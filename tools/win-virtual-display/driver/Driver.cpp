// Calabi Virtual Display Driver (UMDF 2.0 + IddCx 1.4)
// On-demand indirect display driver for headless capture, arbitrary/portrait resolutions,
// and Level-1 physical-display-off privacy mode.

#define UNICODE
#define _UNICODE
#define WIN32_LEAN_AND_MEAN
#define WIN32_NO_STATUS

#include <windows.h>
#undef WIN32_NO_STATUS
#include <ntstatus.h>
#include <initguid.h>
#include <wdf.h>
#include <iddcx.h>
#include <d3d11_2.h>
#include <dxgi1_5.h>
#include <wrl/client.h>

#include <atomic>
#include <cstdint>
#include <cstring>
#include <memory>
#include <mutex>
#include <vector>

#include "../include/calabi_vdd_ioctl.h"

using Microsoft::WRL::ComPtr;

namespace {

struct DisplayModeSpec {
    uint32_t width;
    uint32_t height;
    uint32_t refresh_hz;
};

constexpr DisplayModeSpec kFallbackModes[] = {
    {1920, 1080, 60},
    {1280, 720, 60},
    {2560, 1440, 60},
    {2880, 1800, 60},
    {2560, 1600, 60},
    {3024, 1964, 60},
    {3456, 2234, 60},
    {3840, 2160, 60},
    {3440, 1440, 60},
    {1920, 1200, 60},
    {1600, 900, 60},
    {1440, 900, 60},
    {1080, 1920, 60},
    {1920, 1080, 120},
    {2560, 1440, 120},
    {3840, 2160, 120},
};

bool NormalizeMode(const CalabiVddMode& in, DisplayModeSpec& out) {
    uint32_t w = in.width;
    uint32_t h = in.height;
    uint32_t hz = in.refresh_hz == 0 ? 60u : in.refresh_hz;

    if (w < CALABI_VDD_MIN_WIDTH || w > CALABI_VDD_MAX_WIDTH ||
        h < CALABI_VDD_MIN_HEIGHT || h > CALABI_VDD_MAX_HEIGHT) {
        return false;
    }
    // Enforce even dimensions for 4:2:0 video encoders.
    w &= ~1u;
    h &= ~1u;
    if (static_cast<uint64_t>(w) * static_cast<uint64_t>(h) > CALABI_VDD_MAX_PIXELS) {
        return false;
    }
    if (hz != 30u && hz != 60u && hz != 120u) {
        hz = 60u;
    }
    out = {w, h, hz};
    return true;
}

// Build a valid 128-byte EDID v1.3 block advertising the requested preferred timing
// so Windows Display Settings accepts arbitrary landscape or portrait dimensions.
void BuildSyntheticEdid(uint8_t edid[128], const DisplayModeSpec& pref) {
    std::memset(edid, 0, 128);

    // Header
    static const uint8_t kHeader[8] = {0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00};
    std::memcpy(edid, kHeader, 8);

    // Manufacturer ID "CLB" (C=3, L=12, B=2) big-endian packed 5-bit letters
    const uint16_t mfg = static_cast<uint16_t>(((3u & 0x1Fu) << 10) | ((12u & 0x1Fu) << 5) | (2u & 0x1Fu));
    edid[8] = static_cast<uint8_t>((mfg >> 8) & 0xFF);
    edid[9] = static_cast<uint8_t>(mfg & 0xFF);

    // Product code 0x0001, serial 1, week 1, year 2026 (2026 - 1990 = 36)
    edid[10] = 0x01;
    edid[11] = 0x00;
    edid[12] = 0x01;
    edid[16] = 1;
    edid[17] = 36;

    // EDID version 1.3
    edid[18] = 1;
    edid[19] = 3;

    // Digital input, 53cm x 30cm (~24"), gamma 2.2, sRGB + preferred timing bit
    edid[20] = 0x80;
    edid[21] = 53;
    edid[22] = 30;
    edid[23] = 120;
    edid[24] = 0x0A;

    // Standard sRGB chromaticity coordinates
    edid[25] = 0xEE; edid[26] = 0x91; edid[27] = 0xA3; edid[28] = 0x54;
    edid[29] = 0x4C; edid[30] = 0x99; edid[31] = 0x26; edid[32] = 0x0F;
    edid[33] = 0x50; edid[34] = 0x54;

    // Standard timings unused (0x01 0x01)
    for (int i = 38; i < 54; i += 2) {
        edid[i] = 0x01;
        edid[i + 1] = 0x01;
    }

    // Descriptor 1 (bytes 54..71): Detailed Timing Descriptor for preferred mode (clamped to 12-bit EDID max 4095)
    const uint32_t h_active = pref.width > 4095 ? 4095 : pref.width;
    const uint32_t v_active = pref.height > 4095 ? 4095 : pref.height;
    const uint32_t h_blank = 160;
    const uint32_t v_blank = 45;
    const uint64_t pclk_hz = static_cast<uint64_t>(h_active + h_blank) * (v_active + v_blank) * pref.refresh_hz;
    uint32_t pclk_10khz = static_cast<uint32_t>(pclk_hz / 10000ULL);
    if (pclk_10khz == 0) pclk_10khz = 14850;
    if (pclk_10khz > 65535) pclk_10khz = 65535;

    uint8_t* d1 = &edid[54];
    d1[0] = static_cast<uint8_t>(pclk_10khz & 0xFF);
    d1[1] = static_cast<uint8_t>((pclk_10khz >> 8) & 0xFF);
    d1[2] = static_cast<uint8_t>(h_active & 0xFF);
    d1[3] = static_cast<uint8_t>(h_blank & 0xFF);
    d1[4] = static_cast<uint8_t>(((h_active >> 8) & 0x0F) << 4 | ((h_blank >> 8) & 0x0F));
    d1[5] = static_cast<uint8_t>(v_active & 0xFF);
    d1[6] = static_cast<uint8_t>(v_blank & 0xFF);
    d1[7] = static_cast<uint8_t>(((v_active >> 8) & 0x0F) << 4 | ((v_blank >> 8) & 0x0F));
    d1[8] = 48;  // H sync offset
    d1[9] = 32;  // H sync width
    d1[10] = 0x35; // V sync offset=3, width=5
    d1[11] = 0x00;
    d1[12] = 0x12; // H image size mm low
    d1[13] = 0x2C; // V image size mm low
    d1[14] = 0x21; // H/V image size mm high
    d1[15] = 0;
    d1[16] = 0;
    d1[17] = 0x1E; // Digital separate sync

    // Descriptor 2 (bytes 72..89): Monitor Range Limits
    uint8_t* d2 = &edid[72];
    d2[3] = 0xFD;
    d2[5] = 24;   // Min V rate Hz
    d2[6] = 144;  // Max V rate Hz
    d2[7] = 15;   // Min H rate kHz
    d2[8] = 255;  // Max H rate kHz
    d2[9] = 120;  // Max pixel clock 1200 MHz: 4K at 120 Hz needs about 1.06 GHz
    d2[10] = 0x00;
    d2[11] = 0x0A;
    for (int i = 12; i < 18; ++i) d2[i] = 0x20;

    // Descriptor 3 (bytes 90..107): Monitor Name "Calabi VDD"
    uint8_t* d3 = &edid[90];
    d3[3] = 0xFC;
    static const char kName[] = "Calabi VDD\n  ";
    std::memcpy(&d3[5], kName, 13);

    // Descriptor 4 (bytes 108..125): Dummy descriptor
    edid[108 + 3] = 0x10;

    // Checksum byte
    uint32_t sum = 0;
    for (int i = 0; i < 127; ++i) sum += edid[i];
    edid[127] = static_cast<uint8_t>((256u - (sum & 0xFFu)) & 0xFFu);
}

void FillSignalInfo(DISPLAYCONFIG_VIDEO_SIGNAL_INFO& sig, uint32_t w, uint32_t h, uint32_t hz, uint32_t vsync_divider) {
    sig.totalSize.cx = w;
    sig.totalSize.cy = h;
    sig.activeSize.cx = w;
    sig.activeSize.cy = h;
    sig.AdditionalSignalInfo.vSyncFreqDivider = vsync_divider;
    sig.AdditionalSignalInfo.videoStandard = 255;
    sig.vSyncFreq.Numerator = hz;
    sig.vSyncFreq.Denominator = 1;
    sig.hSyncFreq.Numerator = hz * h;
    sig.hSyncFreq.Denominator = 1;
    sig.pixelRate = static_cast<UINT64>(w) * h * hz;
    sig.scanLineOrdering = DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE;
}

IDDCX_TARGET_MODE MakeTargetMode(uint32_t w, uint32_t h, uint32_t hz) {
    IDDCX_TARGET_MODE mode = {};
    mode.Size = sizeof(mode);
    // IDDCX_TARGET_MODE requires vSyncFreqDivider != 0 (used to compute desktop update rate).
    FillSignalInfo(mode.TargetVideoSignalInfo.targetVideoSignalInfo, w, h, hz, 1);
    return mode;
}

IDDCX_MONITOR_MODE MakeMonitorMode(uint32_t w, uint32_t h, uint32_t hz, IDDCX_MONITOR_MODE_ORIGIN origin) {
    IDDCX_MONITOR_MODE mode = {};
    mode.Size = sizeof(mode);
    mode.Origin = origin;
    // IDDCX_MONITOR_MODE requires vSyncFreqDivider == 0 per iddcx.h.
    FillSignalInfo(mode.MonitorVideoSignalInfo, w, h, hz, 0);
    return mode;
}

class SwapChainProcessor {
public:
    SwapChainProcessor(IDDCX_SWAPCHAIN swap_chain, HANDLE available_event, LUID render_luid, std::atomic<uint64_t>* counter)
        : swap_chain_(swap_chain),
          available_event_(available_event),
          render_luid_(render_luid),
          frames_processed_(counter) {
        stop_event_ = CreateEventW(nullptr, TRUE, FALSE, nullptr);
        thread_ = CreateThread(nullptr, 0, &SwapChainProcessor::ThreadProc, this, 0, nullptr);
    }

