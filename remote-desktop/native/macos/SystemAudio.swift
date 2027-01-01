import AudioToolbox
import CoreAudio
import CoreGraphics
import CoreMedia
import Foundation
import ScreenCaptureKit

public typealias SystemAudioCallback = @convention(c) (
    UnsafeMutableRawPointer, UnsafePointer<Float>?, UInt32, UInt64
) -> Int32

@_cdecl("rd_audio_available")
public func rdAudioAvailable() -> Int32 {
    if #available(macOS 13, *) { return 1 }
    return 0
}

private func hasOutput() -> Bool {
    var address = AudioObjectPropertyAddress(
        mSelector: kAudioHardwarePropertyDefaultOutputDevice,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMain)
    var device = AudioDeviceID(kAudioObjectUnknown)
    var size = UInt32(MemoryLayout.size(ofValue: device))
    return AudioObjectGetPropertyData(
        AudioObjectID(kAudioObjectSystemObject), &address, 0, nil, &size, &device
    ) == noErr && device != kAudioObjectUnknown
}

@available(macOS 13, *)
private final class SystemAudio: NSObject, SCStreamOutput, SCStreamDelegate {
    // Rust admits only one run at a time. Retain the fence until even a
    // late start has completed its matching asynchronous stop.
    private static let draining = DispatchGroup()
    private let starting = DispatchGroup()
    private let lock = NSLock()
    private let queue = DispatchQueue(label: "rd.system-audio", qos: .userInitiated)
    private let send: SystemAudioCallback
    private var context: UnsafeMutableRawPointer?
    private var capture: SCStream?
    private var result: Int32?
    private var started = false

    init(_ opaque: UnsafeMutableRawPointer, _ callback: @escaping SystemAudioCallback) {
        context = opaque
        send = callback
    }

    // Called on a dedicated thread. The lock fences all uses of the borrowed Rust context.
    func run() -> Int32 {
        guard Self.draining.wait(timeout: .now() + 8) == .success else { return 3 }
        guard let initial = context, send(initial, nil, 0, 0) != 0 else { return 0 }
        SCShareableContent.getExcludingDesktopWindows(false, onScreenWindowsOnly: false) {
            [weak self] content, error in
            self?.start(content, error)
        }
        let deadline = ProcessInfo.processInfo.systemUptime + 8
        while true {
            lock.lock()
            if let context, send(context, nil, 0, 0) == 0 { result = 0 }
            if !started && result == nil && ProcessInfo.processInfo.systemUptime >= deadline {
                result = 3
            }
            if let result {
                context = nil
                let current = capture
                capture = nil
                lock.unlock()
                if let current {
                    let fence = Self.draining
                    fence.enter()
                    starting.notify(queue: queue) {
                        current.stopCapture { _ in fence.leave() }
                    }
                }
                return result
            }
            lock.unlock()
            Thread.sleep(forTimeInterval: 0.01)
        }
    }

    private func start(_ content: SCShareableContent?, _ error: Error?) {
        lock.lock()
        defer { lock.unlock() }
        guard context != nil else { return }
        guard let content, let display = content.displays.first else {
            // The list can be empty just after a display wakes. Report a failure so the host can retry.
            result = error == nil || CGPreflightScreenCaptureAccess() ? 3 : 2
            return
        }
        let parent = getppid()
        let excluded = content.applications.filter {
            $0.processID == parent || $0.processID == getpid() ||
            $0.bundleIdentifier == "com.anzhiyu.yuyucode" ||
            $0.bundleIdentifier.hasPrefix("com.anzhiyu.yuyucode.")
        }
        let filter = SCContentFilter(display: display, excludingApplications: excluded, exceptingWindows: [])
        let config = SCStreamConfiguration()
        config.capturesAudio = true
        config.excludesCurrentProcessAudio = true
        config.sampleRate = 48_000
        config.channelCount = 2
        config.width = 2
        config.height = 2
        config.minimumFrameInterval = CMTime(value: 1, timescale: 1)
        let stream = SCStream(filter: filter, configuration: config, delegate: self)
        do {
            try stream.addStreamOutput(self, type: .audio, sampleHandlerQueue: queue)
        } catch {
            result = 3
            return
        }
        capture = stream
        let pending = starting
        pending.enter()
        stream.startCapture { [weak self] error in
            defer { pending.leave() }
            guard let self else { return }
            self.lock.lock()
            defer { self.lock.unlock() }
            guard self.context != nil else { return }
            if let error {
                self.result = (error as NSError).code == -3801 || !CGPreflightScreenCaptureAccess() ? 2 : 3
            } else {
                self.started = true
            }
        }
    }

    func stream(_ stream: SCStream, didStopWithError error: Error) {
        lock.lock()
        result = CGPreflightScreenCaptureAccess() ? 3 : 2
        lock.unlock()
    }

    func stream(_ stream: SCStream, didOutputSampleBuffer buffer: CMSampleBuffer,
                of type: SCStreamOutputType) {
        guard type == .audio, buffer.isValid, buffer.numSamples > 0 else { return }
        lock.lock()
        defer { lock.unlock() }
        guard let context, result == nil else { return }
        guard let format = buffer.formatDescription,
              let asbd = CMAudioFormatDescriptionGetStreamBasicDescription(format)?.pointee,
              asbd.mSampleRate == 48_000, asbd.mChannelsPerFrame == 2,
              asbd.mBitsPerChannel == 32, asbd.mFormatFlags & kAudioFormatFlagIsFloat != 0
        else { result = 3; return }
        let list = AudioBufferList.allocate(maximumBuffers: 2)
        defer { free(list.unsafeMutablePointer) }
        var block: CMBlockBuffer?
        let size = MemoryLayout<AudioBufferList>.size + MemoryLayout<AudioBuffer>.stride
        let status = CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            buffer, bufferListSizeNeededOut: nil, bufferListOut: list.unsafeMutablePointer,
            bufferListSize: size, blockBufferAllocator: nil, blockBufferMemoryAllocator: nil,
            flags: 0, blockBufferOut: &block)
        let frames = buffer.numSamples
        let seconds = buffer.presentationTimeStamp.seconds
        guard seconds.isFinite, seconds >= 0, seconds * 1_000_000 < Double(UInt64.max) else {
            if send(context, nil, 0, 1) == 0 { result = 0 }
            return
        }
        guard status == noErr, list.count >= 1,
              let left = list[0].mData?.assumingMemoryBound(to: Float.self)
        else { result = 3; return }
        let timestamp = UInt64(seconds * 1_000_000)
        withExtendedLifetime(block) {
            if list.count == 1, list[0].mDataByteSize >= frames * 8 {
                if send(context, left, UInt32(frames), timestamp) == 0 { result = 0 }
            } else if list.count == 2, list[0].mDataByteSize >= frames * 4,
                      list[1].mDataByteSize >= frames * 4,
                      let right = list[1].mData?.assumingMemoryBound(to: Float.self) {
                var pcm = [Float](repeating: 0, count: frames * 2)
                for i in 0..<frames {
                    pcm[i * 2] = left[i]
                    pcm[i * 2 + 1] = right[i]
                }
                if send(context, pcm, UInt32(frames), timestamp) == 0 { result = 0 }
            } else { result = 3 }
        }
    }
}

@_cdecl("rd_audio_run")
public func rdAudioRun(_ context: UnsafeMutableRawPointer,
                       _ callback: @escaping SystemAudioCallback) -> Int32 {
    guard #available(macOS 13, *), hasOutput() else { return 1 }
    guard CGPreflightScreenCaptureAccess() else { return 2 }
    return SystemAudio(context, callback).run()
}
