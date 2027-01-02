// Window-free checks run everywhere. Only an explicitly opted-in hosted runner may touch the desktop.
import AppKit
import ApplicationServices
import ScreenCaptureKit

@main
struct CoverTests {
    static func main() {
        // A crash must not take the lines before it along when the output is a file or a pipe.
        setvbuf(stdout, nil, _IOLBF, 0)
        let inputChild = CommandLine.arguments.contains("--input-child")
        let focusParent = CommandLine.arguments.contains("--focus-parent")
        let focusOther = CommandLine.arguments.contains("--focus-other")
        let focusChild = CommandLine.arguments.contains("--focus-child")
        // The parent reads the first byte of the child's output.
        if !inputChild && !focusParent && !focusOther && !focusChild {
            checkCaptureState()
            checkCaptureSamples()
            if CommandLine.arguments.contains("--capture-state-only") { return }
            checkActiveDisplayList()
            checkCoveredDisplays()
            checkScreenMatch()
            checkCoverageDuringFade()
            checkCoverReply()
            checkCoverBudget()
            checkStreamSnapshot()
            checkLockDeadline()
            checkLockScreen()
            checkDisplayChanges()
            checkStalledRemoval()
            checkArtworkSize()
            checkLocalInput()
            checkPassThrough()
            checkHeldInputs()
            checkGestures()
        }
        let env = ProcessInfo.processInfo.environment
        guard env["KETTU_RD_LIVE_COVER"] == "1", env["GITHUB_ACTIONS"] == "true",
              env["RUNNER_ENVIRONMENT"] == "github-hosted" else {
            print("SKIP live desktop checks (requires an opted-in GitHub-hosted Mac)")
            return
        }
        let display = CGMainDisplayID()
        guard display != kCGNullDirectDisplay, CGDisplayIsActive(display) != 0 else {
            print("SKIP live desktop checks including capture monitor (no active display)")
            return
        }
        if focusParent || focusOther {
            if focusOther { alarm(10) }
            try! checkFocusWindow(other: focusOther)
            return
        }
        // Bound the helper even if its parent exits or the main loop stalls.
        if focusChild { alarm(4) }
        kettu_rd_macos_init_main_thread()
        DispatchQueue.global().async {
            if inputChild {
                checkInputChild()
            } else if focusChild {
                checkFocusChild()
            } else {
                checkCaptureMonitor(display)
                try! checkIdleResize()
                checkWindows()
                checkInput()
                checkFocus()
                checkShutdown()
            }
            kettu_rd_macos_stop_main_loop()
        }
        kettu_rd_macos_run_main_loop()
    }

    static func checkCaptureMonitor(_ display: CGDirectDisplayID) {
        let monitor = CaptureMonitor()
        // Exercise the real observers without posting lock or sleep events to other consumers.
        let locks = NotificationCenter()
        let workspace = NotificationCenter()
        monitor.install(center: locks, workspace: workspace)

        // Like the Rust reader, wait for word() itself to start the probe. verify() would mask a stall.
        func expectDesktop(_ reason: String) {
            let deadline = DispatchTime.now() + .seconds(2)
            var phase: UInt64 = 5
            repeat {
                phase = monitor.word(display) & 0xff
                if phase == 0 { return }
                Thread.sleep(forTimeInterval: 0.03)
            } while DispatchTime.now() < deadline
            preconditionFailure("CaptureMonitor stuck in phase \(phase) after \(reason)")
        }
        func cycle(_ center: NotificationCenter, _ pause: Notification.Name,
                   _ resume: Notification.Name, phase: UInt64) {
            center.post(name: pause, object: nil)
            precondition(monitor.word(display) & 0xff == phase, "missed \(pause.rawValue)")
            center.post(name: resume, object: nil)
            expectDesktop(resume.rawValue)
        }
        expectDesktop("first read")
        cycle(locks, Notification.Name("com.apple.screenIsLocked"),
              Notification.Name("com.apple.screenIsUnlocked"), phase: 2)
        cycle(workspace, NSWorkspace.screensDidSleepNotification, NSWorkspace.screensDidWakeNotification, phase: 4)
        cycle(workspace, NSWorkspace.willSleepNotification, NSWorkspace.didWakeNotification, phase: 4)
        cycle(workspace, NSWorkspace.sessionDidResignActiveNotification,
              NSWorkspace.sessionDidBecomeActiveNotification, phase: 5)
    }

    static func checkCaptureState() {
        let left = CGRect(x: -800, y: 0, width: 800, height: 600)
        let right = CGRect(x: 0, y: 0, width: 1024, height: 768)
        let screens: CoverLock.Screens = [1: left, 2: right]
        var state = CaptureState()
        func observe(_ locked: Bool?, _ windows: [CGRect]?, asleep: Set<UInt32> = [],
                     active: Bool = true, since revision: UInt64? = nil) {
            let token = revision ?? state.revision
            state.observe(locked: locked, active: active, screens: screens, asleep: asleep,
                          windows: windows, since: token)
        }
        func phase(_ display: UInt32 = 1) -> UInt64 { state.word(display) & 0xff }
        precondition(phase() == 5)
        observe(nil, [])
        precondition(phase() == 5)
        observe(false, [])
        let desktop = state.word(1)
        precondition(phase() == 0 && phase(3) == 5)
        let earlier = state.revision
        state.notify(.locked(true))
        observe(false, [], since: earlier)
        observe(false, [])
        precondition(phase() == 2)
        observe(true, [left])
        precondition(phase() == 2 && phase(2) == 2)
        observe(true, [left, right.insetBy(dx: 1, dy: 1)])
        precondition(phase() == 2)
        observe(true, [left, right])
        let locked = state.word(1)
        precondition(phase() == 1 && phase(2) == 1)
        state.notify(.locked(true))
        precondition(state.word(1) == locked)
        state.notify(.locked(false))
        observe(true, [left, right])
        precondition(phase() == 3)
        observe(false, [left])
        precondition(phase() == 3)
        observe(false, nil)
        precondition(phase() == 5)
        observe(false, [])
        precondition(phase() == 0 && state.word(1) != desktop)
        state.checkFlag(true)
        precondition(phase() == 2)
        observe(true, [left, right])
        let beforeNotice = state.word(1)
        state.notify(.locked(true))
        precondition(phase() == 1 && state.word(1) == beforeNotice)
        observe(true, [left, right], asleep: [2])
        precondition(phase(2) == 4)
        observe(true, [left, right])
        let beforeSleep = state.word(1)
        state.notify(.systemSleep(true))
        state.notify(.displaySleep(true))
        state.notify(.systemSleep(false))
        precondition(phase() == 4)
        state.notify(.displaySleep(false))
        precondition(phase() != 1)
        observe(true, [left, right])
        precondition(phase() == 1 && state.word(1) != beforeSleep)
        state.notify(.displaySleep(true))
        observe(true, [left, right])
        precondition(phase() == 4)
        observe(true, [left, right], asleep: [1, 2])
        observe(true, [left, right])
        precondition(phase() == 1)
        state.expire()
        precondition(phase() == 5)
        observe(true, [left, right])
        state.checkFlag(nil)
        precondition(phase() == 5)
        observe(false, [], active: false)
        precondition(phase() == 5)
    }

