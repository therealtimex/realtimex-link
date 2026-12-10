//! Pending connection requests (ADR-2611 §1.4): a new computer
//! without the password asks, the person at this computer allows or denies. The requests live in
//! memory: a restart drops them and the controller sees "expired". Each request has two ids:
//! `id`, the poll capability returned only to the requester, and `ref`, which this computer's UI
//! uses.
//!
//! Each request's outcome (pending, allowed with the client entry it made, denied, expired) is
//! also kept on disk by `ref` for a day after it settles (realtimex-ai-app#3791), so RealTimeX can
//! ask GET /v1/host/connection-requests/{ref} after a lost answer or a restart instead of reading
//! "gone from the list" as an answer. A request is written there before it leaves the list.
//!
//! The client ID a request names is self-reported, so it doesn't make a request anyone's: an open
//! request is handed back only to the same address with the same account verdict, and anyone else
//! naming that client gets a 409.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::sync::Notify;

use crate::error::ApiError;
use crate::store::Store;
use crate::util::{base64url, iso, now_ms, random_bytes, same_bytes};

pub const REQUEST_TTL_MS: i64 = 60 * 1000;
/// Settled requests are kept this long so a poll in flight still learns the outcome.
const SETTLED_TTL_MS: i64 = 60 * 1000;
pub const MAX_WAIT_MS: u64 = 25 * 1000;
const MAX_NAME_LENGTH: usize = 80;
// Requests not from this computer's account (ADR-2611 §1.5).
pub const PER_SOURCE_LIMIT: usize = 3;
const PER_SOURCE_WINDOW_MS: i64 = 10 * 60 * 1000;
pub const TOTAL_LIMIT: usize = 10;
const TOTAL_WINDOW_MS: i64 = 60 * 60 * 1000;
pub const MAX_PENDING_OTHER: usize = 3;
/// Where request outcomes are kept (realtimex-ai-app#3791), by `ref`.
pub const OUTCOMES_KEY: &str = "connectionRequestOutcomes";
/// A settled request's outcome is kept this long.
pub const OUTCOME_TTL_MS: i64 = 24 * 60 * 60 * 1000;
/// At most this many outcomes are kept; the oldest settled go first.
const MAX_OUTCOMES: usize = 500;

/// Control and format characters removed, at most 80 characters: names are attacker-chosen.
pub fn clean_name(value: Option<&Value>) -> String {
    let text = value.and_then(Value::as_str).unwrap_or("");
    let kept: String = text
        .chars()
        .filter(|c| !c.is_control() && !is_format(*c))
        .collect();
    let units: Vec<u16> = kept.trim().encode_utf16().take(MAX_NAME_LENGTH).collect();
    String::from_utf16_lossy(&units)
}

/// Unicode Cf (format) characters that matter in names: bidi controls, zero-width marks, BOM…
fn is_format(c: char) -> bool {
    matches!(c as u32,
        0x00AD | 0x0600..=0x0605 | 0x061C | 0x06DD | 0x070F | 0x0890..=0x0891 | 0x08E2 | 0x180E
        | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x2064 | 0x2066..=0x206F | 0xFEFF
        | 0xFFF9..=0xFFFB | 0x110BD | 0x110CD | 0x13430..=0x1343F | 0x1BCA0..=0x1BCA3
        | 0x1D173..=0x1D17A | 0xE0001 | 0xE0020..=0xE007F)
}

fn new_id() -> String {
    base64url(&random_bytes::<16>())
}

fn at(ms: i64) -> String {
    iso(chrono::DateTime::from_timestamp_millis(ms).unwrap_or_default())
}

#[derive(Clone, Debug)]
pub struct Request {
    pub id: String,
    pub reference: String,
    pub client_id: String,
    pub client_name: String,
    pub machine: String,
    pub same_account: bool,
    pub verified_machine_name: Option<String>,
    pub via: String,
    pub remote_address: Option<String>,
    pub tailnet_login: Option<String>,
    pub created_at: i64,
    pub expires_at: i64,
    pub status: String,
    pub grant: Option<Value>,
    pub admit: Option<Value>,
    pub decided_at: Option<i64>,
    /// Allowed, its entry saved, but its outcome not on disk yet (realtimex-ai-app#3791): kept
    /// in memory past its minute and saved again at every access until that works.
    pub outcome_unsaved: bool,
}

impl Request {
    /// Still waiting: pending, or being allowed right now ("deciding", see `begin_decision`).
    pub fn open(&self) -> bool {
        self.status == "pending" || self.status == "deciding"
    }

