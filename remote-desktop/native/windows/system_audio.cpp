// Shared-mode WASAPI loopback. The output tap lives entirely on the capture worker.
#define NOMINMAX
#include <windows.h>
#include <audioclient.h>
#include <audioclientactivationparams.h>
#include <mmdeviceapi.h>
#include <tlhelp32.h>
#include <wrl.h>
#include <vector>
#include <string>

using namespace Microsoft::WRL;
using OutputCallback = int (*)(void*, const float*, UINT32, UINT64, UINT64);
using RouteCallback = void (*)(void*, const wchar_t*, UINT32, UINT64);

namespace {
DWORD parentPid() {
    const HANDLE snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
    if (snapshot == INVALID_HANDLE_VALUE) return 0;
    PROCESSENTRY32 entry{};
    entry.dwSize = sizeof(entry);
    DWORD parent = 0;
    for (BOOL ok = Process32First(snapshot, &entry); ok; ok = Process32Next(snapshot, &entry)) {
        if (entry.th32ProcessID == GetCurrentProcessId()) {
            parent = entry.th32ParentProcessID;
            break;
        }
    }
    CloseHandle(snapshot);
    return parent;
}

class Activation final : public RuntimeClass<RuntimeClassFlags<ClassicCom>,
        IActivateAudioInterfaceCompletionHandler, FtmBase> {
public:
    HANDLE done = CreateEventW(nullptr, TRUE, FALSE, nullptr);
    ComPtr<IAudioClient> client;
    HRESULT result = E_FAIL;
    ~Activation() { if (done) CloseHandle(done); }

    HRESULT STDMETHODCALLTYPE ActivateCompleted(IActivateAudioInterfaceAsyncOperation* op) override {
        ComPtr<IUnknown> object;
        HRESULT status = E_FAIL;
        result = op->GetActivateResult(&status, &object);
        if (SUCCEEDED(result)) result = status;
        if (SUCCEEDED(result)) result = object.As(&client);
        SetEvent(done);
        return S_OK;
    }
};

HRESULT excludingApp(ComPtr<IAudioClient>& client, void* ctx, OutputCallback send) {
    AUDIOCLIENT_ACTIVATION_PARAMS params{};
    params.ActivationType = AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK;
    params.ProcessLoopbackParams.ProcessLoopbackMode = PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE;
    params.ProcessLoopbackParams.TargetProcessId = parentPid();
    if (!params.ProcessLoopbackParams.TargetProcessId) return E_FAIL;
    PROPVARIANT prop{};
    prop.vt = VT_BLOB;
    prop.blob.cbSize = sizeof(params);
    prop.blob.pBlobData = reinterpret_cast<BYTE*>(&params);
    auto handler = Make<Activation>();
    if (!handler || !handler->done) return E_FAIL;
    ComPtr<IActivateAudioInterfaceAsyncOperation> op;
    auto hr = ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
        __uuidof(IAudioClient), &prop, handler.Get(), &op);
    if (FAILED(hr)) return hr;
    for (int i = 0; i < 400; ++i) {
        if (!send(ctx, nullptr, 0, 0, 0)) return E_ABORT;
        if (WaitForSingleObject(handler->done, 10) == WAIT_OBJECT_0) {
            client = handler->client;
            return handler->result;
        }
    }
    return E_FAIL;
}

int failure(HRESULT hr) {
    return hr == E_ACCESSDENIED ? 2 : 3;
}

// WASAPI reports the first sample's QPC in 100 ns units. Pass its age to
// Rust so it can timestamp it on the same monotonic timeline as video.
struct PacketClock {
    bool estimated = false;
    bool discontinuous = false;

    UINT64 age(UINT64 nowUs, UINT64 first100ns, DWORD flags, UINT32 frames) {
        const bool invalid = !first100ns || first100ns / 10 > nowUs ||
                             (flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR);
        discontinuous = (flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY) || invalid != estimated;
        estimated = invalid;
        return invalid ? frames * 1000000ULL / 48000 : nowUs - first100ns / 10;
    }
};

