// MIDI 2 Keyboard virtual HID device: a UMDF 2 HID minidriver.
//
// It has no hardware. To Windows it is one HID device with a keyboard, a consumer control, a
// system control, a mouse and a vendor-defined collection (see protocol.h, the contract with
// the application). The application writes output reports to the vendor collection; each one
// carries an input report for one of the other collections, and the driver hands it to
// Windows as if the device had produced it.
//
// How the pieces fit:
//
// - hidclass.sys keeps read requests (IOCTL_HID_READ_REPORT) pending with the minidriver;
//   completing one delivers one input report. They wait in the manual queue `Reads`.
// - Reports from the application wait in `Pending` (a ring) until a read is there to carry
//   them. They are delivered strictly in the order they were written: a press and its release
//   swapped would leave a key down.
// - Everything runs under the device's synchronization scope (one callback at a time, the
//   watchdog timer included), which is what keeps that order and the state below consistent
//   without a lock of our own.
// - The driver remembers what it has passed on as down. When the application stops writing
//   while something is down (it crashed, or was killed), the watchdog releases it.
//
// Being user mode, a fault in here ends the driver's host process, not Windows.

#include <windows.h>
#include <wdf.h>
#include <hidport.h>

#include "protocol.h"

// The longest input report (the keyboard's).
#define MAX_INPUT_REPORT M2K_KEYBOARD_REPORT_SIZE

// How many reports may wait for hidclass to pick them up. hidclass reads continuously, so
// the ring only fills when the system is not taking input at all.
#define PENDING_CAPACITY 256

#define MANUFACTURER_STRING L"MIDI 2 Keyboard"
#define PRODUCT_STRING L"MIDI 2 Keyboard virtual keyboard and mouse"
#define SERIAL_STRING L"1"