    static func checkCaptureSamples() {
        for status in [SCFrameStatus.blank, .started, .stopped, .idle, .suspended] {
            precondition(!CaptureState.accepts([.status: status.rawValue, .displayTime: UInt64(2)], after: 1))
        }
        var sample: [SCStreamFrameInfo: Any] = [.dirtyRects: [], .displayTime: UInt64(2)]
        precondition(!CaptureState.accepts(sample, after: 1))
        sample[.status] = SCFrameStatus.complete.rawValue
        precondition(CaptureState.accepts(sample, after: 1))
        precondition(!CaptureState.accepts(sample, after: 2))
        sample[.displayTime] = nil
        precondition(!CaptureState.accepts(sample, after: 1))
    }

    static func checkActiveDisplayList() {
        let frame = CGRect(x: 0, y: 0, width: 800, height: 600)
        var calls = 0
        let screens = CoverLock.activeDisplayBounds(read: { capacity, ids, count in
            calls += 1
            // A size-only query would see one screen, then a second screen arrives.
            guard let ids else { count?.pointee = 1; return .success }
            precondition(capacity == 64)
            ids[0] = 1
            ids[1] = 2
            count?.pointee = 2
            return .success
        }, bounds: { _ in frame })
        precondition(calls == 1 && screens == [1: frame, 2: frame])
        precondition(CoverLock.activeDisplayBounds(read: { capacity, _, count in
            count?.pointee = capacity
            return .success
        }, bounds: { _ in frame }) == nil, "a full buffer could omit displays")
        precondition(CoverLock.activeDisplayBounds(read: { _, _, _ in .failure }) == nil)
        precondition(CoverLock.activeDisplayBounds(read: { _, _, count in
            count?.pointee = 0
            return .success
        }) == [:])
        precondition(CoverLock.activeDisplayBounds(read: { _, _, count in
            count?.pointee = 1
            return .success
        }, bounds: { _ in .zero }) == nil)
    }

    static func checkCoveredDisplays() {
        let windows: [CGDirectDisplayID: CGWindowID] = [1: 10, 2: 20]
        func window(_ id: CGWindowID, _ alpha: Double) -> [String: Any] {
            [kCGWindowNumber as String: id, kCGWindowAlpha as String: alpha]
        }
        let list = [window(10, 0.99), window(20, 0.98), window(30, 1)]
        precondition(ScreenCover.coveredDisplays(windows, in: list, asleep: { _ in false }) == [1])
        precondition(ScreenCover.coveredDisplays(windows, in: list, asleep: { $0 == 2 }) == [1, 2])
        precondition(ScreenCover.coveredDisplays(windows, in: [], asleep: { $0 == 2 }) == [2])
    }

    static func checkScreenMatch() {
        let primary = CGRect(x: 0, y: 0, width: 1440, height: 900)
        let left = CGRect(x: -1280, y: -100, width: 1280, height: 800)
        let leftFrame = CGRect(x: -1280, y: 200, width: 1280, height: 800)
        let active: CoverLock.Screens = [1: primary, 2: left]
        let screens: CoverLock.Screens = [1: primary, 2: leftFrame]
        func match(_ active: CoverLock.Screens, _ appKit: CoverLock.Screens,
                   offline: CGDirectDisplayID? = nil, mirror: CGDirectDisplayID? = nil) -> Bool {
            ScreenCover.screensMatch(active: active, appKit: appKit, primaryHeight: primary.height,
                                     online: { $0 != offline }, mirrored: { $0 == mirror })
        }
        precondition(match(active, screens))
        precondition(!match(active, [1: primary]), "new display missing from AppKit")
        precondition(!match([1: primary], screens, offline: 2), "removed display still in AppKit")
        precondition(!match(active, [1: primary, 3: leftFrame]), "same frame, different display")
        var narrower = leftFrame
        narrower.size.width -= 1
        precondition(!match(active, [1: primary, 2: narrower]))
        precondition(!match(active, [1: primary, 2: leftFrame.offsetBy(dx: 0, dy: 1)]))
        precondition(match([1: primary], screens), "sleeping display is still online")
        precondition(match(active, [1: primary], mirror: 2))
        precondition(match([:], screens), "all displays asleep")
        precondition(match([:], [:]))
        precondition(!match([:], screens, offline: 2))
    }

    static func checkCoverageDuringFade() {
        let main = CGRect(x: 0, y: 0, width: 1440, height: 900)
        let right = CGRect(x: 1440, y: 0, width: 1440, height: 900)
        let both: CoverLock.Screens = [1: main, 2: right]
        func check(_ active: CoverLock.Screens?, drawn: [CGWindowID],
                   offline: CGDirectDisplayID? = nil, asleep: CGDirectDisplayID? = nil,
                   mirror: CGDirectDisplayID? = nil) -> ScreenCover.Coverage {
            let list: [[String: Any]] = drawn.map {
                [kCGWindowNumber as String: $0, kCGWindowAlpha as String: 1.0]
            }
            return ScreenCover.coverage(active: active, primaryHeight: main.height, frames: both,
                                        windows: [1: 10, 2: 20], in: list, online: { $0 != offline },
                                        mirrored: { $0 == mirror }, asleep: { $0 == asleep })
        }

        for drawn: [CGWindowID] in [[10, 20], [10]] {
            let detached = check([1: main], drawn: drawn, offline: 2)
            precondition(detached.state == .ready && detached.displays == [1])
        }
        let offline = check([1: main], drawn: [10], offline: 2, asleep: 2)
        precondition(offline.state == .ready && offline.displays == [1])
        precondition(check(both, drawn: [10]).state == .waiting)
        precondition(check(both, drawn: [10, 20]).state == .ready)
        let attached: CoverLock.Screens = [1: main, 2: right, 3: right.offsetBy(dx: 1440, dy: 0)]
        precondition(check(attached, drawn: [10, 20]).state == .stale)
        precondition(check(attached, drawn: [10]).state == .stale)
        precondition(check([1: main, 2: right.offsetBy(dx: 0, dy: 50)], drawn: [10, 20]).state == .stale)
        var larger = right
        larger.size.width += 100
        let resized = check([1: main, 2: larger], drawn: [10, 20])
        precondition(resized.state == .stale && resized.displays == [1])
        for active in [both, [1: main]] {
            let sleeping = check(active, drawn: [10], asleep: 2)
            precondition(sleeping.state == .ready && sleeping.displays == [1, 2])
        }
        let asleep = check([:], drawn: [], offline: 2, asleep: 1)
        precondition(asleep.state == .ready && asleep.displays == [1])
        let mirrored = check(both, drawn: [10], mirror: 2)
        precondition(mirrored.state == .ready && mirrored.displays == [1])
        precondition(check(nil, drawn: [10, 20]).state != .ready)
    }

