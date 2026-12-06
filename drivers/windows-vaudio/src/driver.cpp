/*
 * omniput-vaudio: PortCls / WaveRT virtual audio driver skeleton for Windows.
 *
 * Exposes `\\.\OmniputVaudio` for user-mode `omniput-audio.exe` to create and
 * destroy virtual Render/Capture endpoints and exchange PCM ring-buffer frames.
 *
 * Note: Requires Windows Driver Kit (WDK) headers/libraries (`portcls.lib`,
 * `ntoskrnl.lib`, `ksguid.lib`) to compile into `omniput-vaudio.sys`.
 */

#define _KERNEL_MODE 1
#include <ntddk.h>
#include <portcls.h>
#include "../include/omniput_vaudio_ioctl.h"

#define OMNIPUT_VAUDIO_POOL_TAG 'OVmO'
#define MAX_VIRTUAL_ENDPOINTS   16
#define RING_CAPACITY_BYTES     (48000u * 2u * 2u) /* 1 second stereo i16 */

typedef struct _VIRTUAL_ENDPOINT {
    BOOLEAN       in_use;
    ULONG         endpoint_id;
    ULONG         kind;
    ULONG         sample_rate;
    USHORT        channels;
    USHORT        bits_per_sample;
    WCHAR         friendly_name[OMNIPUT_VAUDIO_MAX_NAME_LEN];
    PUCHAR        ring_buf;
    ULONG         read_pos;
    ULONG         write_pos;
    ULONG         buffered_bytes;
} VIRTUAL_ENDPOINT;

typedef struct _DRIVER_STATE {
    KSPIN_LOCK       lock;
    PDEVICE_OBJECT   control_dev;
    ULONG            next_endpoint_id;
    VIRTUAL_ENDPOINT endpoints[MAX_VIRTUAL_ENDPOINTS];
} DRIVER_STATE;

static DRIVER_STATE g_state = {0};

static VIRTUAL_ENDPOINT* FindEndpointLocked(ULONG id) {
    for (ULONG i = 0; i < MAX_VIRTUAL_ENDPOINTS; ++i) {
        if (g_state.endpoints[i].in_use && g_state.endpoints[i].endpoint_id == id) {
            return &g_state.endpoints[i];
        }
    }
    return NULL;
}

static ULONG CountActiveEndpointsLocked(void) {
    ULONG count = 0;
    for (ULONG i = 0; i < MAX_VIRTUAL_ENDPOINTS; ++i) {
        if (g_state.endpoints[i].in_use) {
            ++count;
        }
    }
    return count;
}

static ULONG RingWriteLocked(VIRTUAL_ENDPOINT* ep, const UCHAR* src, ULONG len) {
    if (!ep->ring_buf || len == 0) {
        return 0;
    }
    ULONG space = RING_CAPACITY_BYTES - ep->buffered_bytes;
    ULONG to_write = (len < space) ? len : space;
    for (ULONG i = 0; i < to_write; ++i) {
        ep->ring_buf[ep->write_pos] = src[i];
        ep->write_pos = (ep->write_pos + 1) % RING_CAPACITY_BYTES;
    }
    ep->buffered_bytes += to_write;
    return to_write;
}

static ULONG RingReadLocked(VIRTUAL_ENDPOINT* ep, UCHAR* dst, ULONG max_len) {
    if (!ep->ring_buf || max_len == 0) {
        return 0;
    }
    ULONG to_read = (max_len < ep->buffered_bytes) ? max_len : ep->buffered_bytes;
    for (ULONG i = 0; i < to_read; ++i) {
        dst[i] = ep->ring_buf[ep->read_pos];
        ep->read_pos = (ep->read_pos + 1) % RING_CAPACITY_BYTES;
    }
    ep->buffered_bytes -= to_read;
    return to_read;
}