    /// What this computer's own UI sees: no poll capability, no admission.
    pub fn visible(&self) -> Value {
        json!({
            "ref": self.reference,
            "clientId": self.client_id,
            "clientName": self.client_name,
            "machine": self.machine,
            "account": { "sameAccount": self.same_account, "verifiedMachineName": self.verified_machine_name },
            "via": self.via,
            "remoteAddress": self.remote_address,
            "tailnetLogin": self.tailnet_login,
            "createdAt": at(self.created_at),
            "expiresAt": at(self.expires_at),
            // Being allowed (`begin_decision`) is still pending to everyone: the request leaves
            // the list only once its client entry is saved (realtimex-ai-app#3791).
            "status": if self.status == "deciding" { "pending" } else { self.status.as_str() },
            "grant": self.grant,
            "decidedAt": self.decided_at.map(at),
        })
    }
}

/// The client entry an admission made: its own `id` and its `clientId`.
pub fn admitted_client(admit: Option<&Value>) -> Option<Value> {
    let client = admit?.get("client")?;
    let id = client.get("id")?.as_str()?;
    let client_id = client.get("clientId")?.as_str()?;
    Some(json!({ "id": id, "clientId": client_id }))
}

/// A request's outcome as it is kept and answered: `pending`, `allowed` (with `client`),
/// `denied` or `expired` (`reason: "withdrawn"` when the requester gave up).
fn outcome_record(request: &Request) -> Value {
    let status = match request.status.as_str() {
        "pending" | "deciding" => "pending",
        "allowed" | "claimed" => "allowed",
        "denied" => "denied",
        _ => "expired",
    };
    let mut record = json!({
        "ref": request.reference,
        "status": status,
        "createdAt": at(request.created_at),
    });
    if request.status == "withdrawn" {
        record["reason"] = json!("withdrawn");
    }
    if status == "allowed" {
        if let Some(client) = admitted_client(request.admit.as_ref()) {
            record["client"] = client;
        }
    }
    if let Some(decided) = request.decided_at.filter(|_| status != "pending") {
        record["settledAt"] = json!(at(decided));
        record["settledAtMs"] = json!(decided);
    }
    record
}

fn settled_ms(record: &Value) -> Option<i64> {
    record.get("settledAtMs").and_then(Value::as_i64)
}

/// Forget outcomes older than a day, then the oldest settled ones past MAX_OUTCOMES.
fn prune_outcomes(map: &mut Map<String, Value>, now: i64) {
    map.retain(|_, record| settled_ms(record).is_none_or(|at| now - at < OUTCOME_TTL_MS));
    while map.len() > MAX_OUTCOMES {
        let oldest = map
            .iter()
            .filter_map(|(reference, record)| Some((settled_ms(record)?, reference.clone())))
            .min();
        match oldest {
            Some((_, reference)) => {
                map.remove(&reference);
            }
            None => break,
        }
    }
}

pub struct NewRequest {
    pub client_id: String,
    pub client_name: Option<Value>,
    pub machine: Option<Value>,
    pub same_account: bool,
    pub verified_machine_name: Option<String>,
    pub via: String,
    pub remote_address: Option<String>,
    pub tailnet_login: Option<String>,
    /// The `requestId` the requester was given for its open request, sent back to ask again.
    pub request_id: Option<String>,
}

/// The requester's poll answer.
pub enum Poll {
    Claimed,
    Allowed(Value),
    Waiting { status: String, expires_at: String },
}

type Hook = Box<dyn Fn(&Request) + Send + Sync>;

#[derive(Default)]
struct State {
    requests: HashMap<String, Request>,
    wakers: HashMap<String, Arc<Notify>>,
    other_sources: HashMap<String, Vec<i64>>,
    other_total: Vec<i64>,
}

pub struct RequestStore {
    state: Mutex<State>,
    on_create: Hook,
    on_settle: Hook,
    /// Where outcomes are kept (`keeping_outcomes`); None keeps them in memory only.
    outcomes: Option<Arc<Store>>,
    /// Tests: outcome writes fail while this is set.
    fail_outcome_writes: AtomicBool,
}

fn request_conflict() -> ApiError {
    ApiError::coded(
        409,
        "request-conflict",
        "Another request to connect is open for this client",
    )
}

fn rate_limited(retry_after_ms: i64) -> ApiError {
    let seconds = ((retry_after_ms.max(0) + 999) / 1000).max(1) as u64;
    ApiError::coded(
        429,
        "rate-limited",
        "Too many requests to connect; try again later",
    )
    .retry_after(seconds)
}

impl RequestStore {
    pub fn new(on_create: Hook, on_settle: Hook) -> Self {
        Self {
            state: Mutex::new(State::default()),
            on_create,
            on_settle,
            outcomes: None,
            fail_outcome_writes: AtomicBool::new(false),
        }
    }

    /// Tests: make every outcome write fail (true) or work again (false).
    #[cfg(test)]
    pub(crate) fn fail_outcome_writes_for_test(&self, fail: bool) {
        self.fail_outcome_writes.store(fail, Ordering::SeqCst);
    }