    ~SwapChainProcessor() {
        if (stop_event_) {
            SetEvent(stop_event_);
        }
        if (thread_) {
            WaitForSingleObject(thread_, 5000);
            CloseHandle(thread_);
        }
        if (stop_event_) {
            CloseHandle(stop_event_);
        }
    }

private:
    static DWORD CALLBACK ThreadProc(LPVOID param) {
        static_cast<SwapChainProcessor*>(param)->Run();
        return 0;
    }

    bool InitDevice() {
        ComPtr<IDXGIFactory5> factory;
        if (FAILED(CreateDXGIFactory2(0, IID_PPV_ARGS(&factory)))) {
            return false;
        }
        ComPtr<IDXGIAdapter1> adapter;
        if (FAILED(factory->EnumAdapterByLuid(render_luid_, IID_PPV_ARGS(&adapter)))) {
            factory->EnumAdapters1(0, &adapter);
        }
        D3D_FEATURE_LEVEL levels[] = {D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0};
        HRESULT hr = D3D11CreateDevice(
            adapter.Get(),
            adapter ? D3D_DRIVER_TYPE_UNKNOWN : D3D_DRIVER_TYPE_HARDWARE,
            nullptr,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            levels,
            ARRAYSIZE(levels),
            D3D11_SDK_VERSION,
            &device_,
            nullptr,
            &context_);
        if (FAILED(hr)) {
            hr = D3D11CreateDevice(
                nullptr,
                D3D_DRIVER_TYPE_WARP,
                nullptr,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                levels,
                ARRAYSIZE(levels),
                D3D11_SDK_VERSION,
                &device_,
                nullptr,
                &context_);
        }
        if (FAILED(hr) || !device_) {
            return false;
        }
        ComPtr<IDXGIDevice> dxgi_dev;
        if (FAILED(device_.As(&dxgi_dev))) {
            return false;
        }
        IDARG_IN_SWAPCHAINSETDEVICE set_dev = {};
        set_dev.pDevice = dxgi_dev.Get();
        return SUCCEEDED(IddCxSwapChainSetDevice(swap_chain_, &set_dev));
    }

