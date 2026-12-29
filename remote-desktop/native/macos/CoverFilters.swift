import Foundation
import ScreenCaptureKit

/// Accessed only under the filter lock. Streams own their registration lifetime.
final class CoverStreams {
    private let entries = NSMapTable<SCStream, NSNumber>.weakToStrongObjects()

    func add(_ stream: SCStream, display: CGDirectDisplayID) {
        entries.setObject(NSNumber(value: display), forKey: stream)
    }

    func remove(_ stream: SCStream) {
        entries.removeObject(forKey: stream)
    }

    func snapshot() -> [(SCStream, CGDirectDisplayID)] {
        // SCStream cannot be copied as a dictionary key. Retain it for the entire update.
        var active: [(SCStream, CGDirectDisplayID)] = []
        let keys = entries.keyEnumerator()
        while let stream = keys.nextObject() as? SCStream {
            if let id = entries.object(forKey: stream) {
                active.append((stream, id.uint32Value))
            }
        }
        return active
    }
}

/// Registration and the snapshot for a filter change share a lock. A racing stream either
/// participates in that change or starts with the new exclusions, even on a capture retry.
final class CoverFilters {
    static let shared = CoverFilters()
    private let lock = NSLock()
    private let streams = CoverStreams()
    private var excluded = Set<CGWindowID>()
    private let updates = DispatchGroup()

    func makeStream(content: SCShareableContent, display: SCDisplay,
                    config: SCStreamConfiguration, delegate: SCStreamDelegate) -> SCStream? {
        lock.lock()
        defer { lock.unlock() }
        let windows = content.windows.filter { excluded.contains($0.windowID) }
        guard windows.count == excluded.count else { return nil }
        let filter = SCContentFilter(display: display, excludingWindows: windows)
        let stream = SCStream(filter: filter, configuration: config, delegate: delegate)
        streams.add(stream, display: display.displayID)
        return stream
    }

    func remove(_ stream: SCStream) {
        lock.lock()
        streams.remove(stream)
        lock.unlock()
    }

    /// Removing a hidden panel needs no round trip. A timed-out reflow must leave
    /// cleanup to close(), which may already have moved on to the next cover.
    func discard(_ windows: Set<CGWindowID>, until deadline: DispatchTime = .distantFuture) {
        lock.lock()
        if DispatchTime.now() < deadline { excluded.subtract(windows) }
        lock.unlock()
    }

    func prepare(_ ids: Set<CGWindowID>, until deadline: DispatchTime = .distantFuture) -> Bool {
        lock.lock()
        guard DispatchTime.now() < deadline else { lock.unlock(); return false }
        let added = ids.subtracting(excluded)
        if added.isEmpty { lock.unlock(); return true }
        // A late completion of a timed-out update must never undo a newer filter.
        guard updates.wait(timeout: .now()) == .success else { lock.unlock(); return false }
        excluded = ids
        let active = streams.snapshot()
        lock.unlock()
        if active.isEmpty { return true }

        guard let content = shareableContent(including: ids, until: deadline) else {
            discard(added, until: deadline)
            return false
        }
        let windows = content.windows.filter { ids.contains($0.windowID) }
        let result = UpdateResult()
        for (stream, id) in active {
            guard let display = content.displays.first(where: { $0.displayID == id }) else {
                result.fail()
                continue
            }
            // Check the deadline under the same lock as prepare: a late lookup
            // cannot submit a filter after the next cover has started.
            lock.lock()
            guard DispatchTime.now() < deadline else { lock.unlock(); return false }
            updates.enter()
            lock.unlock()
            stream.updateContentFilter(SCContentFilter(display: display, excludingWindows: windows)) {
                [updates] error in
                if error != nil { result.fail() }
                updates.leave()
            }
        }
        guard updates.wait(timeout: min(deadline, .now() + .seconds(2))) == .success, result.ok else {
            discard(added, until: deadline)
            return false
        }
        return true
    }

    private final class UpdateResult {
        private let lock = NSLock()
        private var success = true
        func fail() { lock.lock(); success = false; lock.unlock() }
        var ok: Bool { lock.lock(); defer { lock.unlock() }; return success }
    }

    private func shareableContent(including ids: Set<CGWindowID>,
                                  until deadline: DispatchTime) -> SCShareableContent? {
        let end = min(deadline, DispatchTime.now() + .seconds(1))
        repeat {
            let done = DispatchSemaphore(value: 0)
            var snapshot: SCShareableContent?
            SCShareableContent.getExcludingDesktopWindows(false, onScreenWindowsOnly: false) { content, _ in
                snapshot = content
                done.signal()
            }
            guard done.wait(timeout: end) == .success else { return nil }
            if let snapshot, ids.isSubset(of: snapshot.windows.map(\.windowID)) { return snapshot }
            Thread.sleep(forTimeInterval: 0.02)
        } while DispatchTime.now() < end
        return nil
    }
}
