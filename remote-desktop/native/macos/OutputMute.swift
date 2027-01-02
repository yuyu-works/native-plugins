import CoreAudio
import Foundation

private let systemObject = AudioObjectID(kAudioObjectSystemObject)
private func address(_ selector: AudioObjectPropertySelector, _ element: UInt32 = 0,
                     global: Bool = false) -> AudioObjectPropertyAddress {
    AudioObjectPropertyAddress(mSelector: selector,
        mScope: global ? kAudioObjectPropertyScopeGlobal : kAudioDevicePropertyScopeOutput,
        mElement: element)
}

private func word(_ device: AudioDeviceID, _ property: AudioObjectPropertyAddress) -> UInt32? {
    var key = property
    var size: UInt32 = 4
    var value: UInt32 = 0
    guard AudioObjectGetPropertyData(device, &key, 0, nil, &size, &value) == noErr,
          size == 4 else { return nil }
    return value
}

private func uid(_ device: AudioDeviceID) -> String? {
    var key = address(kAudioDevicePropertyDeviceUID, global: true)
    var value: Unmanaged<CFString>?
    var size = UInt32(MemoryLayout.size(ofValue: value))
    guard AudioObjectGetPropertyData(device, &key, 0, nil, &size, &value) == noErr,
          let value else { return nil }
    return value.takeRetainedValue() as String
}

private func resolve(_ name: String) -> AudioDeviceID? {
    var key = address(kAudioHardwarePropertyTranslateUIDToDevice, global: true)
    var device: AudioDeviceID = 0
    var size: UInt32 = 4
    let result = withExtendedLifetime(name as CFString) { string -> OSStatus in
        var value = Unmanaged.passUnretained(string)
        return AudioObjectGetPropertyData(systemObject, &key,
            UInt32(MemoryLayout.size(ofValue: value)), &value, &size, &device)
    }
    return result == noErr && device != 0 && uid(device) == name ? device : nil
}

private func channelCount(_ device: AudioDeviceID) -> UInt32? {
    var key = address(kAudioDevicePropertyStreamConfiguration)
    var size: UInt32 = 0
    guard AudioObjectGetPropertyDataSize(device, &key, 0, nil, &size) == noErr,
          size >= MemoryLayout<AudioBufferList>.size else { return nil }
    let raw = UnsafeMutableRawPointer.allocate(byteCount: Int(size),
                                               alignment: MemoryLayout<AudioBufferList>.alignment)
    defer { raw.deallocate() }
    guard AudioObjectGetPropertyData(device, &key, 0, nil, &size, raw) == noErr else { return nil }
    let buffers = UnsafeMutableAudioBufferListPointer(raw.assumingMemoryBound(to: AudioBufferList.self))
    let count = buffers.reduce(UInt32(0)) { $0 + $1.mNumberChannels }
    return (1...128).contains(count) ? count : nil
}

// HAL has no event context. Serialize the expected readback with its listener,
// and discard callbacks from a detached device even if its object ID is reused.
private final class OutputWatch {
    static let shared = OutputWatch()
    let queue = DispatchQueue(label: "rd.output-mute")
    var generation = 0
    var device: AudioDeviceID?
    var own = [UInt32: UInt32]()
    var confirmation: (() -> Bool)?
    var events: UInt32 = 0
    var listeners: [(AudioObjectID, AudioObjectPropertyAddress, AudioObjectPropertyListenerBlock)] = []
    // Pending writes can outlive the active listener and target another output.
    var pending = [String: (AudioObjectID, AudioObjectPropertyAddress, AudioObjectPropertyListenerBlock)]()

    func stopObserving(_ name: String) {
        guard let (device, property, block) = pending.removeValue(forKey: name) else { return }
        var key = property
        AudioObjectRemovePropertyListenerBlock(device, &key, queue, block)
    }

    func detach() {
        generation &+= 1
        for (object, property, block) in listeners {
            var key = property
            AudioObjectRemovePropertyListenerBlock(object, &key, queue, block)
        }
        listeners.removeAll()
        own.removeAll()
        device = nil
        events = 0
    }

    func listen(_ object: AudioObjectID, _ property: AudioObjectPropertyAddress) -> Bool {
        let epoch = generation
        let block: AudioObjectPropertyListenerBlock = { [weak self] _, _ in
            guard let self, self.generation == epoch else { return }
            if object == systemObject { self.events |= 2; return }
            guard let value = word(object, property) else { return }
            if property.mSelector == kAudioDevicePropertyMute,
               let expected = self.own[property.mElement] {
                if expected == value { self.own.removeValue(forKey: property.mElement) }
                return
            }
            self.events |= 1
        }
        var key = property
        guard AudioObjectAddPropertyListenerBlock(object, &key, queue, block) == noErr else {
            return false
        }
        listeners.append((object, key, block))
        return true
    }
}

