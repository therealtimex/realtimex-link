//! Hosting: being the computer others control. This
//! machine has an App ID and a password the user can copy or change; controllers sign in with
//! the password or a client key and are listed as clients, each with its own permissions; a new
//! computer may ask first. It listens on Tailscale.
//!
//! It is also reached through its own Public Exposure relay (relay.rs) once RealTimeX has signed
//! it in; its App ID is then the relay's exposure ID.
//!
//! "Allow my own computers" admits a controller that proves the same RealTimeX account
//! (identity.rs) without asking; without this computer's account it behaves like "Ask me".

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use serde_json::{json, Value};

use crate::audit::{Audit, Outcome, Who as AuditWho};
use crate::backend::Backend;
use crate::clients::{normalize_permissions, Authenticated, ClientStore, ConnectRequest, KeyState};
use crate::error::ApiError;
use crate::identity::IdentityVerifier;
use crate::password;
use crate::relay::Relay;
use crate::requests::{NewRequest, Poll, RequestStore};
use crate::router::{self, Listener};
use crate::secret_box::SecretBox;
use crate::store::Store;
use crate::tailscale::{self, Tailnet};
use crate::util::{iso_now, now_ms};

pub const DEFAULT_PORT: u16 = 7420;
/// Several hosts can share a machine (the installed app and a dev build): each takes the first
/// free port; controllers scan the same range.
pub const PORT_RANGE: u16 = 10;
/// How often the Tailscale watcher asks the CLI again (realtimex-ai-app#3654). The CLI is never
/// asked on a request's path: a person's own `tailscale` can hang for seconds.
const TAILSCALE_INTERVAL: Duration = Duration::from_secs(15);
pub const NEW_COMPUTER_POLICIES: [&str; 3] = ["ask", "own-account", "password-only"];
const DEFAULT_NEW_COMPUTER_POLICY: &str = "ask";
/// A saved client's first request after this long without one is a new session (ADR-2611 §3).
const SESSION_GAP_MS: i64 = 10 * 60 * 1000;
/// macOS permissions are read in a fresh helper process (a grant reaches only processes started
/// after it); the window asks for the overview every few seconds, so the answer is kept this long.
const PERMISSIONS_FOR: Duration = Duration::from_secs(10);
/// The window's light/dark theme as RealTimeX set it (absent: follow the OS).
const APPEARANCE_KEY: &str = "appearance";
const LANGUAGE_KEY: &str = "language";

pub mod keys {
    pub const PASSWORD: &str = "password";
    pub const FALLBACK_APP_ID: &str = "fallback-app-id";
    pub const SETTINGS: &str = "settings";
}

pub struct Settings {
    pub default_permissions: Value,
    pub allow_incoming: bool,
    pub new_computer_policy: String,
    /// "Keep RealTimeX Link running" (realtimex-ai-app#2836): on by default. Off, nothing reaches
    /// this computer (no relay, no remote control) and Link doesn't start at login.
    pub keep_running: bool,
    /// How many virtual displays a headless GNOME Wayland session records (realtimex-link#12):
    /// 1 to 4, 1 by default (as 0.2.6). The next remote session takes it.
    pub virtual_displays: u32,
}

struct State {
    password: String,
    password_changed_at: Option<String>,
    fallback_app_id: String,
    default_permissions: Value,
    allow_incoming: bool,
    new_computer_policy: String,
    keep_running: bool,
    virtual_displays: u32,
    last_error: Option<String>,
    helper_error: Option<String>,
    tailscale: Option<Tailnet>,
    /// Whether the Tailscale watcher has answered once: until then `tailscale` is unknown.
    tailscale_checked: bool,
    listening: Option<String>,
    port: u16,
    session: Option<Value>,
    stopped: bool,
}

/// A sign-in's answer: the HTTP status and body POST /connect sends.
pub struct Admitted {
    pub status: u16,
    pub body: Value,
    pub wrong_password: bool,
    pub retry_after: Option<u64>,
}

impl Admitted {
    fn refuse(status: u16, code: &str, error: &str) -> Self {
        Self {
            status,
            body: json!({ "error": error, "code": code }),
            wrong_password: false,
            retry_after: None,
        }
    }
}

pub struct Host {
    pub store: Arc<Store>,
    /// The activity log (audit.rs, realtimex-ai-app#3055 §1.4).
    pub audit: Audit,
    /// The accessibility layer's refs and queue (ax.rs, Phase 2), shared by remote clients and
    /// agents on this computer.
    pub ax: crate::ax::Ax,
    secrets: SecretBox,
    pub clients: ClientStore,
    pub requests: RequestStore,
    pub backend: Arc<Backend>,
    state: Mutex<State>,
    listener: tokio::sync::Mutex<Option<Listener>>,
    /// This computer's own Public Exposure (relay.rs).
    pub relay: Arc<Relay>,
    /// Link's own sign-in to the account (signin.rs).
    pub signin: Arc<crate::signin::SignIn>,
    /// Link's own updates (update.rs).
    pub updater: Arc<crate::update::Updater>,
    identity: IdentityVerifier,
    reconciling: tokio::sync::Mutex<()>,
    /// Asks the Tailscale watcher to check now instead of at its next tick.
    tailscale_poke: tokio::sync::Notify,
    last_active: Mutex<HashMap<String, i64>>,
    permissions: Mutex<Option<(std::time::Instant, Value)>>,
    base_port: u16,
    me: Weak<Host>,
    pub log: Arc<dyn Fn(&str) + Send + Sync>,
}