UINT64 qpcUs() {
    LARGE_INTEGER ticks{}, frequency{};
    QueryPerformanceFrequency(&frequency);
    QueryPerformanceCounter(&ticks);
    return ticks.QuadPart / frequency.QuadPart * 1000000ULL +
           ticks.QuadPart % frequency.QuadPart * 1000000ULL / frequency.QuadPart;
}

struct WasapiOutput {
    void* ctx;
    OutputCallback send;
    RouteCallback onRoute;
    IMMDeviceEnumerator* devices;
    bool process;
    ComPtr<IMMDevice> output;
    ComPtr<IAudioClient> client;
    ComPtr<IAudioCaptureClient> capture;
    PacketClock clock;
    std::vector<float> pcm;

    bool alive() { return send(ctx, nullptr, 0, 0, 0) != 0; }
    void route(const std::wstring& id) {
        onRoute(ctx, id.c_str(), static_cast<UINT32>(id.size()), qpcUs());
    }
    UINT64 now() { return GetTickCount64(); }
    bool gap() { return send(ctx, nullptr, 0, 1, 0) != 0; }
    void wait() { Sleep(20); }

    HRESULT current(std::wstring& id) {
        auto hr = devices->GetDefaultAudioEndpoint(eRender, eConsole, &output);
        if (FAILED(hr)) return hr;
        LPWSTR name = nullptr;
        hr = output->GetId(&name);
        if (FAILED(hr)) return hr;
        id = name;
        CoTaskMemFree(name);
        return S_OK;
    }

    HRESULT open(const std::wstring&) {
        auto hr = process ? excludingApp(client, ctx, send) :
            output->Activate(__uuidof(IAudioClient), CLSCTX_ALL, nullptr,
                             reinterpret_cast<void**>(client.GetAddressOf()));
        if (FAILED(hr)) return hr;
        WAVEFORMATEX fmt{WAVE_FORMAT_PCM, 2, 48000, 192000, 4, 16, 0};
        DWORD flags = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM;
        hr = client->Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 200000, 0, &fmt, nullptr);
        if (FAILED(hr)) return hr;
        hr = client->GetService(IID_PPV_ARGS(&capture));
        if (FAILED(hr)) return hr;
        clock = {};
        return client->Start();
    }

    void close() {
        if (client) client->Stop();
        capture.Reset();
        client.Reset();
    }

    HRESULT read() {
        UINT32 frames = 0;
        auto hr = capture->GetNextPacketSize(&frames);
        if (FAILED(hr)) return hr;
        if (!frames) { Sleep(3); return S_OK; }
        BYTE* data = nullptr;
        DWORD status = 0;
        UINT64 first = 0;
        hr = capture->GetBuffer(&data, &frames, &status, nullptr, &first);
        if (hr == AUDCLNT_S_BUFFER_EMPTY) return S_OK;
        if (FAILED(hr)) return hr;
        pcm.assign(frames * 2, 0.f);
        if (data && !(status & AUDCLNT_BUFFERFLAGS_SILENT)) {
            auto* samples = reinterpret_cast<const short*>(data);
            for (size_t i = 0; i < pcm.size(); ++i) pcm[i] = samples[i] / 32768.f;
        }
        hr = capture->ReleaseBuffer(frames);
        if (FAILED(hr)) return hr;
        const auto age = clock.age(qpcUs(), first, status, frames);
        if (clock.discontinuous && !gap()) return E_ABORT;
        // Estimated timestamps remain useful for playback, never as proof of
        // when WASAPI actually sampled an already buffered packet.
        return send(ctx, pcm.data(), frames, age, clock.estimated ? 0 : first / 10)
            ? S_OK : E_ABORT;
    }
};