    void Run() {
        if (!InitDevice()) {
            return;
        }
        HANDLE waits[2] = {available_event_, stop_event_};
        for (;;) {
            IDARG_OUT_RELEASEANDACQUIREBUFFER buf = {};
            HRESULT hr = IddCxSwapChainReleaseAndAcquireBuffer(swap_chain_, &buf);
            if (hr == E_PENDING) {
                DWORD w = WaitForMultipleObjects(2, waits, FALSE, 100);
                if (w == WAIT_OBJECT_0 + 1) {
                    break;
                }
                continue;
            }
            if (FAILED(hr)) {
                break;
            }
            // DWM already updated the desktop surface that DXGI Desktop Duplication reads;
            // acknowledge frame processing immediately so DWM presents smoothly.
            if (buf.MetaData.pSurface) {
                buf.MetaData.pSurface->Release();
            }
            if (frames_processed_) {
                frames_processed_->fetch_add(1, std::memory_order_relaxed);
            }
            if (FAILED(IddCxSwapChainFinishedProcessingFrame(swap_chain_))) {
                break;
            }
        }
    }

    IDDCX_SWAPCHAIN swap_chain_;
    HANDLE available_event_;
    LUID render_luid_;
    std::atomic<uint64_t>* frames_processed_;
    HANDLE stop_event_ = nullptr;
    HANDLE thread_ = nullptr;
    ComPtr<ID3D11Device> device_;
    ComPtr<ID3D11DeviceContext> context_;
};

struct AdapterContext {
    struct DeviceContext* dev_ctx = nullptr;
};

struct MonitorContext {
    struct DeviceContext* dev_ctx = nullptr;
    std::unique_ptr<SwapChainProcessor> processor;
    HANDLE cursor_event = nullptr;
    ~MonitorContext() {
        if (cursor_event) {
            CloseHandle(cursor_event);
        }
    }
};

struct DeviceContext {
    WDFDEVICE device = nullptr;
    IDDCX_ADAPTER adapter = nullptr;
    IDDCX_MONITOR monitor = nullptr;
    std::recursive_mutex mu;
    bool adapter_init_started = false;
    bool adapter_ready = false;
    bool plugged = false;
    DisplayModeSpec mode = {1920, 1080, 60};
    std::atomic<uint64_t> frames_processed{0};
};

} // namespace

WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(DeviceContext, GetDeviceContext);
WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(AdapterContext, GetAdapterContext);
WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(MonitorContext, GetMonitorContext);

extern "C" {

DRIVER_INITIALIZE DriverEntry;
EVT_WDF_DRIVER_DEVICE_ADD CalabiEvtDeviceAdd;
EVT_WDF_DEVICE_D0_ENTRY CalabiEvtDeviceD0Entry;
EVT_WDF_DEVICE_D0_EXIT CalabiEvtDeviceD0Exit;
EVT_WDF_OBJECT_CONTEXT_CLEANUP CalabiEvtDeviceCleanup;
EVT_WDF_OBJECT_CONTEXT_CLEANUP CalabiEvtMonitorCleanup;

EVT_IDD_CX_DEVICE_IO_CONTROL CalabiEvtIddCxDeviceIoControl;
EVT_IDD_CX_ADAPTER_INIT_FINISHED CalabiEvtAdapterInitFinished;
EVT_IDD_CX_ADAPTER_COMMIT_MODES CalabiEvtAdapterCommitModes;
EVT_IDD_CX_PARSE_MONITOR_DESCRIPTION CalabiEvtParseMonitorDescription;
EVT_IDD_CX_MONITOR_GET_DEFAULT_DESCRIPTION_MODES CalabiEvtMonitorGetDefaultModes;
EVT_IDD_CX_MONITOR_QUERY_TARGET_MODES CalabiEvtMonitorQueryTargetModes;
EVT_IDD_CX_MONITOR_ASSIGN_SWAPCHAIN CalabiEvtMonitorAssignSwapChain;
EVT_IDD_CX_MONITOR_UNASSIGN_SWAPCHAIN CalabiEvtMonitorUnassignSwapChain;

} // extern "C"

static std::vector<DisplayModeSpec> CollectModes(const DisplayModeSpec& preferred) {
    std::vector<DisplayModeSpec> out;
    out.push_back(preferred);
    for (const auto& m : kFallbackModes) {
        if (m.width == preferred.width && m.height == preferred.height && m.refresh_hz == preferred.refresh_hz) {
            continue;
        }
        out.push_back(m);
    }
    return out;
}

static NTSTATUS UnplugMonitorLocked(DeviceContext* ctx) {
    if (!ctx->monitor) {
        ctx->plugged = false;
        return STATUS_SUCCESS;
    }
    IDDCX_MONITOR mon = ctx->monitor;
    ctx->monitor = nullptr;
    ctx->plugged = false;
    return IddCxMonitorDeparture(mon);
}

static NTSTATUS PlugInMonitorLocked(DeviceContext* ctx, const DisplayModeSpec& mode) {
    if (!ctx->adapter_ready || !ctx->adapter) {
        return STATUS_DEVICE_NOT_READY;
    }
    if (ctx->monitor) {
        // Keep the current timing valid until the agent commits the new source
        // size. Never depart the only active display during a privacy session.
        auto modes = CollectModes(mode);
        const auto old = ctx->mode;
        bool retained = false;
        std::vector<IDDCX_TARGET_MODE> targets;
        for (const auto& m : modes) {
            retained |= m.width == old.width && m.height == old.height && m.refresh_hz == old.refresh_hz;
            targets.push_back(MakeTargetMode(m.width, m.height, m.refresh_hz));
        }
        if (!retained) targets.push_back(MakeTargetMode(old.width, old.height, old.refresh_hz));
        IDARG_IN_UPDATEMODES update = {};
        update.Reason = IDDCX_UPDATE_REASON_CONFIGURATION_CONSTRAINTS;
        update.TargetModeCount = static_cast<UINT>(targets.size());
        update.pTargetModes = targets.data();
        NTSTATUS result = IddCxMonitorUpdateModes(ctx->monitor, &update);
        if (NT_SUCCESS(result)) ctx->mode = mode;
        return result;
    }

    ctx->mode = mode;

    IDDCX_MONITOR_INFO info = {};
    info.Size = sizeof(info);
    info.MonitorType = DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED;
    info.ConnectorIndex = 0;
    info.MonitorDescription.Size = sizeof(info.MonitorDescription);
    info.MonitorDescription.Type = IDDCX_MONITOR_DESCRIPTION_TYPE_EDID;
    // DataSize = 0 instructs IddCx to query EvtIddCxMonitorGetDefaultDescriptionModes,
    // which supports arbitrary even dimensions up to 4096x4096 (including portrait modes).
    info.MonitorDescription.DataSize = 0;
    info.MonitorDescription.pData = nullptr;
    CoCreateGuid(&info.MonitorContainerId);

    WDF_OBJECT_ATTRIBUTES attr;
    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attr, MonitorContext);
    attr.EvtCleanupCallback = CalabiEvtMonitorCleanup;

    IDARG_IN_MONITORCREATE create_in = {};
    create_in.ObjectAttributes = &attr;
    create_in.pMonitorInfo = &info;

    IDARG_OUT_MONITORCREATE create_out = {};
    NTSTATUS status = IddCxMonitorCreate(ctx->adapter, &create_in, &create_out);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    MonitorContext* mon_ctx = GetMonitorContext(create_out.MonitorObject);
    new (mon_ctx) MonitorContext();
    mon_ctx->dev_ctx = ctx;

    IDARG_OUT_MONITORARRIVAL arrival_out = {};
    status = IddCxMonitorArrival(create_out.MonitorObject, &arrival_out);
    if (!NT_SUCCESS(status)) {
        WdfObjectDelete(create_out.MonitorObject);
        return status;
    }

    ctx->monitor = create_out.MonitorObject;
    ctx->plugged = true;
    return STATUS_SUCCESS;
}

