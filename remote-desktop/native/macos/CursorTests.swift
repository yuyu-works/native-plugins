// Run with KettuRDBridge.swift as a standalone executable. No window or input is needed.
import AppKit

@main
struct CursorTests {
    static func main() {
        kettu_rd_macos_init_main_thread()
        var failures = 0
        func check(_ condition: Bool, _ message: String) {
            if !condition {
                print("FAIL: \(message)")
                failures += 1
            }
        }

        var cases: [(NSCursor, UInt8)] = [
            (.arrow, 0), (.iBeam, 1), (.iBeamCursorForVerticalLayout, 1),
            (.pointingHand, 2), (.crosshair, 3),
            (.resizeLeft, 4), (.resizeRight, 4), (.resizeLeftRight, 4),
            (.resizeUp, 5), (.resizeDown, 5), (.resizeUpDown, 5)
        ]
        if #available(macOS 15, *) {
            cases += [(.columnResize, 4), (.columnResize(directions: .left), 4),
                      (.columnResize(directions: .right), 4), (.rowResize, 5),
                      (.rowResize(directions: .up), 5), (.rowResize(directions: .down), 5)]
            for direction: NSCursor.FrameResizeDirection.Set in [.inward, .outward, [.inward, .outward]] {
                for edge: NSCursor.FrameResizePosition in [.left, .right, .top, .bottom] {
                    let shape: UInt8 = edge == .left || edge == .right ? 4 : 5
                    cases.append((.frameResize(position: edge, directions: direction), shape))
                }
            }
        }

        let matcher = CursorMatcher()
        for (index, entry) in cases.enumerated() {
            let (original, shape) = entry
            let image = original.image
            let copy = NSCursor(image: image, hotSpot: original.hotSpot)
            check(copy !== original && matcher.read(copy).standard == shape,
                  "copy \(index) should match shape \(shape)")
            let blank = NSImage(size: original.image.size, flipped: false) { _ in true }
            check(matcher.read(NSCursor(image: blank, hotSpot: original.hotSpot)).standard == nil,
                  "different pixels matched shape \(shape)")
            let offset = NSPoint(x: original.hotSpot.x + 1, y: original.hotSpot.y)
            check(matcher.read(NSCursor(image: original.image, hotSpot: offset)).standard == nil,
                  "different hotspot matched shape \(shape)")
        }
        var customCases: [(NSCursor, UInt8)] = [(.openHand, 2), (.closedHand, 2), (.operationNotAllowed, 0)]
        if #available(macOS 15, *) {
            customCases += [(.zoomIn, 0), (.zoomOut, 0),
                            (.frameResize(position: .topLeft, directions: [.inward, .outward]), 4)]
        }
        for (cursor, fallback) in customCases {
            let result = matcher.read(cursor)
            check(result.standard == nil && result.shape == fallback, "custom shape fallback")
            var sizes: [Int] = []
            result.offerImage { w, h, x, y, png in
                guard let rep = NSBitmapImageRep(data: png) else { return false }
                check(x < w && y < h, "hotspot out of bounds")
                check(Int(w) == Int(cursor.image.size.width.rounded()), "width is in points")
                sizes.append(rep.pixelsWide / Int(w))
                return sizes.count == 2
            }
            check(sizes == [2, 1], "retry at 1x if the 2x PNG does not fit")
        }
        matcher.read(.iBeam).offerImage { _, _, _, _, _ in
            check(false, "standard cursor must not offer an image")
            return false
        }
        var draws = 0
        let drawing = NSImage(size: NSSize(width: 12, height: 15), flipped: false) { rect in
            draws += 1
            NSColor.red.setFill()
            rect.fill()
            return true
        }
        drawing.cacheMode = .never
        let custom = NSCursor(image: drawing, hotSpot: .zero)
        _ = matcher.read(custom)
        let revision = matcher.revision
        let initial = draws
        for _ in 0..<100 { _ = matcher.read(custom) }
        check(initial > 0 && draws == initial, "an unchanged cursor was rasterized again")
        check(matcher.revision == revision, "unchanged cursor should retain its encoded image")
        NSWorkspace.shared.notificationCenter.post(
            name: NSWorkspace.accessibilityDisplayOptionsDidChangeNotification, object: nil)
        _ = matcher.read(custom)
        check(draws > initial, "a display preference change should invalidate the cache")
        let renewed = matcher.revision
        let replacement = NSImage(size: drawing.size, flipped: false) { rect in
            NSColor.blue.setFill()
            rect.fill()
            return true
        }
        let changed = matcher.read(NSCursor(image: replacement, hotSpot: .zero))
        check(renewed != matcher.revision, "new pixels at the same hotspot must replace the cached image")
        var encoded = 0
        changed.offerImage { w, h, x, y, png in
            encoded += 1
            check(w == 12 && h == 15 && x == 0 && y == 0, "custom point geometry")
            check(NSBitmapImageRep(data: png)?.pixelsWide == 24, "custom Retina image")
            return true
        }
        check(encoded == 1, "accepted custom PNG should not be encoded twice")
        // Count system reads without moving the actual pointer. Even a parked pointer
        // can change shape, so updates must resume promptly at the same location.
        var reads = 0
        func source(_ cursor: NSCursor) -> NSCursor {
            reads += 1
            return cursor
        }
        let idle = CursorMatcher()
        for tick in 0...40 {
            _ = idle.systemReading(at: .zero, now: Double(tick) * 0.016, cursor: source(.arrow))
        }
        check(reads < 34, "stationary polling should skip redundant system reads")
        let hand = idle.systemReading(at: .zero, now: 0.700, cursor: source(.pointingHand))
        check(hand.standard == 2, "a stationary cursor can still change shape")
        let moved = idle.systemReading(at: CGPoint(x: 1, y: 1), now: 0.701, cursor: source(.iBeam))
        check(moved.standard == 1, "movement should refresh the cursor immediately")
        let missing = matcher.read(nil)
        check(missing.visible && missing.standard == 0, "missing system cursor must be a visible arrow")
        // After shutdown the main loop cannot service a synchronous AppKit read.
        _ = CursorMatcher.shared
        kettu_rd_macos_stop_main_loop()
        let done = DispatchSemaphore(value: 0)
        DispatchQueue.global().async {
            var visible = false
            var shape: UInt8 = 255
            let previous = UInt64.max
            let result = kettu_rd_macos_cursor_state(
                0, nil, nil, &visible, &shape, previous, nil, nil
            )
            if visible && shape == 0 && result == previous { done.signal() }
        }
        check(done.wait(timeout: .now() + 2) == .success,
              "background cursor read after shutdown must retain the revision and return a visible arrow")
        print("\(cases.count) system cursors, \(failures) failures")
        if failures > 0 { exit(1) }
    }
}