static NTSTATUS HandleCreateEndpoint(PIRP irp, PIO_STACK_LOCATION stack, ULONG_PTR* info) {
    if (stack->Parameters.DeviceIoControl.InputBufferLength < sizeof(OMNIPUT_CREATE_ENDPOINT_REQ) ||
        stack->Parameters.DeviceIoControl.OutputBufferLength < sizeof(OMNIPUT_CREATE_ENDPOINT_RESP)) {
        return STATUS_BUFFER_TOO_SMALL;
    }

    auto* req = (OMNIPUT_CREATE_ENDPOINT_REQ*)irp->AssociatedIrp.SystemBuffer;
    if ((req->kind != OMNIPUT_ENDPOINT_RENDER && req->kind != OMNIPUT_ENDPOINT_CAPTURE) ||
        req->channels == 0 || req->channels > 2 || req->sample_rate < 8000) {
        return STATUS_INVALID_PARAMETER;
    }

    PUCHAR ring = (PUCHAR)ExAllocatePool2(POOL_FLAG_NON_PAGED, RING_CAPACITY_BYTES, OMNIPUT_VAUDIO_POOL_TAG);
    if (!ring) {
        return STATUS_INSUFFICIENT_RESOURCES;
    }

    KIRQL old_irql;
    KeAcquireSpinLock(&g_state.lock, &old_irql);

    VIRTUAL_ENDPOINT* slot = NULL;
    for (ULONG i = 0; i < MAX_VIRTUAL_ENDPOINTS; ++i) {
        if (!g_state.endpoints[i].in_use) {
            slot = &g_state.endpoints[i];
            break;
        }
    }
    if (!slot) {
        KeReleaseSpinLock(&g_state.lock, old_irql);
        ExFreePoolWithTag(ring, OMNIPUT_VAUDIO_POOL_TAG);
        return STATUS_INSUFFICIENT_RESOURCES;
    }

    RtlZeroMemory(slot, sizeof(*slot));
    slot->in_use = TRUE;
    slot->endpoint_id = ++g_state.next_endpoint_id;
    slot->kind = req->kind;
    slot->sample_rate = req->sample_rate;
    slot->channels = req->channels;
    slot->bits_per_sample = req->bits_per_sample;
    RtlCopyMemory(slot->friendly_name, req->friendly_name, sizeof(slot->friendly_name));
    slot->ring_buf = ring;

    ULONG assigned_id = slot->endpoint_id;
    KeReleaseSpinLock(&g_state.lock, old_irql);

    /*
     * TODO(wdmaudio): Register dynamic PortCls WaveRT + Topology subdevice
     * (`PcRegisterSubdevice`) for `assigned_id` so Windows Audio Endpoint
     * Builder exposes it as a system playback/recording device and routes its
     * cyclic WaveRT buffer to `slot->ring_buf`.
     */

    auto* resp = (OMNIPUT_CREATE_ENDPOINT_RESP*)irp->AssociatedIrp.SystemBuffer;
    resp->endpoint_id = assigned_id;
    *info = sizeof(OMNIPUT_CREATE_ENDPOINT_RESP);
    return STATUS_SUCCESS;
}

static NTSTATUS HandleDestroyEndpoint(PIRP irp, PIO_STACK_LOCATION stack) {
    if (stack->Parameters.DeviceIoControl.InputBufferLength < sizeof(OMNIPUT_DESTROY_ENDPOINT_REQ)) {
        return STATUS_BUFFER_TOO_SMALL;
    }
    auto* req = (OMNIPUT_DESTROY_ENDPOINT_REQ*)irp->AssociatedIrp.SystemBuffer;

    PUCHAR ring_to_free = NULL;
    KIRQL old_irql;
    KeAcquireSpinLock(&g_state.lock, &old_irql);
    VIRTUAL_ENDPOINT* ep = FindEndpointLocked(req->endpoint_id);
    if (!ep) {
        KeReleaseSpinLock(&g_state.lock, old_irql);
        return STATUS_NOT_FOUND;
    }
    ring_to_free = ep->ring_buf;
    RtlZeroMemory(ep, sizeof(*ep));
    KeReleaseSpinLock(&g_state.lock, old_irql);

    if (ring_to_free) {
        ExFreePoolWithTag(ring_to_free, OMNIPUT_VAUDIO_POOL_TAG);
    }
    return STATUS_SUCCESS;
}