    static func checkCoverReply() {
        let frame = CGRect(x: 0, y: 0, width: 1440, height: 900)
        let larger = CGRect(x: 0, y: 0, width: 1600, height: 900)
        func single(_ active: CoverLock.Screens?, drawn: Bool = true) -> ScreenCover.Coverage {
            let panel: [String: Any] = [kCGWindowNumber as String: CGWindowID(10), kCGWindowAlpha as String: 1.0]
            return ScreenCover.coverage(active: active, primaryHeight: frame.height, frames: [1: frame],
                                        windows: [1: 10], in: drawn ? [panel] : [], online: { _ in true },
                                        mirrored: { _ in false }, asleep: { _ in false })
        }
        func check(_ result: ScreenCover.Coverage, panels: [CGDirectDisplayID], ok: Bool, displays: [CGDirectDisplayID]) {
            for blocked in [false, true] {
                let reply = ScreenCover.coverStatus(result, panels: panels, inputBlocked: blocked, imageFailed: false)
                precondition(reply.ok == ok && reply.displays == displays && reply.inputBlocked == blocked)
            }
        }
        check(single(nil), panels: [1], ok: false, displays: [1])
        check(single([1: larger]), panels: [1], ok: false, displays: [1])
        check(single([1: frame], drawn: false), panels: [1], ok: false, displays: [1])
        check((.waiting, []), panels: [2, 1], ok: false, displays: [1, 2])
        check(single([1: frame]), panels: [2, 1], ok: true, displays: [1])
        check((.ready, []), panels: [1], ok: true, displays: [])
        check((.waiting, [2]), panels: [2, 1], ok: false, displays: [2])
        check((.stale, [1]), panels: [2, 1], ok: false, displays: [1])
    }

    static func checkCoverBudget() {
        let start = DispatchTime(uptimeNanoseconds: 10_000_000_000)
        let budget = ScreenCover.Budget(start: start)
        let layout = budget.layout
        precondition(layout == start + .seconds(1))
        // No Accessibility access or an existing tap leaves the full pre-fade time for filters.
        let filters = budget.filters(startingTap: false)
        precondition(filters == layout + .milliseconds(1140))
        let reduced = ScreenCover.Budget(start: start, reduceMotion: true)
        precondition(reduced.filters(startingTap: false) == start + .milliseconds(2300))
        precondition(start + .milliseconds(20 + 500 + 900) < filters)
        let withTap = budget.filters(startingTap: true)
        precondition(withTap == layout + .milliseconds(840))
        precondition(budget.tap(from: layout) == layout + .seconds(1))
        let tap = budget.tap(from: withTap)
        precondition(tap == withTap + .milliseconds(300))
        // Decoding consumed 600 ms of the tap's allowance.
        let decoded = layout + .milliseconds(600)
        precondition(budget.tap(from: decoded) == decoded + .milliseconds(540))
        precondition(budget.tap(from: tap + .milliseconds(1)) == tap)
        // With screens already aligned, listing windows and updating filters each take 600 ms.
        let updated = start + .milliseconds(600 + 600)
        precondition(updated < withTap)
        let afterTap = budget.tap(from: updated)
        precondition(afterTap == updated + .milliseconds(940))
        let fade = afterTap + .milliseconds(160)
        precondition(budget.drawing(from: fade) == fade + .milliseconds(200))
        precondition(budget.drawing(from: fade) == start + .milliseconds(2500))
        precondition(budget.drawing(from: start) == start + .seconds(2))
    }

    static func checkStreamSnapshot() {
        let streams = CoverStreams()
        autoreleasepool {
            let stream = SCStream(filter: SCContentFilter(), configuration: SCStreamConfiguration(),
                                  delegate: nil)
            streams.add(stream, display: 42)
            let active = streams.snapshot()
            precondition(active.count == 1 && active[0].0 === stream && active[0].1 == 42)
        }
        precondition(streams.snapshot().isEmpty)
    }

    static func checkLockDeadline() {
        for available in [false, true] {
            var time = 0.0, locks = 0, sleeps = 0
            CoverLock.retry(isLocked: { false }, request: {
                locks += 1
                return available
            }, sleepDisplay: { sleeps += 1 }, now: { time }, wait: { time += $0 })
            precondition(time >= 9 && time < 9.1 && locks >= 2 && sleeps >= 2)
        }
        var time = 0.0
        CoverLock.retry(isLocked: { time >= 0.3 }, request: { true },
                        sleepDisplay: { fatalError("already locked") },
                        now: { time }, wait: { time += $0 })
        precondition(time < 0.5)
    }

    static func checkLockScreen() {
        let screens = [CGRect(x: 0, y: 0, width: 1440, height: 900),
                       CGRect(x: -1280, y: 0, width: 1280, height: 800)]
        func check(full: @escaping (TimeInterval) -> Bool, unlock: TimeInterval = .infinity,
                   release: TimeInterval?, finish: TimeInterval) {
            var time = 0.0
            var releases: [TimeInterval] = []
            let locked = CoverLock.waitForScreen(
                screens: { [1: screens[0], 2: screens[1]] }, isLocked: { time < unlock },
                loginWindows: {
                    precondition(time < unlock)
                    return full(time) ? screens : [screens[0], screens[1].insetBy(dx: 1, dy: 0)]
                },
                releaseInput: { releases.append(time) },
                now: { time }, wait: { time += $0 })
            if unlock == 0 { precondition(time == 0) }
            precondition(locked == (finish < unlock))
            precondition(time >= finish - 0.001 && time < finish + 0.04 && time <= 5.6)
            if let release {
                precondition(releases.count == 1 && abs(releases[0] - release) < 0.031)
            } else {
                precondition(releases.isEmpty)
            }
        }

        check(full: { $0 >= 1.5 }, release: 1.5, finish: 2.1)
        check(full: { _ in false }, release: nil, finish: 5)
        check(full: { (0.3..<0.6).contains($0) || $0 >= 1.5 }, release: 0.3, finish: 2.1)
        check(full: { $0 >= 4.8 }, release: 4.8, finish: 5.4)
        check(full: { (4.9..<5.3).contains($0) }, release: 4.9, finish: 5.3)
        check(full: { _ in true }, unlock: 0.3, release: 0, finish: 0.3)
        check(full: { _ in false }, unlock: 0.3, release: nil, finish: 0.3)
        check(full: { _ in fatalError("unlocked") }, unlock: 0, release: nil, finish: 0)
    }

    static func checkDisplayChanges() {
        let small = CGRect(x: 0, y: 0, width: 1024, height: 768)
        let large = CGRect(x: 0, y: 0, width: 1920, height: 1080)
        let left = CGRect(x: -1280, y: 0, width: 1280, height: 800)
        typealias Screens = CoverLock.Screens
        func check(_ name: String, from initial: Screens, to changed: Screens,
                   change: TimeInterval = 0.6, windows: @escaping (TimeInterval) -> [CGRect],
                   finish: TimeInterval) {
            var time = 0.0
            var panels = initial
            var releases = 0
            let locked = CoverLock.waitForScreen(
                screens: { time < change ? initial : changed },
                reflow: { screens, _ in panels = screens; return true },
                isLocked: { true },
                loginWindows: {
                    precondition(panels == (time < change ? initial : changed))
                    return windows(time)
                },
                releaseInput: { releases += 1 }, now: { time }, wait: { time += $0 })
            print("Lock screen \(name): removed at \(time) s")
            precondition(locked && panels == changed && releases == 1)
            precondition(time >= finish - 0.001 && time < finish + 0.04 && time <= 5.6)
        }
        check("resize", from: [1: small, 2: left], to: [1: large, 2: left],
              windows: { $0 < 0.3 ? [] : [$0 < 2 ? small : large, left] }, finish: 2.6)
        check("attach", from: [1: small], to: [1: small, 2: left],
              windows: { $0 < 0.3 ? [] : ($0 < 2 ? [small] : [small, left]) }, finish: 2.6)
        check("detach", from: [1: small, 2: left], to: [1: small],
              windows: { _ in [small] }, finish: 1.2)
        check("reset", from: [1: large], to: [1: small], change: 0.45,
              windows: { _ in [large] }, finish: 1.05)
        check("late change", from: [1: small], to: [2: small], change: 4.8,
              windows: { $0 < 4.5 ? [] : [small] }, finish: 5.4)
        check("change during hold", from: [1: small], to: [2: small], change: 5.2,
              windows: { $0 < 4.9 ? [] : [small] }, finish: 5.6)
    }