impl Host {
    pub fn new(
        store: Arc<Store>,
        secrets: SecretBox,
        backend: Arc<Backend>,
        base_port: u16,
        log: Arc<dyn Fn(&str) + Send + Sync>,
    ) -> Arc<Self> {
        let audit = Audit::start(store.clone());
        let host = Arc::new_cyclic(|me: &Weak<Host>| {
            let created = log.clone();
            let settled = log.clone();
            let asked = audit.clone();
            let expired = audit.clone();
            let revoker = me.clone();
            Host {
                clients: ClientStore::new(store.clone()),
                requests: RequestStore::new(
                    Box::new(move |request| {
                        let kind = if request.same_account {
                            "same account"
                        } else {
                            "other"
                        };
                        created(&format!(
                            "[remote-control] {} asks to connect ({kind})",
                            request.client_name
                        ));
                        // A pending request (Addendum 1 D3); the owner's answer is an access row.
                        asked.note(
                            request_who(request),
                            "connect",
                            Outcome::Pending,
                            None,
                            json!({}),
                        );
                    }),
                    Box::new(move |request| {
                        settled(&format!(
                            "[remote-control] request from {}: {}",
                            request.client_name, request.status
                        ));
                        // Ended without an admission: no entry may name it (realtimex-ai-app#3791).
                        if matches!(request.status.as_str(), "denied" | "withdrawn" | "expired") {
                            if let Some(host) = revoker.upgrade() {
                                // A failed save is kept and tried again at every access
                                // (`revokePending` until then).
                                let _ = host.clients.revoke_by_request(&request.reference);
                            }
                        }
                        // Nobody answered within its minute.
                        if request.status == "expired" {
                            expired.note(
                                request_who(request),
                                "connect",
                                Outcome::Refused,
                                Some("request-expired"),
                                json!({}),
                            );
                        }
                    }),
                )
                .keeping_outcomes(store.clone()),
                audit,
                ax: crate::ax::Ax::new(ax_state_dir()),
                store,
                secrets,
                backend,
                state: Mutex::new(State {
                    password: String::new(),
                    password_changed_at: None,
                    fallback_app_id: String::new(),
                    default_permissions: json!({ "view": true, "control": true }),
                    allow_incoming: false,
                    new_computer_policy: DEFAULT_NEW_COMPUTER_POLICY.into(),
                    keep_running: true,
                    virtual_displays: crate::backend::DEFAULT_VIRTUAL_DISPLAYS,
                    last_error: None,
                    helper_error: None,
                    tailscale: None,
                    tailscale_checked: false,
                    listening: None,
                    port: base_port,
                    session: None,
                    stopped: true,
                }),
                listener: tokio::sync::Mutex::new(None),
                relay: Relay::new(me.clone()),
                signin: Arc::new(crate::signin::SignIn::new(me.clone())),
                updater: crate::update::Updater::new(me.clone()),
                identity: IdentityVerifier::new(),
                reconciling: tokio::sync::Mutex::new(()),
                tailscale_poke: tokio::sync::Notify::new(),
                last_active: Mutex::new(HashMap::new()),
                permissions: Mutex::new(None),
                base_port,
                me: me.clone(),
                log,
            }
        });
        // Requests kept as denied or expired admitted nobody: an entry naming one (a revocation
        // that couldn't be saved before Link stopped) is revoked now (realtimex-ai-app#3791).
        for reference in host.requests.ended_without_admission() {
            let _ = host.clients.revoke_by_request(&reference);
        }
        host
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    // --- identity -----------------------------------------------------------

    /// This computer's App ID, Link's own: its relay exposure ID once it has one (relay.rs), else
    /// the one it made for itself.
    pub fn app_id(&self) -> String {
        self.relay
            .exposure_id()
            .unwrap_or_else(|| self.state().fallback_app_id.clone())
    }

    /// The App IDs Link had before: the one it made for itself before its relay exposure, and its
    /// own exposure's before it adopted RealTimeX's. Controllers that saved one find Link by it
    /// and move to the current one.
    pub fn former_app_ids(&self) -> Vec<String> {
        let current = self.app_id();
        let fallback = self.state().fallback_app_id.clone();
        // And the exposure IDs it had before it adopted RealTimeX's (relay.rs).
        let mut former = self.relay.former_ids();
        if !fallback.is_empty() && !former.contains(&fallback) {
            former.push(fallback);
        }
        former.retain(|id| *id != current);
        former
    }

    pub fn identity(&self) -> Value {
        // Controllers mark only "dev" (a development build); the daemon is an installed app.
        // label: which Link instance on that computer (instance.rs), null for the default one.
        let mut identity = json!({
            "appId": self.app_id(),
            "machine": machine_name(),
            "channel": "app",
            "label": crate::instance::label(),
        });
        let former = self.former_app_ids();
        if !former.is_empty() {
            identity["formerAppIds"] = json!(former);
        }
        identity
    }

    /// A secret sealed with this computer's key (for the store).
    pub fn seal_secret(&self, text: &str) -> anyhow::Result<Value> {
        self.secrets.seal(text)
    }

    pub fn open_secret(&self, sealed: &Value) -> Option<String> {
        self.secrets.open(sealed)
    }

    pub fn password(&self) -> String {
        self.state().password.clone()
    }

    pub fn settings(&self) -> Settings {
        let state = self.state();
        Settings {
            default_permissions: state.default_permissions.clone(),
            allow_incoming: state.allow_incoming,
            new_computer_policy: state.new_computer_policy.clone(),
            keep_running: state.keep_running,
            virtual_displays: state.virtual_displays,
        }
    }

    /// Whether other computers may connect now: allowed, and Link is kept running. Off, every
    /// remote client is refused, admitted or not (realtimex-ai-app#3173); agents on this computer
    /// (`/v1/rc/*`, `/v1/ax/*`) don't ask.
    pub fn incoming(&self) -> bool {
        let state = self.state();
        state.allow_incoming && state.keep_running
    }

    /// Tests: "Allow remote control" without the listener, Tailscale or the backend.
    #[cfg(test)]
    pub(crate) fn set_incoming_for_test(&self, allow: bool) {
        self.state().allow_incoming = allow;
    }

    /// This computer's own Public Exposure (relay.rs): { state, url, detail }.
    pub fn public_state(&self) -> Value {
        self.relay.state()
    }

    pub fn load_identity(&self) -> Result<(), ApiError> {
        let settings = self.store.get(keys::SETTINGS).unwrap_or(json!({}));
        {
            let mut state = self.state();
            if let Some(permissions) = settings.get("defaultPermissions").filter(|v| v.is_object())
            {
                state.default_permissions = normalize_permissions(permissions);
            }
            state.allow_incoming = settings.get("allowIncoming") == Some(&Value::Bool(true));
            state.keep_running = settings.get("keepRunning") != Some(&Value::Bool(false));
            state.virtual_displays = settings
                .get("virtualDisplays")
                .and_then(Value::as_u64)
                .filter(|n| crate::backend::VIRTUAL_DISPLAYS.contains(n))
                .map_or(crate::backend::DEFAULT_VIRTUAL_DISPLAYS, |n| n as u32);
            self.backend.set_virtual_displays(state.virtual_displays);
            state.new_computer_policy = settings
                .get("newComputerPolicy")
                .and_then(Value::as_str)
                .filter(|policy| NEW_COMPUTER_POLICIES.contains(policy))
                .unwrap_or(DEFAULT_NEW_COMPUTER_POLICY)
                .to_string();
        }
        let mut fallback = self
            .store
            .get(keys::FALLBACK_APP_ID)
            .and_then(|v| v.as_str().map(String::from))
            .unwrap_or_default();
        if fallback.is_empty() {
            let number =
                10_000_000 + u32::from_le_bytes(crate::util::random_bytes::<4>()) % 90_000_000;
            fallback = format!("rc{number}");
            self.store.set(keys::FALLBACK_APP_ID, &json!(fallback))?;
        }
        self.state().fallback_app_id = fallback;
        let stored = self.store.get(keys::PASSWORD);
        let saved = stored
            .as_ref()
            .and_then(|s| s.get("ciphertext"))
            .and_then(Value::as_str)
            .and_then(|ciphertext| self.secrets.decrypt(ciphertext))
            .filter(|password| !password.is_empty());
        match (saved, stored) {
            (Some(password), Some(stored)) => {
                let generation = stored
                    .get("generation")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                self.clients
                    .key_generation
                    .store(generation, std::sync::atomic::Ordering::SeqCst);
                let mut state = self.state();
                state.password = password;
                state.password_changed_at = stored
                    .get("changedAt")
                    .and_then(Value::as_str)
                    .map(String::from);
            }
            _ => self.save_password(&password::generate(), false)?,
        }
        Ok(())
    }

    fn save_password(&self, password: &str, bump_generation: bool) -> Result<(), ApiError> {
        let ciphertext = self
            .secrets
            .encrypt(password)
            .map_err(|_| ApiError::internal("Could not encrypt the Remote Control password"))?;
        let current = self
            .clients
            .key_generation
            .load(std::sync::atomic::Ordering::SeqCst);
        let generation = current + i64::from(bump_generation);
        let changed_at = iso_now();
        self.store.set(
            keys::PASSWORD,
            &json!({ "ciphertext": ciphertext, "changedAt": changed_at, "generation": generation }),
        )?;
        self.clients
            .key_generation
            .store(generation, std::sync::atomic::Ordering::SeqCst);
        let mut state = self.state();
        state.password = password.to_string();
        state.password_changed_at = Some(changed_at);
        Ok(())
    }

    /// New password: every client must sign in again with it; the running session ends.
    pub async fn change_password(&self, password: Option<&str>) -> Result<(), ApiError> {
        let next = match password {
            Some(password) => password::validate(password)?,
            None => password::generate(),
        };
        self.save_password(&next, true)?;
        self.audit.note(
            AuditWho::owner(None),
            "access",
            Outcome::Ok,
            None,
            json!({ "change": "new-password" }),
        );
        self.clients.sign_out_all()?;
        self.end_streams(|_| true).await;
        let _ = self.backend.stop().await;
        self.state().session = None;
        Ok(())
    }

    // --- sign-in ------------------------------------------------------------

    /// POST /connect (ADR-2611 §1.3), first match wins: client key, password, password-only
    /// refusal, else a pending request. `password_blocked`: too many wrong passwords lately
    /// (router.rs), which refuses the password branch only.
    pub async fn admit(
        &self,
        body: &Value,
        address: &str,
        via: &str,
        password_blocked: bool,
    ) -> Result<Admitted, ApiError> {
        if !self.incoming() {
            return Ok(Admitted::refuse(
                403,
                "not-accepting",
                "This computer does not accept remote control",
            ));
        }
        let text = |key: &str| {
            body.get(key)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        let client = body
            .get("client")
            .filter(|c| c.is_object())
            .cloned()
            .unwrap_or(json!({}));
        let client_id = match client.get("id") {
            Some(Value::String(id)) => id.clone(),
            Some(Value::Number(n)) => n.to_string(),
            _ => String::new(),
        };
        let actor = if client.get("actor").and_then(Value::as_str) == Some("agent") {
            "agent"
        } else {
            "person"
        };
        let who = Who {
            client_id,
            name: client.get("name").cloned(),
            machine: client.get("machine").cloned(),
            actor,
            address: address.to_string(),
            via: via.to_string(),
        };
        let client_key = text("clientKey");
        if !client_key.is_empty() {
            return Ok(match self.clients.by_client_key(&client_key) {
                Some(KeyState::Ok(found)) => {
                    let id = found
                        .get("clientId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    self.admit_client(
                        &Who {
                            client_id: id,
                            ..who
                        },
                        "client-key",
                        None,
                        false,
                        None,
                    )?
                }
                Some(KeyState::Revoked) => Admitted::refuse(
                    403,
                    "access-revoked",
                    "This computer no longer accepts this client",
                ),
                // Reset by a password change, or unknown (removed): the controller recovers.
                _ => Admitted::refuse(
                    401,
                    "credential-reset",
                    "Sign in again: this computer's password changed",
                ),
            });
        }
        let supplied = text("password");
        if !supplied.is_empty() {
            if password_blocked {
                // As the router's other 429s say it.
                return Ok(Admitted {
                    status: 429,
                    body: json!({ "error": "Too many failed attempts" }),
                    wrong_password: false,
                    retry_after: None,
                });
            }
            if !password::same(&self.password(), &supplied) {
                let mut refused =
                    Admitted::refuse(401, "wrong-password", "Wrong App ID or password");
                refused.wrong_password = true;
                return Ok(refused);
            }
            self.requests.withdraw_client(&who.client_id);
            let request_id = text("requestId");
            if !request_id.is_empty() {
                self.requests.withdraw(&request_id);
            }
            return self.admit_client(&who, "password", None, false, None);
        }
        // Same account (identity.rs): in at once with "Allow my own computers", else marked so.
        let identity = text("identity");
        let account = if identity.is_empty() {
            None
        } else {
            self.identity
                .verify(
                    &self.store,
                    &identity,
                    &self.app_id(),
                    &self.relay.api_base(),
                )
                .await
        };
        if account.is_some() && self.state().new_computer_policy == "own-account" {
            return self.admit_client(&who, "account", None, false, None);
        }
        if self.state().new_computer_policy == "password-only" {
            return Ok(Admitted::refuse(
                401,
                "password-required",
                "This computer needs its password",
            ));
        }
        if self
            .clients
            .by_client_id(&who.client_id)
            .is_some_and(|saved| saved.get("revoked") == Some(&Value::Bool(true)))
        {
            return Ok(Admitted::refuse(
                403,
                "access-revoked",
                "This computer no longer accepts this client",
            ));
        }
        // Over the tailnet the address names its owner; over the relay nobody is named.
        let login = if via == "tailnet" {
            tailscale::login_of(address).await
        } else {
            None
        };
        let created = self.requests.create(NewRequest {
            client_id: if who.client_id.is_empty() {
                crate::util::uuid()
            } else {
                who.client_id.clone()
            },
            client_name: who.name.clone(),
            machine: who.machine.clone(),
            same_account: account.is_some(),
            verified_machine_name: account.and_then(|a| a.verified_machine_name),
            via: via.to_string(),
            remote_address: Some(address.to_string()),
            tailnet_login: login,
            // Asking again for an open request (RealTimeX sends the requestId it was given).
            request_id: Some(text("requestId")).filter(|id| !id.is_empty()),
        });
        match created {
            Ok((request, _)) => Ok(Admitted {
                status: 202,
                body: json!({
                    "code": "pending",
                    "requestId": request.id,
                    "expiresAt": request.visible()["expiresAt"],
                    "pollAfterMs": 0,
                    "sameAccount": request.same_account,
                }),
                wrong_password: false,
                retry_after: None,
            }),
            Err(error) if error.code.as_deref() == Some("rate-limited") => {
                let mut refused = Admitted::refuse(429, "rate-limited", &error.message);
                refused.retry_after = error.retry_after;
                Ok(refused)
            }
            // A request is open for this client ID and this caller didn't show its requestId.
            Err(error) if error.code.as_deref() == Some("request-conflict") => {
                Ok(Admitted::refuse(409, "request-conflict", &error.message))
            }
            Err(error) => Err(error),
        }
    }

    /// A client is in: a fresh 24 h token, and a client key when it has none for this password.
    /// `by_request`: the connection request (`ref`) an owner's allow admits it by.
    fn admit_client(
        &self,
        who: &Who,
        admitted_by: &str,
        permissions: Option<&Value>,
        new_key: bool,
        by_request: Option<&str>,
    ) -> Result<Admitted, ApiError> {
        let defaults = self.state().default_permissions.clone();
        let connected = self.clients.connect(ConnectRequest {
            client_id: &who.client_id,
            name: who.name.as_ref(),
            machine: who.machine.as_ref(),
            address: Some(&who.address),
            default_permissions: &defaults,
            permissions,
            via: &who.via,
            actor: who.actor,
            admitted_by,
            admitted_by_request: by_request,
            new_key,
        })?;
        let Some(connected) = connected else {
            return Ok(Admitted::refuse(
                403,
                "access-revoked",
                "This computer no longer accepts this client",
            ));
        };
        let mut body = json!({
            "token": connected.token,
            "tokenExpiresAt": connected.token_expires_at,
            "client": connected.client,
            "admittedBy": admitted_by,
        });
        if let Some(key) = connected.client_key {
            body["clientKey"] = json!(key);
        }
        if let (Some(target), Some(identity)) = (body.as_object_mut(), self.identity().as_object())
        {
            target.extend(identity.clone());
        }
        Ok(Admitted {
            status: 200,
            body,
            wrong_password: false,
            retry_after: None,
        })
    }

    pub async fn poll_request(&self, id: &str, wait_ms: u64) -> Option<Poll> {
        self.requests.poll(id, wait_ms).await
    }

    pub fn cancel_request(&self, id: &str) -> Option<String> {
        self.requests.withdraw(id)
    }

    /// Open requests for this computer's own UI.
    pub fn connection_requests(&self) -> Value {
        json!({ "requests": self.requests.pending(), "hostEmail": null })
    }

    /// Allow (control or view only) or deny; the requester's next poll claims the result.
    ///
    /// Allowing marks the request "deciding" first, so a second allow can't admit the client
    /// again and replace the credentials just approved. A request names its client ID itself: when
    /// that ID is a saved client whose key still works, the request never proved that key, so
    /// allowing it admits a new client instead of changing (and taking over) the saved one. A
    /// saved client whose key a password change reset has no working credential to protect: it
    /// comes back through a request as itself.
    pub async fn decide_connection_request(
        &self,
        reference: &str,
        decision: &str,
    ) -> Result<Value, ApiError> {
        let settled =
            || ApiError::coded(409, "request-settled", "This request was already settled");
        if decision == "deny" {
            let request = self.requests.find(reference);
            if !self.requests.deny(reference)? {
                return Err(settled());
            }
            if let Some(request) = request {
                self.note_access(&request_subject(&request, None), "denied", None);
            }
            // An entry naming it that couldn't be saved revoked yet: denied, but not done
            // (realtimex-ai-app#3791); the outcome route shows it with `revokePending`.
            if self
                .clients
                .by_request(reference)
                .iter()
                .any(|entry| entry["revoked"] != true)
            {
                return Err(ApiError::coded(
                    500,
                    "revoke-pending",
                    "Denied, but a client it admitted couldn't be revoked yet",
                ));
            }
            return Ok(json!({ "status": "denied" }));
        }
        if decision != "allow-control" && decision != "allow-view" {
            return Err(ApiError::bad_request(
                "decision must be allow-control, allow-view or deny",
            ));
        }
        let request = self
            .requests
            .begin_decision(reference)
            .ok_or_else(settled)?;
        let grant = json!({ "view": true, "control": decision == "allow-control" });
        let client_id = if self.clients.has_working_key(&request.client_id) {
            crate::util::uuid()
        } else {
            request.client_id.clone()
        };
        let who = Who {
            client_id,
            name: Some(json!(request.client_name)),
            machine: Some(json!(request.machine)),
            actor: "person",
            address: request.remote_address.clone().unwrap_or_default(),
            via: request.via.clone(),
        };
        // The entry is saved (with `admittedByRequest`) while the request is still listed as
        // pending; `allow` then saves the outcome and only then takes it off the list
        // (realtimex-ai-app#3791). Admitting fails without leaving an entry (`connect` puts the
        // list back), so only then is the request pending again. A retried allow of the same
        // request is that same entry, never a second one.
        let admitted = match self.admit_client(
            &who,
            "request",
            Some(&grant),
            true,
            Some(&request.reference),
        ) {
            Ok(admitted) => admitted,
            Err(error) => {
                self.requests.undecide(&request.reference);
                return Err(error);
            }
        };
        if admitted.status != 200 {
            self.requests.deny_decided(&request.reference);
            self.note_access(&request_subject(&request, None), "denied", None);
            return Ok(json!({ "status": "denied" }));
        }
        let subject = request_subject(&request, admitted.body.get("client"));
        let permission = if decision == "allow-control" {
            "control"
        } else {
            "view"
        };
        let connected = admitted.body.clone();
        let entry = crate::requests::admitted_client(Some(&connected));
        // The entry is saved: from here the request is allowed, never pending again, even when
        // its outcome can't be saved yet (that is retried; the entry answers meanwhile).
        if !self
            .requests
            .allow(&request.reference, grant, admitted.body)
        {
            return Err(settled());
        }
        // The owner's answer, then the client's admission (Addendum 1 D3).
        self.note_access(&subject, "allowed", Some(permission));
        if let Some(client) = connected.get("client") {
            self.audit.note(
                AuditWho {
                    actor: "person".into(),
                    via: request.via.clone(),
                    ..AuditWho::owner(Some(client))
                },
                "connect",
                Outcome::Ok,
                None,
                json!({ "admittedBy": "request", "permission": permission }),
            );
        }
        // The admitted entry itself (realtimex-ai-app#3791): its `id` and its `clientId`, which
        // is a fresh one when the requester's own ID already belongs to a working entry.
        Ok(json!({ "status": "allowed", "client": entry }))
    }

    /// GET /v1/host/connection-requests/{ref} (realtimex-ai-app#3791): pending, allowed (with
    /// the entry's `id` and `clientId`), denied or expired, kept a day after it settled.
    ///
    /// The entries are the truth: when any entry names this request (`admittedByRequest`), it
    /// was admitted, whatever the kept outcome says. Then `status` is `allowed`, `clients` lists
    /// every such entry `{ id, clientId, revoked }` oldest first, and `client` is the latest.
    /// `denied` or `expired` only when no entry names it.
    pub fn connection_request_outcome(&self, reference: &str) -> Result<Value, ApiError> {
        let kept = self.requests.outcome(reference);
        let entries = self.clients.by_request(reference);
        let Some(latest) = entries.last() else {
            let mut kept = kept
                .ok_or_else(|| ApiError::coded(404, "unknown", "No such connection request"))?;
            kept["clients"] = json!([]);
            return Ok(kept);
        };
        let mut outcome = kept.unwrap_or_else(|| json!({ "ref": reference }));
        outcome["status"] = json!("allowed");
        if let Some(fields) = outcome.as_object_mut() {
            fields.remove("reason");
        }
        outcome["client"] = json!({ "id": latest["id"], "clientId": latest["clientId"] });
        outcome["clients"] = json!(entries);
        Ok(outcome)
    }

    /// "Connected" once per session: after SESSION_GAP_MS without requests.
    fn note_active(&self, client: &Authenticated) {
        let key = format!("{}:{}", client.id(), client.actor);
        let now = now_ms();
        let last = self
            .last_active
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(key, now)
            .unwrap_or(0);
        if now - last >= SESSION_GAP_MS {
            (self.log)(&format!(
                "[remote-control] {} ({}) connected",
                client.name(),
                client.actor
            ));
        }
    }

    /// A viewer sent a file here, pasted something or fetched files: told to the log for now.
    pub fn note_transfer(&self, client: &Value, transfer: &Value) {
        let name = client
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("A client");
        (self.log)(&format!("[remote-control] transfer by {name}: {transfer}"));
    }

    /// Every request of a signed-in client; also tracks who holds the current session. With
    /// "Allow remote control" off, no client is signed in (realtimex-ai-app#3173): the relay
    /// still carries requests, and a live view's per-frame check ends it. The client is kept, so
    /// its token works again once Allow is on.
    pub fn authenticate(&self, token: &str, address: Option<&str>) -> Option<Authenticated> {
        if !self.incoming() {
            return None;
        }
        let client = self.clients.authenticate(token, address)?;
        self.note_active(&client);
        self.hold_session(client.id(), client.name(), client.actor);
        Some(client)
    }

    /// Who holds the current session, which the settings page and the window show with Stop: a
    /// signed-in client's request (authenticate), or an agent on this computer (`/v1/rc/*`,
    /// realtimex-ai-app#3095), which never signs in. A new holder, or the first request after the
    /// session ended, starts it anew.
    pub fn hold_session(&self, id: &str, name: &str, actor: &str) {
        let started = self.backend.started();
        let mut state = self.state();
        let holder = state
            .session
            .as_ref()
            .and_then(|s| s.get("clientId"))
            .and_then(Value::as_str)
            .map(String::from);
        if !started || holder.as_deref() != Some(id) {
            state.session = Some(
                json!({ "clientId": id, "clientName": name, "actor": actor, "since": iso_now() }),
            );
        }
    }

    pub fn token_expired(&self, token: &str) -> bool {
        self.clients.token_expired(token)
    }

    // --- settings -----------------------------------------------------------

    fn save_settings(&self) -> Result<(), ApiError> {
        let settings = self.settings();
        self.store.set(
            keys::SETTINGS,
            &json!({
                "defaultPermissions": settings.default_permissions,
                "allowIncoming": settings.allow_incoming,
                "newComputerPolicy": settings.new_computer_policy,
                "keepRunning": settings.keep_running,
                "virtualDisplays": settings.virtual_displays,
            }),
        )?;
        Ok(())
    }

    pub async fn set_new_computer_policy(&self, policy: &str) -> Result<(), ApiError> {
        if !NEW_COMPUTER_POLICIES.contains(&policy) {
            return Err(ApiError::bad_request(format!(
                "newComputerPolicy must be one of {}",
                NEW_COMPUTER_POLICIES.join(", ")
            )));
        }
        self.state().new_computer_policy = policy.to_string();
        self.save_settings()
    }

    pub async fn set_default_permissions(&self, permissions: &Value) -> Result<(), ApiError> {
        self.state().default_permissions = normalize_permissions(permissions);
        self.save_settings()
    }

    /// Turning incoming control off closes the listener and ends any session at once.
    ///
    /// realtimex-ai-app#3654: the answer never waits for the listener. The same value changes
    /// nothing (RealTimeX turns it on before every viewer sign-in); a change starts reconcile in
    /// the background, and `/v1/host/status` shows where it got to.
    pub async fn set_allow_incoming(&self, allow: bool) -> Result<(), ApiError> {
        if self.state().allow_incoming == allow {
            return Ok(());
        }
        self.state().allow_incoming = allow;
        self.save_settings()?;
        if !allow {
            self.end_hosting().await;
        }
        self.tailscale_poke.notify_one();
        self.spawn_reconcile();
        Ok(())
    }

    /// reconcile() in the background, so a local API answer never waits for it.
    fn spawn_reconcile(&self) {
        if let Some(host) = self.me.upgrade() {
            tokio::spawn(async move { host.reconcile().await });
        }
    }

    /// "Keep RealTimeX Link running" (realtimex-ai-app#2836). Off: the relay stops (nothing
    /// shared reaches this computer), remote control stops and Link no longer starts at login; the
    /// local API still answers, so RealTimeX can say Link is off. On: all of it comes back, at
    /// login too.
    /// How many virtual displays a headless GNOME Wayland session records (1 to 4): kept with
    /// the settings, taken by the next remote session (realtimex-link#12).
    pub fn set_virtual_displays(&self, count: u64) -> Result<(), ApiError> {
        if !crate::backend::VIRTUAL_DISPLAYS.contains(&count) {
            return Err(ApiError::bad_request("count must be an integer from 1 to 4"));
        }
        self.state().virtual_displays = count as u32;
        self.save_settings()?;
        self.backend.set_virtual_displays(count as u32);
        Ok(())
    }

    pub async fn set_keep_running(&self, on: bool) -> Result<(), ApiError> {
        self.state().keep_running = on;
        self.save_settings()?;
        self.follow_hosting_at_login();
        if !on {
            self.end_hosting().await;
        }
        self.tailscale_poke.notify_one();
        self.spawn_reconcile();
        self.relay.wake();
        (self.log)(if on {
            "[link] RealTimeX Link is kept running"
        } else {
            "[link] RealTimeX Link is turned off"
        });
        Ok(())
    }

    /// "Reopen RealTimeX if it crashes" (supervision.rs, realtimex-ai-app#3241): on by default.
    pub fn reopen_realtimex(&self) -> bool {
        crate::supervision::enabled(&self.store)
    }

    /// Turn it on or off; the login item follows Keep running or this (Q5).
    pub fn set_reopen_realtimex(&self, on: bool) -> Result<(), ApiError> {
        crate::supervision::set_enabled(&self.store, on)?;
        self.follow_hosting_at_login();
        (self.log)(if on {
            "[link] RealTimeX is reopened if it crashes"
        } else {
            "[link] RealTimeX is no longer reopened if it crashes"
        });
        Ok(())
    }

    /// No more incoming control: viewers are cut off first, then capture stops.
    async fn end_hosting(&self) {
        self.end_streams(|_| true).await;
        self.close_listener().await;
        let _ = self.backend.stop().await;
        self.state().session = None;
    }

    /// Link starts at login while Keep running or Reopen RealTimeX is on (realtimex-ai-app#3241
    /// Q5): with the defaults, always. Both off, nothing needs Link at login, so the item goes
    /// (autostart.rs). It no longer follows Remote Control. A copy with its own data folder
    /// (development, tests) leaves the login item alone.
    fn sync_login_item(&self) -> anyhow::Result<()> {
        // The service's daemon runs as SYSTEM: its HKCU isn't the owner's.
        if !crate::paths::is_standard() || crate::service::active() {
            return Ok(());
        }
        let keep_running = self.state().keep_running;
        let wanted = keep_running || self.reopen_realtimex();
        match crate::autostart::follow(wanted)? {
            crate::autostart::Change::Add => {
                (self.log)("[remote-control] RealTimeX Link starts at login");
            }
            crate::autostart::Change::Remove => {
                (self.log)("[remote-control] RealTimeX Link no longer starts at login");
            }
            crate::autostart::Change::Keep => {}
        }
        Ok(())
    }

    /// Bring the login item in line now (POST /v1/unattended turning on).
    pub fn follow_hosting_at_login_now(&self) {
        self.follow_hosting_at_login();
    }

    fn follow_hosting_at_login(&self) {
        if let Err(error) = self.sync_login_item() {
            (self.log)(&format!(
                "[remote-control] couldn't update starting at login: {error:#}"
            ));
        }
    }

    /// POST /v1/autostart, which older RealTimeX builds may still send: it changes nothing now
    /// (#3241 Q5). The login item follows Keep running or Reopen RealTimeX; off is logged as
    /// ignored, on was already a no-op.
    pub fn set_start_at_login(&self, on: bool) {
        if let Some(line) = crate::autostart::requested(on) {
            (self.log)(line);
        }
    }

    /// The one-time migration at start (#3241 Q5): the old opt-out goes.
    fn retire_autostart_opt_out(&self) {
        match crate::autostart::retire_opt_out(&self.store) {
            Ok(true) => (self.log)(
                "[link] start at login no longer follows Remote Control: the old opt-out was cleared (#3241)",
            ),
            Ok(false) => {}
            Err(error) => (self.log)(&format!(
                "[link] couldn't clear the old start-at-login opt-out: {error:#}"
            )),
        }
    }

    /// The owning RealTimeX lets this Link go (POST /v1/account/release). Link is its own again
    /// and offers its own sign-in and sign-out (§6.2).
    /// - Uninstalled (`moves` false): only the owner record goes; Link keeps its App ID, its
    ///   exposure and its sign-in, and keeps serving.
    /// - A dev RealTimeX moving to a Link instance of its own (`moves`, instance.rs): the exposure
    ///   adopted from it goes too (that instance adopts it next, and this one must never take it
    ///   back), and Link signs out for RealTimeX (no token: nothing to recover or enroll until the
    ///   next handover). In that order, the owner record last, so a crash part-way leaves a
    ///   release RealTimeX can retry; and with no work with the Marketplace in flight or starting
    ///   until the token is gone, so nothing enrolls or recovers what moved.
    ///
    /// Answers the dropped exposure's ID. 409 adopted-other from anyone but the owner, and when
    /// no RealTimeX owns Link.
    pub async fn release_by_realtimex(
        &self,
        install_id: &str,
        moves: bool,
    ) -> Result<Option<String>, ApiError> {
        if !crate::owner::present(&self.store) {
            return Err(ApiError::coded(
                409,
                "adopted-other",
                "RealTimeX Link isn't owned by this RealTimeX",
            ));
        }
        crate::owner::check(&self.store, install_id)?;
        let mut dropped = None;
        if moves {
            let _quiet = self.relay.hold_remote_work().await;
            dropped = self.relay.release_adopted().map_err(ApiError::internal)?;
            self.signin
                .sign_out_for_realtimex()
                .await
                .map_err(|error| ApiError::new(500, error.to_string()))?;
        }
        crate::owner::release(&self.store)?;
        (self.log)(if moves {
            "[sign-in] RealTimeX released RealTimeX Link for an instance of its own"
        } else {
            "[sign-in] RealTimeX released RealTimeX Link"
        });
        Ok(dropped)
    }

    /// Light, dark or system (the OS's, the default): RealTimeX's theme, which it posts on start
    /// and when it changes (POST /v1/appearance), so Link's window looks like RealTimeX's.
    pub fn appearance(&self) -> &'static str {
        appearance(&self.store)
    }

    pub fn set_appearance(&self, theme: &str) -> Result<(), ApiError> {
        set_appearance(&self.store, theme)
    }

    /// The window's language, a BCP-47 tag (vi, zh-cn, pt-br), or system (the OS's, the
    /// default): RealTimeX's, posted with its theme, or the one chosen in Link's Settings.
    pub fn language(&self) -> String {
        language(&self.store)
    }

    pub fn set_language(&self, tag: &str) -> Result<(), ApiError> {
        set_language(&self.store, tag)
    }

    // --- lifecycle ----------------------------------------------------------

    pub async fn start(self: &Arc<Self>) {
        self.state().stopped = false;
        if let Err(error) = self.load_identity() {
            self.state().last_error = Some(error.message);
        }
        self.reconcile().await;
        self.retire_autostart_opt_out();
        self.follow_hosting_at_login();
        self.relay.start();
        // Only the computer's Link updates itself (instance.rs): the others run whatever binary is
        // installed, which the default instance's update replaces for all of them.
        if crate::paths::is_standard() {
            self.updater.start();
        }
        // Whether RealTimeX is still here to own Link (§6.3 A3): checked when needed (here, when
        // the window opens, before a sign-out), never on a timer.
        if crate::owner::check_presence(&self.store) {
            (self.log)("[sign-in] RealTimeX is gone: RealTimeX Link manages its own account again");
        }
        // The webhook inbox keeps deliveries for a week (webhooks.rs); the activity log 30 days
        // and 50,000 rows (audit.rs).
        let store = self.store.clone();
        let audit = self.audit.clone();
        tokio::spawn(async move {
            loop {
                let before = crate::util::now_ms() - crate::webhooks::RETENTION_MS;
                let _ = store.inbox_prune(before);
                let pruning = audit.clone();
                let _ = tokio::task::spawn_blocking(move || pruning.prune()).await;
                tokio::time::sleep(Duration::from_secs(60 * 60)).await;
            }
        });
        self.watch_tailscale();
    }

    /// The one owner of `tailscale::detect()` (realtimex-ai-app#3654): it asks the CLI every
    /// TAILSCALE_INTERVAL, or at once when poked, one check at a time, keeps the answer in the
    /// state and reconciles. Nothing else waits for the CLI.
    fn watch_tailscale(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut misses = 0;
            loop {
                let answer = tailscale::detect().await;
                let Some(host) = weak.upgrade() else { return };
                if host.state().stopped {
                    return;
                }
                {
                    let mut state = host.state();
                    state.tailscale = tailscale::settle(state.tailscale.take(), answer, &mut misses);
                    state.tailscale_checked = true;
                }
                // Also the retry for a listener that failed to start (as the old 60 s recheck):
                // with nothing to change, reconcile returns at once.
                host.reconcile().await;
                if misses == 1 {
                    (host.log)("[remote-control] Tailscale didn't answer in time; asking again");
                }
                tokio::select! {
                    _ = tokio::time::sleep(TAILSCALE_INTERVAL) => {}
                    _ = host.tailscale_poke.notified() => {}
                }
            }
        });
    }

    /// Follow Tailscale: listen on its address, move if it changes, wait if it is down. It reads
    /// the watcher's last answer and never runs the CLI itself (realtimex-ai-app#3654).
    pub async fn reconcile(&self) {
        let _one = self.reconciling.lock().await;
        if self.state().stopped {
            return;
        }
        // Development and tests: listen on this address instead of Tailscale's.
        if let Some(address) = std::env::var("RTX_LINKD_LISTEN_ADDRESS")
            .ok()
            .filter(|a| !a.is_empty())
        {
            let mut state = self.state();
            state.tailscale = Some(Tailnet {
                address,
                dns_name: None,
            });
            state.tailscale_checked = true;
        }
        let address = {
            let state = self.state();
            let tailnet = state.tailscale.clone();
            if state.allow_incoming && state.keep_running {
                tailnet.map(|t| t.address)
            } else {
                None
            }
        };
        if self.state().listening == address {
            return;
        }
        self.close_listener().await;
        let Some(address) = address else { return };
        if !self.backend.available() {
            return;
        }
        self.state().last_error = None;
        for offset in 0..PORT_RANGE {
            let port = self.base_port + offset;
            match router::start_listener(&address, port, self.me.clone(), self.log.clone()).await {
                Ok(listener) => {
                    *self.listener.lock().await = Some(listener);
                    let mut state = self.state();
                    state.port = port;
                    state.listening = Some(address.clone());
                    state.last_error = None;
                    drop(state);
                    (self.log)(&format!("[remote-control] listening on {address}:{port}"));
                    return;
                }
                Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
                    self.state().last_error = Some(format!(
                        "Ports {}–{} are all in use on {address}",
                        self.base_port,
                        self.base_port + PORT_RANGE - 1
                    ));
                }
                Err(error) => {
                    self.state().last_error = Some(error.to_string());
                    return;
                }
            }
        }
    }

    async fn close_listener(&self) {
        if let Some(listener) = self.listener.lock().await.take() {
            listener.shutdown().await;
        }
        self.state().listening = None;
    }

    pub async fn stop(&self) {
        self.state().stopped = true;
        self.relay.stop();
        self.close_listener().await;
        self.backend.dispose();
        // Accessibility reads still adding up to their minute become rows now, and the writer
        // saves what it has (at most 5 s); a crash still loses them (the log is best-effort).
        self.audit.flush_reads(true);
        let audit = self.audit.clone();
        let _ = tokio::task::spawn_blocking(move || audit.flush()).await;
    }

    /// End the open live views of clients `matches` accepts.
    async fn end_streams(&self, matches: impl Fn(&str) -> bool) {
        if let Some(listener) = self.listener.lock().await.as_ref() {
            listener.end_streams(&matches);
        }
        if let Some(routes) = self.relay.routes() {
            routes.end_streams(&matches);
        }
    }

    async fn revalidate(&self, id: &str) {
        let listener = self.listener.lock().await.as_ref().map(Listener::shared);
        let relayed = self.relay.routes().map(|routes| routes.shared());
        for shared in listener.into_iter().chain(relayed) {
            router::revalidate_peers(&shared, |client| client == id).await;
        }
    }

    /// Ask macOS for a permission (its prompt and settings pane); the next overview reads them
    /// again instead of the kept answer.
    pub async fn request_permission(&self, name: &str) -> Result<(), ApiError> {
        *self.permissions.lock().unwrap_or_else(|p| p.into_inner()) = None;
        self.backend.request_permission(name).await
    }

    pub async fn stop_session(&self) {
        let _ = self.backend.stop().await;
        self.state().session = None;
    }

    // --- clients ------------------------------------------------------------

    /// An `access` row: the owner changed `change` about `subject` (a client as listed), or about
    /// no client (Addendum 1 D1, D4).
    fn note_access(&self, subject: &Value, change: &str, permission: Option<&str>) {
        let subject = Some(subject).filter(|s| s.is_object());
        let mut detail = json!({ "change": change });
        if let Some(permission) = permission {
            detail["permission"] = json!(permission);
        }
        self.audit.note(
            AuditWho::owner(subject),
            "access",
            Outcome::Ok,
            None,
            detail,
        );
    }

    /// The saved client as the overview lists it.
    fn listed_client(&self, id: &str) -> Option<Value> {
        self.clients
            .list()
            .into_iter()
            .find(|client| client.get("id").and_then(Value::as_str) == Some(id))
    }

    pub async fn set_client_permissions(
        &self,
        id: &str,
        permissions: &Value,
    ) -> Result<Value, ApiError> {
        let client = self.clients.set_permissions(id, permissions)?;
        let control = client.pointer("/permissions/control") == Some(&Value::Bool(true));
        self.note_access(
            &client,
            "permission",
            Some(if control { "control" } else { "view" }),
        );
        if client.pointer("/permissions/view") != Some(&Value::Bool(true)) {
            self.end_streams(|client| client == id).await;
        } else {
            // Still viewing, maybe without control now: its clipboard and transfers stop at once.
            self.revalidate(id).await;
        }
        Ok(client)
    }

    /// Revoking also ends the running session, which may belong to that client.
    pub async fn set_client_revoked(&self, id: &str, revoked: bool) -> Result<Value, ApiError> {
        let client = self.clients.set_revoked(id, revoked)?;
        self.note_access(
            &client,
            if revoked { "blocked" } else { "allowed-again" },
            None,
        );
        if revoked {
            self.end_streams(|client| client == id).await;
            let _ = self.backend.stop().await;
            self.state().session = None;
        }
        Ok(client)
    }

    /// Disconnect: its session ends now; it may connect again.
    pub async fn disconnect_client(&self, id: &str) -> Result<Value, ApiError> {
        let client = self.clients.sign_out(id)?;
        self.note_access(&client, "disconnected", None);
        self.end_streams(|client| client == id).await;
        let holder = self
            .state()
            .session
            .as_ref()
            .and_then(|s| s.get("clientId"))
            .and_then(Value::as_str)
            .map(String::from);
        if holder.as_deref() == Some(id) {
            let _ = self.backend.stop().await;
            self.state().session = None;
        }
        Ok(client)
    }

    pub async fn remove_client(&self, id: &str) -> Result<(), ApiError> {
        let subject = self.listed_client(id);
        self.clients.remove(id)?;
        if let Some(subject) = subject {
            self.note_access(&subject, "removed", None);
        }
        self.end_streams(|client| client == id).await;
        let _ = self.backend.stop().await;
        self.state().session = None;
        Ok(())
    }

    // --- status -------------------------------------------------------------

    async fn read_permissions(&self) -> Value {
        if !self.backend.available() {
            return Value::Null;
        }
        let cached = self
            .permissions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some((_, permissions)) = cached.filter(|(at, _)| at.elapsed() < PERMISSIONS_FOR) {
            return permissions;
        }
        match self.backend.permissions().await {
            Ok(permissions) => {
                self.state().helper_error = None;
                let permissions = permissions.unwrap_or(Value::Null);
                *self.permissions.lock().unwrap_or_else(|p| p.into_inner()) =
                    Some((std::time::Instant::now(), permissions.clone()));
                permissions
            }
            Err(error) => {
                self.state().helper_error = Some(error.message);
                Value::Null
            }
        }
    }

    fn state_code(&self) -> &'static str {
        let available = self.backend.available();
        let state = self.state();
        if !state.allow_incoming || !state.keep_running {
            "off"
        } else if !available {
            "unsupported"
        } else if state.last_error.is_some() || state.helper_error.is_some() {
            "error"
        } else if !state.tailscale_checked {
            "starting"
        } else if state.tailscale.is_none() {
            "waiting-tailscale"
        } else if state.listening.is_none() {
            "starting"
        } else {
            "ready"
        }
    }

    /// Everything the settings page shows, except the password.
    pub async fn overview(&self) -> Value {
        // First: a failing helper must already count in the state below.
        let permissions = self.read_permissions().await;
        let code = self.state_code();
        let detected = self.backend.detected();
        let session_active = self.state().session.is_some() && self.backend.in_use();
        let app_id = self.app_id();
        let state = self.state();
        json!({
            "appId": app_id,
            "appIdSource": "plugin",
            "allowIncoming": state.allow_incoming,
            "keepRunning": state.keep_running,
            "publicExposure": self.public_state(),
            "state": code,
            "stateDetail": match code {
                "unsupported" => detected.reason.clone().unwrap_or_default(),
                "error" => state.last_error.clone().or_else(|| state.helper_error.clone()).unwrap_or_default(),
                _ => String::new(),
            },
            "stateDetailCode": if code == "unsupported" { json!(detected.code) } else { Value::Null },
            "machine": machine_name(),
            "tailscale": state.listening.as_ref().map(|address| json!({
                "address": address,
                "port": state.port,
                "dnsName": state.tailscale.as_ref().and_then(|t| t.dns_name.clone()),
            })),
            "session": match (&state.session, session_active) {
                (Some(session), true) => { let mut s = session.clone(); s["active"] = json!(true); s }
                _ => json!({ "active": false }),
            },
            "permissions": permissions,
            "clients": self.clients.list(),
            "defaultPermissions": state.default_permissions,
            "newComputerPolicy": state.new_computer_policy,
            "passwordChangedAt": state.password_changed_at,
            // Activity rows that couldn't be saved since Link started (audit.rs).
            "auditDropped": self.audit.dropped(),
        })
    }

    fn state_label(&self) -> String {
        let detected = self.backend.detected();
        let state = self.state();
        if !state.keep_running {
            return "Off: RealTimeX Link is turned off".into();
        }
        if !state.allow_incoming {
            return "Off: turn on Allow remote control".into();
        }
        if detected.binary.is_none() {
            return detected
                .reason
                .unwrap_or_else(|| "Not supported on this desktop".into());
        }
        if let Some(error) = &state.last_error {
            return format!("Error: {error}");
        }
        if !state.tailscale_checked {
            return "Starting: looking for Tailscale".into();
        }
        if state.tailscale.is_none() {
            return "Waiting for Tailscale: install it and sign in on this machine".into();
        }
        if state.listening.is_none() {
            return "Starting".into();
        }
        "Ready".into()
    }

    pub async fn status(&self) -> Value {
        let describe = |client: &Value| {
            let access = if client.get("revoked") == Some(&Value::Bool(true)) {
                "revoked"
            } else if client.pointer("/permissions/control") == Some(&Value::Bool(true)) {
                "view + control"
            } else {
                "view only"
            };
            let name = client.get("name").and_then(Value::as_str).unwrap_or("");
            let machine = client
                .get("machine")
                .and_then(Value::as_str)
                .filter(|m| !m.is_empty())
                .map(|m| format!(" ({m})"))
                .unwrap_or_default();
            let used = client
                .get("lastUsedAt")
                .and_then(Value::as_str)
                .unwrap_or("never");
            format!("{name}{machine}: {access}, last used {used}")
        };
        let clients = self.clients.list();
        let label = self.state_label();
        let in_use = self.backend.in_use();
        let app_id = self.app_id();
        let state = self.state();
        json!({
            "appId": app_id,
            "appIdSource": "This computer",
            "state": label,
            "machine": machine_name(),
            "tailscale": state.listening.as_ref().map_or(String::new(), |address| {
                let dns = state.tailscale.as_ref().and_then(|t| t.dns_name.clone()).map(|d| format!(" ({d})")).unwrap_or_default();
                format!("{address}:{}{dns}", state.port)
            }),
            "publicExposure": "Not available yet",
            "desktop": desktop_label(self.backend.available()),
            "session": if in_use { "Active: an agent is connected" } else { "Idle" },
            // realtimex-link#17: the remote-control helper's own state.
            "helper": self.backend.helper_state(),
            "passwordChangedAt": state.password_changed_at.clone().unwrap_or_default(),
            "clients": if clients.is_empty() { "No clients yet".to_string() } else { clients.iter().map(describe).collect::<Vec<_>>().join("; ") },
            "updatedAt": iso_now(),
        })
    }
}