// clang-format off
static const UCHAR ReportDescriptor[] = {
    // Keyboard: 8 modifier bits, then M2K_KEYBOARD_KEYS slots holding the usages that are down.
    0x05, 0x01,                     // Usage Page (Generic Desktop)
    0x09, 0x06,                     // Usage (Keyboard)
    0xA1, 0x01,                     // Collection (Application)
    0x85, M2K_REPORT_KEYBOARD,      //   Report ID
    0x05, 0x07,                     //   Usage Page (Keyboard)
    0x19, 0xE0,                     //   Usage Minimum (Left Control)
    0x29, 0xE7,                     //   Usage Maximum (Right GUI)
    0x15, 0x00,                     //   Logical Minimum (0)
    0x25, 0x01,                     //   Logical Maximum (1)
    0x75, 0x01,                     //   Report Size (1)
    0x95, 0x08,                     //   Report Count (8)
    0x81, 0x02,                     //   Input (Data, Variable, Absolute)
    0x19, 0x00,                     //   Usage Minimum (0)
    0x29, 0xFF,                     //   Usage Maximum (255)
    0x15, 0x00,                     //   Logical Minimum (0)
    0x26, 0xFF, 0x00,               //   Logical Maximum (255)
    0x75, 0x08,                     //   Report Size (8)
    0x95, M2K_KEYBOARD_KEYS,        //   Report Count
    0x81, 0x00,                     //   Input (Data, Array)
    0xC0,                           // End Collection

    // Consumer control: M2K_CONSUMER_KEYS slots of 16-bit usages.
    0x05, 0x0C,                     // Usage Page (Consumer)
    0x09, 0x01,                     // Usage (Consumer Control)
    0xA1, 0x01,                     // Collection (Application)
    0x85, M2K_REPORT_CONSUMER,      //   Report ID
    0x19, 0x00,                     //   Usage Minimum (0)
    0x2A, 0xFF, 0x03,               //   Usage Maximum (0x3FF)
    0x15, 0x00,                     //   Logical Minimum (0)
    0x26, 0xFF, 0x03,               //   Logical Maximum (0x3FF)
    0x75, 0x10,                     //   Report Size (16)
    0x95, M2K_CONSUMER_KEYS,        //   Report Count
    0x81, 0x00,                     //   Input (Data, Array)
    0xC0,                           // End Collection

    // System control: power down, sleep, wake up.
    0x05, 0x01,                     // Usage Page (Generic Desktop)
    0x09, 0x80,                     // Usage (System Control)
    0xA1, 0x01,                     // Collection (Application)
    0x85, M2K_REPORT_SYSTEM,        //   Report ID
    0x19, 0x81,                     //   Usage Minimum (System Power Down)
    0x29, 0x83,                     //   Usage Maximum (System Wake Up)
    0x15, 0x00,                     //   Logical Minimum (0)
    0x25, 0x01,                     //   Logical Maximum (1)
    0x75, 0x01,                     //   Report Size (1)
    0x95, 0x03,                     //   Report Count (3)
    0x81, 0x02,                     //   Input (Data, Variable, Absolute)
    0x75, 0x05,                     //   Report Size (5)
    0x95, 0x01,                     //   Report Count (1)
    0x81, 0x03,                     //   Input (Constant)
    0xC0,                           // End Collection

    // Mouse: 5 buttons, relative X / Y (16 bit), wheel and horizontal wheel (8 bit).
    0x05, 0x01,                     // Usage Page (Generic Desktop)
    0x09, 0x02,                     // Usage (Mouse)
    0xA1, 0x01,                     // Collection (Application)
    0x85, M2K_REPORT_MOUSE,         //   Report ID
    0x09, 0x01,                     //   Usage (Pointer)
    0xA1, 0x00,                     //   Collection (Physical)
    0x05, 0x09,                     //     Usage Page (Button)
    0x19, 0x01,                     //     Usage Minimum (Button 1)
    0x29, 0x05,                     //     Usage Maximum (Button 5)
    0x15, 0x00,                     //     Logical Minimum (0)
    0x25, 0x01,                     //     Logical Maximum (1)
    0x75, 0x01,                     //     Report Size (1)
    0x95, 0x05,                     //     Report Count (5)
    0x81, 0x02,                     //     Input (Data, Variable, Absolute)
    0x75, 0x03,                     //     Report Size (3)
    0x95, 0x01,                     //     Report Count (1)
    0x81, 0x03,                     //     Input (Constant)
    0x05, 0x01,                     //     Usage Page (Generic Desktop)
    0x09, 0x30,                     //     Usage (X)
    0x09, 0x31,                     //     Usage (Y)
    0x16, 0x01, 0x80,               //     Logical Minimum (-32767)
    0x26, 0xFF, 0x7F,               //     Logical Maximum (32767)
    0x75, 0x10,                     //     Report Size (16)
    0x95, 0x02,                     //     Report Count (2)
    0x81, 0x06,                     //     Input (Data, Variable, Relative)
    0x09, 0x38,                     //     Usage (Wheel)
    0x15, 0x81,                     //     Logical Minimum (-127)
    0x25, 0x7F,                     //     Logical Maximum (127)
    0x75, 0x08,                     //     Report Size (8)
    0x95, 0x01,                     //     Report Count (1)
    0x81, 0x06,                     //     Input (Data, Variable, Relative)
    0x05, 0x0C,                     //     Usage Page (Consumer)
    0x0A, 0x38, 0x02,               //     Usage (AC Pan)
    0x15, 0x81,                     //     Logical Minimum (-127)
    0x25, 0x7F,                     //     Logical Maximum (127)
    0x75, 0x08,                     //     Report Size (8)
    0x95, 0x01,                     //     Report Count (1)
    0x81, 0x06,                     //     Input (Data, Variable, Relative)
    0xC0,                           //   End Collection
    0xC0,                           // End Collection

    // The application's side: commands in (an output report), the protocol version out (a
    // feature report).
    0x06, (M2K_USAGE_PAGE & 0xFF), (M2K_USAGE_PAGE >> 8), // Usage Page (vendor defined)
    0x09, M2K_USAGE,                // Usage
    0xA1, 0x01,                     // Collection (Application)
    0x85, M2K_REPORT_COMMAND,       //   Report ID
    0x09, 0x02,                     //   Usage
    0x15, 0x00,                     //   Logical Minimum (0)
    0x26, 0xFF, 0x00,               //   Logical Maximum (255)
    0x75, 0x08,                     //   Report Size (8)
    0x95, M2K_COMMAND_PAYLOAD,      //   Report Count
    0x91, 0x02,                     //   Output (Data, Variable, Absolute)
    0x85, M2K_REPORT_INFO,          //   Report ID
    0x09, 0x03,                     //   Usage
    0x75, 0x08,                     //   Report Size (8)
    0x95, (M2K_INFO_REPORT_SIZE - 1), // Report Count
    0xB1, 0x02,                     //   Feature (Data, Variable, Absolute)
    0xC0,                           // End Collection
};
// clang-format on