    static func checkStalledRemoval() {
        let screen = CGRect(x: 0, y: 0, width: 1024, height: 768)
        let resume = DispatchSemaphore(value: 0)
        let returned = DispatchSemaphore(value: 0)
        let start = ProcessInfo.processInfo.systemUptime
        var events: [String] = []
        var release = 0.0
        var removed = 0.0
        CoverLock.remove(
            screens: { [1: screen] }, reflow: { _, _ in true }, isLocked: { true },
            loginWindows: {
                precondition(resume.wait(timeout: .now() + 7) == .success)
                returned.signal()
                return [screen]
            },
            releaseInput: {
                release = ProcessInfo.processInfo.systemUptime - start
                events.append("release")
            },
            fade: { fatalError("unexpected fade on timeout") },
            close: {
                removed = ProcessInfo.processInfo.systemUptime - start
                events.append("close")
            })
        print("Stalled window query: released at \(release) s, removed at \(removed) s")
        precondition(release >= 5 && removed >= release && removed <= 5.3)
        // Let the old lookup report full coverage during a new, still uncovered session.
        var checks = 0
        var secondSamples = 0
        events.append("new cover")
        CoverLock.remove(
            screens: { [1: screen] }, reflow: { _, _ in true },
            isLocked: { checks += 1; return checks <= 3 },
            loginWindows: {
                secondSamples += 1
                if secondSamples == 1 {
                    resume.signal()
                    precondition(returned.wait(timeout: .now() + 1) == .success)
                }
                return []
            },
            releaseInput: { events.append("release again") },
            fade: { events.append("fade") }, close: { events.append("close again") })
        precondition(events == ["release", "close", "new cover", "fade", "release again", "close again"])
    }

    static func checkArtworkSize() {
        let screen = CGSize(width: 1440, height: 900)
        precondition(CoverArtwork.decodeSize(width: 2000, height: 4000, orientation: 1,
                                             screen: screen) == 2880)
        precondition(CoverArtwork.decodeSize(width: 4000, height: 2000, orientation: 6,
                                             screen: screen) == 2880)
        precondition(CoverArtwork.decodeSize(width: 4000, height: 2000, orientation: 1,
                                             screen: screen) == 1800)
        precondition(CoverArtwork.decodeSize(width: 600, height: 800, orientation: 1,
                                             screen: screen) == 800)
    }

    static func checkPassThrough() {
        let outside = CGPoint(x: 20, y: 20)
        let inside = CGPoint(x: -40, y: 20)
        let chord: CGEventFlags = [.maskControl, .maskAlternate, .maskCommand]
        var rules = CoverRules(rects: [CGRect(x: -120, y: 0, width: 120, height: 44)],
                               keys: [CoverShortcut(code: 47, flags: chord.rawValue)])
        func passes(_ type: CGEventType, _ point: CGPoint = .zero, button: Int64 = 0,
                    code: Int64 = 0, flags: CGEventFlags = [], pid: Int64 = 0) -> Bool {
            rules.decide(type, source: pid, ownPID: 12, point: point,
                         button: button, key: code, flags: flags).allow
        }
        precondition(!passes(.leftMouseDown, outside))
        precondition(!passes(.leftMouseDragged, inside))
        precondition(!passes(.leftMouseUp, inside))
        precondition(passes(.leftMouseDown, inside))
        precondition(!passes(.rightMouseUp, outside, button: 1))
        precondition(!passes(.leftMouseUp, outside, pid: 13))
        precondition(!passes(.leftMouseDragged, outside, pid: 13))
        precondition(passes(.leftMouseDragged, outside))
        precondition(passes(.leftMouseUp, outside))
        precondition(!passes(.leftMouseDragged, inside))
        precondition(!passes(.scrollWheel, inside))
        precondition(passes(.mouseMoved, outside))
        precondition(!passes(.flagsChanged, code: 55, flags: .maskCommand))
        precondition(!passes(.keyDown, code: 47, flags: [.maskControl, .maskCommand]))
        precondition(!passes(.keyDown, code: 47, flags: chord.union(.maskShift)))
        precondition(passes(.keyDown, code: 47, flags: chord))
        precondition(!passes(.keyUp, code: 47, pid: 13))
        precondition(passes(.keyUp, code: 47))
        precondition(!passes(.keyUp, code: 47))
        precondition(passes(.keyDown, code: 12, flags: [.maskControl, .maskCommand]))
        precondition(passes(.keyDown, code: 72))
        precondition(passes(.keyDown, pid: 12))
        precondition(passes(.leftMouseDown, outside, pid: 12))
        precondition(!passes(.keyDown, pid: 13))
        precondition(!passes(.leftMouseDown, outside, pid: 13))
        precondition(!passes(.leftMouseUp, outside, pid: 13))
        let remote = rules.decide(.keyDown, source: 12, ownPID: 12)
        precondition(remote.allow && remote.kind == nil)
        precondition(rules.decide(.mouseMoved, source: 13, ownPID: 12).kind == .move)
        precondition(rules.decide(.scrollWheel, source: 13, ownPID: 12).kind == .press)
    }

    static func checkHeldInputs() {
        var rules = CoverRules(rects: [], keys: [])
        rules.heldKeys = [36, 55]
        rules.heldButtons = [0]
        func check(_ type: CGEventType, _ allow: Bool, _ kind: LocalInputKind?,
                   key: Int64 = 0, source: Int64 = 0) {
            let result = rules.decide(type, source: source, ownPID: 12, key: key)
            precondition(result.allow == allow && result.kind == kind)
        }
        check(.keyUp, false, .press, key: 36, source: 13)
        check(.keyDown, false, nil, key: 36)
        check(.keyUp, true, nil, key: 36)
        check(.keyUp, false, .press, key: 36)
        check(.flagsChanged, true, nil, key: 55)
        check(.leftMouseUp, false, .press, source: 13)
        check(.leftMouseDragged, false, nil)
        check(.leftMouseUp, true, nil)
        check(.leftMouseDown, false, .press)
        check(.leftMouseUp, false, .press)
    }

    static func checkGestures() {
        var rules = CoverRules(rects: [], keys: [])
        for raw: UInt32 in [18, 29, 30, 31, 32] {
            precondition(CoverInputTap.eventMask & (1 << raw) != 0)
            let type = CGEventType(rawValue: raw)!
            let local = rules.decide(type, source: 0, ownPID: 12)
            precondition(!local.allow && local.kind == .press)
            let remote = rules.decide(type, source: 12, ownPID: 12)
            precondition(remote.allow && remote.kind == nil)
        }
    }