/// agent-desktop's state (its refs between calls): `<data dir>/agent-desktop/<user>`, private.
/// Under Link's Windows service (SYSTEM) it is in Link's ProgramData folder instead, protected
/// (service::ax_state_dir, realtimex-ai-app#3055 G3).
fn ax_state_dir() -> Option<std::path::PathBuf> {
    #[cfg(windows)]
    if crate::service::active() {
        return crate::service::ax_state_dir();
    }
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .ok()
        .filter(|u| !u.is_empty() && u.chars().all(|c| c.is_alphanumeric() || "-_.$".contains(c)))
        .unwrap_or_else(|| "default".into());
    crate::paths::data_dir().map(|dir| dir.join("agent-desktop").join(user))
}

/// Who a connection request is from, for its activity rows: the saved client with that client
/// id when there is one, else only what the request calls itself.
fn request_who(request: &crate::requests::Request) -> AuditWho {
    AuditWho {
        client_id: None,
        client_name: Some(request.client_name.clone()).filter(|n| !n.is_empty()),
        machine: Some(request.machine.clone()).filter(|m| !m.is_empty()),
        actor: "person".into(),
        via: request.via.clone(),
    }
}

/// The subject of the owner's answer to a request: the client it admitted, else the request's
/// own names.
fn request_subject(request: &crate::requests::Request, admitted: Option<&Value>) -> Value {
    admitted.cloned().unwrap_or_else(|| {
        json!({ "id": null, "name": request.client_name, "machine": request.machine })
    })
}