extern "C" NTSTATUS DriverEntry(
    _In_ PDRIVER_OBJECT DriverObject,
    _In_ PUNICODE_STRING RegistryPath) {
    WDF_DRIVER_CONFIG config;
    WDF_DRIVER_CONFIG_INIT(&config, CalabiEvtDeviceAdd);
    return WdfDriverCreate(DriverObject, RegistryPath, WDF_NO_OBJECT_ATTRIBUTES, &config, WDF_NO_HANDLE);
}

extern "C" NTSTATUS CalabiEvtDeviceAdd(
    _In_ WDFDRIVER Driver,
    _Inout_ PWDFDEVICE_INIT DeviceInit) {
    UNREFERENCED_PARAMETER(Driver);

    WDF_PNPPOWER_EVENT_CALLBACKS pnp;
    WDF_PNPPOWER_EVENT_CALLBACKS_INIT(&pnp);
    pnp.EvtDeviceD0Entry = CalabiEvtDeviceD0Entry;
    pnp.EvtDeviceD0Exit = CalabiEvtDeviceD0Exit;
    WdfDeviceInitSetPnpPowerEventCallbacks(DeviceInit, &pnp);

    IDD_CX_CLIENT_CONFIG idd_cfg;
    IDD_CX_CLIENT_CONFIG_INIT(&idd_cfg);
    idd_cfg.EvtIddCxAdapterInitFinished = CalabiEvtAdapterInitFinished;
    idd_cfg.EvtIddCxAdapterCommitModes = CalabiEvtAdapterCommitModes;
    idd_cfg.EvtIddCxParseMonitorDescription = CalabiEvtParseMonitorDescription;
    idd_cfg.EvtIddCxMonitorGetDefaultDescriptionModes = CalabiEvtMonitorGetDefaultModes;
    idd_cfg.EvtIddCxMonitorQueryTargetModes = CalabiEvtMonitorQueryTargetModes;
    idd_cfg.EvtIddCxMonitorAssignSwapChain = CalabiEvtMonitorAssignSwapChain;
    idd_cfg.EvtIddCxMonitorUnassignSwapChain = CalabiEvtMonitorUnassignSwapChain;
    idd_cfg.EvtIddCxDeviceIoControl = CalabiEvtIddCxDeviceIoControl;

    NTSTATUS status = IddCxDeviceInitConfig(DeviceInit, &idd_cfg);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    WDF_OBJECT_ATTRIBUTES attr;
    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attr, DeviceContext);
    attr.EvtCleanupCallback = CalabiEvtDeviceCleanup;

    WDFDEVICE device = nullptr;
    status = WdfDeviceCreate(&DeviceInit, &attr, &device);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    DeviceContext* ctx = GetDeviceContext(device);
    new (ctx) DeviceContext();
    ctx->device = device;

    status = IddCxDeviceInitialize(device);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    return WdfDeviceCreateDeviceInterface(device, &GUID_DEVINTERFACE_CALABI_VDD, nullptr);
}