    static func checkLocalInput() {
        var limiter = LocalInputLimiter()
        precondition(limiter.accept(.move, at: 0))
        precondition(limiter.accept(.press, at: 1))
        precondition(!limiter.accept(.move, at: 999_999_999))
        precondition(!limiter.accept(.press, at: 1_000_000_000))
        precondition(limiter.accept(.move, at: 1_000_000_000))
        precondition(limiter.accept(.press, at: 1_000_000_001))
    }
}

private final class Samples {
    private let lock = NSLock()
    private var green = 0
    private var blue = 0
    private var leaked = false

    func sample(_ buffer: UnsafeMutableRawPointer?, _ w: UInt32, _ h: UInt32) {
        guard let buffer else { fatalError("capture stopped unexpectedly") }
        defer { kettu_rd_macos_pixel_buffer_release(buffer) }
        var data: UnsafePointer<UInt8>?
        var stride = 0
        precondition(kettu_rd_macos_pixel_buffer_lock_bgra(buffer, &data, &stride))
        defer { kettu_rd_macos_pixel_buffer_unlock(buffer) }
        let pixel = data! + (Int(h) / 2) * stride + (Int(w) / 2) * 4
        lock.lock()
        defer { lock.unlock() }
        if pixel[2] > 35 || max(pixel[0], pixel[1]) < 180 { leaked = true }
        if pixel[1] > pixel[0] { green += 1 } else { blue += 1 }
    }

    func check(_ expectGreen: Bool) {
        for _ in 0..<100 {
            lock.lock()
            let received = expectGreen ? green : blue
            precondition(!leaked, "a frame showed the cover or a blank desktop")
            lock.unlock()
            if received >= 3 { return }
            Thread.sleep(forTimeInterval: 0.02)
        }
        fatalError("the captured desktop stopped updating")
    }

    func reset() {
        lock.lock()
        precondition(!leaked, "unexpected cover pixels")
        green = 0
        blue = 0
        lock.unlock()
    }
}

private extension CoverTests {
    static func image(_ color: NSColor) -> URL {
        let url = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let data = DispatchQueue.main.sync {
            NSImage(size: NSSize(width: 64, height: 64), flipped: false) { rect in
                color.setFill()
                rect.fill()
                return true
            }.tiffRepresentation!
        }
        try! data.write(to: url)
        return url
    }

    /// What WindowServer shows, which AppKit can be ahead of.
    static func coverWindowsOnScreen() -> [[String: Any]] {
        let list = CGWindowListCopyWindowInfo(.optionOnScreenOnly, kCGNullWindowID) as? [[String: Any]] ?? []
        let level = Int(CGWindowLevelForKey(.screenSaverWindow))
        return list.filter {
            $0[kCGWindowOwnerPID as String] as? pid_t == getpid()
                && $0[kCGWindowLayer as String] as? Int == level
                && ($0[kCGWindowAlpha as String] as? Double ?? 0) >= 0.99
        }
    }

    static func coversOnScreen() -> Int {
        coverWindowsOnScreen().count
    }

    static func checkIdleResize() throws {
        enum Failure: Error { case changeMode, waitForMode, activeDisplays, firstCover }
        let main = CGMainDisplayID()
        guard let original = CGDisplayCopyDisplayMode(main) else { throw Failure.activeDisplays }
        let options = [kCGDisplayShowDuplicateLowResolutionModes: true] as CFDictionary
        let modes = CGDisplayCopyAllDisplayModes(main, options) as? [CGDisplayMode] ?? []
        guard let other = modes.first(where: {
            $0.isUsableForDesktopGUI() && ($0.width != original.width || $0.height != original.height)
        }) else {
            print("::warning::SKIP idle display resize (no other desktop resolution)")
            return
        }

        // Prime AppKit's screen cache while the helper is still idle.
        _ = DispatchQueue.main.sync { NSScreen.screens.map(\.frame) }
        var restored = false
        defer { if !restored { _ = CGDisplaySetDisplayMode(main, original, nil) } }
        for mode in [other, original] {
            guard CGDisplaySetDisplayMode(main, mode, nil) == .success else { throw Failure.changeMode }
            let size = CGSize(width: mode.width, height: mode.height)
            let end = DispatchTime.now() + .seconds(6)
            while CGDisplayBounds(main).size != size && DispatchTime.now() < end {
                Thread.sleep(forTimeInterval: 0.01)
            }
            guard CGDisplayBounds(main).size == size else { throw Failure.waitForMode }
            restored = mode === original
            Thread.sleep(forTimeInterval: 1)

            let result = ScreenCover.shared.apply(CoverSettings())
            // Sample immediately, before a queued screen notification can repair a stale layout.
            let windows = coverWindowsOnScreen()
            defer { _ = ScreenCover.shared.apply(nil) }
            let frames = windows.compactMap { window -> CGRect? in
                guard let bounds = window[kCGWindowBounds as String] as? [String: Any] else { return nil }
                return CGRect(dictionaryRepresentation: bounds as CFDictionary)
            }
            let capacity: UInt32 = 64
            var ids = [CGDirectDisplayID](repeating: 0, count: Int(capacity))
            var count: UInt32 = 0
            guard CGGetActiveDisplayList(capacity, &ids, &count) == .success, count > 0, count < capacity else {
                throw Failure.activeDisplays
            }
            let active = ids.prefix(Int(count)).filter { CGDisplayMirrorsDisplay($0) == kCGNullDirectDisplay }
            print("First cover after idle resize: \(result), panels \(frames), displays \(active.map(CGDisplayBounds))")
            guard result.ok, active.contains(main), active.allSatisfy({
                result.displays.contains($0) && frames.contains(CGDisplayBounds($0))
            }) else { throw Failure.firstCover }
        }
    }