static const HID_DESCRIPTOR HidDescriptor = {
    0x09,   // bLength
    0x21,   // bDescriptorType: HID
    0x0111, // bcdHID
    0x00,   // bCountry: not localized
    0x01,   // bNumDescriptors
    {0x22, sizeof(ReportDescriptor)},
};

typedef struct _PENDING_REPORT {
    UCHAR Length;
    UCHAR Bytes[MAX_INPUT_REPORT];
} PENDING_REPORT;

typedef struct _DEVICE_CONTEXT {
    // Reads from hidclass waiting for a report.
    WDFQUEUE Reads;
    WDFTIMER Watchdog;

    // Reports waiting for a read: a ring starting at Head, Count long.
    PENDING_REPORT Pending[PENDING_CAPACITY];
    ULONG Head;
    ULONG Count;

    // What has been passed on as down, as the last report of each kind.
    UCHAR Keyboard[M2K_KEYBOARD_REPORT_SIZE];
    UCHAR Consumer[M2K_CONSUMER_REPORT_SIZE];
    UCHAR System[M2K_SYSTEM_REPORT_SIZE];
    UCHAR Buttons;
} DEVICE_CONTEXT, *PDEVICE_CONTEXT;

WDF_DECLARE_CONTEXT_TYPE_WITH_NAME(DEVICE_CONTEXT, GetDeviceContext);

DRIVER_INITIALIZE DriverEntry;
EVT_WDF_DRIVER_DEVICE_ADD EvtDeviceAdd;
EVT_WDF_IO_QUEUE_IO_DEVICE_CONTROL EvtIoDeviceControl;
EVT_WDF_TIMER EvtWatchdog;

NTSTATUS DriverEntry(_In_ PDRIVER_OBJECT DriverObject, _In_ PUNICODE_STRING RegistryPath)
{
    WDF_DRIVER_CONFIG config;

    WDF_DRIVER_CONFIG_INIT(&config, EvtDeviceAdd);
    return WdfDriverCreate(DriverObject, RegistryPath, WDF_NO_OBJECT_ATTRIBUTES, &config, WDF_NO_HANDLE);
}

NTSTATUS EvtDeviceAdd(_In_ WDFDRIVER Driver, _Inout_ PWDFDEVICE_INIT DeviceInit)
{
    NTSTATUS status;
    WDF_OBJECT_ATTRIBUTES attributes;
    WDFDEVICE device;
    PDEVICE_CONTEXT context;
    WDF_IO_QUEUE_CONFIG queueConfig;
    WDF_TIMER_CONFIG timerConfig;
    WDFQUEUE queue;

    UNREFERENCED_PARAMETER(Driver);

    // A HID minidriver sits under hidclass (through mshidumdf.sys) as a filter; this also
    // leaves power policy to the stack.
    WdfFdoInitSetFilter(DeviceInit);

    WDF_OBJECT_ATTRIBUTES_INIT_CONTEXT_TYPE(&attributes, DEVICE_CONTEXT);
    // One callback at a time for the whole device: I/O and the watchdog timer.
    attributes.SynchronizationScope = WdfSynchronizationScopeDevice;

    status = WdfDeviceCreate(&DeviceInit, &attributes, &device);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    context = GetDeviceContext(device);
    RtlZeroMemory(context, sizeof(*context));
    context->Keyboard[0] = M2K_REPORT_KEYBOARD;
    context->Consumer[0] = M2K_REPORT_CONSUMER;
    context->System[0] = M2K_REPORT_SYSTEM;

    // Everything hidclass sends arrives here. mshidumdf.sys turns its internal device
    // controls into ordinary ones, which is what UMDF can receive.
    WDF_IO_QUEUE_CONFIG_INIT_DEFAULT_QUEUE(&queueConfig, WdfIoQueueDispatchParallel);
    queueConfig.EvtIoDeviceControl = EvtIoDeviceControl;
    status = WdfIoQueueCreate(device, &queueConfig, WDF_NO_OBJECT_ATTRIBUTES, &queue);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    WDF_IO_QUEUE_CONFIG_INIT(&queueConfig, WdfIoQueueDispatchManual);
    status = WdfIoQueueCreate(device, &queueConfig, WDF_NO_OBJECT_ATTRIBUTES, &context->Reads);
    if (!NT_SUCCESS(status)) {
        return status;
    }

    // One shot; armed again by every write while something is down.
    WDF_TIMER_CONFIG_INIT(&timerConfig, EvtWatchdog);
    WDF_OBJECT_ATTRIBUTES_INIT(&attributes);
    attributes.ParentObject = device;
    return WdfTimerCreate(&timerConfig, &attributes, &context->Watchdog);
}