extern "C" NTSTATUS CalabiEvtDeviceD0Entry(
    _In_ WDFDEVICE Device,
    _In_ WDF_POWER_DEVICE_STATE PreviousState) {
    UNREFERENCED_PARAMETER(PreviousState);

    DeviceContext* ctx = GetDeviceContext(Device);
    std::lock_guard<std::recursive_mutex> lock(ctx->mu);
    if (ctx->adapter_init_started) {
        return STATUS_SUCCESS;
    }

    IDDCX_ADAPTER_CAPS caps = {};
    caps.Size = sizeof(caps);
    caps.MaxMonitorsSupported = 1;
    caps.EndPointDiagnostics.Size = sizeof(caps.EndPointDiagnostics);
    caps.EndPointDiagnostics.GammaSupport = IDDCX_FEATURE_IMPLEMENTATION_NONE;
    caps.EndPointDiagnostics.TransmissionType = IDDCX_TRANSMISSION_TYPE_OTHER;
    caps.EndPointDiagnostics.pEndPointFriendlyName = L"Calabi Virtual Display";
    caps.EndPointDiagnostics.pEndPointManufacturerName = L"Calabi";
    caps.EndPointDiagnostics.pEndPointModelName = L"Calabi VDD 1.0";

    IDDCX_ENDPOINT_VERSION ver = {};
    ver.Size = sizeof(ver);
    ver.MajorVer = 1;
    ver.MinorVer = 0;
    caps.EndPointDiagnostics.pFirmwareVersion = &ver;
    caps.EndPointDiagnostics.pHardwareVersion = &ver;

    WDF_OBJECT_ATTRIBUTES adapter_attr;
    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&adapter_attr, AdapterContext);

    IDARG_IN_ADAPTER_INIT init = {};
    init.WdfDevice = Device;
    init.pCaps = &caps;
    init.ObjectAttributes = &adapter_attr;

    IDARG_OUT_ADAPTER_INIT init_out = {};
    NTSTATUS status = IddCxAdapterInitAsync(&init, &init_out);
    if (NT_SUCCESS(status)) {
        AdapterContext* adapter_ctx = GetAdapterContext(init_out.AdapterObject);
        adapter_ctx->dev_ctx = ctx;
        ctx->adapter = init_out.AdapterObject;
        ctx->adapter_init_started = true;
    }
    return status;
}

extern "C" NTSTATUS CalabiEvtDeviceD0Exit(
    _In_ WDFDEVICE Device,
    _In_ WDF_POWER_DEVICE_STATE TargetState) {
    UNREFERENCED_PARAMETER(TargetState);
    DeviceContext* ctx = GetDeviceContext(Device);
    std::lock_guard<std::recursive_mutex> lock(ctx->mu);
    UnplugMonitorLocked(ctx);
    return STATUS_SUCCESS;
}

extern "C" VOID CalabiEvtDeviceCleanup(_In_ WDFOBJECT Object) {
    DeviceContext* ctx = GetDeviceContext(Object);
    {
        std::lock_guard<std::recursive_mutex> lock(ctx->mu);
        UnplugMonitorLocked(ctx);
    }
    ctx->~DeviceContext();
}

extern "C" VOID CalabiEvtMonitorCleanup(_In_ WDFOBJECT Object) {
    MonitorContext* mon_ctx = GetMonitorContext(Object);
    mon_ctx->processor.reset();
    mon_ctx->~MonitorContext();
}

extern "C" NTSTATUS CalabiEvtAdapterInitFinished(
    _In_ IDDCX_ADAPTER AdapterObject,
    _In_ const IDARG_IN_ADAPTER_INIT_FINISHED* pInArgs) {
    AdapterContext* adapter_ctx = GetAdapterContext(AdapterObject);
    if (!adapter_ctx || !adapter_ctx->dev_ctx) {
        return STATUS_INVALID_PARAMETER;
    }
    DeviceContext* ctx = adapter_ctx->dev_ctx;
    std::lock_guard<std::recursive_mutex> lock(ctx->mu);
    ctx->adapter = AdapterObject;
    ctx->adapter_ready = NT_SUCCESS(pInArgs->AdapterInitStatus);
    return STATUS_SUCCESS;
}

extern "C" NTSTATUS CalabiEvtAdapterCommitModes(
    _In_ IDDCX_ADAPTER AdapterObject,
    _In_ const IDARG_IN_COMMITMODES* pInArgs) {
    UNREFERENCED_PARAMETER(AdapterObject);
    UNREFERENCED_PARAMETER(pInArgs);
    return STATUS_SUCCESS;
}

extern "C" NTSTATUS CalabiEvtParseMonitorDescription(
    _In_ const IDARG_IN_PARSEMONITORDESCRIPTION* pInArgs,
    _Out_ IDARG_OUT_PARSEMONITORDESCRIPTION* pOutArgs) {
    UNREFERENCED_PARAMETER(pInArgs);
    // Delegate mode list generation to EvtMonitorGetDefaultModes.
    pOutArgs->MonitorModeBufferOutputCount = 0;
    pOutArgs->PreferredMonitorModeIdx = NO_PREFERRED_MODE;
    return STATUS_SUCCESS;
}

extern "C" NTSTATUS CalabiEvtMonitorGetDefaultModes(
    _In_ IDDCX_MONITOR MonitorObject,
    _In_ const IDARG_IN_GETDEFAULTDESCRIPTIONMODES* pInArgs,
    _Out_ IDARG_OUT_GETDEFAULTDESCRIPTIONMODES* pOutArgs) {
    MonitorContext* mon_ctx = GetMonitorContext(MonitorObject);
    DisplayModeSpec pref = {1920, 1080, 60};
    if (mon_ctx && mon_ctx->dev_ctx) {
        std::lock_guard<std::recursive_mutex> lock(mon_ctx->dev_ctx->mu);
        pref = mon_ctx->dev_ctx->mode;
    }
    auto modes = CollectModes(pref);
    pOutArgs->DefaultMonitorModeBufferOutputCount = static_cast<UINT>(modes.size());
    pOutArgs->PreferredMonitorModeIdx = 0;
    if (pInArgs->DefaultMonitorModeBufferInputCount == 0) {
        return STATUS_SUCCESS;
    }
    if (pInArgs->DefaultMonitorModeBufferInputCount < modes.size()) {
        return STATUS_BUFFER_TOO_SMALL;
    }
    for (size_t i = 0; i < modes.size(); ++i) {
        pInArgs->pDefaultMonitorModes[i] = MakeMonitorMode(
            modes[i].width,
            modes[i].height,
            modes[i].refresh_hz,
            IDDCX_MONITOR_MODE_ORIGIN_DRIVER);
    }
    return STATUS_SUCCESS;
}