static NTSTATUS ControlCreateClose(PDEVICE_OBJECT dev, PIRP irp) {
    UNREFERENCED_PARAMETER(dev);
    irp->IoStatus.Status = STATUS_SUCCESS;
    irp->IoStatus.Information = 0;
    IoCompleteRequest(irp, IO_NO_INCREMENT);
    return STATUS_SUCCESS;
}

static NTSTATUS ControlDeviceIoControl(PDEVICE_OBJECT dev, PIRP irp) {
    if (dev != g_state.control_dev) {
        return PcDispatchIrp(dev, irp);
    }

    PIO_STACK_LOCATION stack = IoGetCurrentIrpStackLocation(irp);
    ULONG code = stack->Parameters.DeviceIoControl.IoControlCode;
    ULONG_PTR info = 0;
    NTSTATUS status = STATUS_INVALID_DEVICE_REQUEST;

    switch (code) {
    case IOCTL_OMNIPUT_VAUDIO_GET_STATUS: {
        if (stack->Parameters.DeviceIoControl.OutputBufferLength < sizeof(OMNIPUT_VAUDIO_STATUS)) {
            status = STATUS_BUFFER_TOO_SMALL;
            break;
        }
        auto* out = (OMNIPUT_VAUDIO_STATUS*)irp->AssociatedIrp.SystemBuffer;
        KIRQL old_irql;
        KeAcquireSpinLock(&g_state.lock, &old_irql);
        out->protocol_version = OMNIPUT_VAUDIO_PROTOCOL_VER;
        out->active_endpoints = CountActiveEndpointsLocked();
        KeReleaseSpinLock(&g_state.lock, old_irql);
        info = sizeof(OMNIPUT_VAUDIO_STATUS);
        status = STATUS_SUCCESS;
        break;
    }
    case IOCTL_OMNIPUT_VAUDIO_CREATE_ENDPOINT:
        status = HandleCreateEndpoint(irp, stack, &info);
        break;
    case IOCTL_OMNIPUT_VAUDIO_DESTROY_ENDPOINT:
        status = HandleDestroyEndpoint(irp, stack);
        break;
    case IOCTL_OMNIPUT_VAUDIO_WRITE_PCM: {
        ULONG in_len = stack->Parameters.DeviceIoControl.InputBufferLength;
        if (in_len < sizeof(OMNIPUT_PCM_HEADER)) {
            status = STATUS_BUFFER_TOO_SMALL;
            break;
        }
        auto* hdr = (OMNIPUT_PCM_HEADER*)irp->AssociatedIrp.SystemBuffer;
        if (in_len < sizeof(OMNIPUT_PCM_HEADER) + hdr->byte_count) {
            status = STATUS_INVALID_PARAMETER;
            break;
        }
        const UCHAR* pcm = (const UCHAR*)(hdr + 1);
        KIRQL old_irql;
        KeAcquireSpinLock(&g_state.lock, &old_irql);
        VIRTUAL_ENDPOINT* ep = FindEndpointLocked(hdr->endpoint_id);
        if (!ep) {
            KeReleaseSpinLock(&g_state.lock, old_irql);
            status = STATUS_NOT_FOUND;
            break;
        }
        info = RingWriteLocked(ep, pcm, hdr->byte_count);
        KeReleaseSpinLock(&g_state.lock, old_irql);
        status = STATUS_SUCCESS;
        break;
    }
    case IOCTL_OMNIPUT_VAUDIO_READ_PCM: {
        ULONG in_len = stack->Parameters.DeviceIoControl.InputBufferLength;
        ULONG out_len = stack->Parameters.DeviceIoControl.OutputBufferLength;
        if (in_len < sizeof(OMNIPUT_PCM_HEADER) || out_len < sizeof(OMNIPUT_PCM_HEADER)) {
            status = STATUS_BUFFER_TOO_SMALL;
            break;
        }
        auto* in_hdr = (OMNIPUT_PCM_HEADER*)irp->AssociatedIrp.SystemBuffer;
        ULONG ep_id = in_hdr->endpoint_id;
        ULONG max_bytes = out_len - sizeof(OMNIPUT_PCM_HEADER);

        KIRQL old_irql;
        KeAcquireSpinLock(&g_state.lock, &old_irql);
        VIRTUAL_ENDPOINT* ep = FindEndpointLocked(ep_id);
        if (!ep) {
            KeReleaseSpinLock(&g_state.lock, old_irql);
            status = STATUS_NOT_FOUND;
            break;
        }
        auto* out_hdr = (OMNIPUT_PCM_HEADER*)irp->AssociatedIrp.SystemBuffer;
        UCHAR* out_pcm = (UCHAR*)(out_hdr + 1);
        ULONG read_bytes = RingReadLocked(ep, out_pcm, max_bytes);
        out_hdr->endpoint_id = ep_id;
        out_hdr->byte_count = read_bytes;
        KeReleaseSpinLock(&g_state.lock, old_irql);

        info = sizeof(OMNIPUT_PCM_HEADER) + read_bytes;
        status = STATUS_SUCCESS;
        break;
    }
    default:
        break;
    }

    irp->IoStatus.Status = status;
    irp->IoStatus.Information = info;
    IoCompleteRequest(irp, IO_NO_INCREMENT);
    return status;
}