    static func checkWindows() {
        let cover = ScreenCover.shared
        let black = cover.apply(CoverSettings(image: "/missing-cover-test"))
        precondition(coversOnScreen() == black.displays.count, "the cover was reported before it was drawn")
        precondition(black.ok && black.imageFailed && !black.displays.isEmpty)
        DispatchQueue.main.sync {
            let panels = NSApp.windows.compactMap { $0 as? CoverPanel }.filter(\.isVisible)
            precondition(panels.count == NSScreen.screens.count)
            for panel in panels {
                precondition(panel.frame == panel.screen?.frame && panel.alphaValue == 1)
                precondition(!panel.isOpaque && !panel.canBecomeKey)
                precondition(panel.level.rawValue == Int(CGWindowLevelForKey(.screenSaverWindow)))
                precondition(panel.level.rawValue > Int(CGWindowLevelForKey(.mainMenuWindow)))
                precondition(panel.level.rawValue > Int(CGWindowLevelForKey(.dockWindow)))
                precondition(panel.ignoresMouseEvents == black.inputBlocked)
            }
        }
        print("Verified preview, display bounds, menu and Dock levels and fallback click policy")
        precondition(cover.apply(nil).ok)
        guard CGPreflightScreenCaptureAccess() else {
            print("::warning::SKIP live capture, fades and restart (no Screen Recording access)")
            return
        }
        let red = image(.red)
        let white = image(.white)
        defer {
            try? FileManager.default.removeItem(at: red)
            try? FileManager.default.removeItem(at: white)
        }
        let scene = DispatchQueue.main.sync { () -> (NSPanel, Timer) in
            let screen = NSScreen.screens[0]
            let window = NSPanel(contentRect: screen.frame, styleMask: [.borderless, .nonactivatingPanel],
                                 backing: .buffered, defer: false)
            window.level = NSWindow.Level(rawValue: Int(CGWindowLevelForKey(.screenSaverWindow)) - 1)
            window.hidesOnDeactivate = false
            window.backgroundColor = .green
            window.orderFrontRegardless()
            var pulse = false
            let timer = Timer.scheduledTimer(withTimeInterval: 1.0 / 30, repeats: true) { _ in
                pulse.toggle()
                let shade: CGFloat = pulse ? 1.0 : 0.85
                let green = window.backgroundColor!.usingColorSpace(.sRGB)!.greenComponent > 0.5
                window.backgroundColor = NSColor(srgbRed: 0, green: green ? shade : 0,
                                                 blue: green ? 0 : shade, alpha: 1)
                window.displayIfNeeded()
            }
            return (window, timer)
        }
        defer { DispatchQueue.main.sync { scene.1.invalidate(); scene.0.orderOut(nil) } }
        Thread.sleep(forTimeInterval: 0.2)
        let samples = Samples()
        func capture() -> UnsafeMutableRawPointer {
            let display = CGMainDisplayID()
            let handle = kettu_rd_macos_capture_create(display, 640, 400, 60, false, {
                context, buffer, w, h, _, _, _, _ in
                Unmanaged<Samples>.fromOpaque(context!).takeUnretainedValue().sample(buffer, w, h)
            }, Unmanaged.passUnretained(samples).toOpaque(), CaptureMonitor.shared.verify(display))
            guard let handle else { fatalError("could not start a permitted stream") }
            return handle
        }
        // The app reads the state every 50 ms. Without a reader it expires between sparse frames.
        let reader = DispatchSource.makeTimerSource(queue: .global(qos: .userInitiated))
        reader.schedule(deadline: .now(), repeating: .milliseconds(50))
        reader.setEventHandler { _ = CaptureMonitor.shared.word(CGMainDisplayID()) }
        reader.resume()
        defer { reader.cancel() }
        var handle = capture()
        samples.check(true)
        let first = cover.apply(CoverSettings(image: red.path))
        precondition(first.ok && !first.imageFailed)
        // Occlusion changes are AppKit events, which are only handled while a cover is up.
        func visible() -> Bool {
            DispatchQueue.main.sync { scene.0.occlusionState.contains(.visible) }
        }
        let limit = DispatchTime.now() + .seconds(5)
        while !visible() && DispatchTime.now() < limit { Thread.sleep(forTimeInterval: 0.02) }
        precondition(visible(), "the cover hid the desktop from its apps")
        DispatchQueue.main.sync { scene.0.backgroundColor = .blue }
        samples.check(false)
        samples.reset()
        let monitor = DispatchQueue.main.sync {
            Timer.scheduledTimer(withTimeInterval: 1.0 / 120, repeats: true) { _ in
                let panels = NSApp.windows.compactMap { $0 as? CoverPanel }
                precondition(panels.count == first.displays.count)
                for panel in panels {
                    precondition(panel.isVisible && panel.alphaValue == 1)
                    let layers = panel.contentView!.subviews.compactMap { $0 as? CoverView }
                    precondition(layers.contains { $0.alphaValue == 1 && $0.image != nil },
                                 "image replacement exposed the desktop")
                }
            }
        }
        let second = cover.apply(CoverSettings(image: white.path))
        DispatchQueue.main.sync { monitor.invalidate() }
        precondition(second.ok && !second.imageFailed)
        samples.check(false)
        kettu_rd_macos_capture_destroy(handle)
        samples.reset()
        handle = capture()
        samples.check(false)
        samples.reset()
        precondition(cover.apply(nil).ok)
        DispatchQueue.main.sync { scene.0.backgroundColor = .green }
        samples.check(true)
        kettu_rd_macos_capture_destroy(handle)
        samples.reset()
        print("Verified live capture, updates under cover, image replacement, restart and removal")
    }

    static func postPair() {
        for down in [true, false] {
            CGEvent(keyboardEventSource: nil, virtualKey: 111, keyDown: down)?.post(tap: .cghidEventTap)
            let bounds = CGDisplayBounds(CGMainDisplayID())
            CGEvent(mouseEventSource: nil, mouseType: down ? .leftMouseDown : .leftMouseUp,
                    mouseCursorPosition: CGPoint(x: bounds.midX, y: bounds.midY),
                    mouseButton: .left)?.post(tap: .cghidEventTap)
        }
    }

    static func checkInputChild() {
        let status = ScreenCover.shared.apply(CoverSettings())
        precondition(status.ok)
        FileHandle.standardOutput.write(Data([status.inputBlocked ? 1 : 0]))
        if FileHandle.standardInput.readData(ofLength: 1).isEmpty { return }
        postPair()
        _ = FileHandle.standardInput.readData(ofLength: 1)
    }

    static func checkInput() {
        guard AXIsProcessTrusted() else {
            print("::warning::SKIP live event blocking and SIGKILL recovery (no Accessibility access)")
            return
        }
        let seen = InputWitness()
        guard let port = CGEvent.tapCreate(
            tap: .cgSessionEventTap, place: .tailAppendEventTap, options: .listenOnly,
            eventsOfInterest: (1 << CGEventType.keyDown.rawValue) | (1 << CGEventType.leftMouseDown.rawValue),
            callback: { _, type, event, context in
                Unmanaged<InputWitness>.fromOpaque(context!).takeUnretainedValue().record(type, event)
                return Unmanaged.passUnretained(event)
            }, userInfo: Unmanaged.passUnretained(seen).toOpaque()
        ) else {
            print("::warning::SKIP live input observation (no Input Monitoring access)")
            return
        }
        let source = CFMachPortCreateRunLoopSource(nil, port, 0)
        CFRunLoopAddSource(CFRunLoopGetMain(), source, .commonModes)
        defer {
            CFMachPortInvalidate(port)
            withExtendedLifetime(seen) {}
        }
        let child = Process()
        child.executableURL = Bundle.main.executableURL!
        child.arguments = ["--input-child"]
        let input = Pipe()
        let output = Pipe()
        child.standardInput = input
        child.standardOutput = output
        try! child.run()
        defer { if child.isRunning { kill(child.processIdentifier, SIGKILL) } }
        precondition(output.fileHandleForReading.readData(ofLength: 1) == Data([1]),
                     "the child did not install an input tap")
        let bounds = CGDisplayBounds(CGMainDisplayID())
        let center = CGPoint(x: bounds.midX, y: bounds.midY)
        CGEvent(mouseEventSource: nil, mouseType: .mouseMoved, mouseCursorPosition: center,
                mouseButton: .left)?.post(tap: .cghidEventTap)
        Thread.sleep(forTimeInterval: 0.1)
        guard let moved = CGEvent(source: nil)?.location else { fatalError("missing pointer") }
        precondition(abs(center.x - moved.x) <= 1 && abs(center.y - moved.y) <= 1)
        postPair()
        Thread.sleep(forTimeInterval: 0.25)
        precondition(CGEvent(source: nil)?.location == moved, "pointer jumped after blocked input")
        precondition(seen.events(getpid()).isEmpty, "external input reached the desktop")
        input.fileHandleForWriting.write(Data([1]))
        Thread.sleep(forTimeInterval: 0.35)
        precondition(seen.events(child.processIdentifier).count == 2, "viewer input was blocked")
        kill(child.processIdentifier, SIGKILL)
        child.waitUntilExit()
        postPair()
        Thread.sleep(forTimeInterval: 0.35)
        precondition(seen.events(getpid()).count == 2, "input did not recover after SIGKILL")
        print("Verified event sources, blocking and SIGKILL recovery")
    }

