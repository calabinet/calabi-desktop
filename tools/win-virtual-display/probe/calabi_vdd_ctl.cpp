// CLI control & probe utility for Calabi Virtual Display Driver.
// Supports:
//   calabi-vdd-ctl status
//   calabi-vdd-ctl plug <width> <height> [refresh_hz]
//   calabi-vdd-ctl unplug
//   calabi-vdd-ctl list-displays
//   calabi-vdd-ctl install <path-to-CalabiVirtualDisplay.inf>
//   calabi-vdd-ctl uninstall

#define UNICODE
#define _UNICODE
#define WIN32_LEAN_AND_MEAN

#include <windows.h>
#include <initguid.h>
#include <setupapi.h>
#include <newdev.h>
#include <devguid.h>
#include <devpkey.h>
#include <cfgmgr32.h>
#include <shlobj.h>
#pragma comment(lib, "shell32.lib")

#include <algorithm>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <string>
#include <vector>

#include "../include/calabi_vdd_ioctl.h"

namespace {

constexpr wchar_t kHardwareId[] = L"Root\\CalabiVirtualDisplay";

std::wstring FindDevicePath() {
    HDEVINFO info = SetupDiGetClassDevsW(
        &GUID_DEVINTERFACE_CALABI_VDD,
        nullptr,
        nullptr,
        DIGCF_PRESENT | DIGCF_DEVICEINTERFACE);
    if (info == INVALID_HANDLE_VALUE) {
        return {};
    }

    SP_DEVICE_INTERFACE_DATA iface = {};
    iface.cbSize = sizeof(iface);
    std::wstring result;
    if (SetupDiEnumDeviceInterfaces(info, nullptr, &GUID_DEVINTERFACE_CALABI_VDD, 0, &iface)) {
        DWORD needed = 0;
        SetupDiGetDeviceInterfaceDetailW(info, &iface, nullptr, 0, &needed, nullptr);
        if (needed > 0) {
            std::vector<uint8_t> buf(needed);
            auto* detail = reinterpret_cast<SP_DEVICE_INTERFACE_DETAIL_DATA_W*>(buf.data());
            detail->cbSize = sizeof(SP_DEVICE_INTERFACE_DETAIL_DATA_W);
            if (SetupDiGetDeviceInterfaceDetailW(info, &iface, detail, needed, nullptr, nullptr)) {
                result = detail->DevicePath;
            }
        }
    }
    SetupDiDestroyDeviceInfoList(info);
    return result;
}

HANDLE OpenVddDevice() {
    std::wstring path = FindDevicePath();
    if (path.empty()) {
        std::fprintf(stderr, "error: Calabi Virtual Display device interface not found (is the driver installed & started?)\n");
        return INVALID_HANDLE_VALUE;
    }
    HANDLE h = CreateFileW(
        path.c_str(),
        GENERIC_READ | GENERIC_WRITE,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        nullptr,
        OPEN_EXISTING,
        FILE_ATTRIBUTE_NORMAL,
        nullptr);
    if (h == INVALID_HANDLE_VALUE) {
        std::fprintf(stderr, "error: CreateFileW(%ls) failed: %lu\n", path.c_str(), GetLastError());
    }
    return h;
}

int CmdStatus(bool requireReady = false) {
    HANDLE h = OpenVddDevice();
    if (h == INVALID_HANDLE_VALUE) return 1;
    CalabiVddStatus st = {};
    DWORD returned = 0;
    BOOL ok = DeviceIoControl(h, IOCTL_CALABI_VDD_GET_STATUS, nullptr, 0, &st, sizeof(st), &returned, nullptr);
    DWORD err = GetLastError();
    CloseHandle(h);
    if (!ok || returned != sizeof(st)) {
        std::fprintf(stderr, "error: IOCTL_CALABI_VDD_GET_STATUS failed: %lu\n", err);
        return 1;
    }
    std::printf(
        "abi=%u adapter_ready=%u plugged=%u mode=%ux%u@%uHz frames=%llu\n",
        st.abi_version,
        st.adapter_ready,
        st.plugged,
        st.width,
        st.height,
        st.refresh_hz,
        static_cast<unsigned long long>(st.frames_processed));
    return requireReady && (!st.adapter_ready || st.abi_version != CALABI_VDD_ABI_VERSION) ? 1 : 0;
}

int CmdPlug(uint32_t w, uint32_t h, uint32_t hz) {
    HANDLE dev = OpenVddDevice();
    if (dev == INVALID_HANDLE_VALUE) return 1;
    CalabiVddMode req = {w, h, hz, 0};
    DWORD returned = 0;
    BOOL ok = DeviceIoControl(dev, IOCTL_CALABI_VDD_PLUG_IN, &req, sizeof(req), nullptr, 0, &returned, nullptr);
    DWORD err = GetLastError();
    CloseHandle(dev);
    if (!ok) {
        std::fprintf(stderr, "error: IOCTL_CALABI_VDD_PLUG_IN(%ux%u@%u) failed: %lu\n", w, h, hz, err);
        return 1;
    }
    std::printf("plugged %ux%u@%uHz\n", w, h, hz == 0 ? 60u : hz);
    return 0;
}

int CmdUnplug() {
    HANDLE dev = OpenVddDevice();
    if (dev == INVALID_HANDLE_VALUE) return 1;
    DWORD returned = 0;
    BOOL ok = DeviceIoControl(dev, IOCTL_CALABI_VDD_UNPLUG, nullptr, 0, nullptr, 0, &returned, nullptr);
    DWORD err = GetLastError();
    CloseHandle(dev);
    if (!ok) {
        std::fprintf(stderr, "error: IOCTL_CALABI_VDD_UNPLUG failed: %lu\n", err);
        return 1;
    }
    std::printf("unplugged\n");
    return 0;
}

int CmdListDisplays() {
    DISPLAY_DEVICEW dd = {};
    dd.cb = sizeof(dd);
    int found = 0;
    for (DWORD i = 0; EnumDisplayDevicesW(nullptr, i, &dd, 0); ++i) {
        if ((dd.StateFlags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP) == 0) {
            continue;
        }
        DEVMODEW dm = {};
        dm.dmSize = sizeof(dm);
        if (EnumDisplaySettingsW(dd.DeviceName, ENUM_CURRENT_SETTINGS, &dm)) {
            std::printf(
                "[%d] %ls (%ls) %lux%lu@%luHz pos=(%ld,%ld)%s\n",
                found++,
                dd.DeviceName,
                dd.DeviceString,
                dm.dmPelsWidth,
                dm.dmPelsHeight,
                dm.dmDisplayFrequency,
                dm.dmPosition.x,
                dm.dmPosition.y,
                (dd.StateFlags & DISPLAY_DEVICE_PRIMARY_DEVICE) ? " [PRIMARY]" : "");
        }
    }
    if (found == 0) {
        std::printf("(no attached displays)\n");
    }
    return 0;
}

// Match by hardware ID even if an earlier installation registered a node
// whose UMDF interface never started. Never remove other root display adapters.
int Devices(bool remove, bool presentOnly = false, bool checkVersion = false) {
    HDEVINFO info = SetupDiGetClassDevsW(&GUID_DEVCLASS_DISPLAY, nullptr, nullptr,
                                        presentOnly ? DIGCF_PRESENT : 0);
    if (info == INVALID_HANDLE_VALUE) return -1;
    SP_DEVINFO_DATA dev = {};
    dev.cbSize = sizeof(dev);
    int count = 0;
    for (DWORD i = 0;; ++i) {
        if (!SetupDiEnumDeviceInfo(info, i, &dev)) {
            if (GetLastError() != ERROR_NO_MORE_ITEMS) count = -1;
            break;
        }
        wchar_t ids[1024] = {};
        if (!SetupDiGetDeviceRegistryPropertyW(info, &dev, SPDRP_HARDWAREID, nullptr,
                reinterpret_cast<PBYTE>(ids), sizeof(ids) - sizeof(wchar_t), nullptr)) {
            if (GetLastError() == ERROR_INVALID_DATA) continue;
            count = -1;
            break;
        }
        if (_wcsicmp(ids, kHardwareId)) continue;
        if (checkVersion) {
            DEVPROPTYPE type = 0;
            wchar_t version[128] = {};
            if (!SetupDiGetDevicePropertyW(info, &dev, &DEVPKEY_Device_DriverVersion, &type,
                    reinterpret_cast<PBYTE>(version), sizeof(version) - sizeof(wchar_t), nullptr, 0) ||
                type != DEVPROP_TYPE_STRING) {
                count = -1;
                break;
            }
            unsigned a, b, c, d;
            if (swscanf_s(version, L"%u.%u.%u.%u", &a, &b, &c, &d) != 4 ||
                !a || (a == 1 && !b && !c && !d)) {
                std::fprintf(stderr, "Unsupported active driver version: %ls\n", version);
                count = -1;
                break;
            }
        }
        ++count;
        if (remove && !SetupDiCallClassInstaller(DIF_REMOVE, info, &dev)) {
            std::fprintf(stderr, "DIF_REMOVE failed: %lu\n", GetLastError());
            count = -1;
            break;
        }
    }
    SetupDiDestroyDeviceInfoList(info);
    return count;
}

bool IsCalabiInf(const wchar_t* path) {
    HINF inf = SetupOpenInfFileW(path, L"Display", INF_STYLE_WIN4, nullptr);
    if (inf == INVALID_HANDLE_VALUE) return false;
    auto equals = [&](const wchar_t* section, const wchar_t* key, DWORD field, const wchar_t* expected) {
        INFCONTEXT line = {};
        wchar_t value[256] = {};
        return SetupFindFirstLineW(inf, section, key, &line) &&
               SetupGetStringFieldW(&line, field, value, ARRAYSIZE(value), nullptr) &&
               !_wcsicmp(value, expected);
    };
    bool match = equals(L"Version", L"Provider", 1, L"Calabi") &&
                 equals(L"Version", L"CatalogFile", 1, L"CalabiVirtualDisplay.cat") &&
                 equals(L"Standard.NTamd64", nullptr, 1, L"CalabiVdd_Install") &&
                 equals(L"Standard.NTamd64", nullptr, 2, kHardwareId);
    SetupCloseInfFile(inf);
    return match;
}

// Resolve published OEM names from the actual INF files. Localized pnputil
// output does not reliably associate a published name with an original name.
int DriverPackages(bool remove, std::vector<std::wstring>* snapshot = nullptr,
                   const std::vector<std::wstring>* preserve = nullptr) {
    wchar_t windows[MAX_PATH] = {};
    UINT len = GetWindowsDirectoryW(windows, ARRAYSIZE(windows));
    if (!len || len >= ARRAYSIZE(windows)) return 1;
    std::wstring dir = std::wstring(windows) + L"\\INF\\";
    WIN32_FIND_DATAW entry = {};
    HANDLE search = FindFirstFileW((dir + L"oem*.inf").c_str(), &entry);
    if (search == INVALID_HANDLE_VALUE) return GetLastError() == ERROR_FILE_NOT_FOUND ? 0 : 1;
    std::vector<std::wstring> packages;
    do {
        const wchar_t* digits = entry.cFileName + 3;
        size_t n = wcsspn(digits, L"0123456789");
        if (n && !_wcsicmp(digits + n, L".inf") && IsCalabiInf((dir + entry.cFileName).c_str()))
            packages.emplace_back(entry.cFileName);
    } while (FindNextFileW(search, &entry));
    DWORD error = GetLastError();
    FindClose(search);
    if (error != ERROR_NO_MORE_FILES) return 1;
    if (snapshot) {
        *snapshot = packages;
        return 0;
    }
    for (auto& name : packages) {
        if (preserve && std::find(preserve->begin(), preserve->end(), name) != preserve->end()) continue;
        std::printf("CalabiVirtualDisplay: %ls\n", name.c_str());
        if (remove && !SetupUninstallOEMInfW(name.c_str(), 0, nullptr)) {
            std::fprintf(stderr, "remove %ls failed: %lu\n", name.c_str(), GetLastError());
            return 1;
        }
    }
    return 0;
}

int CmdUninstall() {
    int removed = Devices(true);
    if (removed < 0) return 1;
    std::printf("removed %d CalabiVirtualDisplay device node(s)\n", removed);
    return DriverPackages(true);
}

int CmdInstall(const wchar_t* inf_path) {
    wchar_t full_inf[MAX_PATH] = {};
    DWORD len = GetFullPathNameW(inf_path, MAX_PATH, full_inf, nullptr);
    if (!len || len >= MAX_PATH || !IsCalabiInf(full_inf)) {
        std::fprintf(stderr, "error: invalid INF path\n");
        return 1;
    }

    // Create Root\CalabiVirtualDisplay device node if not already present.
    // Snapshot before registering a device. If Windows stages an INF but
    // refuses to start the driver, undo only packages added by this attempt.
    std::vector<std::wstring> previous;
    if (DriverPackages(false, &previous)) return 1;
    int existing = Devices(false, true);
    if (existing < 0) return 1;
    HDEVINFO created = INVALID_HANDLE_VALUE;
    SP_DEVINFO_DATA registered = {};
    if (!existing) {
        GUID class_guid = GUID_DEVCLASS_DISPLAY;
        HDEVINFO info = SetupDiCreateDeviceInfoList(&class_guid, nullptr);
        if (info == INVALID_HANDLE_VALUE) {
            std::fprintf(stderr, "error: SetupDiCreateDeviceInfoList failed: %lu\n", GetLastError());
            return 1;
        }
        SP_DEVINFO_DATA dev = {};
        dev.cbSize = sizeof(dev);
        if (!SetupDiCreateDeviceInfoW(info, L"Display", &class_guid, L"Calabi Virtual Display Adapter", nullptr, DICD_GENERATE_ID, &dev)) {
            std::fprintf(stderr, "error: SetupDiCreateDeviceInfoW failed: %lu\n", GetLastError());
            SetupDiDestroyDeviceInfoList(info);
            return 1;
        }
        wchar_t hwid_multi[64] = {};
        wcscpy_s(hwid_multi, kHardwareId);
        DWORD hwid_bytes = static_cast<DWORD>((wcslen(kHardwareId) + 2) * sizeof(wchar_t));
        if (!SetupDiSetDeviceRegistryPropertyW(info, &dev, SPDRP_HARDWAREID, reinterpret_cast<const BYTE*>(hwid_multi), hwid_bytes) ||
            !SetupDiCallClassInstaller(DIF_REGISTERDEVICE, info, &dev)) {
            std::fprintf(stderr, "error: register root device failed: %lu\n", GetLastError());
            SetupDiDestroyDeviceInfoList(info);
            return 1;
        }
        created = info;
        registered = dev;
    }

    BOOL reboot = FALSE;
    BOOL updated = UpdateDriverForPlugAndPlayDevicesW(nullptr, kHardwareId, full_inf,
                                                     INSTALLFLAG_NONINTERACTIVE, &reboot);
    DWORD err = updated ? ERROR_SUCCESS : GetLastError();
    // An equal or higher-ranked installed driver may already be selected.
    bool ok = updated || (existing && err == ERROR_NO_MORE_ITEMS);
    if (ok && !reboot) {
        ok = false;
        for (int i = 0; i < 40; ++i) {
            if (!FindDevicePath().empty() && CmdStatus(true) == 0) {
                ok = Devices(false, true, true) == 1;
                break;
            }
            Sleep(250);
        }
    }
    bool cleanupPending = false;
    if (created != INVALID_HANDLE_VALUE) {
        if (!ok && !SetupDiCallClassInstaller(DIF_REMOVE, created, &registered)) {
            std::fprintf(stderr, "rollback of new node failed: %lu\n", GetLastError());
            cleanupPending = true;
        }
        SetupDiDestroyDeviceInfoList(created);
    }
    if (!ok) {
        std::fprintf(stderr, "CalabiVirtualDisplay install/start failed (0x%08lX)\n", err);
        if (DriverPackages(true, nullptr, &previous)) cleanupPending = true;
        // Tell the lab installer to retry cleanup on removal if we were the
        // first owner. Never claim an unrelated pre-existing installation.
        return cleanupPending && !existing && previous.empty() ? 11 : 1;
    }
    return reboot ? ERROR_SUCCESS_REBOOT_REQUIRED : 0;
}

int Maintain(const wchar_t* inf) {
    wchar_t data[MAX_PATH] = {};
    if (FAILED(SHGetFolderPathW(nullptr, CSIDL_COMMON_APPDATA, nullptr, 0, data))) return 1;
    std::wstring dir = std::wstring(data) + L"\\Calabi";
    if (!CreateDirectoryW(dir.c_str(), nullptr) && GetLastError() != ERROR_ALREADY_EXISTS) return 1;
    // Same exclusive lease as VddSession. Never interrupt an active session
    // or delete the adapter needed by a pending privacy recovery.
    std::wstring base = dir + L"\\remote-display-restore.";
    HANDLE lease = CreateFileW((base + L"lock").c_str(), GENERIC_WRITE, 0, nullptr,
                               OPEN_ALWAYS, FILE_ATTRIBUTE_NORMAL, nullptr);
    if (lease == INVALID_HANDLE_VALUE) {
        std::fprintf(stderr, "display session busy (%lu)\n", GetLastError());
        return 1;
    }
    int result = 1;
    if (GetFileAttributesW((base + L"json").c_str()) == INVALID_FILE_ATTRIBUTES &&
        GetLastError() == ERROR_FILE_NOT_FOUND) {
        result = inf ? CmdInstall(inf) : CmdUninstall();
    } else {
        std::fprintf(stderr, "display recovery pending\n");
    }
    CloseHandle(lease);
    if (!inf && !result) DeleteFileW((base + L"lock").c_str());
    return result;
}

} // namespace

