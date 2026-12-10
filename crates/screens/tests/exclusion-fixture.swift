// Fixture for tests/exclusion_live.rs (realtimex-ai-app#3638), in a process of its own: a
// checkered scene window with a solid magenta window over its middle, a cyan window with
// sharingType none (what Electron's setContentProtection sets), and two hidden windows: one never
// shown, one shown and ordered out. Prints one JSON line (pid, window numbers, frames in global
// top-left points), then quits when stdin closes, or after 60 s. Test code, never shipped.
import AppKit

let square: CGFloat = 40

final class Checker: NSView {
  override func draw(_ dirtyRect: NSRect) {
    let green = NSColor(srgbRed: 0, green: 0.6, blue: 0, alpha: 1)
    let yellow = NSColor(srgbRed: 1, green: 0.9, blue: 0, alpha: 1)
    for row in 0...Int(bounds.height / square) {
      for col in 0...Int(bounds.width / square) {
        ((row + col) % 2 == 0 ? green : yellow).setFill()
        NSRect(x: CGFloat(col) * square, y: CGFloat(row) * square, width: square, height: square).fill()
      }
    }
  }
}

let app = NSApplication.shared
app.setActivationPolicy(.accessory)
let screen = NSScreen.screens[0].frame

// Cocoa frames from global top-left points on the main screen.
func frame(_ x: CGFloat, _ y: CGFloat, _ w: CGFloat, _ h: CGFloat) -> NSRect {
  NSRect(x: x, y: screen.height - y - h, width: w, height: h)
}

func window(_ rect: NSRect, level: Int) -> NSWindow {
  let w = NSWindow(contentRect: rect, styleMask: [.borderless], backing: .buffered, defer: false)
  w.level = NSWindow.Level(rawValue: level)
  w.isReleasedWhenClosed = false
  w.hasShadow = false
  return w
}

let floating = NSWindow.Level.floating.rawValue
let sceneRect = (x: CGFloat(160), y: CGFloat(160), w: CGFloat(640), h: CGFloat(400))
let scene = window(frame(sceneRect.x, sceneRect.y, sceneRect.w, sceneRect.h), level: floating)
scene.contentView = Checker(frame: NSRect(x: 0, y: 0, width: sceneRect.w, height: sceneRect.h))
let overlayRect = (x: CGFloat(360), y: CGFloat(300), w: CGFloat(240), h: CGFloat(120))
let overlay = window(frame(overlayRect.x, overlayRect.y, overlayRect.w, overlayRect.h), level: floating + 1)
overlay.backgroundColor = NSColor(srgbRed: 1, green: 0, blue: 1, alpha: 1)
let protectedRect = (x: CGFloat(200), y: CGFloat(460), w: CGFloat(120), h: CGFloat(60))
let protected = window(frame(protectedRect.x, protectedRect.y, protectedRect.w, protectedRect.h), level: floating + 1)
protected.backgroundColor = NSColor(srgbRed: 0, green: 1, blue: 1, alpha: 1)
protected.sharingType = .none
let hiddenNever = window(frame(900, 160, 200, 100), level: floating + 1)
hiddenNever.backgroundColor = .red
let hiddenOrderedOut = window(frame(900, 300, 200, 100), level: floating + 1)
hiddenOrderedOut.backgroundColor = .red

scene.orderFrontRegardless()
overlay.orderFrontRegardless()
protected.orderFrontRegardless()
hiddenOrderedOut.orderFrontRegardless()

DispatchQueue.main.asyncAfter(deadline: .now() + 0.5) { hiddenOrderedOut.orderOut(nil) }
DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) {
  let rect = { (r: (x: CGFloat, y: CGFloat, w: CGFloat, h: CGFloat)) in [r.x, r.y, r.w, r.h] }
  let fields: [String: Any] = [
    "pid": ProcessInfo.processInfo.processIdentifier,
    "screen": [screen.width, screen.height],
    "square": square,
    "scene": scene.windowNumber, "sceneFrame": rect(sceneRect),
    "overlay": overlay.windowNumber, "overlayFrame": rect(overlayRect),
    "protected": protected.windowNumber, "protectedFrame": rect(protectedRect),
    "hiddenNever": hiddenNever.windowNumber, "hiddenOrderedOut": hiddenOrderedOut.windowNumber,
    "hiddenNeverVisible": hiddenNever.isVisible, "hiddenOrderedOutVisible": hiddenOrderedOut.isVisible,
  ]
  let data = try! JSONSerialization.data(withJSONObject: fields, options: [.sortedKeys])
  FileHandle.standardOutput.write(data + Data("\n".utf8))
}
DispatchQueue.global().async {
  while readLine() != nil {}
  exit(0)
}
DispatchQueue.main.asyncAfter(deadline: .now() + 60) { exit(0) }
app.run()