    // Keep the regular application's launch and activation out of the other live tests.
    static func checkFocus() {
        let parent = Process()
        parent.executableURL = Bundle.main.executableURL!
        parent.arguments = ["--focus-parent"]
        try! parent.run()
        let end = DispatchTime.now() + .seconds(19)
        while parent.isRunning && DispatchTime.now() < end { Thread.sleep(forTimeInterval: 0.01) }
        if parent.isRunning {
            kill(parent.processIdentifier, SIGKILL)
            fatalError("focus check timed out")
        }
        precondition(parent.terminationReason == .exit && parent.terminationStatus == 0)
    }

    enum FocusError: Error { case activation, lostFocus, timeout, childFailed }

    @MainActor
    static func checkFocusWindow(other: Bool) throws {
        let end = DispatchTime.now() + .seconds(17)
        let app = NSApplication.shared
        app.setActivationPolicy(.regular)
        app.finishLaunching()
        let window = NSWindow(contentRect: NSRect(x: 80, y: 80, width: 240, height: 80),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        defer { window.close() }
        let field = NSTextField(frame: NSRect(x: 10, y: 24, width: 220, height: 24))
        window.contentView?.addSubview(field)
        window.makeKeyAndOrderFront(nil)
        window.makeFirstResponder(field)
        app.activate(ignoringOtherApps: true)

        func pump() {
            if let event = app.nextEvent(matching: .any, until: Date(timeIntervalSinceNow: 0.01),
                                         inMode: .default, dequeue: true) {
                app.sendEvent(event)
            }
            app.updateWindows()
        }
        func focused() -> Bool {
            guard let editor = field.currentEditor() else { return false }
            return NSWorkspace.shared.frontmostApplication?.processIdentifier == getpid()
                && window.isKeyWindow && window.firstResponder === editor && editor.selectedRange.length == 0
        }
        let ready = DispatchTime.now() + .seconds(3)
        while !focused() && DispatchTime.now() < ready { pump() }
        guard focused() else { throw FocusError.activation }

        func watch(_ reply: FileHandle?, running: () -> Bool) throws {
            var acknowledged = false
            repeat {
                pump()
                guard focused() else { throw FocusError.lostFocus }
                guard DispatchTime.now() < end else { throw FocusError.timeout }
                if let reply, !acknowledged && field.currentEditor()?.string == "a" {
                    reply.write(Data([1]))
                    acknowledged = true
                }
            } while running()
        }
        if other {
            let helper = pid_t(CommandLine.arguments.last!)!
            FileHandle.standardOutput.write(Data([0]))
            try watch(.standardOutput) { kill(helper, 0) == 0 }
            return
        }

        for mode in ["--type", "--no-tap", "--switch"] {
            let child = Process()
            child.executableURL = Bundle.main.executableURL!
            child.arguments = ["--focus-child", mode]
            let input = Pipe()
            child.standardInput = input
            let ready = Pipe()
            if mode == "--switch" { child.standardOutput = ready }
            try child.run()
            defer { if child.isRunning { kill(child.processIdentifier, SIGKILL) } }
            if mode == "--switch" {
                // Start a separate editor only after the helper has initialized under this app.
                let signal = ready.fileHandleForReading
                var fd = pollfd(fd: signal.fileDescriptor, events: Int16(POLLIN), revents: 0)
                try watch(nil) { poll(&fd, 1, 0) <= 0 }
                guard signal.readData(ofLength: 1) == Data([0]) else { throw FocusError.childFailed }
                let editor = Process()
                editor.executableURL = Bundle.main.executableURL!
                editor.arguments = ["--focus-other", String(child.processIdentifier)]
                editor.standardOutput = input
                try editor.run()
                defer { if editor.isRunning { kill(editor.processIdentifier, SIGKILL) } }
                while child.isRunning || editor.isRunning {
                    pump()
                    guard DispatchTime.now() < end else { throw FocusError.timeout }
                }
                guard editor.terminationReason == .exit && editor.terminationStatus == 0
                else { throw FocusError.childFailed }
            } else {
                try watch(mode == "--type" ? input.fileHandleForWriting : nil) { child.isRunning }
            }
            guard child.terminationReason == .exit && child.terminationStatus == 0 else {
                throw FocusError.childFailed
            }
        }
        print("Verified keyboard focus across cover changes in the parent and after switching apps")
    }

    static let pressed = DispatchSemaphore(value: 0)

    static func checkFocusChild() {
        let fallback = CommandLine.arguments.contains("--no-tap")
        let cover = fallback ? ScreenCover(isTrusted: { false }) : ScreenCover.shared
        let red = image(.red)
        let blue = image(.blue)
        defer {
            try? FileManager.default.removeItem(at: red)
            try? FileManager.default.removeItem(at: blue)
        }
        func apply(_ image: URL?) {
            alarm(4)
            let status = cover.apply(image.map { CoverSettings(image: $0.path) }) { line in
                let data = Data(bytes: line, count: strlen(line))
                if let message = try? JSONSerialization.jsonObject(with: data) as? [String: String],
                   message["type"] == "rd.localInput", message["kind"] == "press" {
                    CoverTests.pressed.signal()
                }
            }
            precondition(status.ok && !status.imageFailed && (!fallback || !status.inputBlocked))
            precondition(status.displays.isEmpty == (image == nil))
            let end = DispatchTime.now() + .seconds(1)
            while coversOnScreen() != status.displays.count && DispatchTime.now() < end {
                Thread.sleep(forTimeInterval: 0.01)
            }
            precondition(coversOnScreen() == status.displays.count)
            alarm(4)
        }

        let canPost = CGPreflightPostEventAccess()
        if CommandLine.arguments.contains("--switch") {
            // The second editor permits the first cover only once it owns keyboard focus.
            alarm(4)
            FileHandle.standardOutput.write(Data([0]))
            precondition(FileHandle.standardInput.readData(ofLength: 1) == Data([0]), "missing switch")
        }
        apply(red)
        // Activation can follow the first frame by several event-loop iterations.
        Thread.sleep(forTimeInterval: 0.35)
        if !canPost {
            let warning = "::warning::SKIP live typing and panel input (no event posting access)\n"
            FileHandle.standardError.write(Data(warning.utf8))
        } else if fallback {
            checkPanelPresses()
        } else {
            // Send from the helper just like viewer input. Keep the cover up until the edit arrives.
            var letter = "a".utf16.first!
            for down in [true, false] {
                let key = CGEvent(keyboardEventSource: nil, virtualKey: 0, keyDown: down)!
                key.flags = []
                key.keyboardSetUnicodeString(stringLength: 1, unicodeString: &letter)
                key.post(tap: .cghidEventTap)
            }
            precondition(FileHandle.standardInput.readData(ofLength: 1) == Data([1]), "missing edit")
        }
        apply(blue)
        apply(nil)
        apply(red)
        if fallback && canPost {
            CGEvent(scrollWheelEvent2Source: nil, units: .line, wheelCount: 1,
                    wheel1: 3, wheel2: 0, wheel3: 0)!.post(tap: .cghidEventTap)
            precondition(pressed.wait(timeout: .now() + 1) == .success, "missing panel scroll")
        }
        apply(nil)
    }

    static func checkPanelPresses() {
        let bounds = CGDisplayBounds(CGMainDisplayID())
        func post(_ type: CGEventType, offset: CGFloat = 0) {
            CGEvent(mouseEventSource: nil, mouseType: type,
                    mouseCursorPosition: CGPoint(x: bounds.midX + offset, y: bounds.midY),
                    mouseButton: .left)!.post(tap: .cghidEventTap)
        }
        post(.leftMouseDown)
        let clicked = pressed.wait(timeout: .now() + 1)
        // CoverActivity throttles consecutive presses for one second.
        Thread.sleep(forTimeInterval: 1.05)
        post(.leftMouseDragged, offset: 20)
        let dragged = pressed.wait(timeout: .now() + 1)
        post(.leftMouseUp, offset: 20)
        precondition(clicked == .success, "missing panel click")
        precondition(dragged == .success, "missing panel drag")
    }

    // Last, because a successful lock takes away the runner's interactive desktop.
    static func checkShutdown() {
        let child = Process()
        let bin = ProcessInfo.processInfo.environment["KETTU_RD_BIN"]!
        child.executableURL = URL(fileURLWithPath: bin)
        let input = Pipe()
        let output = Pipe()
        child.standardInput = input
        child.standardOutput = output
        try! child.run()
        defer { if child.isRunning { kill(child.processIdentifier, SIGKILL) } }
        let command = #"{"type":"rd.cover","id":1,"on":true,"lockIfHostGone":true}"#
        input.fileHandleForWriting.write(Data((command + "\n").utf8))
        var line = Data()
        while line.last != 10 {
            let byte = output.fileHandleForReading.readData(ofLength: 1)
            precondition(!byte.isEmpty, "missing cover result")
            line.append(byte)
        }
        let result = try! JSONSerialization.jsonObject(with: line) as! [String: Any]
        precondition(result["type"] as? String == "rd.cover.result" && result["ok"] as? Bool == true)
        let displays = result["displays"] as! [CGDirectDisplayID]
        let witness = ShutdownWitness(pid: child.processIdentifier, screens: displays.map(CGDisplayBounds))
        witness.start()
        let start = DispatchTime.now()
        child.terminate()
        while child.isRunning && DispatchTime.now() < start + .milliseconds(12000) {
            Thread.sleep(forTimeInterval: 0.02)
        }
        if child.isRunning {
            kill(child.processIdentifier, SIGKILL)
            fatalError("covered helper did not exit within its shutdown budget")
        }
        child.waitUntilExit()
        precondition(child.terminationReason == .exit && child.terminationStatus == 0)
        let locked = CoverLock.isLocked()
        witness.finish(locked: locked)
        if locked {
            print("Verified lock after SIGTERM")
        } else {
            print("::warning::Lock not confirmed by IOConsoleLocked on this runner, verify on a physical Mac")
        }
    }
}

// Observe both windows in the same snapshot, independently of the helper's lock decision.
private final class ShutdownWitness {
    private let queue = DispatchQueue(label: "test.shutdown-windows")
    private let ready = DispatchSemaphore(value: 0)
    private let done = DispatchSemaphore(value: 0)
    private let pid: pid_t
    private let screens: [CGRect]
    private var lockedAt: TimeInterval?
    private var firstFull: TimeInterval?
    private var lastCover: TimeInterval?
    private var firstAbsent: TimeInterval?

