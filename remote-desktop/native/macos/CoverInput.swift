import AppKit
import CoreGraphics
import Foundation

enum LocalInputKind: String {
    case move, press
}

struct LocalInputLimiter {
    private var last: [LocalInputKind: UInt64] = [:]

    mutating func accept(_ kind: LocalInputKind, at now: UInt64) -> Bool {
        if let previous = last[kind], now &- previous < 1_000_000_000 { return false }
        last[kind] = now
        return true
    }
}

/// Shared between the tap thread and the panels' fallback click handlers.
final class CoverActivity {
    private let lock = NSLock()
    private var limiter = LocalInputLimiter()
    private let send: (LocalInputKind) -> Void

    init(send: @escaping (LocalInputKind) -> Void) {
        self.send = send
    }

    func observed(_ kind: LocalInputKind) {
        lock.lock()
        let accepted = limiter.accept(kind, at: DispatchTime.now().uptimeNanoseconds)
        lock.unlock()
        if accepted { send(kind) }
    }
}

struct CoverShortcut: Decodable {
    let code: Int64
    let flags: UInt64
}

struct CoverRules {
    static let modifiers: CGEventFlags = [.maskControl, .maskCommand, .maskAlternate, .maskShift]
    var rects: [CGRect]
    var keys: [CoverShortcut]
    var heldKeys = Set<Int64>()
    var heldButtons = Set<Int64>()
    private struct Input: Hashable {
        let source: Int64
        let code: Int64
    }
    private var buttons = Set<Input>()
    private var shortcuts = Set<Input>()
    private(set) var remoteFlags: CGEventFlags = []

    init(rects: [CGRect], keys: [CoverShortcut]) {
        self.rects = rects
        self.keys = keys
    }

    mutating func decide(_ type: CGEventType, source: Int64, ownPID: Int64,
                         point: CGPoint = .zero, button: Int64 = 0, key: Int64 = 0,
                         flags: CGEventFlags = []) -> (allow: Bool, kind: LocalInputKind?) {
        let modifiers = flags.intersection(Self.modifiers)
        if source == ownPID {
            if type == .keyDown || type == .keyUp || type == .flagsChanged { remoteFlags = modifiers }
            return (true, nil)
        }
        // The initial HID snapshot belongs to physical input (PID 0). Another
        // process sending the same key must not consume the matching release.
        if source == 0 {
            switch type {
            case .keyDown where heldKeys.contains(key):
                return (false, nil)
            case .keyUp, .flagsChanged:
                if heldKeys.remove(key) != nil { return (true, nil) }
            case .leftMouseDragged, .rightMouseDragged, .otherMouseDragged:
                if heldButtons.contains(button) { return (false, nil) }
            case .leftMouseUp, .rightMouseUp, .otherMouseUp:
                if heldButtons.remove(button) != nil { return (true, nil) }
            default:
                break
            }
        }
        let mouse = Input(source: source, code: button)
        let shortcut = Input(source: source, code: key)
        switch type {
        case .mouseMoved:
            return (true, .move)
        case .leftMouseDown, .rightMouseDown, .otherMouseDown:
            let allowed = rects.contains { $0.contains(point) }
            if allowed { buttons.insert(mouse) } else { buttons.remove(mouse) }
            return (allowed, .press)
        case .leftMouseDragged, .rightMouseDragged, .otherMouseDragged:
            return (buttons.contains(mouse), .press)
        case .leftMouseUp, .rightMouseUp, .otherMouseUp:
            return (buttons.remove(mouse) != nil, .press)
        case .keyDown, .keyUp:
            // Volume, mute and brightness. System-defined media events bypass this mask too.
            if [72, 73, 74, 144, 145].contains(key) { return (true, .press) }
            if type == .keyUp { return (shortcuts.remove(shortcut) != nil, .press) }
            let lock = key == 12 && modifiers == [.maskControl, .maskCommand]
            let allowed = lock || keys.contains { $0.code == key && $0.flags == modifiers.rawValue }
            if allowed { shortcuts.insert(shortcut) }
            return (allowed, .press)
        default:
            // Includes flagsChanged. Local modifiers must never latch into the viewer's input.
            return (false, .press)
        }
    }
}

final class CoverInputTap {
    private let activity: CoverActivity
    private let ownPID = Int64(getpid())
    private let lock = NSLock()
    private var rules: CoverRules
    private var tap: CFMachPort?
    private var loop: CFRunLoop?
    private var stopped = false

    init(rules: CoverRules, activity: CoverActivity) {
        self.rules = rules
        self.activity = activity
    }

