// Virtual pen of omniput: a UMDF 2 HID minidriver with two collections. An
// application writes pen reports to the vendor-defined one, and Windows sees
// them come out of the pen. It runs in user mode, so a fault here cannot take
// Windows down. Its structure follows Microsoft's `vhidmini2` sample.
#include <windows.h>
#include <wdf.h>
#include <hidport.h>
#include "report.h"

#define RING 256

typedef struct _DEVICE_CONTEXT {
    WDFQUEUE    Reads;      // pended IOCTL_HID_READ_REPORT requests
    WDFWAITLOCK Lock;
    PEN_REPORT  Ring[RING]; // samples no read has picked up yet
    ULONG       Head;
    ULONG       Count;
} DEVICE_CONTEXT, *PDEVICE_CONTEXT;
WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(DEVICE_CONTEXT, GetContext)

DRIVER_INITIALIZE DriverEntry;
EVT_WDF_DRIVER_DEVICE_ADD EvtDeviceAdd;
EVT_WDF_IO_QUEUE_IO_DEVICE_CONTROL EvtIoDeviceControl;

static UCHAR ReportDescriptor[] = {
    0x05, 0x0D,                   // Usage Page (Digitizer)
    0x09, 0x02,                   // Usage (Pen)
    0xA1, 0x01,                   // Collection (Application)
    0x85, REPORT_ID_PEN,          //   Report ID
    0x09, 0x20,                   //   Usage (Stylus)
    0xA1, 0x00,                   //   Collection (Physical)
    0x09, 0x42,                   //     Tip Switch
    0x09, 0x44,                   //     Barrel Switch
    0x09, 0x3C,                   //     Invert
    0x09, 0x45,                   //     Eraser
    0x09, 0x32,                   //     In Range
    0x09, 0x5A,                   //     Secondary Barrel Switch
    0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x06, 0x81, 0x02,
    0x95, 0x02, 0x81, 0x03,       //     Padding
    0x05, 0x01,                   //     Usage Page (Generic Desktop)
    0x27, 0xFF, 0xFF, 0x00, 0x00, //     Logical Maximum (65535)
    0x35, 0x00,                   //     Physical Minimum (0)
    0x55, 0x0E, 0x65, 0x11,       //     Unit: 0.01 cm
    0x75, 0x10, 0x95, 0x01,
    0x46, 0xD8, 0x13,             //     Physical Maximum (50.80 cm)
    0x09, 0x30, 0x81, 0x02,       //     X
    0x46, 0x2A, 0x0B,             //     Physical Maximum (28.58 cm)
    0x09, 0x31, 0x81, 0x02,       //     Y
    0x45, 0x00, 0x55, 0x00, 0x65, 0x00,
    0x05, 0x0D,                   //     Usage Page (Digitizer)
    0x26, 0xFF, 0x1F,             //     Logical Maximum (8191)
    0x09, 0x30, 0x81, 0x02,       //     Tip Pressure
    0x16, 0xD8, 0xDC, 0x26, 0x28, 0x23, // Logical -9000..9000
    0x36, 0xD8, 0xDC, 0x46, 0x28, 0x23, // Physical -9000..9000
    0x55, 0x0E, 0x65, 0x14,       //     Unit: 0.01 degree
    0x09, 0x3D, 0x81, 0x02,       //     X Tilt
    0x09, 0x3E, 0x81, 0x02,       //     Y Tilt
    0xC0,
    0xC0,
    0x06, 0x00, 0xFF,             // Usage Page (Vendor Defined)
    0x09, 0x01,                   // Usage 1
    0xA1, 0x01,                   // Collection (Application)
    0x85, REPORT_ID_FEED,         //   Report ID
    0x09, 0x02,
    0x15, 0x00, 0x26, 0xFF, 0x00, 0x35, 0x00, 0x45, 0x00, 0x55, 0x00, 0x65, 0x00,
    0x75, 0x08, 0x95, sizeof(PEN_REPORT) - 1,
    0x91, 0x02,                   //   Output: the pen report without its ID
    0xC0,
};

static HID_DESCRIPTOR HidDescriptor = {
    0x09, 0x21, 0x0100, 0x00, 0x01, { { 0x22, sizeof(ReportDescriptor) } }
};

static NTSTATUS CopyOut(WDFREQUEST Request, const void *Data, size_t Size)
{
    WDFMEMORY memory;
    size_t available;
    NTSTATUS status = WdfRequestRetrieveOutputMemory(Request, &memory);
    if (!NT_SUCCESS(status)) return status;
    WdfMemoryGetBuffer(memory, &available);
    if (available < Size) return STATUS_INVALID_BUFFER_SIZE;
    status = WdfMemoryCopyFromBuffer(memory, 0, (PVOID)Data, Size);
    if (NT_SUCCESS(status)) WdfRequestSetInformation(Request, Size);
    return status;
}

// Hands queued samples to pended reads, oldest first.
static void Deliver(PDEVICE_CONTEXT ctx)
{
    WdfWaitLockAcquire(ctx->Lock, NULL);
    while (ctx->Count > 0) {
        WDFREQUEST read;
        NTSTATUS status;
        if (!NT_SUCCESS(WdfIoQueueRetrieveNextRequest(ctx->Reads, &read))) break;
        status = CopyOut(read, &ctx->Ring[ctx->Head], sizeof(PEN_REPORT));
        ctx->Head = (ctx->Head + 1) % RING;
        ctx->Count--;
        WdfRequestComplete(read, status);
    }
    WdfWaitLockRelease(ctx->Lock);
}