// Copies `length` bytes into the request's output buffer and sets its information.
static NTSTATUS CopyToRequest(_In_ WDFREQUEST Request, _In_reads_bytes_(Length) const VOID* Source, _In_ size_t Length)
{
    NTSTATUS status;
    WDFMEMORY memory;
    size_t capacity;

    status = WdfRequestRetrieveOutputMemory(Request, &memory);
    if (!NT_SUCCESS(status)) {
        return status;
    }
    WdfMemoryGetBuffer(memory, &capacity);
    if (capacity < Length) {
        return STATUS_INVALID_BUFFER_SIZE;
    }
    status = WdfMemoryCopyFromBuffer(memory, 0, (PVOID)Source, Length);
    if (NT_SUCCESS(status)) {
        WdfRequestSetInformation(Request, Length);
    }
    return status;
}

// Hands waiting reports to waiting reads, oldest first.
static VOID Deliver(_In_ PDEVICE_CONTEXT Context)
{
    while (Context->Count != 0) {
        WDFREQUEST read;
        const PENDING_REPORT* report;
        NTSTATUS status;

        if (!NT_SUCCESS(WdfIoQueueRetrieveNextRequest(Context->Reads, &read))) {
            break;
        }
        report = &Context->Pending[Context->Head];
        status = CopyToRequest(read, report->Bytes, report->Length);
        Context->Head = (Context->Head + 1) % PENDING_CAPACITY;
        Context->Count--;
        WdfRequestComplete(read, status);
    }
}

static NTSTATUS Enqueue(_In_ PDEVICE_CONTEXT Context, _In_reads_bytes_(Length) const UCHAR* Report, _In_ UCHAR Length)
{
    PENDING_REPORT* slot;

    if (Context->Count == PENDING_CAPACITY) {
        return STATUS_DEVICE_BUSY;
    }
    slot = &Context->Pending[(Context->Head + Context->Count) % PENDING_CAPACITY];
    slot->Length = Length;
    RtlCopyMemory(slot->Bytes, Report, Length);
    Context->Count++;
    return STATUS_SUCCESS;
}

static BOOLEAN AnyNonZero(_In_reads_bytes_(Length) const UCHAR* Bytes, _In_ size_t Length)
{
    size_t index;

    for (index = 0; index < Length; index++) {
        if (Bytes[index] != 0) {
            return TRUE;
        }
    }
    return FALSE;
}

static BOOLEAN AnythingDown(_In_ PDEVICE_CONTEXT Context)
{
    return AnyNonZero(Context->Keyboard + 1, sizeof(Context->Keyboard) - 1) ||
           AnyNonZero(Context->Consumer + 1, sizeof(Context->Consumer) - 1) ||
           AnyNonZero(Context->System + 1, sizeof(Context->System) - 1) || Context->Buttons != 0;
}

// Everything that was passed on as down goes up.
static VOID ReleaseAll(_In_ PDEVICE_CONTEXT Context)
{
    // The releases must get through. What still waits is older than them and is about to be
    // overruled anyway, so when there is no room it is dropped.
    if (Context->Count + 4 > PENDING_CAPACITY) {
        Context->Head = 0;
        Context->Count = 0;
    }
    if (AnyNonZero(Context->Keyboard + 1, sizeof(Context->Keyboard) - 1)) {
        RtlZeroMemory(Context->Keyboard + 1, sizeof(Context->Keyboard) - 1);
        (VOID)Enqueue(Context, Context->Keyboard, sizeof(Context->Keyboard));
    }
    if (AnyNonZero(Context->Consumer + 1, sizeof(Context->Consumer) - 1)) {
        RtlZeroMemory(Context->Consumer + 1, sizeof(Context->Consumer) - 1);
        (VOID)Enqueue(Context, Context->Consumer, sizeof(Context->Consumer));
    }
    if (AnyNonZero(Context->System + 1, sizeof(Context->System) - 1)) {
        RtlZeroMemory(Context->System + 1, sizeof(Context->System) - 1);
        (VOID)Enqueue(Context, Context->System, sizeof(Context->System));
    }
    if (Context->Buttons != 0) {
        UCHAR mouse[M2K_MOUSE_REPORT_SIZE] = {M2K_REPORT_MOUSE};
        Context->Buttons = 0;
        (VOID)Enqueue(Context, mouse, sizeof(mouse));
    }
}