    /// Keep outcomes in `store` (realtimex-ai-app#3791). Requests that were open when Link
    /// stopped are settled now: allowed when a client entry they admitted was saved, else
    /// expired with the restart.
    pub fn keeping_outcomes(mut self, store: Arc<Store>) -> Self {
        if let Some(Value::Object(mut map)) = store.get(OUTCOMES_KEY) {
            let now = now_ms();
            let clients = store.get(crate::clients::STORE_KEY);
            let mut changed = false;
            for (reference, record) in map.iter_mut() {
                if record.get("status").and_then(Value::as_str) != Some("pending") {
                    continue;
                }
                let admitted = clients.as_ref().and_then(Value::as_array).and_then(|list| {
                    list.iter().find(|client| {
                        client.get("admittedByRequest").and_then(Value::as_str)
                            == Some(reference.as_str())
                    })
                });
                match admitted.and_then(|client| admitted_client(Some(&json!({ "client": client }))))
                {
                    Some(client) => {
                        record["status"] = json!("allowed");
                        record["client"] = client;
                    }
                    None => {
                        record["status"] = json!("expired");
                        record["reason"] = json!("restart");
                    }
                }
                record["settledAt"] = json!(at(now));
                record["settledAtMs"] = json!(now);
                changed = true;
            }
            let before = map.len();
            prune_outcomes(&mut map, now);
            if changed || map.len() != before {
                let _ = store.set(OUTCOMES_KEY, &Value::Object(map));
            }
        }
        self.outcomes = Some(store);
        self
    }

    /// Write this request's outcome to disk (nothing without `keeping_outcomes`).
    fn save_outcome(&self, request: &Request, now: i64) -> Result<(), ApiError> {
        let Some(store) = &self.outcomes else {
            return Ok(());
        };
        if self.fail_outcome_writes.load(Ordering::SeqCst) {
            return Err(ApiError::new(500, "Could not save the request's outcome"));
        }
        let mut map = match store.get(OUTCOMES_KEY) {
            Some(Value::Object(map)) => map,
            _ => Map::new(),
        };
        map.insert(request.reference.clone(), outcome_record(request));
        prune_outcomes(&mut map, now);
        store
            .set(OUTCOMES_KEY, &Value::Object(map))
            .map_err(ApiError::from)
    }

    /// Kept requests that ended denied or expired (withdrawn included): they admitted nobody.
    pub fn ended_without_admission(&self) -> Vec<String> {
        let Some(Value::Object(map)) = self.outcomes.as_ref().and_then(|store| store.get(OUTCOMES_KEY))
        else {
            return Vec::new();
        };
        map.iter()
            .filter(|(_, record)| {
                matches!(record.get("status").and_then(Value::as_str), Some("denied" | "expired"))
            })
            .map(|(reference, _)| reference.clone())
            .collect()
    }

    /// A settled outcome kept on disk, within its day.
    fn saved_outcome(&self, reference: &str, now: i64) -> Option<Value> {
        let saved = self.outcomes.as_ref()?.get(OUTCOMES_KEY)?;
        let record = saved.get(reference)?;
        // Pending on disk but not in memory: left by a restart, settled by the next start.
        let at = settled_ms(record)?;
        (now - at < OUTCOME_TTL_MS).then(|| record.clone())
    }

