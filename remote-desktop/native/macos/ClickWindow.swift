// A separate AppKit process so the test can drive the same event path as a remote client.
import AppKit

func emit(_ fields: [String: Any]) {
    var line = try! JSONSerialization.data(withJSONObject: fields)
    line.append(10)
    FileHandle.standardOutput.write(line)
}

final class ClickApplication: NSApplication {
    // Controls can dequeue the up inside mouseDown without sending it through sendEvent.
    // Hold that event until the control has updated its selection and fired any action.
    var trackedUp: NSEvent?

    override func nextEvent(matching mask: NSEvent.EventTypeMask, until expiration: Date?,
                            inMode mode: RunLoop.Mode, dequeue deq: Bool) -> NSEvent? {
        let event = super.nextEvent(matching: mask, until: expiration, inMode: mode, dequeue: deq)
        if deq && event?.type == .leftMouseUp { trackedUp = event }
        return event
    }
}

final class ClickWindow: NSWindow, NSTableViewDataSource {
    let text = NSTextView(frame: NSRect(x: 12, y: 94, width: 456, height: 104))
    let table = NSTableView(frame: NSRect(x: 12, y: 12, width: 456, height: 70))
    private var ready = false
    private var down: NSEvent?

    func show() {
        level = .floating
        text.font = .monospacedSystemFont(ofSize: 20, weight: .regular)
        text.textContainerInset = NSSize(width: 12, height: 12)
        text.string = "one testing three\nfour five six"
        contentView!.addSubview(text)

        let column = NSTableColumn(identifier: NSUserInterfaceItemIdentifier("sample"))
        column.width = table.bounds.width
        table.addTableColumn(column)
        table.headerView = nil
        table.rowHeight = 28
        table.dataSource = self
        table.target = self
        table.doubleAction = #selector(doubleClicked)
        contentView!.addSubview(table)
        table.reloadData()

        makeFirstResponder(text)
        makeKeyAndOrderFront(nil)
        NSApp.activate(ignoringOtherApps: true)
    }

    func numberOfRows(in tableView: NSTableView) -> Int { 2 }

    func tableView(_ tableView: NSTableView, objectValueFor column: NSTableColumn?, row: Int) -> Any? {
        "Row \(row)"
    }

    override func becomeKey() {
        super.becomeKey()
        guard !ready else { return }
        ready = true
        DispatchQueue.main.async { self.reportPositions() }
    }

    private func reportPositions() {
        displayIfNeeded()
        let screen = NSScreen.screens[0].frame
        func point(_ rect: NSRect) -> [CGFloat] {
            [(rect.midX - screen.minX) / (screen.width - 1),
             (screen.maxY - rect.midY) / (screen.height - 1)]
        }
        func insertion(_ index: Int) -> [CGFloat] {
            let range = NSRange(location: index, length: 0)
            let caret = text.firstRect(forCharacterRange: range, actualRange: nil)
            return point(caret)
        }
        let row = table.convert(table.rect(ofRow: 0), to: nil)
        emit(["ready": true, "display": CGMainDisplayID(), "text": insertion(6),
              "drag": insertion(9), "table": point(convertToScreen(row))])
    }

    private func report(_ kind: String, _ event: NSEvent) {
        let location = event.locationInWindow
        let view = table.bounds.contains(table.convert(location, from: nil)) ? "table" :
            text.bounds.contains(text.convert(location, from: nil)) ? "text" : "outside"
        let selection = text.selectedRange()
        emit(["event": kind, "view": view, "count": event.clickCount,
              "start": selection.location, "length": selection.length])
    }

    @objc private func doubleClicked() {
        report("double", down!)
    }

    override func sendEvent(_ event: NSEvent) {
        let app = NSApp as! ClickApplication
        if event.type == .leftMouseDown {
            down = event
            app.trackedUp = nil
            report("down", event)
        }
        super.sendEvent(event)
        if event.type == .leftMouseUp {
            report("up", event)
            down = nil
        } else if event.type == .leftMouseDown, down != nil,
                  let up = app.trackedUp ?? app.currentEvent, up.type == .leftMouseUp {
            report("up", up)
            down = nil
        }
    }
}

let env = ProcessInfo.processInfo.environment
guard env["KETTU_RD_LIVE_CLICKS"] == "1", env["GITHUB_ACTIONS"] == "true",
      env["RUNNER_ENVIRONMENT"] == "github-hosted" else {
    print("SKIP click window (requires an opted-in GitHub-hosted Mac)")
    exit(0)
}

// Neither shutdown path depends on the main thread leaving a mouse tracking loop.
DispatchQueue.global().asyncAfter(deadline: .now() + 60) { _exit(1) }
DispatchQueue.global().async {
    while !FileHandle.standardInput.readData(ofLength: 1).isEmpty {}
    _exit(0)
}
let app = ClickApplication.shared
app.setActivationPolicy(.accessory)
let frame = NSScreen.screens[0].frame
let window = ClickWindow(contentRect: NSRect(x: frame.midX - 240, y: frame.midY - 105,
                                             width: 480, height: 210),
                         styleMask: [.titled], backing: .buffered, defer: false)
window.show()
app.run()