int wmain(int argc, wchar_t** argv) {
    if (argc < 2) {
        std::fprintf(stderr, "usage: calabi-vdd-ctl <status|plug <w> <h> [hz]|unplug|list-displays|packages|check-inf <inf>|install <inf>|uninstall>\n");
        return 2;
    }
    if (_wcsicmp(argv[1], L"packages") == 0) return DriverPackages(false);
    if (_wcsicmp(argv[1], L"check-inf") == 0 && argc == 3) return IsCalabiInf(argv[2]) ? 0 : 1;
    if (_wcsicmp(argv[1], L"status") == 0) return CmdStatus();
    if (_wcsicmp(argv[1], L"unplug") == 0) return CmdUnplug();
    if (_wcsicmp(argv[1], L"list-displays") == 0) return CmdListDisplays();
    if (_wcsicmp(argv[1], L"uninstall") == 0) return Maintain(nullptr);
    if (_wcsicmp(argv[1], L"plug") == 0 && argc >= 4) {
        uint32_t w = static_cast<uint32_t>(_wtoi(argv[2]));
        uint32_t h = static_cast<uint32_t>(_wtoi(argv[3]));
        uint32_t hz = argc >= 5 ? static_cast<uint32_t>(_wtoi(argv[4])) : 60u;
        return CmdPlug(w, h, hz);
    }
    if (_wcsicmp(argv[1], L"install") == 0 && argc >= 3) {
        return Maintain(argv[2]);
    }
    std::fprintf(stderr, "invalid arguments\n");
    return 2;
}