VOID EvtWatchdog(_In_ WDFTIMER Timer)
{
    PDEVICE_CONTEXT context = GetDeviceContext((WDFDEVICE)WdfTimerGetParentObject(Timer));

    // Nothing was written for M2K_WATCHDOG_MS while something was down: the application is
    // gone or stuck.
    ReleaseAll(context);
    Deliver(context);
}

// One output report from the application (the report id first).
static NTSTATUS Command(_In_ PDEVICE_CONTEXT Context, _In_reads_bytes_(Length) const UCHAR* Report, _In_ size_t Length)
{
    const UCHAR* payload;
    NTSTATUS status = STATUS_SUCCESS;

    if (Length < M2K_COMMAND_REPORT_SIZE || Report[0] != M2K_REPORT_COMMAND) {
        return STATUS_INVALID_PARAMETER;
    }
    payload = Report + 1;

    switch (payload[0]) {
    case M2K_REPORT_KEYBOARD:
        status = Enqueue(Context, payload, M2K_KEYBOARD_REPORT_SIZE);
        if (NT_SUCCESS(status)) {
            RtlCopyMemory(Context->Keyboard, payload, M2K_KEYBOARD_REPORT_SIZE);
        }
        break;
    case M2K_REPORT_CONSUMER:
        status = Enqueue(Context, payload, M2K_CONSUMER_REPORT_SIZE);
        if (NT_SUCCESS(status)) {
            RtlCopyMemory(Context->Consumer, payload, M2K_CONSUMER_REPORT_SIZE);
        }
        break;
    case M2K_REPORT_SYSTEM: {
        // Only the three bits the descriptor declares.
        UCHAR report[M2K_SYSTEM_REPORT_SIZE] = {M2K_REPORT_SYSTEM, (UCHAR)(payload[1] & 0x07)};
        status = Enqueue(Context, report, sizeof(report));
        if (NT_SUCCESS(status)) {
            RtlCopyMemory(Context->System, report, sizeof(report));
        }
        break;
    }
    case M2K_REPORT_MOUSE: {
        UCHAR report[M2K_MOUSE_REPORT_SIZE];
        RtlCopyMemory(report, payload, sizeof(report));
        report[1] &= 0x1F;
        status = Enqueue(Context, report, sizeof(report));
        if (NT_SUCCESS(status)) {
            Context->Buttons = report[1];
        }
        break;
    }
    case M2K_COMMAND_KEEPALIVE:
        break;
    case M2K_COMMAND_RELEASE:
        ReleaseAll(Context);
        break;
    default:
        return STATUS_INVALID_PARAMETER;
    }

    // The application is alive: the watchdog starts over, or rests when nothing is down.
    if (AnythingDown(Context)) {
        WdfTimerStart(Context->Watchdog, WDF_REL_TIMEOUT_IN_MS(M2K_WATCHDOG_MS));
    } else {
        WdfTimerStop(Context->Watchdog, FALSE);
    }

    Deliver(Context);
    return status;
}

// A report written by a client. hidclass hands minidrivers a structure with a pointer in it,
// which cannot cross into a user-mode driver; mshidumdf.sys passes the report as the
// request's input buffer instead.
static NTSTATUS WriteReport(_In_ PDEVICE_CONTEXT Context, _In_ WDFREQUEST Request)
{
    NTSTATUS status;
    WDFMEMORY memory;
    const UCHAR* report;
    size_t length;

    status = WdfRequestRetrieveInputMemory(Request, &memory);
    if (!NT_SUCCESS(status)) {
        return status;
    }
    report = (const UCHAR*)WdfMemoryGetBuffer(memory, &length);

    status = Command(Context, report, length);
    if (NT_SUCCESS(status)) {
        WdfRequestSetInformation(Request, M2K_COMMAND_REPORT_SIZE);
    }
    return status;
}

