import AppKit
import ScreenCaptureKit

/// One process-local snapshot for all readers. An SCStream belongs to exactly one snapshot.
struct CaptureState {
    enum Notice {
        case locked(Bool), systemSleep(Bool), displaySleep(Bool), active(Bool)
    }

    private enum Phase: UInt64 {
        case desktop, lockScreen, locking, unlocking, asleep, unknown
    }

    private(set) var revision: UInt64 = 0
    private var phase = Phase.unknown
    private var screens: CoverLock.Screens = [:]
    private var asleep = Set<CGDirectDisplayID>()
    private var systemSleeping = false
    private var displaysSleeping = false
    private var confirmedSleep = false
    private var active = true
    private var expectedLock: Bool?
    private var observedLock: Bool?

    func word(_ id: CGDirectDisplayID) -> UInt64 {
        let status: Phase
        if systemSleeping || displaysSleeping || asleep.contains(id) {
            status = .asleep
        } else {
            status = active && screens[id] != nil ? phase : .unknown
        }
        return (revision << 8) | status.rawValue
    }

    mutating func notify(_ notice: Notice) {
        switch notice {
        case .locked(let locked):
            guard (expectedLock ?? observedLock) != locked else { return }
            expectedLock = locked
            phase = locked ? .locking : .unlocking
            revision &+= 1
            return
        case .systemSleep(let sleeping):
            guard systemSleeping != sleeping else { return }
            systemSleeping = sleeping
        case .displaySleep(let sleeping):
            guard displaysSleeping != sleeping else { return }
            displaysSleeping = sleeping
            confirmedSleep = false
        case .active(let value):
            guard active != value else { return }
            active = value
        }
        phase = .unknown
        revision &+= 1
    }

    // A fast flag read may interrupt a stream. Only an observation of all screens can start one.
    mutating func checkFlag(_ locked: Bool?) {
        guard expectedLock == nil, observedLock != locked else { return }
        observedLock = locked
        phase = locked.map { $0 ? .locking : .unlocking } ?? .unknown
        revision &+= 1
    }

    mutating func expire() {
        guard phase == .desktop || phase == .lockScreen else { return }
        phase = .unknown
        revision &+= 1
    }

    mutating func observe(locked: Bool?, active: Bool, screens: CoverLock.Screens?,
                          asleep: Set<CGDirectDisplayID>, windows: [CGRect]?, since token: UInt64) {
        guard token == revision else { return }
        if displaysSleeping, let screens {
            // A wake can also be established by observing an asleep-to-awake transition.
            if screens.keys.allSatisfy(asleep.contains) {
                confirmedSleep = true
            } else if confirmedSleep {
                displaysSleeping = false
            }
        }
        let next: Phase
        if let expectedLock, locked != expectedLock {
            next = expectedLock ? .locking : .unlocking
        } else if let locked, active, let screens, !screens.isEmpty, let windows {
            expectedLock = nil
            observedLock = locked
            if locked {
                let covered = screens.values.allSatisfy { frame in windows.contains { $0.contains(frame) } }
                next = covered ? .lockScreen : .locking
            } else {
                next = windows.isEmpty ? .desktop : .unlocking
            }
        } else {
            next = .unknown
        }

        if phase != next || self.screens != (screens ?? [:]) || self.asleep != asleep {
            revision &+= 1
        }
        phase = next
        self.screens = screens ?? [:]
        self.asleep = asleep
    }

    static func accepts(_ info: [SCStreamFrameInfo: Any], after start: UInt64) -> Bool {
        guard let status = info[.status] as? Int, status == SCFrameStatus.complete.rawValue,
              let displayed = info[.displayTime] as? UInt64 else { return false }
        return displayed > start
    }
}

final class CaptureMonitor {
    static let shared = CaptureMonitor()
    private let lock = NSLock()
    private var state = CaptureState()
    private var probing = false
    // nil requests an immediate probe. A DispatchTime of zero means "now", not the past.
    private var lastRead: DispatchTime?