extern "C" NTSTATUS CalabiEvtMonitorQueryTargetModes(
    _In_ IDDCX_MONITOR MonitorObject,
    _In_ const IDARG_IN_QUERYTARGETMODES* pInArgs,
    _Out_ IDARG_OUT_QUERYTARGETMODES* pOutArgs) {
    MonitorContext* mon_ctx = GetMonitorContext(MonitorObject);
    DisplayModeSpec pref = {1920, 1080, 60};
    if (mon_ctx && mon_ctx->dev_ctx) {
        std::lock_guard<std::recursive_mutex> lock(mon_ctx->dev_ctx->mu);
        pref = mon_ctx->dev_ctx->mode;
    }
    auto modes = CollectModes(pref);
    pOutArgs->TargetModeBufferOutputCount = static_cast<UINT>(modes.size());
    if (pInArgs->TargetModeBufferInputCount == 0) {
        return STATUS_SUCCESS;
    }
    if (pInArgs->TargetModeBufferInputCount < modes.size()) {
        return STATUS_BUFFER_TOO_SMALL;
    }
    for (size_t i = 0; i < modes.size(); ++i) {
        pInArgs->pTargetModes[i] = MakeTargetMode(modes[i].width, modes[i].height, modes[i].refresh_hz);
    }
    return STATUS_SUCCESS;
}

// Without a hardware cursor the OS draws the pointer into the desktop image, and the controller then
// shows two: the one in the picture and its own. The shape and position still reach the agent through
// Desktop Duplication, so the driver never reads them and nobody waits on the event.
static void EnableHardwareCursor(IDDCX_MONITOR monitor, MonitorContext* mon_ctx) {
    if (!mon_ctx->cursor_event) {
        mon_ctx->cursor_event = CreateEventW(nullptr, FALSE, FALSE, nullptr);
    }
    if (!mon_ctx->cursor_event) {
        return;
    }
    // A pointer larger than the limit falls back to software, so ask for the large accessibility sizes first.
    for (UINT edge : {256u, 128u}) {
        IDARG_IN_SETUP_HWCURSOR setup = {};
        setup.CursorInfo.Size = sizeof(setup.CursorInfo);
        setup.CursorInfo.ColorXorCursorSupport = IDDCX_XOR_CURSOR_SUPPORT_FULL; // the text I-beam
        setup.CursorInfo.AlphaCursorSupport = TRUE;
        setup.CursorInfo.MaxX = edge;
        setup.CursorInfo.MaxY = edge;
        setup.hNewCursorDataAvailable = mon_ctx->cursor_event;
        if (NT_SUCCESS(IddCxMonitorSetupHardwareCursor(monitor, &setup))) {
            return;
        }
    }
}

extern "C" NTSTATUS CalabiEvtMonitorAssignSwapChain(
    _In_ IDDCX_MONITOR MonitorObject,
    _In_ const IDARG_IN_SETSWAPCHAIN* pInArgs) {
    MonitorContext* mon_ctx = GetMonitorContext(MonitorObject);
    if (!mon_ctx) {
        return STATUS_INVALID_PARAMETER;
    }
    std::atomic<uint64_t>* counter = mon_ctx->dev_ctx ? &mon_ctx->dev_ctx->frames_processed : nullptr;
    mon_ctx->processor.reset();
    mon_ctx->processor = std::make_unique<SwapChainProcessor>(
        pInArgs->hSwapChain,
        pInArgs->hNextSurfaceAvailable,
        pInArgs->RenderAdapterLuid,
        counter);
    // Each committed mode starts over with a software cursor.
    EnableHardwareCursor(MonitorObject, mon_ctx);
    return STATUS_SUCCESS;
}

extern "C" NTSTATUS CalabiEvtMonitorUnassignSwapChain(
    _In_ IDDCX_MONITOR MonitorObject) {
    MonitorContext* mon_ctx = GetMonitorContext(MonitorObject);
    if (mon_ctx) {
        mon_ctx->processor.reset();
    }
    return STATUS_SUCCESS;
}

struct CallerAuthCtx {
    bool allowed;
};