struct Who {
    client_id: String,
    name: Option<Value>,
    machine: Option<Value>,
    actor: &'static str,
    address: String,
    via: String,
}

pub fn machine_name() -> String {
    #[cfg(unix)]
    {
        let mut buffer = [0u8; 256];
        // SAFETY: the buffer is valid for its length; the name is NUL-terminated within it.
        if unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) } == 0 {
            let end = buffer.iter().position(|b| *b == 0).unwrap_or(buffer.len());
            return String::from_utf8_lossy(&buffer[..end]).into_owned();
        }
        String::new()
    }
    #[cfg(not(unix))]
    {
        std::env::var("COMPUTERNAME").unwrap_or_default()
    }
}

fn desktop_label(available: bool) -> String {
    if !available {
        return "Not supported".into();
    }
    if cfg!(target_os = "linux") {
        let wayland = std::env::var("XDG_SESSION_TYPE").as_deref() == Ok("wayland")
            || std::env::var_os("WAYLAND_DISPLAY").is_some();
        return if wayland {
            "GNOME on Wayland".into()
        } else {
            "X11".into()
        };
    }
    match std::env::consts::OS {
        "macos" => "macOS".into(),
        "windows" => "Windows".into(),
        other => other.into(),
    }
}

fn appearance(store: &Store) -> &'static str {
    match store.get(APPEARANCE_KEY).as_ref().and_then(Value::as_str) {
        Some("light") => "light",
        Some("dark") => "dark",
        _ => "system",
    }
}