    // Installed once by the process main loop. No capture or display activity is requested here.
    func install(center: NotificationCenter = DistributedNotificationCenter.default(),
                 workspace: NotificationCenter = NSWorkspace.shared.notificationCenter) {
        for (name, locked) in [("com.apple.screenIsLocked", true), ("com.apple.screenIsUnlocked", false)] {
            _ = center.addObserver(forName: Notification.Name(name), object: nil, queue: nil) { [self] _ in
                notify(.locked(locked))
            }
        }
        let changes: [(Notification.Name, CaptureState.Notice)] = [
            (NSWorkspace.willSleepNotification, .systemSleep(true)),
            (NSWorkspace.didWakeNotification, .systemSleep(false)),
            (NSWorkspace.screensDidSleepNotification, .displaySleep(true)),
            (NSWorkspace.screensDidWakeNotification, .displaySleep(false)),
            (NSWorkspace.sessionDidResignActiveNotification, .active(false)),
            (NSWorkspace.sessionDidBecomeActiveNotification, .active(true)),
        ]
        for (name, change) in changes {
            _ = workspace.addObserver(forName: name, object: nil, queue: nil) { [self] _ in
                notify(change)
            }
        }
    }

    private func notify(_ notice: CaptureState.Notice) {
        lock.lock()
        let previous = state.revision
        state.notify(notice)
        if state.revision != previous { lastRead = nil }
        lock.unlock()
    }

    // The Rust reader never waits for WindowServer. A stalled probe expires the snapshot.
    func word(_ id: CGDirectDisplayID, checkFlag: Bool = false) -> UInt64 {
        let flag = checkFlag ? CoverLock.consoleLocked() : nil
        lock.lock()
        defer { lock.unlock() }
        if checkFlag { state.checkFlag(flag) }
        let now = DispatchTime.now()
        if let lastRead, lastRead + .milliseconds(500) < now {
            state.expire()
        }
        if !probing, lastRead.map({ $0 + .milliseconds(50) < now }) ?? true {
            probing = true
            let token = state.revision
            DispatchQueue.global(qos: .userInitiated).async { [self] in
                autoreleasepool { probe(since: token) }
                lock.lock()
                probing = false
                lock.unlock()
            }
        }
        return state.word(id)
    }

    // Also invoked on the capture worker immediately before creating a stream.
    func verify(_ id: CGDirectDisplayID) -> UInt64 {
        lock.lock()
        let token = state.revision
        lock.unlock()
        probe(since: token)
        return word(id)
    }

    private func probe(since token: UInt64) {
        let flag = CoverLock.consoleLocked()
        let session = CGSessionCopyCurrentDictionary() as? [String: Any]
        let active = session?["kCGSSessionOnConsoleKey"] as? Bool == true &&
            session?["kCGSSessionUserIDKey"] as? UInt32 == getuid()
        let screens = CoverLock.activeDisplayBounds()
        let asleep = screens.map { Set($0.keys.filter { CGDisplayIsAsleep($0) != 0 }) } ?? []
        let windows = CoverLock.loginWindowBounds(requireOpaque: flag == true)
        let sessionLocked = session?["CGSSessionScreenIsLocked"] as? Bool
        let consistent = (sessionLocked == nil || sessionLocked == flag) &&
            flag == CoverLock.consoleLocked() && screens == CoverLock.activeDisplayBounds()
        lock.lock()
        defer { lock.unlock() }
        guard state.revision == token else { return }
        state.observe(locked: consistent ? flag : nil, active: active, screens: screens,
                      asleep: asleep, windows: windows, since: token)
        lastRead = .now()
    }
}

@_cdecl("kettu_rd_macos_capture_state")
public func kettu_rd_macos_capture_state(_ displayId: UInt32) -> UInt64 {
    CaptureMonitor.shared.word(displayId)
}