@_cdecl("rd_output_id")
public func outputID(_ buffer: UnsafeMutablePointer<CChar>, _ length: UInt32) -> Int32 {
    guard let device = word(systemObject, address(kAudioHardwarePropertyDefaultOutputDevice, global: true)),
          let name = uid(device), name.utf8.count < length else { return 0 }
    return name.withCString { _ = strcpy(buffer, $0); return 1 }
}

@_cdecl("rd_output_read")
public func outputRead(_ name: UnsafePointer<CChar>, _ watch: Int32,
                       _ data: UnsafeMutablePointer<UInt32>, _ length: UInt32) -> Int32 {
    guard let device = resolve(String(cString: name)), let count = channelCount(device) else { return 0 }
    let w = OutputWatch.shared
    return w.queue.sync {
        if watch != 0 {
            w.detach()
            w.device = device
            guard w.listen(systemObject, address(kAudioHardwarePropertyDefaultOutputDevice, global: true))
                else { return 0 }
        }
        var main = address(kAudioDevicePropertyMute)
        let elements: [UInt32] = AudioObjectHasProperty(device, &main) ? [0] : Array(1...count)
        var result: [UInt32] = [UInt32(elements.count)]
        for element in elements {
            var key = address(kAudioDevicePropertyMute, element)
            var writable: DarwinBoolean = false
            guard AudioObjectIsPropertySettable(device, &key, &writable) == noErr, writable.boolValue,
                  watch == 0 || w.listen(device, key),
                  let value = word(device, key) else { return 0 }
            result.append(contentsOf: [element, value])
        }
        for element in 0...count {
            var key = address(kAudioDevicePropertyVolumeScalar, element)
            if !AudioObjectHasProperty(device, &key) { continue }
            guard watch == 0 || w.listen(device, key), let value = word(device, key) else { return 0 }
            result.append(value)
        }
        guard result.count <= length else { return 0 }
        data.update(from: result, count: result.count)
        return Int32(result.count)
    }
}

@_cdecl("rd_output_set")
public func outputSet(_ name: UnsafePointer<CChar>, _ element: UInt32, _ on: Int32) -> Int32 {
    guard let device = resolve(String(cString: name)) else { return 0 }
    let w = OutputWatch.shared
    return w.queue.sync {
        let property = address(kAudioDevicePropertyMute, element)
        var key = property
        var value = UInt32(on)
        guard w.confirmation == nil, w.device != device || w.events & 1 == 0 else { return 0 }
        // Restores can target an unplugged device that returned while another
        // output is being watched. Give this write its own short-lived listener.
        let signal = DispatchSemaphore(value: 0)
        let block: AudioObjectPropertyListenerBlock = { _, _ in
            if word(device, property) == UInt32(on) { signal.signal() }
        }
        guard AudioObjectAddPropertyListenerBlock(device, &key, w.queue, block) == noErr
            else { return 0 }
        if w.device == device { w.own[element] = value }
        guard AudioObjectSetPropertyData(device, &key, 0, nil, 4, &value) == noErr else {
            if w.device == device { w.own.removeValue(forKey: element) }
            AudioObjectRemovePropertyListenerBlock(device, &key, w.queue, block)
            return 0
        }
        w.confirmation = {
            let result = signal.wait(timeout: .now() + .milliseconds(750))
            var key = property
            AudioObjectRemovePropertyListenerBlock(device, &key, w.queue, block)
            return result == .success
        }
        return 1
    }
}

@_cdecl("rd_output_confirm")
public func outputConfirm() -> Int32 {
    let w = OutputWatch.shared
    let wait = w.queue.sync { defer { w.confirmation = nil }; return w.confirmation }
    // Only the Rust worker waits. HAL must be able to run on w.queue throughout.
    return wait?() == true ? 1 : 0
}

@_cdecl("rd_output_events")
public func outputEvents() -> UInt32 {
    let w = OutputWatch.shared
    return w.queue.sync { defer { w.events = 0 }; return w.events }
}

@_cdecl("rd_output_observe")
public func outputObserve(_ name: UnsafePointer<CChar>, _ channel: UInt32,
                          _ wake: (@convention(c) () -> Void)?) {
    let id = String(cString: name)
    let w = OutputWatch.shared
    w.queue.sync {
        w.stopObserving(id)
        guard let wake, let device = resolve(id) else { return }
        var key = address(kAudioDevicePropertyMute, channel)
        let block: AudioObjectPropertyListenerBlock = { _, _ in wake() }
        if AudioObjectAddPropertyListenerBlock(device, &key, w.queue, block) == noErr {
            w.pending[id] = (device, key, block)
        }
    }
}

@_cdecl("rd_output_detach")
public func outputDetach() {
    let w = OutputWatch.shared
    w.queue.sync { w.detach() }
}

@_cdecl("rd_output_close")
public func outputClose() {
    let w = OutputWatch.shared
    w.queue.sync {
        w.detach()
        for name in Array(w.pending.keys) { w.stopObserving(name) }
    }
}