// Keep all COM objects on the capture thread. Poll even if the previous
// endpoint still produces packets or has gone completely quiet.
template<class Source>
int followOutput(Source& source, bool process) {
    std::wstring active;
    std::wstring routed;
    UINT64 checkAt = 0;
    UINT64 retryUntil = 0;
    bool restart = false;
    while (source.alive()) {
        const auto now = source.now();
        if (active.empty() || now >= checkAt) {
            checkAt = now + 200;
            std::wstring current;
            auto hr = source.current(current);
            if (process && !active.empty()) {
                // Process loopback follows the mix without reopening the client.
                // A change of default still invalidates the previous evidence.
                if (current != routed) {
                    source.route(current);
                    routed = current;
                }
            } else if (FAILED(hr) || current != active) {
                if (!active.empty()) {
                    source.close();
                    active.clear();
                    restart = true;
                }
                if (SUCCEEDED(hr)) hr = source.open(current);
                if (FAILED(hr)) {
                    source.close();
                    if (hr == E_ABORT) return 0;
                    if (hr != E_NOTFOUND && hr != AUDCLNT_E_DEVICE_INVALIDATED) return failure(hr);
                    if (!retryUntil) retryUntil = now + 1000;
                    if (now >= retryUntil) return hr == E_NOTFOUND ? 1 : 3;
                    source.wait();
                    continue;
                }
                active = current;
                source.route(current);
                routed = current;
                if (restart && !source.gap()) break;
                restart = false;
            }
        }
        const auto hr = source.read();
        if (SUCCEEDED(hr)) {
            retryUntil = 0;
            continue;
        }
        source.close();
        if (hr == E_ABORT) return 0;
        if (hr != AUDCLNT_E_DEVICE_INVALIDATED && hr != AUDCLNT_E_RESOURCES_INVALIDATED)
            return failure(hr);
        // Expire the old proof even if reopening the same endpoint takes time.
        source.route(L"");
        if (!retryUntil) retryUntil = now + 1000;
        if (now >= retryUntil) return 3;
        active.clear();
        restart = true;
    }
    source.close();
    return 0;
}

int run(void* ctx, OutputCallback send, RouteCallback route) {
    ComPtr<IMMDeviceEnumerator> devices;
    auto hr = CoCreateInstance(__uuidof(MMDeviceEnumerator), nullptr, CLSCTX_ALL,
                               IID_PPV_ARGS(&devices));
    if (FAILED(hr)) return failure(hr);
    // Process loopback is available from build 20348. Never fall back on access errors.
    using GetVersionFn = LONG (WINAPI*)(OSVERSIONINFOW*);
    auto version = reinterpret_cast<GetVersionFn>(
        GetProcAddress(GetModuleHandleW(L"ntdll.dll"), "RtlGetVersion"));
    OSVERSIONINFOW os{};
    os.dwOSVersionInfoSize = sizeof(os);
    if (!version || version(&os) != 0) return 3;
    const bool process = os.dwBuildNumber >= 20348;
    WasapiOutput source{ctx, send, route, devices.Get(), process};
    return followOutput(source, process);
}
}

#ifdef RD_AUDIO_TESTS
#include "audio_routing_test.h"
extern "C" int rd_audio_test_clock() {
    PacketClock clock;
    if (clock.age(250000, 2000000, 0, 480) != 50000 || clock.discontinuous) return 1;
    if (clock.age(250000, 2100000, 0, 480) != 40000 || clock.discontinuous) return 2;
    clock.age(250000, 2200000, AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, 480);
    if (!clock.discontinuous) return 3;
    if (clock.age(250000, 0, AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR, 480) != 10000 ||
        !clock.discontinuous) return 4;
    clock.age(250000, 2300000, 0, 480);
    if (!clock.discontinuous) return 5;
    clock.age(250000, 2400000, 0, 480);
    return clock.discontinuous ? 6 : 0;
}
#endif

extern "C" int rd_audio_available() { return 1; }

extern "C" UINT64 rd_audio_clock_us() { return qpcUs(); }

extern "C" int rd_audio_run(void* ctx, OutputCallback send, RouteCallback route) {
    auto hr = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
    if (FAILED(hr)) return failure(hr);
    auto result = run(ctx, send, route);
    CoUninitialize();
    return result;
}
