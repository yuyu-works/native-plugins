import AppKit
import IOKit

enum CoverLock {
    static func isLocked() -> Bool {
        consoleLocked() == true
    }

    static func consoleLocked() -> Bool? {
        let root = IORegistryGetRootEntry(kIOMainPortDefault)
        guard root != IO_OBJECT_NULL else { return nil }
        defer { IOObjectRelease(root) }
        let value = IORegistryEntryCreateCFProperty(root, "IOConsoleLocked" as CFString, nil, 0)
        return (value?.takeRetainedValue() as? NSNumber)?.boolValue
    }

    // Run on a blocking worker. The main loop keeps the panels and input tap alive throughout.
    static func lock() {
        retry(isLocked: isLocked, request: requestLock, sleepDisplay: sleepDisplay,
              now: { ProcessInfo.processInfo.systemUptime }, wait: Thread.sleep(forTimeInterval:))
    }

    typealias Screens = [CGDirectDisplayID: CGRect]

    private static func activeScreens() -> Screens {
        activeDisplayBounds() ?? [:]
    }

    // A failed lookup cannot confirm coverage, even though an empty active list can be valid.
    static func activeDisplayBounds(
        read: (UInt32, UnsafeMutablePointer<CGDirectDisplayID>?, UnsafeMutablePointer<UInt32>?) -> CGError
            = CGGetActiveDisplayList,
        bounds: (CGDirectDisplayID) -> CGRect = CGDisplayBounds
    ) -> Screens? {
        // A display can arrive between a count query and the read. Reject possibly truncated lists.
        let capacity: UInt32 = 64
        var ids = [CGDirectDisplayID](repeating: 0, count: Int(capacity))
        var count: UInt32 = 0
        guard read(capacity, &ids, &count) == .success, count < capacity else { return nil }
        var screens: Screens = [:]
        for id in ids.prefix(Int(count)) {
            let frame = bounds(id)
            guard !frame.isEmpty else { return nil }
            screens[id] = frame
        }
        return screens
    }

    // The cover queue owns input and teardown. A slow lookup can only publish to
    // its own slot, never to the panels or to a subsequent removal.
    private final class Lookup<Value> {
        private let done = DispatchSemaphore(value: 0)
        private var result: Value?

        init(_ read: @escaping () -> Value) {
            DispatchQueue.global(qos: .userInitiated).async { [self] in
                result = read()
                done.signal()
            }
        }

        func value(until end: DispatchTime) -> Value? {
            guard done.wait(timeout: end) == .success else { return nil }
            return result
        }
    }

    static func remove(screens: @escaping () -> Screens = activeScreens,
                       reflow: @escaping (Screens, DispatchTime) -> Bool,
                       isLocked: () -> Bool = isLocked,
                       loginWindows: @escaping () -> [CGRect] = loginWindows,
                       releaseInput: () -> Void, fade: () -> Void = {}, close: () -> Void) {
        var released = false
        func release() {
            guard !released else { return }
            released = true
            releaseInput()
        }
        let locked = waitForScreen(screens: screens, reflow: reflow, isLocked: isLocked,
                                   loginWindows: loginWindows, releaseInput: release)
        if !locked { fade() }
        release()
        close()
    }