    /// GET /v1/host/connection-requests/{ref}: the request's outcome, kept a day after it
    /// settled; None for an unknown or forgotten ref.
    pub fn outcome(&self, reference: &str) -> Option<Value> {
        if reference.is_empty() {
            return None;
        }
        let now = now_ms();
        let (answer, expired) = {
            let mut state = self.lock();
            let expired = self.sweep(&mut state, now);
            let in_memory = state
                .requests
                .values()
                .find(|r| r.reference == reference)
                .cloned();
            let answer = match in_memory {
                Some(request) if request.open() => Some(outcome_record(&request)),
                other => self
                    .saved_outcome(reference, now)
                    .or_else(|| other.map(|request| outcome_record(&request))),
            };
            (answer, expired)
        };
        self.settled(expired);
        answer.map(|mut answer| {
            if let Some(fields) = answer.as_object_mut() {
                fields.remove("settledAtMs");
            }
            answer
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Expire what is due and forget what was settled long ago; returns the newly expired.
    fn sweep(&self, state: &mut State, now: i64) -> Vec<Request> {
        let mut expired = Vec::new();
        for request in state.requests.values_mut() {
            if request.status == "pending" && now >= request.expires_at {
                request.status = "expired".into();
                request.decided_at = Some(now);
                let _ = self.save_outcome(request, now);
                expired.push(request.clone());
            }
            // An admission whose outcome didn't save: try again now.
            if request.outcome_unsaved && self.save_outcome(request, now).is_ok() {
                request.outcome_unsaved = false;
            }
        }
        state.requests.retain(|_, r| {
            r.outcome_unsaved
                || r.decided_at
                    .is_none_or(|decided| now - decided < SETTLED_TTL_MS)
        });
        for request in &expired {
            if let Some(waker) = state.wakers.remove(&request.id) {
                waker.notify_waiters();
            }
        }
        let live: Vec<String> = state.requests.keys().cloned().collect();
        state.wakers.retain(|id, _| live.contains(id));
        expired
    }

    fn settled(&self, expired: Vec<Request>) {
        for request in expired {
            (self.on_settle)(&request);
        }
    }

    /// A pending request for this client, or its existing one when the requester asks again with
    /// that request's `requestId` and the same account verdict; 409 for anyone else naming a
    /// client with an open request. The address proves nothing: computers behind one NAT share
    /// it, and a client ID is no secret (every computer the controller connected to has seen it).
    /// 429 for too many requests not from this computer's account.
    pub fn create(&self, new: NewRequest) -> Result<(Request, bool), ApiError> {
        let now = now_ms();
        let (result, expired) = {
            let mut state = self.lock();
            let expired = self.sweep(&mut state, now);
            let existing = state
                .requests
                .values()
                .find(|r| r.client_id == new.client_id && r.open())
                .cloned();
            if let Some(existing) = existing {
                if existing.status == "pending" && same_requester(&existing, &new) {
                    (Ok((existing, false)), expired)
                } else {
                    (Err(request_conflict()), expired)
                }
            } else {
                match Self::check_other_limits(&mut state, &new, now) {
                    Err(error) => (Err(error), expired),
                    Ok(()) => {
                        let request = Request {
                            id: new_id(),
                            reference: new_id(),
                            client_id: new.client_id,
                            client_name: Some(clean_name(new.client_name.as_ref()))
                                .filter(|n| !n.is_empty())
                                .unwrap_or_else(|| "Unnamed computer".into()),
                            machine: clean_name(new.machine.as_ref()),
                            same_account: new.same_account,
                            verified_machine_name: new.verified_machine_name,
                            via: if new.via == "public" {
                                "public".into()
                            } else {
                                "tailnet".into()
                            },
                            remote_address: new.remote_address,
                            tailnet_login: new.tailnet_login,
                            created_at: now,
                            expires_at: now + REQUEST_TTL_MS,
                            status: "pending".into(),
                            grant: None,
                            admit: None,
                            decided_at: None,
                            outcome_unsaved: false,
                        };
                        // On disk too, so a restart settles it (`keeping_outcomes`).
                        let _ = self.save_outcome(&request, now);
                        state.requests.insert(request.id.clone(), request.clone());
                        (Ok((request, true)), expired)
                    }
                }
            }
        };
        self.settled(expired);
        if let Ok((request, true)) = &result {
            (self.on_create)(request);
        }
        result
    }

    fn check_other_limits(state: &mut State, new: &NewRequest, now: i64) -> Result<(), ApiError> {
        if new.same_account {
            return Ok(());
        }
        // Per IPv4 address or IPv6 /64, as the router counts failed sign-ins.
        let source = new
            .remote_address
            .as_deref()
            .map(|address| match address.parse::<std::net::IpAddr>() {
                Ok(ip) => crate::router::source_of(ip),
                Err(_) => address.to_string(),
            })
            .unwrap_or_else(|| "unknown".into());
        state.other_total.retain(|t| now - t < TOTAL_WINDOW_MS);
        let recent: Vec<i64> = state
            .other_sources
            .get(&source)
            .map_or_else(Vec::new, |list| {
                list.iter()
                    .copied()
                    .filter(|t| now - t < PER_SOURCE_WINDOW_MS)
                    .collect()
            });
        let pending_other = state
            .requests
            .values()
            .filter(|r| r.open() && !r.same_account)
            .count();
        if recent.len() >= PER_SOURCE_LIMIT {
            return Err(rate_limited(PER_SOURCE_WINDOW_MS - (now - recent[0])));
        }
        if state.other_total.len() >= TOTAL_LIMIT {
            return Err(rate_limited(TOTAL_WINDOW_MS - (now - state.other_total[0])));
        }
        if pending_other >= MAX_PENDING_OTHER {
            return Err(rate_limited(REQUEST_TTL_MS));
        }
        let mut recent = recent;
        recent.push(now);
        state.other_sources.insert(source, recent);
        state.other_total.push(now);
        Ok(())
    }

    /// Open requests, for this computer's own UI. One being allowed stays listed (as pending)
    /// until its client entry and outcome are saved (realtimex-ai-app#3791).
    pub fn pending(&self) -> Vec<Value> {
        let (list, expired) = {
            let mut state = self.lock();
            let expired = self.sweep(&mut state, now_ms());
            let mut list: Vec<&Request> = state
                .requests
                .values()
                .filter(|r| r.open())
                .collect();
            list.sort_by_key(|r| r.created_at);
            (list.into_iter().map(Request::visible).collect(), expired)
        };
        self.settled(expired);
        list
    }

    /// The request with this reference, as it is now.
    pub fn find(&self, reference: &str) -> Option<Request> {
        self.lock()
            .requests
            .values()
            .find(|r| r.reference == reference)
            .cloned()
    }

    /// Allowing starts: the request is marked "deciding" under the lock, so a second allow (or a
    /// deny) can't settle it while this one admits the client. None when it isn't pending. Ends
    /// with `allow`, `deny_decided`, or `undecide` when admitting failed.
    pub fn begin_decision(&self, reference: &str) -> Option<Request> {
        let (found, expired) = {
            let mut state = self.lock();
            let expired = self.sweep(&mut state, now_ms());
            let found = state
                .requests
                .values_mut()
                .find(|r| r.reference == reference && r.status == "pending")
                .map(|request| {
                    request.status = "deciding".into();
                    request.clone()
                });
            (found, expired)
        };
        self.settled(expired);
        found
    }

    /// Admitting failed: the request is pending again (until it expires as usual).
    pub fn undecide(&self, reference: &str) {
        let mut state = self.lock();
        if let Some(request) = state
            .requests
            .values_mut()
            .find(|r| r.reference == reference && r.status == "deciding")
        {
            request.status = "pending".into();
        }
    }

    /// The requester's poll: waits up to `wait_ms` (at most 25 s) for a change. An allowed
    /// request is answered with its admission exactly once; it is "claimed" afterwards.
    pub async fn poll(&self, id: &str, wait_ms: u64) -> Option<Poll> {
        let wait = {
            let mut state = self.lock();
            self.sweep(&mut state, now_ms());
            let request = state.requests.get(id)?;
            if request.status == "pending" && wait_ms > 0 {
                let until_expiry = (request.expires_at - now_ms()).max(0) as u64;
                let waker = state
                    .wakers
                    .entry(id.to_string())
                    .or_insert_with(|| Arc::new(Notify::new()))
                    .clone();
                Some((waker, wait_ms.min(MAX_WAIT_MS).min(until_expiry + 50)))
            } else {
                None
            }
        };
        if let Some((waker, ms)) = wait {
            let _ = tokio::time::timeout(Duration::from_millis(ms), waker.notified()).await;
        }
        let (answer, expired) = {
            let mut state = self.lock();
            let expired = self.sweep(&mut state, now_ms());
            let request = state.requests.get_mut(id);
            let answer = request.map(|request| match request.status.as_str() {
                "claimed" => Poll::Claimed,
                "allowed" => {
                    request.status = "claimed".into();
                    Poll::Allowed(request.admit.clone().unwrap_or(json!({})))
                }
                // Being allowed is still waiting, as far as the requester knows.
                "deciding" => Poll::Waiting {
                    status: "pending".into(),
                    expires_at: at(request.expires_at),
                },
                status => Poll::Waiting {
                    status: status.to_string(),
                    expires_at: at(request.expires_at),
                },
            });
            (answer, expired)
        };
        self.settled(expired);
        answer
    }

    /// Settle the first request `matches` accepts, when its status is one of `from`. The outcome
    /// is written to disk before the request changes (realtimex-ai-app#3791): with `strict`, a
    /// failed write leaves it as it was and is the answer; otherwise it settles anyway.
    fn settle(
        &self,
        matches: impl Fn(&Request) -> bool,
        from: &[&str],
        status: &str,
        grant: Option<Value>,
        admit: Option<Value>,
        strict: bool,
    ) -> Result<bool, ApiError> {
        let (settled, swept) = {
            let mut state = self.lock();
            let now = now_ms();
            let swept = self.sweep(&mut state, now);
            let found = state
                .requests
                .values_mut()
                .find(|r| matches(r) && from.contains(&r.status.as_str()));
            let settled = match found {
                None => Ok(None),
                Some(request) => {
                    let mut next = request.clone();
                    next.status = status.into();
                    next.decided_at = Some(now);
                    next.grant = grant;
                    next.admit = admit;
                    match self.save_outcome(&next, now) {
                        Err(error) if strict => Err(error),
                        saved => {
                            // An allow's entry is saved already: it stays allowed, and the
                            // outcome is saved again at the next access (`sweep`).
                            next.outcome_unsaved = saved.is_err();
                            *request = next;
                            Ok(Some(request.clone()))
                        }
                    }
                }
            };
            if let Ok(Some(settled)) = &settled {
                if let Some(waker) = state.wakers.remove(&settled.id) {
                    waker.notify_waiters();
                }
            }
            (settled, swept)
        };
        self.settled(swept);
        match settled? {
            None => Ok(false),
            Some(settled) => {
                (self.on_settle)(&settled);
                Ok(true)
            }
        }
    }

    /// The requester gave up (or connected with the password). Idempotent.
    pub fn withdraw(&self, id: &str) -> Option<String> {
        let _ = self.settle(|r| r.id == id, &["pending"], "withdrawn", None, None, false);
        let state = self.lock();
        state.requests.get(id).map(|r| r.status.clone())
    }

    /// Any open request of this client is withdrawn (it got in some other way).
    pub fn withdraw_client(&self, client_id: &str) {
        while self
            .settle(
                |r| r.client_id == client_id && r.status == "pending",
                &["pending"],
                "withdrawn",
                None,
                None,
                false,
            )
            .unwrap_or(false)
        {}
    }

    /// Only a request `begin_decision` marked: the admission in `admit` was made for it, and its
    /// client entry is saved, so it is allowed from now on whatever happens: it never goes back
    /// to pending, and deny, withdraw and expiry no longer apply. Its outcome (with that entry's
    /// `id` and `clientId`) is saved now, or again at each access until that works.
    pub fn allow(&self, reference: &str, grant: Value, admit: Value) -> bool {
        self.settle(
            |r| r.reference == reference,
            &["deciding"],
            "allowed",
            Some(grant),
            Some(admit),
            false,
        )
        .unwrap_or(false)
    }

    pub fn deny(&self, reference: &str) -> Result<bool, ApiError> {
        self.settle(|r| r.reference == reference, &["pending"], "denied", None, None, true)
    }

    /// The client couldn't be admitted after all (revoked meanwhile): the requester is denied.
    pub fn deny_decided(&self, reference: &str) -> bool {
        self.settle(|r| r.reference == reference, &["deciding"], "denied", None, None, false)
            .unwrap_or(false)
    }
}

/// The same requester asking again: it holds the request's poll capability (only ever sent to
/// whoever created it), with the same account verdict.
fn same_requester(existing: &Request, new: &NewRequest) -> bool {
    new.request_id
        .as_deref()
        .is_some_and(|id| same_bytes(id.as_bytes(), existing.id.as_bytes()))
        && existing.same_account == new.same_account
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> RequestStore {
        RequestStore::new(Box::new(|_| {}), Box::new(|_| {}))
    }

    fn ask(store: &RequestStore, client: &str, from: &str) -> Result<(Request, bool), ApiError> {
        ask_again(store, client, from, None)
    }

    /// Asking with the `requestId` an earlier answer gave (or a guessed one).
    fn ask_again(
        store: &RequestStore,
        client: &str,
        from: &str,
        request_id: Option<&str>,
    ) -> Result<(Request, bool), ApiError> {
        store.create(NewRequest {
            client_id: client.into(),
            client_name: Some(json!("Laptop\u{202e}")),
            machine: None,
            same_account: false,
            verified_machine_name: None,
            via: "tailnet".into(),
            remote_address: Some(from.into()),
            tailnet_login: None,
            request_id: request_id.map(str::to_string),
        })
    }

    #[tokio::test]
    async fn allowed_once_then_claimed() {
        let store = store();
        let (request, created) = ask(&store, "c1", "100.64.0.2").unwrap();
        assert!(created);
        assert_eq!(request.client_name, "Laptop");
        assert!(
            !ask_again(&store, "c1", "100.64.0.2", Some(&request.id))
                .unwrap()
                .1
        );
        assert_eq!(store.pending().len(), 1);
        assert!(store.pending()[0].get("id").is_none());
        // Allowing needs the decision started first.
        assert!(!store.allow(&request.reference, json!({}), json!({})));
        assert!(store.begin_decision(&request.reference).is_some());
        assert!(store.begin_decision(&request.reference).is_none());
        assert!(store.allow(
            &request.reference,
            json!({ "view": true }),
            json!({ "token": "t" })
        ));
        assert!(!store.deny(&request.reference).unwrap());
        assert!(
            matches!(store.poll(&request.id, 0).await, Some(Poll::Allowed(admit)) if admit["token"] == "t")
        );
        assert!(matches!(
            store.poll(&request.id, 0).await,
            Some(Poll::Claimed)
        ));
        assert!(store.poll("unknown", 0).await.is_none());
    }

    #[tokio::test]
    async fn a_waiting_poll_wakes_when_decided() {
        let store = Arc::new(store());
        let (request, _) = ask(&store, "c1", "100.64.0.2").unwrap();
        let poller = {
            let store = store.clone();
            let id = request.id.clone();
            tokio::spawn(async move { store.poll(&id, 20_000).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        store.deny(&request.reference).unwrap();
        let answer = tokio::time::timeout(Duration::from_secs(2), poller)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(answer, Some(Poll::Waiting { status, .. }) if status == "denied"));
    }

    #[test]
    fn another_requester_cannot_take_over_an_open_request() {
        let store = store();
        let (request, _) = ask(&store, "c1", "100.64.0.2").unwrap();
        // The same client ID from another address: 409, not the request.
        let error = ask(&store, "c1", "100.64.0.3").unwrap_err();
        assert_eq!(
            (error.status, error.code.as_deref()),
            (409, Some("request-conflict"))
        );
        // Nor with the request's ID but another account verdict.
        let error = store
            .create(NewRequest {
                client_id: "c1".into(),
                client_name: None,
                machine: None,
                same_account: true,
                verified_machine_name: None,
                via: "tailnet".into(),
                remote_address: Some("100.64.0.2".into()),
                tailnet_login: None,
                request_id: Some(request.id.clone()),
            })
            .unwrap_err();
        assert_eq!(error.status, 409);
        // While it is being allowed, nobody gets it, not even the requester with its ID.
        store.begin_decision(&request.reference).unwrap();
        assert_eq!(
            ask_again(&store, "c1", "100.64.0.2", Some(&request.id))
                .unwrap_err()
                .status,
            409
        );
        store.undecide(&request.reference);
        // The requester asks again with its ID, even from a new address (a phone that moved).
        let (again, created) = ask_again(&store, "c1", "100.64.0.9", Some(&request.id)).unwrap();
        assert!(!created);
        assert_eq!(again.id, request.id);
    }

    /// Two computers behind one NAT: same public address, same (known) client ID, same verdict.
    /// Only the one that created the request can get it back or claim the admission.
    #[tokio::test]
    async fn a_neighbour_behind_the_same_address_gets_nothing() {
        let store = store();
        let (request, _) = ask(&store, "c1", "203.0.113.7").unwrap();
        // The neighbour without the request's ID, or with a guessed one: 409, no request.
        for guess in [None, Some("not-the-id"), Some("")] {
            let error = ask_again(&store, "c1", "203.0.113.7", guess).unwrap_err();
            assert_eq!(
                (error.status, error.code.as_deref()),
                (409, Some("request-conflict"))
            );
        }
        assert_eq!(store.pending().len(), 1);
        // The person allows it: the admission goes to the creator's poll, once.
        store.begin_decision(&request.reference).unwrap();
        assert!(store.allow(
            &request.reference,
            json!({ "view": true }),
            json!({ "token": "t" })
        ));
        assert!(store.poll("not-the-id", 0).await.is_none());
        assert!(
            matches!(store.poll(&request.id, 0).await, Some(Poll::Allowed(admit)) if admit["token"] == "t")
        );
        // Settled: the client ID is free again, as a new request.
        let (next, created) = ask(&store, "c1", "203.0.113.7").unwrap();
        assert!(created);
        assert_ne!(next.id, request.id);
    }

    #[tokio::test]
    async fn a_decision_in_progress_looks_pending_and_settles_once() {
        let store = store();
        let (request, _) = ask(&store, "c1", "100.64.0.2").unwrap();
        store.begin_decision(&request.reference).unwrap();
        assert!(matches!(
            store.poll(&request.id, 0).await,
            Some(Poll::Waiting { status, .. }) if status == "pending"
        ));
        // The requester can't withdraw it now, and a second allow finds nothing to start.
        assert_eq!(store.withdraw(&request.id).as_deref(), Some("deciding"));
        assert!(store.begin_decision(&request.reference).is_none());
        assert!(store.allow(&request.reference, json!({}), json!({ "token": "t" })));
        assert!(!store.allow(&request.reference, json!({}), json!({ "token": "u" })));
        assert!(!store.deny(&request.reference).unwrap());
    }

    fn kept(dir: &std::path::Path) -> (Arc<Store>, RequestStore) {
        let saved = Arc::new(Store::open(dir).unwrap());
        (saved.clone(), store().keeping_outcomes(saved))
    }

    /// realtimex-ai-app#3791: while a request is being allowed it stays listed (as pending) and
    /// its outcome is pending; it leaves the list only with its outcome saved, which a store
    /// opened afterwards (a restart) reads back with the entry.
    #[test]
    fn an_allowed_request_leaves_the_list_only_with_its_outcome_saved() {
        let dir = tempfile::tempdir().unwrap();
        let (saved, store) = kept(dir.path());
        let (request, _) = ask(&store, "c1", "100.64.0.2").unwrap();
        assert_eq!(store.outcome(&request.reference).unwrap()["status"], "pending");
        store.begin_decision(&request.reference).unwrap();
        let listed = store.pending();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["status"], "pending");
        assert_eq!(store.outcome(&request.reference).unwrap()["status"], "pending");
        // Still pending on disk: the entry isn't admitted yet.
        assert_eq!(
            saved.get(OUTCOMES_KEY).unwrap()[&request.reference]["status"],
            "pending"
        );
        let admit = json!({ "token": "t", "client": { "id": "e1", "clientId": "c1", "name": "Laptop" } });
        assert!(store.allow(&request.reference, json!({ "view": true }), admit));
        // Off the list, and the outcome on disk names the entry.
        assert!(store.pending().is_empty());
        let on_disk = saved.get(OUTCOMES_KEY).unwrap()[&request.reference].clone();
        assert_eq!(on_disk["status"], "allowed");
        assert_eq!(on_disk["client"], json!({ "id": "e1", "clientId": "c1" }));
        let (_, restarted) = kept(dir.path());
        let outcome = restarted.outcome(&request.reference).unwrap();
        assert_eq!(outcome["status"], "allowed");
        assert_eq!(outcome["client"], json!({ "id": "e1", "clientId": "c1" }));
        assert!(outcome["settledAt"].is_string());
        assert!(outcome.get("settledAtMs").is_none());
    }

    /// realtimex-ai-app#3791: every state of GET /v1/host/connection-requests/{ref}, before and
    /// after a restart: pending, allowed, denied, expired (withdrawn too), unknown.
    #[test]
    fn outcomes_for_every_state_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let (_, store) = kept(dir.path());
        let (allowed, _) = ask(&store, "c1", "100.64.0.1").unwrap();
        let (denied, _) = ask(&store, "c2", "100.64.0.2").unwrap();
        let (withdrawn, _) = ask(&store, "c3", "100.64.0.3").unwrap();
        store.begin_decision(&allowed.reference).unwrap();
        assert!(store.allow(
            &allowed.reference,
            json!({ "view": true }),
            json!({ "client": { "id": "e1", "clientId": "c1" } }),
        ));
        store.deny(&denied.reference).unwrap();
        store.withdraw(&withdrawn.id);
        let check = |store: &RequestStore| {
            assert_eq!(store.outcome(&allowed.reference).unwrap()["status"], "allowed");
            let denied = store.outcome(&denied.reference).unwrap();
            assert_eq!(denied["status"], "denied");
            assert!(denied.get("client").is_none());
            let withdrawn = store.outcome(&withdrawn.reference).unwrap();
            assert_eq!(withdrawn["status"], "expired");
            assert_eq!(withdrawn["reason"], "withdrawn");
            assert!(store.outcome("unknown-ref").is_none());
            assert!(store.outcome("").is_none());
            // The poll capability is not a ref.
            assert!(store.outcome(&allowed.id).is_none());
        };
        check(&store);
        let (_, restarted) = kept(dir.path());
        check(&restarted);
    }

    /// realtimex-ai-app#3791: requests open when Link stopped are settled by the next start:
    /// allowed when an entry they admitted was saved (Link stopped between the two writes),
    /// else expired with the restart.
    #[test]
    fn a_restart_settles_requests_that_were_open() {
        let dir = tempfile::tempdir().unwrap();
        let (saved, store) = kept(dir.path());
        let (admitted, _) = ask(&store, "c1", "100.64.0.1").unwrap();
        let (open, _) = ask(&store, "c2", "100.64.0.2").unwrap();
        store.begin_decision(&admitted.reference).unwrap();
        // The entry was saved; Link stopped before the outcome was.
        saved
            .set(
                crate::clients::STORE_KEY,
                &json!([{ "id": "e1", "clientId": "c1", "admittedByRequest": admitted.reference }]),
            )
            .unwrap();
        let (_, restarted) = kept(dir.path());
        let allowed = restarted.outcome(&admitted.reference).unwrap();
        assert_eq!(allowed["status"], "allowed");
        assert_eq!(allowed["client"], json!({ "id": "e1", "clientId": "c1" }));
        let expired = restarted.outcome(&open.reference).unwrap();
        assert_eq!(expired["status"], "expired");
        assert_eq!(expired["reason"], "restart");
        assert!(restarted.pending().is_empty());
    }

    /// Outcomes are kept a day after they settle, then forgotten (404 unknown).
    #[test]
    fn outcomes_are_forgotten_after_a_day() {
        let dir = tempfile::tempdir().unwrap();
        let (saved, store) = kept(dir.path());
        let (request, _) = ask(&store, "c1", "100.64.0.1").unwrap();
        store.deny(&request.reference).unwrap();
        let mut outcomes = saved.get(OUTCOMES_KEY).unwrap();
        let old = now_ms() - OUTCOME_TTL_MS - 1;
        outcomes[&request.reference]["settledAtMs"] = json!(old);
        saved.set(OUTCOMES_KEY, &outcomes).unwrap();
        // The next start forgets it, on disk too.
        let (_, restarted) = kept(dir.path());
        assert!(restarted.outcome(&request.reference).is_none());
        assert!(saved.get(OUTCOMES_KEY).unwrap().get(&request.reference).is_none());
    }

    #[test]
    fn limits_requests_from_other_accounts() {
        let store = store();
        for n in 0..MAX_PENDING_OTHER {
            ask(&store, &format!("c{n}"), &format!("100.64.0.{n}")).unwrap();
        }
        let error = ask(&store, "c9", "100.64.0.9").unwrap_err();
        assert_eq!(
            (error.status, error.code.as_deref()),
            (429, Some("rate-limited"))
        );
        assert!(error.retry_after.is_some());
    }
}