static NTSTATUS Feed(PDEVICE_CONTEXT ctx, WDFREQUEST Request)
{
    WDFMEMORY memory;
    size_t size;
    const UCHAR *data;
    NTSTATUS status = WdfRequestRetrieveInputMemory(Request, &memory);
    if (!NT_SUCCESS(status)) return status;
    data = WdfMemoryGetBuffer(memory, &size);
    if (size < sizeof(PEN_REPORT) || data[0] != REPORT_ID_FEED) return STATUS_INVALID_PARAMETER;

    WdfWaitLockAcquire(ctx->Lock, NULL);
    if (ctx->Count == RING) {
        status = STATUS_DEVICE_BUSY;
    } else {
        PEN_REPORT *slot = &ctx->Ring[(ctx->Head + ctx->Count) % RING];
        CopyMemory(slot, data, sizeof(PEN_REPORT));
        slot->ReportId = REPORT_ID_PEN;
        ctx->Count++;
    }
    WdfWaitLockRelease(ctx->Lock);
    if (!NT_SUCCESS(status)) return status;
    WdfRequestSetInformation(Request, sizeof(PEN_REPORT));
    Deliver(ctx);
    return STATUS_SUCCESS;
}

static NTSTATUS GetString(WDFREQUEST Request)
{
    static const WCHAR text[] = L"omniput virtual pen";
    return CopyOut(Request, text, sizeof(text));
}

VOID EvtIoDeviceControl(WDFQUEUE Queue, WDFREQUEST Request, size_t OutLen, size_t InLen, ULONG Code)
{
    PDEVICE_CONTEXT ctx = GetContext(WdfIoQueueGetDevice(Queue));
    NTSTATUS status;
    UNREFERENCED_PARAMETER(OutLen);
    UNREFERENCED_PARAMETER(InLen);

    switch (Code) {
    case IOCTL_HID_GET_DEVICE_DESCRIPTOR:
        status = CopyOut(Request, &HidDescriptor, HidDescriptor.bLength);
        break;
    case IOCTL_HID_GET_DEVICE_ATTRIBUTES: {
        HID_DEVICE_ATTRIBUTES attributes;
        ZeroMemory(&attributes, sizeof(attributes));
        attributes.Size = sizeof(attributes);
        attributes.VendorID = VPEN_VID;
        attributes.ProductID = VPEN_PID;
        attributes.VersionNumber = 1;
        status = CopyOut(Request, &attributes, sizeof(attributes));
        break;
    }
    case IOCTL_HID_GET_REPORT_DESCRIPTOR:
        status = CopyOut(Request, ReportDescriptor, sizeof(ReportDescriptor));
        break;
    case IOCTL_HID_READ_REPORT:
        status = WdfRequestForwardToIoQueue(Request, ctx->Reads);
        if (NT_SUCCESS(status)) {
            Deliver(ctx);
            return;
        }
        break;
    case IOCTL_HID_WRITE_REPORT:
    case IOCTL_UMDF_HID_SET_OUTPUT_REPORT:
        status = Feed(ctx, Request);
        break;
    case IOCTL_HID_GET_STRING:
        status = GetString(Request);
        break;
    default:
        status = STATUS_NOT_IMPLEMENTED;
        break;
    }
    WdfRequestComplete(Request, status);
}

NTSTATUS EvtDeviceAdd(WDFDRIVER Driver, PWDFDEVICE_INIT DeviceInit)
{
    WDF_OBJECT_ATTRIBUTES attributes;
    WDF_IO_QUEUE_CONFIG config;
    WDFDEVICE device;
    PDEVICE_CONTEXT ctx;
    NTSTATUS status;
    UNREFERENCED_PARAMETER(Driver);

    WdfFdoInitSetFilter(DeviceInit);
    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attributes, DEVICE_CONTEXT);
    status = WdfDeviceCreate(&DeviceInit, &attributes, &device);
    if (!NT_SUCCESS(status)) return status;
    ctx = GetContext(device);

    WDF_OBJECT_ATTRIBUTES_INIT(&attributes);
    attributes.ParentObject = device;
    status = WdfWaitLockCreate(&attributes, &ctx->Lock);
    if (!NT_SUCCESS(status)) return status;

    WDF_IO_QUEUE_CONFIG_INIT(&config, WdfIoQueueDispatchManual);
    status = WdfIoQueueCreate(device, &config, WDF_NO_OBJECT_ATTRIBUTES, &ctx->Reads);
    if (!NT_SUCCESS(status)) return status;

    WDF_IO_QUEUE_CONFIG_INIT_DEFAULT_QUEUE(&config, WdfIoQueueDispatchParallel);
    config.EvtIoDeviceControl = EvtIoDeviceControl;
    return WdfIoQueueCreate(device, &config, WDF_NO_OBJECT_ATTRIBUTES, WDF_NO_HANDLE);
}

NTSTATUS DriverEntry(PDRIVER_OBJECT DriverObject, PUNICODE_STRING RegistryPath)
{
    WDF_DRIVER_CONFIG config;
    WDF_DRIVER_CONFIG_INIT(&config, EvtDeviceAdd);
    return WdfDriverCreate(DriverObject, RegistryPath, WDF_NO_OBJECT_ATTRIBUTES, &config, WDF_NO_HANDLE);
}