    // IOConsoleLocked can precede the first frame of the lock animation by seconds.
    // Return false on unlock so the caller can use its ordinary fade.
    static func waitForScreen(screens: @escaping () -> Screens,
                              reflow: @escaping (Screens, DispatchTime) -> Bool = { _, _ in true },
                              isLocked: () -> Bool, loginWindows: @escaping () -> [CGRect],
                              releaseInput: () -> Void,
                              now: () -> TimeInterval = { ProcessInfo.processInfo.systemUptime },
                              wait: (TimeInterval) -> Void = Thread.sleep(forTimeInterval:)) -> Bool {
        let searchEnd = DispatchTime.now() + .seconds(5)
        let deadline = now() + 5
        var previous: Screens = [:]
        var pending: Lookup<[CGRect]>?
        var settledAt: TimeInterval?
        var released = false
        while isLocked() {
            // Only a full screen earns the hold. Neither clock can restart on a display change.
            let end = settledAt == nil ? searchEnd : searchEnd + .milliseconds(600)
            let limit = settledAt == nil ? deadline : deadline + 0.6
            guard now() < limit, DispatchTime.now() < end,
                  let current = Lookup(screens).value(until: end) else { return true }
            if current != previous {
                pending = nil
                settledAt = nil
                previous = [:]
                if !current.isEmpty {
                    guard let ready = Lookup({ reflow(current, end) }).value(until: end) else { return true }
                    if ready { previous = current }
                }
            }
            if previous.isEmpty {
                settledAt = nil
                wait(min(0.03, max(0, deadline - now())))
                continue
            }

            // Continue watching for unlock and topology changes even if WindowServer stalls.
            let query = pending ?? Lookup(loginWindows)
            guard let windows = query.value(until: min(end, .now() + .milliseconds(30))) else {
                pending = query
                continue
            }
            pending = nil
            guard DispatchTime.now() < end else { return true }
            if current.values.allSatisfy({ screen in windows.contains { $0.contains(screen) } }) {
                if settledAt == nil { settledAt = min(deadline + 0.6, now() + 0.6) }
                if !released {
                    releaseInput()
                    released = true
                }
            } else {
                settledAt = nil
            }
            let remaining = (settledAt ?? deadline) - now()
            if remaining <= 0 {
                // A display can change during the last window lookup.
                guard settledAt != nil, now() < limit,
                      let latest = Lookup(screens).value(until: end) else { return true }
                if latest != current {
                    previous = [:]
                    continue
                }
                return isLocked()
            }
            wait(min(0.03, remaining))
        }
        return false
    }

    private static func loginWindows() -> [CGRect] {
        loginWindowBounds(requireOpaque: true) ?? []
    }

    static func loginWindowBounds(requireOpaque: Bool) -> [CGRect]? {
        autoreleasepool {
            let level = Int(CGWindowLevelForKey(.screenSaverWindow))
            guard let list = CGWindowListCopyWindowInfo(.optionOnScreenOnly, kCGNullWindowID)
                    as? [[String: Any]] else { return nil }
            return list.compactMap { window in
                guard let layer = window[kCGWindowLayer as String] as? Int, layer > level,
                      !requireOpaque || (window[kCGWindowAlpha as String] as? Double ?? 0) >= 0.99,
                      let pid = window[kCGWindowOwnerPID as String] as? pid_t,
                      NSRunningApplication(processIdentifier: pid)?.bundleIdentifier == "com.apple.loginwindow",
                      let bounds = window[kCGWindowBounds as String] as? [String: Any] else { return nil }
                return CGRect(dictionaryRepresentation: bounds as CFDictionary)
            }
        }
    }

    private static func requestLock() -> Bool {
        let path = "/System/Library/PrivateFrameworks/login.framework/Versions/Current/login"
        guard let handle = dlopen(path, RTLD_LAZY) else { return false }
        defer { dlclose(handle) }
        guard let address = dlsym(handle, "SACLockScreenImmediate") else { return false }
        let request = unsafeBitCast(address, to: (@convention(c) () -> Int32).self)
        _ = request()
        return true
    }

    static func retry(isLocked: () -> Bool, request: () -> Bool, sleepDisplay: () -> Void,
                      now: () -> TimeInterval, wait: (TimeInterval) -> Void) {
        // The host reserves the last second of its ten-second deadline for teardown.
        let deadline = now() + 9
        func poll(for seconds: TimeInterval) -> Bool {
            let end = min(deadline, now() + seconds)
            while !isLocked() {
                let remaining = end - now()
                if remaining <= 0 { return false }
                wait(min(0.1, remaining))
            }
            return true
        }

        if isLocked() { return }
        for _ in 0..<2 {
            guard now() < deadline, request() else { break }
            if poll(for: 3) { return }
        }
        // Display sleep alone does not confirm a lock. Keep trying both until confirmed.
        while now() < deadline {
            sleepDisplay()
            if poll(for: 0.5) || now() >= deadline { return }
            _ = request()
            if poll(for: 0.5) { return }
        }
    }

    private static func sleepDisplay() {
        let sleep = Process()
        sleep.executableURL = URL(fileURLWithPath: "/usr/bin/pmset")
        sleep.arguments = ["displaysleepnow"]
        do {
            try sleep.run()
            sleep.waitUntilExit()
        } catch {
            // The caller must still release the desktop if display sleep is unavailable.
        }
    }
}

@_cdecl("kettu_rd_macos_lock_screen")
public func kettu_rd_macos_lock_screen() {
    CoverLock.lock()
}

@_cdecl("kettu_rd_macos_is_locked")
public func kettu_rd_macos_is_locked() -> Bool {
    CoverLock.isLocked()
}