static VOID EVT_CheckCallerPrivileged(_In_ WDFREQUEST Request, _In_opt_ PVOID Context) {
    UNREFERENCED_PARAMETER(Request);
    auto* auth = static_cast<CallerAuthCtx*>(Context);
    if (!auth) return;

    HANDLE token = nullptr;
    if (!OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, TRUE, &token)) {
        return;
    }

    SID_IDENTIFIER_AUTHORITY nt_auth = SECURITY_NT_AUTHORITY;
    PSID admin_sid = nullptr;
    PSID system_sid = nullptr;
    BOOL is_admin = FALSE;
    BOOL is_system = FALSE;
    if (AllocateAndInitializeSid(
            &nt_auth, 2, SECURITY_BUILTIN_DOMAIN_RID, DOMAIN_ALIAS_RID_ADMINS,
            0, 0, 0, 0, 0, 0, &admin_sid)) {
        CheckTokenMembership(token, admin_sid, &is_admin);
        FreeSid(admin_sid);
    }
    if (!is_admin && AllocateAndInitializeSid(
            &nt_auth, 1, SECURITY_LOCAL_SYSTEM_RID,
            0, 0, 0, 0, 0, 0, 0, &system_sid)) {
        CheckTokenMembership(token, system_sid, &is_system);
        FreeSid(system_sid);
    }
    CloseHandle(token);
    auth->allowed = (is_admin != FALSE) || (is_system != FALSE);
}

static bool IsCallerAdminOrSystem(WDFREQUEST Request) {
    CallerAuthCtx auth = {false};
    NTSTATUS st = WdfRequestImpersonate(
        Request,
        SecurityIdentification,
        EVT_CheckCallerPrivileged,
        &auth);
    return NT_SUCCESS(st) && auth.allowed;
}

extern "C" VOID CalabiEvtIddCxDeviceIoControl(
    _In_ WDFDEVICE Device,
    _In_ WDFREQUEST Request,
    _In_ size_t OutputBufferLength,
    _In_ size_t InputBufferLength,
    _In_ ULONG IoControlCode) {
    UNREFERENCED_PARAMETER(OutputBufferLength);
    UNREFERENCED_PARAMETER(InputBufferLength);

    DeviceContext* ctx = GetDeviceContext(Device);
    NTSTATUS status = STATUS_INVALID_DEVICE_REQUEST;
    size_t bytes_returned = 0;

    switch (IoControlCode) {
    case IOCTL_CALABI_VDD_GET_STATUS: {
        CalabiVddStatus* out = nullptr;
        status = WdfRequestRetrieveOutputBuffer(Request, sizeof(CalabiVddStatus), reinterpret_cast<PVOID*>(&out), nullptr);
        if (NT_SUCCESS(status)) {
            std::lock_guard<std::recursive_mutex> lock(ctx->mu);
            out->abi_version = CALABI_VDD_ABI_VERSION;
            out->adapter_ready = ctx->adapter_ready ? 1u : 0u;
            out->plugged = ctx->plugged ? 1u : 0u;
            out->width = ctx->plugged ? ctx->mode.width : 0u;
            out->height = ctx->plugged ? ctx->mode.height : 0u;
            out->refresh_hz = ctx->plugged ? ctx->mode.refresh_hz : 0u;
            out->frames_processed = ctx->frames_processed.load(std::memory_order_relaxed);
            bytes_returned = sizeof(CalabiVddStatus);
        }
        break;
    }
    case IOCTL_CALABI_VDD_UPDATE_MODES:
    case IOCTL_CALABI_VDD_PLUG_IN: {
        if (!IsCallerAdminOrSystem(Request)) {
            status = STATUS_ACCESS_DENIED;
            break;
        }
        CalabiVddMode* in = nullptr;
        status = WdfRequestRetrieveInputBuffer(Request, sizeof(CalabiVddMode), reinterpret_cast<PVOID*>(&in), nullptr);
        if (NT_SUCCESS(status)) {
            DisplayModeSpec mode = {};
            if (!NormalizeMode(*in, mode)) {
                status = STATUS_INVALID_PARAMETER;
            } else {
                std::lock_guard<std::recursive_mutex> lock(ctx->mu);
                status = IoControlCode == IOCTL_CALABI_VDD_UPDATE_MODES && !ctx->monitor
                    ? STATUS_DEVICE_NOT_READY : PlugInMonitorLocked(ctx, mode);
            }
        }
        break;
    }
    case IOCTL_CALABI_VDD_UNPLUG: {
        if (!IsCallerAdminOrSystem(Request)) {
            status = STATUS_ACCESS_DENIED;
            break;
        }
        std::lock_guard<std::recursive_mutex> lock(ctx->mu);
        status = UnplugMonitorLocked(ctx);
        break;
    }
    default:
        status = STATUS_INVALID_DEVICE_REQUEST;
        break;
    }

    WdfRequestCompleteWithInformation(Request, status, bytes_returned);
}