fn set_appearance(store: &Store, theme: &str) -> Result<(), ApiError> {
    match theme {
        "light" | "dark" => store.set(APPEARANCE_KEY, &json!(theme))?,
        "system" => store.remove(APPEARANCE_KEY)?,
        _ => return Err(ApiError::bad_request("theme must be light, dark or system")),
    }
    Ok(())
}

fn language(store: &Store) -> String {
    store
        .get(LANGUAGE_KEY)
        .as_ref()
        .and_then(Value::as_str)
        .map_or_else(|| "system".to_string(), str::to_string)
}

fn set_language(store: &Store, tag: &str) -> Result<(), ApiError> {
    if tag == "system" {
        store.remove(LANGUAGE_KEY)?;
        return Ok(());
    }
    let tag = language_tag(tag)
        .ok_or_else(|| ApiError::bad_request("language must be a language tag or system"))?;
    store.set(LANGUAGE_KEY, &json!(tag))?;
    Ok(())
}

/// A BCP-47 tag, lowercase with hyphens ("zh_TW" -> "zh-tw"): a 2–3 letter language, then
/// subtags of 1–8 letters or digits. The window picks the closest of its translations.
pub(crate) fn language_tag(tag: &str) -> Option<String> {
    let tag = tag.trim().replace('_', "-").to_ascii_lowercase();
    let mut subtags = tag.split('-');
    let language = subtags.next()?;
    let language_ok =
        (2..=3).contains(&language.len()) && language.bytes().all(|b| b.is_ascii_lowercase());
    let rest_ok = subtags.all(|subtag| {
        (1..=8).contains(&subtag.len()) && subtag.bytes().all(|b| b.is_ascii_alphanumeric())
    });
    (language_ok && rest_ok).then_some(tag)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// realtimex-ai-app#3654: a person's own `tailscale` CLI can hang for seconds. Settings and
    /// reconcile never run it: only the watcher does. The same Allow value changes nothing.
    #[tokio::test]
    async fn settings_and_reconcile_never_wait_for_tailscale() {
        let dir = tempfile::tempdir().unwrap();
        let backend = Backend::with_detected(crate::backend::Detected {
            binary: None,
            reason: None,
            code: None,
        });
        let store = Arc::new(Store::open(dir.path()).unwrap());
        let secrets = SecretBox::new(dir.path());
        let log: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(|_: &str| {});
        let host = Host::new(store.clone(), secrets, backend, 0, log);
        host.state().stopped = false;
        let before = tailscale::DETECTS.with(|count| count.get());
        let started = std::time::Instant::now();
        host.set_allow_incoming(true).await.unwrap();
        assert!(host.settings().allow_incoming);
        // Saved once; the second, unchanged call doesn't save again.
        store.set(keys::SETTINGS, &json!({})).unwrap();
        host.set_allow_incoming(true).await.unwrap();
        assert_eq!(store.get(keys::SETTINGS), Some(json!({})));
        host.reconcile().await;
        tokio::task::yield_now().await;
        assert!(started.elapsed() < Duration::from_millis(200), "{:?}", started.elapsed());
        assert_eq!(tailscale::DETECTS.with(|count| count.get()), before);
        // Before the watcher's first answer, Tailscale is unknown, not missing.
        assert!(!host.state().tailscale_checked);
        host.set_allow_incoming(false).await.unwrap();
        assert!(!host.settings().allow_incoming);
    }

    async fn hosting(dir: &std::path::Path) -> (Arc<Store>, Arc<Host>) {
        let backend = Backend::with_detected(crate::backend::Detected {
            binary: None,
            reason: None,
            code: None,
        });
        let store = Arc::new(Store::open(dir).unwrap());
        let secrets = SecretBox::new(dir);
        let log: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(|_: &str| {});
        let host = Host::new(store.clone(), secrets, backend, 0, log);
        host.change_password(None).await.unwrap();
        host.set_incoming_for_test(true);
        (store, host)
    }

    /// A computer without the password asks; the request's ref as this computer's UI sees it.
    async fn ask(host: &Host, client_id: &str) -> String {
        let asked = host
            .admit(
                &json!({ "client": { "id": client_id, "name": "Laptop" } }),
                "203.0.113.7",
                "public",
                false,
            )
            .await
            .unwrap();
        assert_eq!(asked.status, 202, "{}", asked.body);
        let listed = host.connection_requests()["requests"].clone();
        let request = listed
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["clientId"] == client_id)
            .cloned()
            .unwrap();
        request["ref"].as_str().unwrap().to_string()
    }

    fn reloaded(dir: &std::path::Path) -> (ClientStore, RequestStore) {
        let store = Arc::new(Store::open(dir).unwrap());
        let requests = RequestStore::new(Box::new(|_| {}), Box::new(|_| {}))
            .keeping_outcomes(store.clone());
        (ClientStore::new(store), requests)
    }

    /// realtimex-ai-app#3791: allowing answers the admitted entry; the entry names the request
    /// in the clients list, and the request's outcome names the entry, also after a restart.
    /// A password admission names no request.
    #[tokio::test]
    async fn an_allow_answers_and_keeps_the_entry_it_admitted() {
        let dir = tempfile::tempdir().unwrap();
        let (_store, host) = hosting(dir.path()).await;
        let by_password = host
            .admit(
                &json!({ "password": host.password(), "client": { "id": "pw-1", "name": "Mac" } }),
                "203.0.113.8",
                "public",
                false,
            )
            .await
            .unwrap();
        assert_eq!(by_password.status, 200, "{}", by_password.body);

        let reference = ask(&host, "req-1").await;
        assert_eq!(
            host.connection_request_outcome(&reference).unwrap()["status"],
            "pending"
        );
        let answer = host
            .decide_connection_request(&reference, "allow-view")
            .await
            .unwrap();
        assert_eq!(answer["status"], "allowed", "{answer}");
        assert_eq!(answer["client"]["clientId"], "req-1");
        let entry_id = answer["client"]["id"].as_str().unwrap().to_string();
        assert!(!entry_id.is_empty());
        assert!(host.connection_requests()["requests"]
            .as_array()
            .unwrap()
            .is_empty());

        let listed = host.clients.list();
        let entry = listed.iter().find(|c| c["id"] == entry_id.as_str()).unwrap();
        assert_eq!(entry["admittedByRequest"], reference.as_str());
        let password_entry = listed.iter().find(|c| c["clientId"] == "pw-1").unwrap();
        assert!(password_entry
            .get("admittedByRequest")
            .is_none_or(Value::is_null));

        let outcome = host.connection_request_outcome(&reference).unwrap();
        assert_eq!(outcome["status"], "allowed");
        assert_eq!(outcome["client"], answer["client"]);
        assert!(outcome.get("settledAtMs").is_none());

        // After a restart: the same entry, the same outcome.
        let (clients, requests) = reloaded(dir.path());
        let entry = clients.by_client_id("req-1").unwrap();
        assert_eq!(entry["admittedByRequest"], reference.as_str());
        assert_eq!(entry["id"], entry_id.as_str());
        assert_eq!(requests.outcome(&reference).unwrap()["client"], answer["client"]);
        assert!(clients
            .by_client_id("pw-1")
            .unwrap()
            .get("admittedByRequest")
            .is_none());

        let unknown = host.connection_request_outcome("no-such-ref").unwrap_err();
        assert_eq!((unknown.status, unknown.code.as_deref()), (404, Some("unknown")));
    }

    /// realtimex-ai-app#3791: a request naming a client ID whose entry still holds a working key
    /// admits a new entry with a fresh clientId; that entry names the request, and the answer
    /// and the outcome give the fresh clientId.
    #[tokio::test]
    async fn a_fresh_client_id_still_names_its_request() {
        let dir = tempfile::tempdir().unwrap();
        let (_store, host) = hosting(dir.path()).await;
        let by_password = host
            .admit(
                &json!({ "password": host.password(), "client": { "id": "taken", "name": "Mac" } }),
                "203.0.113.8",
                "public",
                false,
            )
            .await
            .unwrap();
        assert_eq!(by_password.status, 200, "{}", by_password.body);
        let reference = ask(&host, "taken").await;
        let answer = host
            .decide_connection_request(&reference, "allow-control")
            .await
            .unwrap();
        let fresh = answer["client"]["clientId"].as_str().unwrap().to_string();
        assert_ne!(fresh, "taken");
        let entry = host.clients.by_client_id(&fresh).unwrap();
        assert_eq!(entry["id"], answer["client"]["id"]);
        assert_eq!(entry["admittedByRequest"], reference.as_str());
        assert!(host
            .clients
            .by_client_id("taken")
            .unwrap()
            .get("admittedByRequest")
            .is_none());
        let (clients, requests) = reloaded(dir.path());
        assert_eq!(
            clients.by_client_id(&fresh).unwrap()["admittedByRequest"],
            reference.as_str()
        );
        assert_eq!(requests.outcome(&reference).unwrap()["client"]["clientId"], fresh.as_str());
    }

    /// realtimex-ai-app#3791: a denied request's outcome is "denied" without a client, now and
    /// after a restart; deny answers as before.
    #[tokio::test]
    async fn a_deny_is_kept_as_denied() {
        let dir = tempfile::tempdir().unwrap();
        let (_store, host) = hosting(dir.path()).await;
        let reference = ask(&host, "req-2").await;
        let answer = host
            .decide_connection_request(&reference, "deny")
            .await
            .unwrap();
        assert_eq!(answer, json!({ "status": "denied" }));
        let outcome = host.connection_request_outcome(&reference).unwrap();
        assert_eq!(outcome["status"], "denied");
        assert!(outcome.get("client").is_none());
        let (_, requests) = reloaded(dir.path());
        assert_eq!(requests.outcome(&reference).unwrap()["status"], "denied");
    }

    /// realtimex-ai-app#3791 review: the entry is saved but the allowed outcome can't be. The
    /// request stays allowed (not pending, not decidable again, deny and withdraw change
    /// nothing), the outcome route answers the entry, a retried allow makes no second entry, and
    /// the outcome is saved once writes work again.
    #[tokio::test]
    async fn an_admission_survives_a_failed_outcome_write() {
        let dir = tempfile::tempdir().unwrap();
        let (store, host) = hosting(dir.path()).await;
        let reference = ask(&host, "req-4").await;
        let id = host.requests.find(&reference).unwrap().id;
        host.requests.fail_outcome_writes_for_test(true);
        let answer = host
            .decide_connection_request(&reference, "allow-view")
            .await
            .unwrap();
        assert_eq!(answer["status"], "allowed", "{answer}");
        let entry = answer["client"].clone();
        assert!(entry["id"].is_string());

        assert!(host.connection_requests()["requests"]
            .as_array()
            .unwrap()
            .is_empty());
        for decision in ["deny", "allow-view", "allow-control"] {
            let refused = host
                .decide_connection_request(&reference, decision)
                .await
                .unwrap_err();
            assert_eq!(
                (refused.status, refused.code.as_deref()),
                (409, Some("request-settled")),
                "{decision}"
            );
        }
        assert_eq!(host.requests.withdraw(&id).as_deref(), Some("allowed"));
        assert_eq!(host.clients.by_request(&reference).len(), 1);
        assert_eq!(host.clients.by_request(&reference)[0]["revoked"], false);

        // Not on disk yet; the entry answers.
        assert_eq!(
            store.get(crate::requests::OUTCOMES_KEY).unwrap()[&reference]["status"],
            "pending"
        );
        let outcome = host.connection_request_outcome(&reference).unwrap();
        assert_eq!(outcome["status"], "allowed");
        assert_eq!(outcome["client"], entry);
        assert_eq!(
            outcome["clients"],
            json!([{ "id": entry["id"], "clientId": entry["clientId"], "revoked": false, "revokePending": false }])
        );

        // Writes work again: the next access saves it, and a restart reads it back.
        host.requests.fail_outcome_writes_for_test(false);
        host.connection_requests();
        let saved = store.get(crate::requests::OUTCOMES_KEY).unwrap()[&reference].clone();
        assert_eq!(saved["status"], "allowed");
        assert_eq!(saved["client"], entry);
        let (clients, requests) = reloaded(dir.path());
        assert_eq!(requests.outcome(&reference).unwrap()["client"], entry);
        assert_eq!(clients.by_request(&reference).len(), 1);
    }

    /// realtimex-ai-app#3791 review: Link stops while the allowed outcome still can't be saved.
    /// The next start reports the request allowed with its entry.
    #[tokio::test]
    async fn a_restart_after_a_failed_outcome_write_reports_the_admission() {
        let dir = tempfile::tempdir().unwrap();
        let (_store, host) = hosting(dir.path()).await;
        let reference = ask(&host, "req-7").await;
        host.requests.fail_outcome_writes_for_test(true);
        let answer = host
            .decide_connection_request(&reference, "allow-control")
            .await
            .unwrap();
        let (clients, requests) = reloaded(dir.path());
        let outcome = requests.outcome(&reference).unwrap();
        assert_eq!(outcome["status"], "allowed");
        assert_eq!(outcome["client"], answer["client"]);
        assert_eq!(clients.by_request(&reference).len(), 1);
        assert!(requests.pending().is_empty());
    }

    /// An entry naming `reference`, as a failed write could once have left one.
    fn stray(host: &Host, client_id: &str, reference: &str) -> crate::clients::Connected {
        let defaults = json!({ "view": true });
        host.clients
            .connect(ConnectRequest {
                client_id,
                name: None,
                machine: None,
                address: None,
                default_permissions: &defaults,
                permissions: None,
                via: "public",
                actor: "person",
                admitted_by: "request",
                admitted_by_request: Some(reference),
                new_key: true,
            })
            .unwrap()
            .unwrap()
    }

    /// realtimex-ai-app#3791 review: an entry naming a request that ended denied or withdrawn
    /// is revoked, and the outcome route still reports the admission (allowed, revoked) instead
    /// of a plain denied.
    #[tokio::test]
    async fn an_entry_naming_a_request_that_ended_otherwise_is_revoked() {
        let dir = tempfile::tempdir().unwrap();
        let (_store, host) = hosting(dir.path()).await;
        let denied = ask(&host, "req-5").await;
        let entry = stray(&host, "stray-1", &denied);
        host.decide_connection_request(&denied, "deny")
            .await
            .unwrap();
        assert!(host.clients.authenticate(&entry.token, None).is_none());
        let outcome = host.connection_request_outcome(&denied).unwrap();
        assert_eq!(outcome["status"], "allowed");
        assert_eq!(outcome["client"]["id"], entry.client["id"]);
        assert_eq!(outcome["clients"][0]["revoked"], true);

        let withdrawn = ask(&host, "req-6").await;
        let id = host.requests.find(&withdrawn).unwrap().id;
        let entry = stray(&host, "stray-2", &withdrawn);
        host.requests.withdraw(&id);
        assert!(host.clients.authenticate(&entry.token, None).is_none());
        assert_eq!(host.clients.by_request(&withdrawn)[0]["revoked"], true);
    }

    /// realtimex-ai-app#3791 review: revoking a denied request's entry can't be saved. Nothing
    /// changes yet (the list says live, as the disk does), Deny answers an error, the outcome
    /// route says not revoked with `revokePending`; once saving works the next access saves
    /// it, and a restart reads it revoked.
    #[tokio::test]
    async fn a_revocation_that_cannot_be_saved_is_pending_until_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let (_store, host) = hosting(dir.path()).await;
        let reference = ask(&host, "req-8").await;
        let entry = stray(&host, "stray-3", &reference);
        let entry_id = entry.client["id"].as_str().unwrap().to_string();
        host.clients.fail_writes_for_test(true);
        let refused = host
            .decide_connection_request(&reference, "deny")
            .await
            .unwrap_err();
        assert_eq!(
            (refused.status, refused.code.as_deref()),
            (500, Some("revoke-pending"))
        );
        assert!(host.clients.revoke_by_request(&reference).is_err());
        let listed = host.clients.list();
        let live = listed.iter().find(|c| c["id"] == entry_id.as_str()).unwrap();
        assert_eq!(live["revoked"], false);
        assert!(host.clients.authenticate(&entry.token, None).is_some());
        let outcome = host.connection_request_outcome(&reference).unwrap();
        assert_eq!(outcome["clients"][0]["revoked"], false);
        assert_eq!(outcome["clients"][0]["revokePending"], true);

        host.clients.fail_writes_for_test(false);
        let saved = host.clients.by_request(&reference);
        assert_eq!(saved[0]["revoked"], true);
        assert_eq!(saved[0]["revokePending"], false);
        assert!(host.clients.authenticate(&entry.token, None).is_none());
        let (clients, _) = reloaded(dir.path());
        assert_eq!(clients.by_request(&reference)[0]["revoked"], true);
    }

    /// realtimex-ai-app#3791 review: Link stops before a revocation could be saved. The next
    /// start revokes entries naming a request kept as denied.
    #[tokio::test]
    async fn a_start_revokes_entries_of_requests_that_ended_denied() {
        let dir = tempfile::tempdir().unwrap();
        let (store, host) = hosting(dir.path()).await;
        let reference = ask(&host, "req-9").await;
        stray(&host, "stray-4", &reference);
        host.clients.fail_writes_for_test(true);
        assert!(host
            .decide_connection_request(&reference, "deny")
            .await
            .is_err());
        assert_eq!(
            store.get(crate::requests::OUTCOMES_KEY).unwrap()[&reference]["status"],
            "denied"
        );
        let backend = Backend::with_detected(crate::backend::Detected {
            binary: None,
            reason: None,
            code: None,
        });
        let log: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(|_: &str| {});
        let restarted = Host::new(
            Arc::new(Store::open(dir.path()).unwrap()),
            SecretBox::new(dir.path()),
            backend,
            0,
            log,
        );
        assert_eq!(restarted.clients.by_request(&reference)[0]["revoked"], true);
        let (clients, _) = reloaded(dir.path());
        assert_eq!(clients.by_request(&reference)[0]["revoked"], true);
    }

    /// realtimex-ai-app#3791 review: the owner's Revoke can't be saved. It answers an error and
    /// changes nothing (listed live, outcome not revoked); once saving works it does.
    #[tokio::test]
    async fn a_revoke_that_cannot_be_saved_errors_and_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (_store, host) = hosting(dir.path()).await;
        let reference = ask(&host, "req-10").await;
        let answer = host
            .decide_connection_request(&reference, "allow-view")
            .await
            .unwrap();
        let id = answer["client"]["id"].as_str().unwrap().to_string();
        host.clients.fail_writes_for_test(true);
        let error = host.set_client_revoked(&id, true).await.unwrap_err();
        assert!(error.status >= 500, "{}", error.status);
        let listed = host.clients.list();
        assert_eq!(
            listed.iter().find(|c| c["id"] == id.as_str()).unwrap()["revoked"],
            false
        );
        let outcome = host.connection_request_outcome(&reference).unwrap();
        assert_eq!(outcome["clients"][0]["revoked"], false);
        assert_eq!(outcome["clients"][0]["revokePending"], false);
        let (clients, _) = reloaded(dir.path());
        assert_eq!(clients.by_request(&reference)[0]["revoked"], false);

        host.clients.fail_writes_for_test(false);
        host.set_client_revoked(&id, true).await.unwrap();
        assert_eq!(
            host.connection_request_outcome(&reference).unwrap()["clients"][0]["revoked"],
            true
        );
        let (clients, _) = reloaded(dir.path());
        assert_eq!(clients.by_request(&reference)[0]["revoked"], true);
    }

    #[test]
    fn language_is_a_tag_realtimex_or_settings_set_and_system_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        assert_eq!(language(&store), "system");
        set_language(&store, "vi").unwrap();
        assert_eq!(language(&store), "vi");
        set_language(&store, "zh_TW").unwrap();
        assert_eq!(language(&store), "zh-tw");
        set_language(&store, "pt-BR").unwrap();
        assert_eq!(language(&store), "pt-br");
        for bad in ["", "x", "english!", "en--us", "toolong-language", "e1"] {
            assert!(set_language(&store, bad).is_err(), "{bad}");
        }
        assert_eq!(language(&store), "pt-br");
        set_language(&store, "system").unwrap();
        assert_eq!(language(&store), "system");
        assert_eq!(store.get(LANGUAGE_KEY), None);
    }

    #[test]
    fn appearance_is_what_realtimex_set_and_system_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        assert_eq!(appearance(&store), "system");
        set_appearance(&store, "dark").unwrap();
        assert_eq!(appearance(&store), "dark");
        set_appearance(&store, "light").unwrap();
        assert_eq!(appearance(&store), "light");
        assert!(set_appearance(&store, "blue").is_err());
        assert_eq!(appearance(&store), "light");
        set_appearance(&store, "system").unwrap();
        assert_eq!(appearance(&store), "system");
        assert_eq!(store.get(APPEARANCE_KEY), None);
    }
}
