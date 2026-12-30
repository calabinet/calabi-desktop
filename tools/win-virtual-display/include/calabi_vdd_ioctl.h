#pragma once

#include <stdint.h>

#ifndef CTL_CODE
#include <winioctl.h>
#endif

// Device interface GUID for Calabi Virtual Display Driver (UMDF 2.0 / IddCx 1.4):
// {C41AB101-7D2E-4F90-8A55-9B3C4E12D001}
// Shared between the UMDF driver, C++ CLI probe, and Rust win-remote-agent.
#ifdef DEFINE_GUID
DEFINE_GUID(
    GUID_DEVINTERFACE_CALABI_VDD,
    0xc41ab101, 0x7d2e, 0x4f90,
    0x8a, 0x55, 0x9b, 0x3c, 0x4e, 0x12, 0xd0, 0x01
);
#endif

#define CALABI_VDD_ABI_VERSION 1u

#define CALABI_VDD_MIN_WIDTH   320u
#define CALABI_VDD_MAX_WIDTH   4096u
#define CALABI_VDD_MIN_HEIGHT  320u
#define CALABI_VDD_MAX_HEIGHT  4096u
#define CALABI_VDD_MAX_PIXELS  32000000u

#define IOCTL_CALABI_VDD_GET_STATUS \
    CTL_CODE(FILE_DEVICE_UNKNOWN, 0x800, METHOD_BUFFERED, FILE_ANY_ACCESS)

#define IOCTL_CALABI_VDD_PLUG_IN \
    CTL_CODE(FILE_DEVICE_UNKNOWN, 0x801, METHOD_BUFFERED, FILE_ANY_ACCESS)

#define IOCTL_CALABI_VDD_UNPLUG \
    CTL_CODE(FILE_DEVICE_UNKNOWN, 0x802, METHOD_BUFFERED, FILE_ANY_ACCESS)

// In-place only. Older drivers reject this rather than disconnecting the monitor.
#define IOCTL_CALABI_VDD_UPDATE_MODES \
    CTL_CODE(FILE_DEVICE_UNKNOWN, 0x803, METHOD_BUFFERED, FILE_ANY_ACCESS)

#pragma pack(push, 1)

typedef struct CalabiVddMode {
    uint32_t width;      // Even pixel width in [320..4096]
    uint32_t height;     // Even pixel height in [320..4096]
    uint32_t refresh_hz; // 30, 60, or 120 (0 defaults to 60)
    uint32_t flags;      // Reserved, must be 0
} CalabiVddMode;

typedef struct CalabiVddStatus {
    uint32_t abi_version;
    uint32_t adapter_ready; // 1 when IddCx adapter finished initialization
    uint32_t plugged;       // 1 when a virtual monitor is currently attached
    uint32_t width;
    uint32_t height;
    uint32_t refresh_hz;
    uint64_t frames_processed;
} CalabiVddStatus;

#pragma pack(pop)
