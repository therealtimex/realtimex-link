// Made-up windows for attached_live.rs: a white window, a red one attached to it that sticks out
// at the right and bottom, and a green one nobody attached, in front of both. "left" on stdin
// moves the red one out at the top left. Prints ids and frames (global top-left points) as JSON.
import AppKit

setvbuf(stdout, nil, _IOLBF, 0)
let app = NSApplication.shared
app.setActivationPolicy(.accessory)
func window(_ colour: NSColor, _ x: CGFloat, _ y: CGFloat, _ w: CGFloat, _ h: CGFloat) -> NSWindow {
    let n = NSWindow(contentRect: NSRect(x: x, y: y, width: w, height: h), styleMask: [.borderless],
                     backing: .buffered, defer: false)
    n.isReleasedWhenClosed = false
    n.backgroundColor = colour
    n.hasShadow = true
    n.colorSpace = .sRGB
    return n
}
let main = window(NSColor(srgbRed: 1, green: 1, blue: 1, alpha: 1), 400, 300, 640, 400)
let child = window(NSColor(srgbRed: 1, green: 0, blue: 0, alpha: 1), 900, 200, 300, 200)
let other = window(NSColor(srgbRed: 0, green: 1, blue: 0, alpha: 1), 500, 250, 700, 380)
main.orderFrontRegardless()
main.addChildWindow(child, ordered: .above)
other.orderFrontRegardless()
func report() {
    let top = NSScreen.screens[0].frame.maxY
    func frame(_ w: NSWindow) -> [CGFloat] { [w.frame.minX, top - w.frame.maxY, w.frame.width, w.frame.height] }
    let info: [String: Any] = ["pid": getpid(), "main": main.windowNumber, "mainFrame": frame(main), "childFrame": frame(child)]
    print(String(data: try! JSONSerialization.data(withJSONObject: info), encoding: .utf8)!)
}
DispatchQueue.main.asyncAfter(deadline: .now() + 0.6) { report() }
DispatchQueue.global().async {
    while let line = readLine() {
        guard line == "left" else { continue }
        DispatchQueue.main.async { child.setFrameOrigin(NSPoint(x: 300, y: 600)) }
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.4) { report() }
    }
    exit(0)
}
app.run()
