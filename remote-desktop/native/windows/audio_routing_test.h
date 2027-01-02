// Use the actual capture loop with a deterministic endpoint inventory and clock.
struct FakeOutput {
    std::vector<std::wstring> defaults;
    size_t step = 0;
    bool active = false;
    int invalidAt = -1;
    std::wstring id;
    std::vector<std::wstring> heard;
    std::vector<std::wstring> routes;
    void route(const std::wstring& next) { routes.push_back(next); }
    int gaps = 0;
    int opens = 0;
    bool overlap = false;

    bool alive() { return step < defaults.size(); }
    UINT64 now() { return step * 250ULL; }
    HRESULT current(std::wstring& result) {
        result = defaults.at(step);
        return result.empty() ? E_NOTFOUND : S_OK;
    }
    HRESULT open(const std::wstring& next) {
        if (active) overlap = true;
        active = true;
        id = next;
        ++opens;
        return S_OK;
    }
    void close() { active = false; }
    bool gap() { ++gaps; return true; }
    void wait() { ++step; }
    HRESULT read() {
        if (static_cast<int>(step++) == invalidAt) return AUDCLNT_E_DEVICE_INVALIDATED;
        heard.push_back(id);
        return S_OK;
    }
};

extern "C" int rd_audio_test_routing() {
    FakeOutput f;
    // The speaker remains live through the switch. A later removal creates
    // a short gap, then the same endpoint is invalidated during sleep.
    f.defaults = {L"speaker", L"phones", L"phones", L"", L"usb", L"usb", L"usb"};
    f.invalidAt = 5;
    if (followOutput(f, false) != 0 || f.active || f.overlap) return 1;
    const std::vector<std::wstring> expected{L"speaker", L"phones", L"phones", L"usb", L"usb"};
    if (f.heard != expected || f.opens != 4 || f.gaps != 3) return 2;
    if (f.routes != std::vector<std::wstring>{L"speaker", L"phones", L"usb", L"", L"usb"}) return 5;
    FakeOutput missing;
    missing.defaults = {L"A", L"", L"", L"", L"", L"", L"", L""};
    if (followOutput(missing, false) != 1 || missing.active || missing.heard.size() != 1) return 3;
    FakeOutput process;
    process.defaults = {L"A", L"B"};
    if (followOutput(process, true) != 0 || process.opens != 1 || process.active) return 4;
    if (process.routes != process.defaults) return 6;
    return 0;
}
