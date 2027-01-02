// Only the output worker touches the enumerator and endpoint objects.
#define NOMINMAX
#include <windows.h>
#include <aclapi.h>
#include <endpointvolume.h>
#include <mmdeviceapi.h>
#include <wrl.h>
#include <atomic>
#include <string>
#include <vector>

using namespace Microsoft::WRL;
namespace {
const GUID context = {0x28abcdd7, 0x8433, 0x4b9a, {0xb0, 0x69, 0x92, 0x0d, 0x82, 0xde, 0xa6, 0xd2}};

class Changes final : public RuntimeClass<RuntimeClassFlags<ClassicCom>, IAudioEndpointVolumeCallback> {
public:
    std::atomic<bool> local{false};
    HRESULT STDMETHODCALLTYPE OnNotify(PAUDIO_VOLUME_NOTIFICATION_DATA data) override {
        if (data && !IsEqualGUID(data->guidEventContext, context)) local.store(true);
        return S_OK;
    }
};

thread_local bool initialized = false;
thread_local ComPtr<IMMDeviceEnumerator> devices;
thread_local ComPtr<IAudioEndpointVolume> watched;
thread_local ComPtr<Changes> listener;
thread_local std::string watching;

bool ready() {
    if (!initialized) initialized = SUCCEEDED(CoInitializeEx(nullptr, COINIT_MULTITHREADED));
    if (!initialized) return false;
    return devices || SUCCEEDED(CoCreateInstance(__uuidof(MMDeviceEnumerator), nullptr,
        CLSCTX_ALL, IID_PPV_ARGS(&devices)));
}

ComPtr<IAudioEndpointVolume> endpoint(const char* uid) {
    if (watched && watching == uid) return watched;
    wchar_t id[4096]{};
    ComPtr<IMMDevice> device;
    ComPtr<IAudioEndpointVolume> result;
    DWORD state = 0;
    if (ready() && MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, uid, -1, id, 4096) &&
        SUCCEEDED(devices->GetDevice(id, &device)) &&
        SUCCEEDED(device->GetState(&state)) && state == DEVICE_STATE_ACTIVE) {
        device->Activate(__uuidof(IAudioEndpointVolume), CLSCTX_ALL, nullptr,
                         reinterpret_cast<void**>(result.GetAddressOf()));
    }
    return result;
}
}

extern "C" int rd_output_id(char* buffer, UINT32 len) {
    ComPtr<IMMDevice> device;
    LPWSTR id = nullptr;
    if (!ready() || FAILED(devices->GetDefaultAudioEndpoint(eRender, eConsole, &device)) ||
        FAILED(device->GetId(&id))) return 0;
    int count = WideCharToMultiByte(CP_UTF8, 0, id, -1, buffer, len, nullptr, nullptr);
    CoTaskMemFree(id);
    return count;
}

extern "C" void rd_output_detach() {
    if (watched && listener) watched->UnregisterControlChangeNotify(listener.Get());
    watched.Reset();
    listener.Reset();
    watching.clear();
}

extern "C" void rd_output_close() {
    rd_output_detach();
    devices.Reset();
    if (initialized) CoUninitialize();
    initialized = false;
}

extern "C" UINT32 rd_output_events() {
    return listener && listener->local.exchange(false) ? 1 : 0;
}

extern "C" int rd_output_read(const char* uid, int watch, UINT32* data, UINT32 len) {
    if (watch) rd_output_detach();
    auto volume = endpoint(uid);
    if (!volume) return 0;
    if (watch) {
        auto callback = Make<Changes>();
        if (!callback || FAILED(volume->RegisterControlChangeNotify(callback.Get()))) return 0;
        listener = callback;
        watched = volume;
        watching = uid;
    }
    BOOL muted = FALSE;
    float scalar = 0;
    UINT channels = 0;
    if (FAILED(volume->GetMute(&muted)) || FAILED(volume->GetChannelCount(&channels)) ||
        len < 4 || channels > len - 4 || FAILED(volume->GetMasterVolumeLevelScalar(&scalar))) return 0;
    data[0] = 1;
    data[1] = 0;
    data[2] = muted != FALSE;
    memcpy(data + 3, &scalar, sizeof(scalar));
    for (UINT i = 0; i < channels; ++i) {
        if (FAILED(volume->GetChannelVolumeLevelScalar(i, &scalar))) return 0;
        memcpy(data + 4 + i, &scalar, sizeof(scalar));
    }
    return 4 + channels;
}

extern "C" int rd_output_set(const char* uid, UINT32 channel, int on) {
    auto volume = endpoint(uid);
    if (!volume || channel || (watching == uid && listener && listener->local.load())) return 0;
    return SUCCEEDED(volume->SetMute(on != 0, &context));
}

// Protect the empty temporary file before any device identifiers are written.
extern "C" DWORD rd_output_private(HANDLE file) {
    HANDLE token = nullptr;
    if (!OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &token)) return GetLastError();
    DWORD size = 0;
    GetTokenInformation(token, TokenUser, nullptr, 0, &size);
    std::vector<BYTE> bytes(size);
    BOOL ok = GetTokenInformation(token, TokenUser, bytes.data(), size, &size);
    DWORD error = ok ? ERROR_SUCCESS : GetLastError();
    CloseHandle(token);
    if (!ok) return error;
    EXPLICIT_ACCESSW user{};
    user.grfAccessPermissions = FILE_ALL_ACCESS;
    user.grfAccessMode = SET_ACCESS;
    BuildTrusteeWithSidW(&user.Trustee, reinterpret_cast<TOKEN_USER*>(bytes.data())->User.Sid);
    PACL acl = nullptr;
    error = SetEntriesInAclW(1, &user, nullptr, &acl);
    if (error != ERROR_SUCCESS) return error;
    error = SetSecurityInfo(file, SE_FILE_OBJECT,
        DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
        nullptr, nullptr, acl, nullptr);
    LocalFree(acl);
    return error;
}