// The info feature report. The report id arrives in the input buffer; the report goes into
// the output buffer, which can be written but not read.
static NTSTATUS GetFeature(_In_ WDFREQUEST Request)
{
    NTSTATUS status;
    WDFMEMORY memory;
    const UCHAR* id;
    size_t length;
    const UCHAR info[M2K_INFO_REPORT_SIZE] = {M2K_REPORT_INFO, M2K_PROTOCOL_VERSION, 0};

    status = WdfRequestRetrieveInputMemory(Request, &memory);
    if (!NT_SUCCESS(status)) {
        return status;
    }
    id = (const UCHAR*)WdfMemoryGetBuffer(memory, &length);
    if (length < 1 || *id != M2K_REPORT_INFO) {
        return STATUS_INVALID_PARAMETER;
    }
    return CopyToRequest(Request, info, sizeof(info));
}

static NTSTATUS GetString(_In_ WDFREQUEST Request)
{
    NTSTATUS status;
    WDFMEMORY memory;
    const VOID* input;
    size_t length;

    // The low word of the input value is the string id, the high word the language.
    status = WdfRequestRetrieveInputMemory(Request, &memory);
    if (!NT_SUCCESS(status)) {
        return status;
    }
    input = WdfMemoryGetBuffer(memory, &length);
    if (length < sizeof(ULONG)) {
        return STATUS_INVALID_BUFFER_SIZE;
    }

    switch (*(const ULONG*)input & 0xFFFF) {
    case HID_STRING_ID_IMANUFACTURER:
        return CopyToRequest(Request, MANUFACTURER_STRING, sizeof(MANUFACTURER_STRING));
    case HID_STRING_ID_IPRODUCT:
        return CopyToRequest(Request, PRODUCT_STRING, sizeof(PRODUCT_STRING));
    case HID_STRING_ID_ISERIALNUMBER:
        return CopyToRequest(Request, SERIAL_STRING, sizeof(SERIAL_STRING));
    default:
        return STATUS_INVALID_PARAMETER;
    }
}

VOID EvtIoDeviceControl(
    _In_ WDFQUEUE Queue,
    _In_ WDFREQUEST Request,
    _In_ size_t OutputBufferLength,
    _In_ size_t InputBufferLength,
    _In_ ULONG IoControlCode)
{
    PDEVICE_CONTEXT context = GetDeviceContext(WdfIoQueueGetDevice(Queue));
    NTSTATUS status;

    UNREFERENCED_PARAMETER(OutputBufferLength);
    UNREFERENCED_PARAMETER(InputBufferLength);

    switch (IoControlCode) {
    case IOCTL_HID_GET_DEVICE_DESCRIPTOR:
        status = CopyToRequest(Request, &HidDescriptor, HidDescriptor.bLength);
        break;

    case IOCTL_HID_GET_DEVICE_ATTRIBUTES: {
        HID_DEVICE_ATTRIBUTES attributes;
        RtlZeroMemory(&attributes, sizeof(attributes));
        attributes.Size = sizeof(attributes);
        attributes.VendorID = M2K_VENDOR_ID;
        attributes.ProductID = M2K_PRODUCT_ID;
        attributes.VersionNumber = M2K_DEVICE_VERSION;
        status = CopyToRequest(Request, &attributes, sizeof(attributes));
        break;
    }

    case IOCTL_HID_GET_REPORT_DESCRIPTOR:
        status = CopyToRequest(Request, ReportDescriptor, sizeof(ReportDescriptor));
        break;

    case IOCTL_HID_READ_REPORT:
        // Waits until there is a report to carry. Once it is in the queue it is no longer
        // ours to complete here.
        status = WdfRequestForwardToIoQueue(Request, context->Reads);
        if (NT_SUCCESS(status)) {
            Deliver(context);
            return;
        }
        break;

    case IOCTL_HID_WRITE_REPORT:           // WriteFile
    case IOCTL_UMDF_HID_SET_OUTPUT_REPORT: // HidD_SetOutputReport
        status = WriteReport(context, Request);
        break;

    case IOCTL_UMDF_HID_GET_FEATURE:
        status = GetFeature(Request);
        break;

    case IOCTL_HID_GET_STRING:
        status = GetString(Request);
        break;

    default:
        // Feature writes, input report polling, indexed strings, idle notification,
        // activation: nothing a device without hardware has to do.
        status = STATUS_NOT_IMPLEMENTED;
        break;
    }

    WdfRequestComplete(Request, status);
}