    init(pid: pid_t, screens: [CGRect]) {
        self.pid = pid
        self.screens = screens
        precondition(!screens.isEmpty)
    }

    func start() {
        queue.async { [self] in
            sample()
            precondition(lastCover != nil, "missing cover before SIGTERM")
            ready.signal()
            while done.wait(timeout: .now() + .milliseconds(10)) == .timedOut {
                autoreleasepool { sample() }
            }
        }
        ready.wait()
    }

    private func sample() {
        let time = ProcessInfo.processInfo.systemUptime
        if lockedAt == nil && CoverLock.isLocked() { lockedAt = time }
        guard let list = CGWindowListCopyWindowInfo(.optionOnScreenOnly, kCGNullWindowID)
                as? [[String: Any]] else { return }
        let level = Int(CGWindowLevelForKey(.screenSaverWindow))
        var panelCount = 0
        var login: [CGRect] = []
        for window in list {
            guard let layer = window[kCGWindowLayer as String] as? Int, layer >= level,
                  let owner = window[kCGWindowOwnerPID as String] as? pid_t,
                  let alpha = window[kCGWindowAlpha as String] as? Double, alpha >= 0.99 else { continue }
            if owner == pid && layer == level {
                // The lock animation scales the panels along with the desktop.
                panelCount += 1
            } else if layer > level,
                      NSRunningApplication(processIdentifier: owner)?.bundleIdentifier == "com.apple.loginwindow",
                      let bounds = window[kCGWindowBounds as String] as? [String: Any],
                      let rect = CGRect(dictionaryRepresentation: bounds as CFDictionary) {
                login.append(rect)
            }
        }
        if panelCount == screens.count {
            lastCover = time
        } else if firstAbsent == nil {
            firstAbsent = time
        }
        if firstFull == nil && screens.allSatisfy({ screen in login.contains { $0.contains(screen) } }) {
            firstFull = time
        }
    }

    func finish(locked: Bool) {
        done.signal()
        queue.sync {
            guard locked else { return }
            // Even if the helper exited early, measure when the lock screen finally appeared.
            let end = ProcessInfo.processInfo.systemUptime + 5
            sample()
            while firstFull == nil && ProcessInfo.processInfo.systemUptime < end {
                Thread.sleep(forTimeInterval: 0.01)
                sample()
            }
            let origin = lockedAt!
            func ms(_ time: TimeInterval?) -> String {
                time.map { String(Int((($0 - origin) * 1000).rounded())) } ?? "missing"
            }
            let timing = "ms from lock: login full \(ms(firstFull)), cover last \(ms(lastCover)), first absent \(ms(firstAbsent))"
            FileHandle.standardError.write(Data((timing + "\n").utf8))
            // A busy runner can take half a second between two samples.
            guard let firstFull, let lastCover, let firstAbsent,
                  lastCover >= firstFull, firstAbsent >= firstFull + 0.4, firstAbsent > lastCover else {
                fatalError("cover did not stay through the lock animation: " + timing)
            }
        }
    }
}

private final class InputWitness {
    private let lock = NSLock()
    private var eventsByPID: [Int64: Set<UInt32>] = [:]

    func record(_ type: CGEventType, _ event: CGEvent) {
        lock.lock()
        eventsByPID[event.getIntegerValueField(.eventSourceUnixProcessID), default: []].insert(type.rawValue)
        lock.unlock()
    }

    func events(_ pid: pid_t) -> Set<UInt32> {
        lock.lock()
        defer { lock.unlock() }
        return eventsByPID[Int64(pid)] ?? []
    }
}