static NTSTATUS StartDevice(PDEVICE_OBJECT fdo, PIRP irp, PRESOURCELIST resources) {
    UNREFERENCED_PARAMETER(fdo);
    UNREFERENCED_PARAMETER(irp);
    UNREFERENCED_PARAMETER(resources);
    return STATUS_SUCCESS;
}

static NTSTATUS AddDevice(PDRIVER_OBJECT driver_obj, PDEVICE_OBJECT pdo) {
    return PcAddAdapterDevice(driver_obj, pdo, StartDevice, MAX_VIRTUAL_ENDPOINTS, 0);
}

static VOID DriverUnload(PDRIVER_OBJECT driver_obj) {
    UNICODE_STRING symlink;
    RtlInitUnicodeString(&symlink, OMNIPUT_VAUDIO_SYMLINK_NAME);
    IoDeleteSymbolicLink(&symlink);

    if (g_state.control_dev) {
        IoDeleteDevice(g_state.control_dev);
        g_state.control_dev = NULL;
    }
    for (ULONG i = 0; i < MAX_VIRTUAL_ENDPOINTS; ++i) {
        if (g_state.endpoints[i].ring_buf) {
            ExFreePoolWithTag(g_state.endpoints[i].ring_buf, OMNIPUT_VAUDIO_POOL_TAG);
            g_state.endpoints[i].ring_buf = NULL;
        }
    }
    UNREFERENCED_PARAMETER(driver_obj);
}

extern "C" NTSTATUS DriverEntry(PDRIVER_OBJECT driver_obj, PUNICODE_STRING reg_path) {
    KeInitializeSpinLock(&g_state.lock);

    NTSTATUS status = PcInitializeAdapterDriver(driver_obj, reg_path, AddDevice);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    driver_obj->DriverUnload = DriverUnload;
    driver_obj->MajorFunction[IRP_MJ_CREATE] = ControlCreateClose;
    driver_obj->MajorFunction[IRP_MJ_CLOSE] = ControlCreateClose;
    driver_obj->MajorFunction[IRP_MJ_DEVICE_CONTROL] = ControlDeviceIoControl;

    UNICODE_STRING dev_name;
    UNICODE_STRING symlink;
    RtlInitUnicodeString(&dev_name, OMNIPUT_VAUDIO_DEVICE_NAME);
    RtlInitUnicodeString(&symlink, OMNIPUT_VAUDIO_SYMLINK_NAME);

    status = IoCreateDevice(
        driver_obj,
        0,
        &dev_name,
        FILE_DEVICE_OMNIPUT_VAUDIO,
        FILE_DEVICE_SECURE_OPEN,
        FALSE,
        &g_state.control_dev
    );
    if (!NT_SUCCESS(status)) {
        return status;
    }

    status = IoCreateSymbolicLink(&symlink, &dev_name);
    if (!NT_SUCCESS(status)) {
        IoDeleteDevice(g_state.control_dev);
        g_state.control_dev = NULL;
        return status;
    }

    return STATUS_SUCCESS;
}
