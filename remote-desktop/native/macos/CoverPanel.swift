import AppKit
import ImageIO

struct CoverSettings: Decodable {
    struct Clock: Decodable {
        let date: String
        let time: String
    }
    struct Rect: Decodable {
        let x, y, width, height: CGFloat
    }
    var image: String?
    var clock: Clock?
    var hint: String?
    var passRects: [Rect]?
    var shortcuts: [CoverShortcut]?

    var rules: CoverRules {
        let rects = (passRects ?? []).filter { $0.width > 0 && $0.height > 0 }.map {
            CGRect(x: $0.x, y: $0.y, width: $0.width, height: $0.height)
        }
        return CoverRules(rects: rects, keys: shortcuts ?? [])
    }
}

/// Keep the source across clock ticks and decode once per display resolution.
final class CoverArtwork {
    private var path: String?
    private var source: CGImageSource?
    private var images: [Int: CGImage] = [:]

    func load(_ path: String?) {
        if path == self.path { return }
        self.path = path
        images.removeAll()
        source = nil
        guard let path, path.hasPrefix("/"),
              let data = try? Data(contentsOf: URL(fileURLWithPath: path), options: .mappedIfSafe)
        else { return }
        source = CGImageSourceCreateWithData(data as CFData, nil)
    }

    static func decodeSize(width: Int, height: Int, orientation: Int, screen: CGSize) -> Int {
        // EXIF orientations 5–8 swap the axes before the centered aspect-fill crop.
        let rotated = (5...8).contains(orientation)
        let w = CGFloat(rotated ? height : width)
        let h = CGFloat(rotated ? width : height)
        let scale = min(1, max(screen.width / w, screen.height / h))
        return max(1, Int((max(w, h) * scale).rounded(.up)))
    }

    func image(for screen: CGSize) -> CGImage? {
        guard let source,
              let info = CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any],
              let width = info[kCGImagePropertyPixelWidth] as? Int, width > 0,
              let height = info[kCGImagePropertyPixelHeight] as? Int, height > 0 else { return nil }
        let pixels = Self.decodeSize(width: width, height: height,
                                     orientation: info[kCGImagePropertyOrientation] as? Int ?? 1,
                                     screen: screen)
        if let cached = images[pixels] { return cached }
        let options: [CFString: Any] = [
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceCreateThumbnailWithTransform: true,
            kCGImageSourceThumbnailMaxPixelSize: pixels,
            kCGImageSourceShouldCacheImmediately: true
        ]
        let image = CGImageSourceCreateThumbnailAtIndex(source, 0, options as CFDictionary)
        images[pixels] = image
        return image
    }
}

final class CoverPanel: NSPanel {
    override var canBecomeMain: Bool { false }
    override var canBecomeKey: Bool { false }

    // Use the whole display, including the menu bar and the area reserved for the Dock.
    override func constrainFrameRect(_ frameRect: NSRect, to screen: NSScreen?) -> NSRect { frameRect }

    init(frame: NSRect) {
        super.init(contentRect: frame, styleMask: [.borderless, .nonactivatingPanel],
                   backing: .buffered, defer: false)
        level = .init(rawValue: Int(CGWindowLevelForKey(.screenSaverWindow)))
        collectionBehavior = [.canJoinAllSpaces, .fullScreenAuxiliary, .stationary, .ignoresCycle]
        hidesOnDeactivate = false
        canHide = false
        hasShadow = false
        animationBehavior = .none
        sharingType = .none
        // WindowServer must keep the applications behind us visible to their own render loops.
        isOpaque = false
        backgroundColor = .clear
        ignoresMouseEvents = true
        isReleasedWhenClosed = false
        alphaValue = 0
        contentView?.wantsLayer = true
        setFrame(frame, display: false)
        orderFrontRegardless()
    }
}

final class CoverView: NSView {
    var image: CGImage?
    var clock: CoverSettings.Clock?
    var offset = CGPoint.zero
    var hint: String?
    var activity: CoverActivity?

    override func acceptsFirstMouse(for event: NSEvent?) -> Bool { true }
    override func mouseDown(with event: NSEvent) { activity?.observed(.press) }
    override func rightMouseDown(with event: NSEvent) { activity?.observed(.press) }
    override func otherMouseDown(with event: NSEvent) { activity?.observed(.press) }
    override func mouseDragged(with event: NSEvent) { activity?.observed(.press) }
    override func rightMouseDragged(with event: NSEvent) { activity?.observed(.press) }
    override func otherMouseDragged(with event: NSEvent) { activity?.observed(.press) }
    override func scrollWheel(with event: NSEvent) { activity?.observed(.press) }

    override func draw(_ dirtyRect: NSRect) {
        NSColor.black.setFill()
        bounds.fill()
        if let image {
            let width = CGFloat(image.width), height = CGFloat(image.height)
            let ratio = max(bounds.width / width, bounds.height / height)
            let size = CGSize(width: width * ratio, height: height * ratio)
            let rect = CGRect(x: bounds.midX - size.width / 2, y: bounds.midY - size.height / 2,
                              width: size.width, height: size.height)
            NSGraphicsContext.current?.cgContext.draw(image, in: rect)
        }
        let scale = min(bounds.width / 1440, bounds.height / 900)
        guard scale > 0 else { return }
        if let clock {
            let date = NSAttributedString(string: clock.date, attributes: [
                .font: NSFont.systemFont(ofSize: 28 * scale),
                .foregroundColor: NSColor.white.withAlphaComponent(0.62)
            ])
            let time = NSAttributedString(string: clock.time, attributes: [
                .font: NSFont.monospacedDigitSystemFont(ofSize: 184 * scale, weight: .semibold),
                .kern: -3 * scale, .foregroundColor: NSColor.white.withAlphaComponent(0.92)
            ])
            let x = bounds.midX + offset.x * scale
            let y = bounds.height * 0.54 + offset.y * scale
            let dateHeight = 36 * scale, timeHeight = 184 * 1.08 * scale
            date.draw(at: CGPoint(x: x - date.size().width / 2,
                                  y: y + (timeHeight - date.size().height) / 2))
            time.draw(at: CGPoint(x: x - time.size().width / 2,
                                  y: y - (dateHeight + time.size().height) / 2))
        }
        if let hint, !hint.isEmpty {
            let label = NSAttributedString(string: hint, attributes: [
                .font: NSFont.systemFont(ofSize: 13 * scale), .foregroundColor: NSColor.white
            ])
            let rect = NSRect(x: bounds.midX - label.size().width / 2, y: 45 * scale,
                              width: label.size().width, height: label.size().height)
            NSColor.black.withAlphaComponent(0.46).setFill()
            NSBezierPath(roundedRect: rect.insetBy(dx: -12 * scale, dy: -5 * scale),
                         xRadius: 8 * scale, yRadius: 8 * scale).fill()
            label.draw(at: rect.origin)
        }
    }
}