    func update(_ newRules: CoverRules) {
        lock.lock()
        // An update between mouse-down and mouse-up must not lose the paired release.
        rules.rects = newRules.rects
        rules.keys = newRules.keys
        lock.unlock()
    }

    static var eventMask: CGEventMask {
        let events: [CGEventType] = [
            .keyDown, .keyUp, .flagsChanged, .mouseMoved, .scrollWheel,
            .leftMouseDown, .leftMouseDragged, .leftMouseUp,
            .rightMouseDown, .rightMouseDragged, .rightMouseUp,
            .otherMouseDown, .otherMouseDragged, .otherMouseUp
        ]
        // Core Graphics delivers trackpad gestures under the AppKit event numbers.
        let gestures: NSEvent.EventTypeMask = [.gesture, .magnify, .smartMagnify, .rotate, .swipe]
        return events.reduce(CGEventMask(gestures.rawValue)) { $0 | (1 << $1.rawValue) }
    }

    func start(until end: DispatchTime) -> Bool {
        guard DispatchTime.now() < end else { return false }
        let ready = DispatchSemaphore(value: 0)
        Thread.detachNewThread { [self] in
            guard DispatchTime.now() < end, let port = CGEvent.tapCreate(
                tap: .cghidEventTap, place: .headInsertEventTap, options: .defaultTap,
                eventsOfInterest: Self.eventMask, callback: { _, type, event, context in
                    guard let context else { return Unmanaged.passUnretained(event) }
                    let owner = Unmanaged<CoverInputTap>.fromOpaque(context).takeUnretainedValue()
                    return owner.handle(type, event) ? Unmanaged.passUnretained(event) : nil
                }, userInfo: Unmanaged.passUnretained(self).toOpaque()
            ), let source = CFMachPortCreateRunLoopSource(nil, port, 0) else {
                ready.signal()
                return
            }
            defer { withExtendedLifetime(self) { CFMachPortInvalidate(port) } }
            // A timeout must be able to call stop() while the system is still preparing the tap.
            guard DispatchTime.now() < end else { ready.signal(); return }
            var heldKeys = Set<Int64>()
            var heldButtons = Set<Int64>()
            for key in 0..<128 where CGEventSource.keyState(.hidSystemState, key: CGKeyCode(key)) {
                heldKeys.insert(Int64(key))
            }
            for code in 0..<32 {
                if let button = CGMouseButton(rawValue: UInt32(code)),
                   CGEventSource.buttonState(.hidSystemState, button: button) {
                    heldButtons.insert(Int64(code))
                }
            }
            let current = CFRunLoopGetCurrent()
            guard DispatchTime.now() < end else { ready.signal(); return }
            CFRunLoopAddSource(current, source, .commonModes)
            CGEvent.tapEnable(tap: port, enable: true)
            lock.lock()
            guard !stopped, DispatchTime.now() < end else {
                lock.unlock()
                ready.signal()
                return
            }
            rules.heldKeys = heldKeys
            rules.heldButtons = heldButtons
            tap = port
            loop = current
            lock.unlock()
            ready.signal()
            CFRunLoopRun()
        }
        guard ready.wait(timeout: end) == .success, DispatchTime.now() < end else {
            stop()
            return false
        }
        lock.lock()
        defer { lock.unlock() }
        return tap != nil
    }

    func stop() {
        lock.lock()
        stopped = true
        let port = tap
        let current = loop
        tap = nil
        loop = nil
        lock.unlock()
        if let port { CFMachPortInvalidate(port) }
        if let current { CFRunLoopStop(current) }
    }

    private func handle(_ type: CGEventType, _ event: CGEvent) -> Bool {
        lock.lock()
        guard let tap else { lock.unlock(); return true }
        if type == .tapDisabledByTimeout || type == .tapDisabledByUserInput {
            CGEvent.tapEnable(tap: tap, enable: true)
            lock.unlock()
            return true
        }
        let decision = rules.decide(
            type, source: event.getIntegerValueField(.eventSourceUnixProcessID), ownPID: ownPID,
            point: event.location, button: event.getIntegerValueField(.mouseEventButtonNumber),
            key: event.getIntegerValueField(.keyboardEventKeycode), flags: event.flags)
        if decision.kind == .move {
            event.flags = event.flags.subtracting(CoverRules.modifiers).union(rules.remoteFlags)
        }
        lock.unlock()
        if let kind = decision.kind { activity.observed(kind) }
        return decision.allow
    }
}
