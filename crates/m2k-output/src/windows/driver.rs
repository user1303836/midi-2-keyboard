//! Windows backend for `WindowsKeyMode::Driver`: input through MIDI 2 Keyboard's own virtual HID
//! device (`driver/windows`). The contract is `driver/windows/protocol.h`, mirrored in
//! [`protocol`]; change both together.
//!
//! The device has a keyboard, a consumer control, a system control and a mouse collection,
//! which Windows reads like those of any real device, and a vendor collection that this backend
//! writes to: each write carries one input report, which the driver passes on. Reports carry
//! the whole state (every key that is down), so this backend keeps that state and writes it
//! again for every change. Pointer movement and the wheel are events.
//!
//! - Text and absolute pointer moves have no HID form: they go through `SendInput` (the
//!   Automatic way), with its elevated-window checks, once Windows has taken in the driver's
//!   last change (it would overtake it otherwise). Everything else is real input to Windows,
//!   so it reaches programs running as administrator without any check.
//! - A press is refused while Windows shows a secure screen (the lock screen, Ctrl+Alt+Del, a
//!   UAC prompt), and while the UAC prompt is in front on the normal desktop (its secure desktop
//!   turned off): unlike `SendInput`, real input would reach those. Releases always go through.
//! - Writes are overlapped with a bounded wait. A driver that does not answer within
//!   [`IO_TIMEOUT`] costs the engine that long once, and then counts as lost.
//! - The watchdog: while anything is down, a helper thread writes a keepalive every
//!   `KEEPALIVE_MS`. After a pause long enough for the driver to have released everything
//!   (system sleep, a starved process), the next write sends the whole state first.
//! - Lost device: a write fails or times out, or Windows wants to remove the device (a driver
//!   update, Disable in Device Manager; the handle is closed then, so the removal needs no
//!   restart). Whatever was down is released, [`lost`] says why, and from then on everything
//!   goes through `SendInput` until the runtime replaces this injector.

use std::ffi::c_void;
use std::io;
use std::mem::size_of;
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_GET_DEVICE_INTERFACE_LIST_PRESENT, CM_Get_Device_Interface_List_SizeW,
    CM_Get_Device_Interface_ListW, CM_NOTIFY_ACTION, CM_NOTIFY_ACTION_DEVICEQUERYREMOVE,
    CM_NOTIFY_ACTION_DEVICEREMOVECOMPLETE, CM_NOTIFY_ACTION_DEVICEREMOVEPENDING,
    CM_NOTIFY_EVENT_DATA, CM_NOTIFY_FILTER, CM_NOTIFY_FILTER_0, CM_NOTIFY_FILTER_0_1,
    CM_NOTIFY_FILTER_TYPE_DEVICEHANDLE, CM_Register_Notification, CM_Unregister_Notification,
    CR_BUFFER_SMALL, CR_SUCCESS, HCMNOTIFICATION,
};
use windows_sys::Win32::Devices::HumanInterfaceDevice::{
    HIDD_ATTRIBUTES, HIDP_CAPS, HIDP_STATUS_SUCCESS, HidD_FreePreparsedData, HidD_GetAttributes,
    HidD_GetHidGuid, HidD_GetPreparsedData, HidP_GetCaps,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, ERROR_SUCCESS, GENERIC_READ, GENERIC_WRITE, GetLastError,
    HANDLE, INVALID_HANDLE_VALUE, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, WriteFile,
};
use windows_sys::Win32::System::IO::{
    CancelIoEx, DeviceIoControl, GetOverlappedResultEx, OVERLAPPED,
};
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_READOBJECTS, GetUserObjectInformationW, OpenInputDesktop, UOI_NAME,
};
use windows_sys::Win32::System::Threading::CreateEventW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
use windows_sys::core::{BOOL, GUID};

use super::{SECURE_SCREEN, SendInputInjector, platform, release_by_sendinput};
use crate::keymap::{self, HidUsage};
use crate::platform::DriverState;
use crate::{Injector, Key, MouseButton, OutputError, Result, WindowsKeyMode};

/// `driver/windows/protocol.h`.
mod protocol {
    pub const VERSION: u32 = 1;

    pub const VENDOR_ID: u16 = 0x4D32;
    pub const PRODUCT_ID: u16 = 0x4B42;
    pub const USAGE_PAGE: u16 = 0xFF4D;
    pub const USAGE: u16 = 0x0001;

    pub const REPORT_KEYBOARD: u8 = 0x01;
    pub const REPORT_CONSUMER: u8 = 0x02;
    pub const REPORT_SYSTEM: u8 = 0x03;
    pub const REPORT_MOUSE: u8 = 0x04;
    pub const REPORT_COMMAND: u8 = 0x40;
    pub const REPORT_INFO: u8 = 0x41;

    pub const KEYBOARD_KEYS: usize = 32;
    pub const CONSUMER_KEYS: usize = 4;

    pub const KEYBOARD_REPORT_SIZE: usize = 2 + KEYBOARD_KEYS;
    pub const CONSUMER_REPORT_SIZE: usize = 1 + 2 * CONSUMER_KEYS;
    pub const SYSTEM_REPORT_SIZE: usize = 2;
    pub const MOUSE_REPORT_SIZE: usize = 8;
    pub const COMMAND_PAYLOAD: usize = 40;
    pub const COMMAND_REPORT_SIZE: usize = 1 + COMMAND_PAYLOAD;
    pub const INFO_REPORT_SIZE: usize = 3;

    pub const COMMAND_KEEPALIVE: u8 = 0xF0;
    pub const COMMAND_RELEASE: u8 = 0xF1;

    pub const WATCHDOG_MS: u64 = 2000;
    pub const KEEPALIVE_MS: u64 = 500;
}

use protocol::*;

const NAME: &str = "windows-driver";

/// How long a write or the version query may take before the device counts as lost.
const IO_TIMEOUT: Duration = Duration::from_millis(200);

/// After [`IO_TIMEOUT`], how long a cancelled request may take to finish; after that it is
/// abandoned (its memory stays allocated, the device unused).
const CANCEL_TIMEOUT: Duration = Duration::from_millis(100);

const KEEPALIVE: Duration = Duration::from_millis(KEEPALIVE_MS);

/// A pause after which the driver's watchdog may have released what it held (its timer runs
/// from when it received our last write, which is after we issued it; the margin covers
/// coarse timers): the next write sends the whole state first.
const RESEND_AFTER: Duration = Duration::from_millis(WATCHDOG_MS - KEEPALIVE_MS);

/// The most reports one relative move or scroll is split into (8 × 32767 counts, 8 × 127
/// notches).
const MAX_MOTION_REPORTS: usize = 8;

/// Text and absolute moves wait for a driver change at most this old ([`DriverInjector::settle`]).
const SETTLE_WINDOW: Duration = Duration::from_millis(50);

/// ...and at most this long (it takes well under a millisecond; longer only when the user holds
/// the same key or button).
const SETTLE_LIMIT: Duration = Duration::from_millis(10);

/// I/O buffer: the largest report plus room.
const BUFFER: usize = 64;

const _: () = assert!(COMMAND_REPORT_SIZE <= BUFFER && KEYBOARD_REPORT_SIZE < COMMAND_REPORT_SIZE);

// ---------------------------------------------------------------------------------------------
// The probe
// ---------------------------------------------------------------------------------------------

/// `platform::driver_state`.
pub(crate) fn state() -> DriverState {
    match find() {
        Ok((_, version)) => DriverState::Ready { version },
        Err(state) => state,
    }
}

/// `platform::driver_lost`.
pub(crate) fn lost() -> Option<String> {
    lock(&LOST).clone()
}

/// Why the last injector lost the device; cleared when one opens it.
static LOST: Mutex<Option<String>> = Mutex::new(None);

fn set_lost(reason: Option<String>) {
    *lock(&LOST) = reason;
}

/// The error of `create` for a driver that cannot be used.
fn unavailable(state: &DriverState) -> OutputError {
    OutputError::Unavailable(match state {
        DriverState::Incompatible { version, expected } => format!(
            "The installed MIDI 2 Keyboard driver speaks protocol {version}; this version of the \
             app needs protocol {expected}."
        ),
        DriverState::Failed { error } => {
            format!("The MIDI 2 Keyboard driver cannot be used: {error}.")
        }
        _ => "The MIDI 2 Keyboard driver is not installed, or its device is not running.".into(),
    })
}

/// Finds the vendor collection, opens it and asks for the protocol version. `Err` is the state
/// to report: `NotInstalled` when no collection of the device is present.
///
/// Every HID collection is looked at: the device's interface paths do not carry its vendor and
/// product id (a root-enumerated device's collections are `HID\HIDCLASS&COLnn`).
fn find() -> std::result::Result<(Device, u32), DriverState> {
    let mut unusable = None;
    for path in hid_interfaces() {
        match check(&path) {
            Ok(Some(found)) => return Ok(found),
            Ok(None) => {}
            // Ours but unusable: say so unless another one works.
            Err(state) => unusable = Some(state),
        }
    }
    Err(unusable.unwrap_or(DriverState::NotInstalled))
}

/// `Ok(None)` when `path` is not the vendor collection of the device.
fn check(path: &[u16]) -> std::result::Result<Option<(Device, u32)>, DriverState> {
    // Attributes and capabilities need no access rights, so they can be read even of the
    // collections Windows itself holds open.
    let Some(probe) = open_handle(path, 0, 0) else { return Ok(None) };
    let mut attributes: HIDD_ATTRIBUTES = unsafe { std::mem::zeroed() };
    attributes.Size = size_of::<HIDD_ATTRIBUTES>() as u32;
    if !unsafe { HidD_GetAttributes(raw(&probe), &mut attributes) }
        || attributes.VendorID != VENDOR_ID
        || attributes.ProductID != PRODUCT_ID
    {
        return Ok(None);
    }
    let Some(caps) = capabilities(raw(&probe)) else { return Ok(None) };
    if caps.UsagePage != USAGE_PAGE || caps.Usage != USAGE {
        return Ok(None);
    }
    drop(probe);

    let failed = |error: String| DriverState::Failed { error };
    let mut device = Device::open(path)
        .map_err(|error| failed(format!("Windows would not open it ({error})")))?;
    let feature = usize::from(caps.FeatureReportByteLength);
    if !(INFO_REPORT_SIZE..=BUFFER).contains(&feature) {
        return Err(failed(format!("its version report is {feature} bytes long")));
    }
    let version = device
        .read_info(feature)
        .map_err(|error| failed(format!("it did not say which protocol it speaks ({error})")))?;
    if version != VERSION {
        return Err(DriverState::Incompatible { version, expected: VERSION });
    }
    let output = usize::from(caps.OutputReportByteLength);
    if output != COMMAND_REPORT_SIZE {
        return Err(failed(format!(
            "its command report is {output} bytes long, not {COMMAND_REPORT_SIZE}"
        )));
    }
    Ok(Some((device, version)))
}

/// The device interface paths (NUL-terminated) of every present HID collection.
fn hid_interfaces() -> Vec<Vec<u16>> {
    let mut guid: GUID = unsafe { std::mem::zeroed() };
    unsafe { HidD_GetHidGuid(&mut guid) };
    // The list can grow between asking for its size and reading it.
    for _ in 0..4 {
        let mut len = 0u32;
        let status = unsafe {
            CM_Get_Device_Interface_List_SizeW(
                &mut len,
                &guid,
                null(),
                CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
            )
        };
        if status != CR_SUCCESS {
            return Vec::new();
        }
        let mut list = vec![0u16; len as usize];
        let status = unsafe {
            CM_Get_Device_Interface_ListW(
                &guid,
                null(),
                list.as_mut_ptr(),
                len,
                CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
            )
        };
        match status {
            CR_SUCCESS => {
                return list
                    .split(|&c| c == 0)
                    .filter(|path| !path.is_empty())
                    .map(|path| path.iter().copied().chain(Some(0)).collect())
                    .collect();
            }
            CR_BUFFER_SMALL => continue,
            _ => return Vec::new(),
        }
    }
    Vec::new()
}

fn open_handle(path: &[u16], access: u32, flags: u32) -> Option<OwnedHandle> {
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null(),
            OPEN_EXISTING,
            flags,
            null_mut(),
        )
    };
    // SAFETY: a fresh handle that nothing else owns.
    (handle != INVALID_HANDLE_VALUE).then(|| unsafe { OwnedHandle::from_raw_handle(handle) })
}

fn raw(handle: &OwnedHandle) -> HANDLE {
    use std::os::windows::io::AsRawHandle;
    handle.as_raw_handle()
}

fn capabilities(handle: HANDLE) -> Option<HIDP_CAPS> {
    let mut preparsed = 0;
    if !unsafe { HidD_GetPreparsedData(handle, &mut preparsed) } {
        return None;
    }
    let mut caps: HIDP_CAPS = unsafe { std::mem::zeroed() };
    let status = unsafe { HidP_GetCaps(preparsed, &mut caps) };
    unsafe { HidD_FreePreparsedData(preparsed) };
    (status == HIDP_STATUS_SUCCESS).then_some(caps)
}

// ---------------------------------------------------------------------------------------------
// The device
// ---------------------------------------------------------------------------------------------

/// The vendor collection, open for overlapped I/O. One request at a time.
struct Device {
    handle: HANDLE,
    /// Reused for every request; `None` once a request had to be abandoned (the device is not
    /// used any more then).
    slot: Option<Box<Slot>>,
    /// Registered for [`emergency_release`].
    armed: bool,
}

// SAFETY: the handle and the slot's event are kernel handles, usable from any thread; the
// device is used under the link's lock only.
unsafe impl Send for Device {}

/// A request's memory, which must stay valid until the request completes.
struct Slot {
    overlapped: OVERLAPPED,
    event: HANDLE,
    buffer: [u8; BUFFER],
}

impl Device {
    fn open(path: &[u16]) -> io::Result<Device> {
        let file = open_handle(path, GENERIC_READ | GENERIC_WRITE, FILE_FLAG_OVERLAPPED)
            .ok_or_else(io::Error::last_os_error)?;
        // Manual reset: each request resets it when it starts.
        let event = unsafe { CreateEventW(null(), 1, 0, null()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        use std::os::windows::io::IntoRawHandle;
        Ok(Device {
            handle: file.into_raw_handle(),
            slot: Some(Box::new(Slot {
                overlapped: unsafe { std::mem::zeroed() },
                event,
                buffer: [0; BUFFER],
            })),
            armed: false,
        })
    }

    /// Makes this the device [`emergency_release`] tells to release everything.
    fn arm(&mut self) {
        EMERGENCY_HANDLE.store(self.handle, Ordering::SeqCst);
        self.armed = true;
    }

    /// Runs one request and waits for it, at most [`IO_TIMEOUT`]. `issue` gets the handle, the
    /// buffer and the OVERLAPPED.
    fn request(
        &mut self,
        issue: impl FnOnce(HANDLE, &mut [u8; BUFFER], *mut OVERLAPPED) -> BOOL,
    ) -> io::Result<u32> {
        let Some(slot) = self.slot.as_mut() else {
            return Err(io::Error::other("an earlier request never finished"));
        };
        slot.overlapped = unsafe { std::mem::zeroed() };
        slot.overlapped.hEvent = slot.event;
        let overlapped: *mut OVERLAPPED = &mut slot.overlapped;
        if issue(self.handle, &mut slot.buffer, overlapped) == 0 {
            let error = unsafe { GetLastError() };
            if error != ERROR_IO_PENDING {
                return Err(io::Error::from_raw_os_error(error as i32));
            }
        }
        let mut bytes = 0u32;
        let wait = |timeout: Duration, bytes: &mut u32| unsafe {
            GetOverlappedResultEx(self.handle, overlapped, bytes, timeout.as_millis() as u32, 0)
        };
        if wait(IO_TIMEOUT, &mut bytes) != 0 {
            return Ok(bytes);
        }
        let error = unsafe { GetLastError() };
        if error != WAIT_TIMEOUT {
            return Err(io::Error::from_raw_os_error(error as i32));
        }
        // The driver sits on it: cancel it, and when even that does not end it, leave its memory
        // to it for good.
        unsafe { CancelIoEx(self.handle, overlapped) };
        if wait(CANCEL_TIMEOUT, &mut bytes) == 0
            && unsafe { GetLastError() } == WAIT_TIMEOUT
            && let Some(slot) = self.slot.take()
        {
            Box::leak(slot);
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!("it did not answer within {} ms", IO_TIMEOUT.as_millis()),
        ))
    }

    /// Writes one command: `payload` is an input report (its id first) or a command byte.
    fn command(&mut self, payload: &[u8]) -> io::Result<()> {
        debug_assert!(!payload.is_empty() && payload.len() <= COMMAND_PAYLOAD);
        self.request(|handle, buffer, overlapped| {
            buffer.fill(0);
            buffer[0] = REPORT_COMMAND;
            buffer[1..1 + payload.len()].copy_from_slice(payload);
            unsafe {
                WriteFile(
                    handle,
                    buffer.as_ptr(),
                    COMMAND_REPORT_SIZE as u32,
                    null_mut(),
                    overlapped,
                )
            }
        })
        .map(drop)
    }

    /// The protocol version from the info feature report (`length`: the collection's feature
    /// report length, at least [`INFO_REPORT_SIZE`]).
    fn read_info(&mut self, length: usize) -> io::Result<u32> {
        // IOCTL_HID_GET_FEATURE: HID_OUT_CTL_CODE(100), what HidD_GetFeature sends; issued here
        // so the wait is bounded on the overlapped handle.
        const IOCTL_HID_GET_FEATURE: u32 = 0x000B_0192;
        self.request(|handle, buffer, overlapped| {
            buffer.fill(0);
            buffer[0] = REPORT_INFO;
            let pointer = buffer.as_mut_ptr().cast::<c_void>();
            unsafe {
                DeviceIoControl(
                    handle,
                    IOCTL_HID_GET_FEATURE,
                    pointer,
                    length as u32,
                    pointer,
                    length as u32,
                    null_mut(),
                    overlapped,
                )
            }
        })?;
        let report = &self.slot.as_ref().ok_or_else(|| io::Error::other("no reply"))?.buffer;
        if report[0] != REPORT_INFO {
            return Err(io::Error::other(format!("it answered with report {}", report[0])));
        }
        Ok(u32::from(report[1]))
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        if self.armed {
            retire(self.handle);
        }
        if let Some(slot) = self.slot.take() {
            unsafe { CloseHandle(slot.event) };
        }
        unsafe { CloseHandle(self.handle) };
    }
}

// ---------------------------------------------------------------------------------------------
// The panic path
// ---------------------------------------------------------------------------------------------

/// The handle of the device an injector has open, for [`emergency_release`]: a panic hook must
/// not wait for the injector's lock. Null when none is open.
static EMERGENCY_HANDLE: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

/// Emergency releases in progress: a device is closed only when none is using its handle.
static EMERGENCY_USERS: AtomicUsize = AtomicUsize::new(0);

/// The emergency request's memory: static, so a request the driver never finishes can keep it.
struct EmergencySlot {
    busy: AtomicBool,
    request: std::cell::UnsafeCell<(OVERLAPPED, [u8; BUFFER])>,
}

// SAFETY: `request` is only touched by whoever set `busy`.
unsafe impl Sync for EmergencySlot {}

static EMERGENCY_SLOT: EmergencySlot = EmergencySlot {
    busy: AtomicBool::new(false),
    // SAFETY: all-zero is a valid OVERLAPPED.
    request: std::cell::UnsafeCell::new((unsafe { std::mem::zeroed() }, [0; BUFFER])),
};

/// `crate::release_held` on Windows: tells the open device to release everything it holds
/// down, waiting at most [`IO_TIMEOUT`]. Takes no lock and does not allocate.
pub(crate) fn emergency_release() {
    EMERGENCY_USERS.fetch_add(1, Ordering::SeqCst);
    let handle = EMERGENCY_HANDLE.load(Ordering::SeqCst);
    if !handle.is_null() && !EMERGENCY_SLOT.busy.swap(true, Ordering::SeqCst) {
        // SAFETY: `busy` is ours.
        let finished = unsafe { emergency_write(handle, &mut *EMERGENCY_SLOT.request.get()) };
        if finished {
            EMERGENCY_SLOT.busy.store(false, Ordering::SeqCst);
        }
    }
    EMERGENCY_USERS.fetch_sub(1, Ordering::SeqCst);
}

/// Writes the release command; `false` when the request is still running (the slot must then
/// stay untouched).
unsafe fn emergency_write(handle: HANDLE, request: &mut (OVERLAPPED, [u8; BUFFER])) -> bool {
    let event = unsafe { CreateEventW(null(), 1, 0, null()) };
    if event.is_null() {
        return true;
    }
    let (overlapped, buffer) = request;
    *overlapped = unsafe { std::mem::zeroed() };
    overlapped.hEvent = event;
    buffer.fill(0);
    buffer[0] = REPORT_COMMAND;
    buffer[1] = COMMAND_RELEASE;
    let issued = unsafe {
        WriteFile(handle, buffer.as_ptr(), COMMAND_REPORT_SIZE as u32, null_mut(), overlapped)
    };
    if issued == 0 && unsafe { GetLastError() } != ERROR_IO_PENDING {
        unsafe { CloseHandle(event) };
        return true;
    }
    let mut bytes = 0u32;
    let timeout = IO_TIMEOUT.as_millis() as u32;
    if unsafe { GetOverlappedResultEx(handle, overlapped, &mut bytes, timeout, 0) } == 0
        && unsafe { GetLastError() } == WAIT_TIMEOUT
    {
        unsafe { CancelIoEx(handle, overlapped) };
        let timeout = CANCEL_TIMEOUT.as_millis() as u32;
        if unsafe { GetOverlappedResultEx(handle, overlapped, &mut bytes, timeout, 0) } == 0
            && unsafe { GetLastError() } == WAIT_TIMEOUT
        {
            return false; // the event and the slot stay with the request
        }
    }
    unsafe { CloseHandle(event) };
    true
}

/// Takes `handle` out of the emergency path before it is closed.
fn retire(handle: HANDLE) {
    let _ =
        EMERGENCY_HANDLE.compare_exchange(handle, null_mut(), Ordering::SeqCst, Ordering::SeqCst);
    // An emergency release that read the handle before may still be writing (bounded by its
    // timeouts).
    while EMERGENCY_USERS.load(Ordering::SeqCst) > 0 {
        thread::yield_now();
    }
}

// ---------------------------------------------------------------------------------------------
// The injector
// ---------------------------------------------------------------------------------------------

/// The HID usage the driver sends for `key`, `None` where it would be wrong: Windows layouts
/// have no keypad "=" (its scan code 0x59 is VK_CLEAR on US and types "5" with NumLock on).
fn usage(key: Key) -> Option<HidUsage> {
    (key != Key::NumpadEqual).then(|| keymap::hid(key))
}

/// The bit of `button` in a mouse report.
fn button_bit(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => 1,
        MouseButton::Right => 2,
        MouseButton::Middle => 4,
        MouseButton::Back => 8,
        MouseButton::Forward => 16,
    }
}

/// The virtual key of `button` (`GetAsyncKeyState` reports the physical buttons, as the driver
/// sends them).
fn button_vk(button: MouseButton) -> u16 {
    match button {
        MouseButton::Left => 0x01,
        MouseButton::Right => 0x02,
        MouseButton::Middle => 0x04,
        MouseButton::Back => 0x05,
        MouseButton::Forward => 0x06,
    }
}

const BUTTONS: [MouseButton; 5] = [
    MouseButton::Left,
    MouseButton::Right,
    MouseButton::Middle,
    MouseButton::Back,
    MouseButton::Forward,
];

pub(crate) struct DriverInjector {
    shared: Arc<Shared>,
    /// Text, absolute pointer moves, and everything once the device is lost.
    fallback: SendInputInjector,
    /// The keepalive thread.
    helper: Option<JoinHandle<()>>,
    /// The foreground window last looked at, and whether it is the UAC prompt.
    uac: (usize, bool),
}

/// What the injector, its helper thread and Windows' device notifications share.
struct Shared {
    link: Mutex<Link>,
    /// Wakes the helper thread (something went down, the device was lost, stop).
    wake: Condvar,
    /// The device is lost (readable without the lock).
    lost: AtomicBool,
}

/// The device and what the driver has been told is down.
struct Link {
    device: Option<Device>,
    /// Keys down through the driver.
    keys: Vec<(Key, HidUsage)>,
    /// Mouse buttons down through the driver (bits of the mouse report).
    buttons: u8,
    /// When the last command was issued.
    last_write: Option<Instant>,
    /// The state passed on with the last write had something down: the driver's watchdog
    /// needs keepalives, and may release it after a pause.
    holding: bool,
    /// The last key or button that went down or up through the driver, and when ([`settle`]).
    last_change: Option<(Change, Instant)>,
    /// The device-removal notification. Unregistered outside the lock: unregistering waits for
    /// a running callback, which may be waiting for the lock.
    notification: Option<Notification>,
    stopping: bool,
}

/// A key or button going down (`true`) or up.
#[derive(Clone, Copy)]
enum Change {
    Key(Key, bool),
    Button(MouseButton, bool),
}

/// Why a driver operation did not happen.
enum Fail {
    /// The device is lost (now or before): use the fallback.
    Lost,
    /// Refused for a reason the caller reports (too many keys down).
    Refused(OutputError),
    /// A write failed: the device counts as lost.
    Io(io::Error),
}

impl From<io::Error> for Fail {
    fn from(error: io::Error) -> Self {
        Fail::Io(error)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl DriverInjector {
    /// Opens the device, or says why it cannot be used.
    pub(crate) fn open() -> Result<DriverInjector> {
        let (mut device, _) = find().map_err(|state| unavailable(&state))?;
        device.arm();
        let handle = device.handle;
        let shared = Arc::new(Shared {
            link: Mutex::new(Link {
                device: Some(device),
                keys: Vec::new(),
                buttons: 0,
                last_write: None,
                holding: false,
                last_change: None,
                notification: None,
                stopping: false,
            }),
            wake: Condvar::new(),
            lost: AtomicBool::new(false),
        });
        let notification = Notification::register(handle, &shared);
        lock(&shared.link).notification = notification;
        let helper = {
            let shared = Arc::clone(&shared);
            thread::Builder::new().name("m2k-driver".into()).spawn(move || keep_alive(&shared))
        };
        let helper = match helper {
            Ok(helper) => Some(helper),
            Err(error) => {
                // Without keepalives the driver would let go of every held key after two
                // seconds.
                let mut injector = DriverInjector {
                    shared,
                    fallback: SendInputInjector::new(WindowsKeyMode::Auto),
                    helper: None,
                    uac: (0, false),
                };
                injector.close();
                return Err(OutputError::Unavailable(format!(
                    "The MIDI 2 Keyboard driver cannot be used: no thread for it ({error})."
                )));
            }
        };
        set_lost(None);
        Ok(DriverInjector {
            shared,
            fallback: SendInputInjector::new(WindowsKeyMode::Auto),
            helper,
            uac: (0, false),
        })
    }

    fn is_lost(&self) -> bool {
        self.shared.lost.load(Ordering::SeqCst)
    }

    /// Runs `op` on the link while the device is there; a failed write gives the device up.
    fn drive(&self, op: impl FnOnce(&mut Link) -> std::result::Result<(), Fail>) -> Outcome {
        let mut link = lock(&self.shared.link);
        if link.device.is_none() {
            return Err(Fail::Lost);
        }
        let result = op(&mut link);
        if let Err(Fail::Io(error)) = &result {
            let reason = format!("The MIDI 2 Keyboard driver stopped answering: {error}.");
            link.lose(&self.shared, reason, false);
            return Err(Fail::Lost);
        }
        // The helper plans its next keepalive from the last write.
        self.shared.wake.notify_all();
        result
    }

    /// A press must not reach a secure screen or the UAC prompt (`SendInput` never could).
    fn may_press(&mut self) -> Result<()> {
        if !on_normal_desktop() {
            return Err(OutputError::Permission(SECURE_SCREEN.into()));
        }
        let hwnd = unsafe { GetForegroundWindow() };
        if self.uac.0 != hwnd as usize {
            self.uac = (hwnd as usize, platform::is_uac_prompt(hwnd));
        }
        if self.uac.1 {
            return Err(OutputError::Permission(SECURE_SCREEN.into()));
        }
        Ok(())
    }

    /// Waits until Windows has taken in the last key or button change made through the driver,
    /// at most [`SETTLE_LIMIT`]. `SendInput` events are taken in at once, the driver's reports
    /// a fraction of a millisecond after the write (measured: half of them were not in yet when
    /// it returned), so text right after Ctrl+A could otherwise arrive while Ctrl is still down.
    /// Windows takes reports in order, so the last change showing means all of them do.
    fn settle(&self) {
        let Some((change, at)) = lock(&self.shared.link).last_change else { return };
        if at.elapsed() > SETTLE_WINDOW {
            return;
        }
        let (vk, down) = match change {
            Change::Key(key, down) => match super::virtual_key(key) {
                Some(vk) => (vk, down),
                None => return, // nothing to watch (Brightness, ...)
            },
            Change::Button(button, down) => (button_vk(button), down),
        };
        let deadline = Instant::now() + SETTLE_LIMIT;
        // GetAsyncKeyState reads the state Windows has taken in.
        while (unsafe { GetAsyncKeyState(i32::from(vk)) } as u16 & 0x8000 != 0) != down
            && Instant::now() < deadline
        {
            thread::yield_now();
        }
    }

    /// Releases everything, stops the helper and closes the device.
    fn close(&mut self) {
        let notification = {
            let mut link = lock(&self.shared.link);
            link.stopping = true;
            if let Some(mut device) = link.device.take() {
                // Only when something is still down through this injector (normally the engine
                // has released everything first): the driver then lets go of all it has down,
                // and an empty report also lifts a key that a real keyboard holds too.
                if !link.keys.is_empty() || link.buttons != 0 {
                    let released = device.command(&[COMMAND_RELEASE]).is_ok();
                    if !released {
                        link.release_by_sendinput();
                    }
                }
                drop(device);
                link.keys.clear();
                link.buttons = 0;
            }
            link.notification.take()
        };
        self.shared.wake.notify_all();
        drop(notification);
        if let Some(helper) = self.helper.take() {
            let _ = helper.join();
        }
    }
}

type Outcome = std::result::Result<(), Fail>;

impl Drop for DriverInjector {
    fn drop(&mut self) {
        self.close();
    }
}

impl Link {
    /// Gives the device up: releases what it holds (through the driver when `ask_driver` and it
    /// still answers, otherwise through `SendInput`), closes it and says why ([`lost`]).
    fn lose(&mut self, shared: &Shared, reason: String, ask_driver: bool) {
        let Some(mut device) = self.device.take() else { return };
        log::warn!("{reason} Keys go the Automatic way (SendInput) from now on.");
        let released = ask_driver && device.command(&[COMMAND_RELEASE]).is_ok();
        drop(device);
        if !released {
            self.release_by_sendinput();
        }
        self.keys.clear();
        self.buttons = 0;
        self.holding = false;
        self.last_change = None;
        set_lost(Some(reason));
        shared.lost.store(true, Ordering::SeqCst);
        shared.wake.notify_all();
    }

    /// Releases what the driver was told is down through `SendInput`, in case Windows still
    /// has it down (ordinary keys before modifiers).
    fn release_by_sendinput(&self) {
        let keys = self.keys.iter().map(|(key, _)| *key);
        let ordinary = keys.clone().filter(|key| !key.is_modifier());
        let modifiers = keys.filter(|key| key.is_modifier());
        let buttons = BUTTONS.into_iter().filter(|button| self.buttons & button_bit(*button) != 0);
        release_by_sendinput(ordinary.chain(modifiers), buttons);
    }

    fn keyboard_report(&self) -> [u8; KEYBOARD_REPORT_SIZE] {
        let mut report = [0; KEYBOARD_REPORT_SIZE];
        report[0] = REPORT_KEYBOARD;
        let mut slot = 2;
        for (_, usage) in &self.keys {
            if let Some(bit) = usage.modifier_bit() {
                report[1] |= bit;
            } else if let HidUsage::Keyboard(code) = usage
                && slot < report.len()
            {
                report[slot] = *code;
                slot += 1;
            }
        }
        report
    }

    fn consumer_report(&self) -> [u8; CONSUMER_REPORT_SIZE] {
        let mut report = [0; CONSUMER_REPORT_SIZE];
        report[0] = REPORT_CONSUMER;
        let usages = self.keys.iter().filter_map(|(_, usage)| match usage {
            HidUsage::Consumer(code) => Some(*code),
            _ => None,
        });
        for (slot, code) in report[1..].as_chunks_mut::<2>().0.iter_mut().zip(usages) {
            *slot = code.to_le_bytes();
        }
        report
    }

    fn system_report(&self) -> [u8; SYSTEM_REPORT_SIZE] {
        let mut bits = 0;
        for (_, usage) in &self.keys {
            if let HidUsage::System(code @ 0x81..=0x83) = usage {
                bits |= 1 << (code - 0x81);
            }
        }
        [REPORT_SYSTEM, bits]
    }

    fn mouse_report(&self, dx: i16, dy: i16, wheel: i8, pan: i8) -> [u8; MOUSE_REPORT_SIZE] {
        let [dx0, dx1] = dx.to_le_bytes();
        let [dy0, dy1] = dy.to_le_bytes();
        [REPORT_MOUSE, self.buttons, dx0, dx1, dy0, dy1, wheel as u8, pan as u8]
    }

    /// Writes `reports` (input reports, id first), one command each. After a pause in which the
    /// driver's watchdog may have released what it held, the whole state goes first.
    fn send(&mut self, reports: &[&[u8]]) -> io::Result<()> {
        let stale = self.holding && self.last_write.is_none_or(|at| at.elapsed() >= RESEND_AFTER);
        let state = stale.then(|| {
            (
                self.keyboard_report(),
                self.consumer_report(),
                self.system_report(),
                self.mouse_report(0, 0, 0, 0),
            )
        });
        let Some(device) = self.device.as_mut() else {
            return Err(io::Error::other("the device is closed"));
        };
        let mut write = |payload: &[u8]| {
            self.last_write = Some(Instant::now());
            device.command(payload)
        };
        if let Some((keyboard, consumer, system, mouse)) = &state {
            for payload in [&keyboard[..], &consumer[..], &system[..], &mouse[..]] {
                write(payload)?;
            }
        }
        for payload in reports {
            write(payload)?;
        }
        self.holding = !self.keys.is_empty() || self.buttons != 0;
        Ok(())
    }

    /// Writes the report of `usage`'s collection.
    fn send_for(&mut self, usage: HidUsage) -> io::Result<()> {
        match usage {
            HidUsage::Keyboard(_) => {
                let report = self.keyboard_report();
                self.send(&[&report])
            }
            HidUsage::Consumer(_) => {
                let report = self.consumer_report();
                self.send(&[&report])
            }
            HidUsage::System(_) => {
                let report = self.system_report();
                self.send(&[&report])
            }
        }
    }

    fn holds(&self, key: Key) -> bool {
        self.keys.iter().any(|(held, _)| *held == key)
    }

    fn press(&mut self, key: Key, usage: HidUsage) -> std::result::Result<(), Fail> {
        if self.holds(key) {
            // A modifier pressed again changes nothing. Any other key is let go and pressed
            // again, so the press registers (the HID form of SendInput's repeated key-down).
            if usage.modifier_bit().is_some() {
                return Ok(());
            }
            self.keys.retain(|(held, _)| *held != key);
            self.send_for(usage)?;
        } else {
            // A report has room for so many: the press is refused rather than sent wrong.
            let slot = |held: &HidUsage| match held {
                HidUsage::Keyboard(_) if held.modifier_bit().is_none() => Some(0),
                HidUsage::Consumer(_) => Some(1),
                _ => None,
            };
            let (most, what) = match slot(&usage) {
                Some(0) => (KEYBOARD_KEYS, "keys besides Shift, Ctrl, Alt and Win"),
                Some(_) => (CONSUMER_KEYS, "media, browser and launch keys"),
                None => (usize::MAX, ""),
            };
            let down = self.keys.iter().filter(|(_, held)| slot(held) == slot(&usage)).count();
            if down >= most {
                return Err(Fail::Refused(OutputError::Other(format!(
                    "{} was not pressed: at most {most} {what} can be down at once through the \
                     driver.",
                    key.label()
                ))));
            }
        }
        self.keys.push((key, usage));
        self.last_change = Some((Change::Key(key, true), Instant::now()));
        Ok(self.send_for(usage)?)
    }

    fn release(&mut self, key: Key) -> std::result::Result<(), Fail> {
        let Some(index) = self.keys.iter().position(|(held, _)| *held == key) else {
            return Ok(());
        };
        let (_, usage) = self.keys.remove(index);
        self.last_change = Some((Change::Key(key, false), Instant::now()));
        Ok(self.send_for(usage)?)
    }

    fn button(&mut self, button: MouseButton, down: bool) -> std::result::Result<(), Fail> {
        let bit = button_bit(button);
        let before = self.buttons;
        if down {
            self.buttons |= bit;
        } else {
            self.buttons &= !bit;
        }
        if !down && before == self.buttons {
            return Ok(()); // not down through the driver
        }
        self.last_change = Some((Change::Button(button, down), Instant::now()));
        let report = self.mouse_report(0, 0, 0, 0);
        Ok(self.send(&[&report])?)
    }

    /// Relative movement and wheel notches, split into the ranges of the mouse report.
    fn motion(&mut self, mut dx: i32, mut dy: i32, mut wheel: i32, mut pan: i32) -> Outcome {
        for _ in 0..MAX_MOTION_REPORTS {
            if dx == 0 && dy == 0 && wheel == 0 && pan == 0 {
                break;
            }
            let (x, y) = (dx.clamp(-32767, 32767), dy.clamp(-32767, 32767));
            let (w, p) = (wheel.clamp(-127, 127), pan.clamp(-127, 127));
            let report = self.mouse_report(x as i16, y as i16, w as i8, p as i8);
            self.send(&[&report])?;
            (dx, dy, wheel, pan) = (dx - x, dy - y, wheel - w, pan - p);
        }
        Ok(())
    }

    /// The helper's periodic write while something is down.
    fn keepalive(&mut self) -> io::Result<()> {
        if self.last_write.is_none_or(|at| at.elapsed() >= RESEND_AFTER) {
            return self.send(&[]); // the whole state
        }
        let Some(device) = self.device.as_mut() else { return Ok(()) };
        self.last_write = Some(Instant::now());
        device.command(&[COMMAND_KEEPALIVE])
    }
}

impl Shared {
    fn wait<'a>(&'a self, link: MutexGuard<'a, Link>) -> MutexGuard<'a, Link> {
        self.wake.wait(link).unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Windows is about to remove the device: let go of it while it still answers.
    fn removing(&self) {
        let mut link = lock(&self.link);
        if link.device.is_some() {
            let reason = "Windows is removing or updating the MIDI 2 Keyboard driver.".to_string();
            link.lose(self, reason, true);
        }
    }
}

/// The helper thread: keepalives while something is down; unregisters the removal
/// notification once the device is gone. Ends when the injector closes.
fn keep_alive(shared: &Shared) {
    loop {
        match catch_unwind(AssertUnwindSafe(|| keep_alive_loop(shared))) {
            Ok(()) => return,
            // A bug: keep the watchdog fed rather than lose every held key.
            Err(_) => thread::sleep(Duration::from_millis(100)),
        }
    }
}

fn keep_alive_loop(shared: &Shared) {
    let mut link = lock(&shared.link);
    loop {
        if link.stopping {
            return;
        }
        if link.device.is_none() {
            if let Some(notification) = link.notification.take() {
                drop(link);
                drop(notification);
                link = lock(&shared.link);
            } else {
                link = shared.wait(link);
            }
            continue;
        }
        if !link.holding {
            link = shared.wait(link);
            continue;
        }
        let since = link.last_write.map_or(Duration::MAX, |at| at.elapsed());
        if since >= KEEPALIVE {
            if let Err(error) = link.keepalive() {
                let reason = format!("The MIDI 2 Keyboard driver stopped answering: {error}.");
                link.lose(shared, reason, false);
            }
            continue;
        }
        link = shared
            .wake
            .wait_timeout(link, KEEPALIVE - since)
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .0;
    }
}

/// Whether input goes to the user's normal desktop. Not on the lock screen, the Ctrl+Alt+Del
/// screen or a UAC prompt's secure desktop (none of which this process may open).
fn on_normal_desktop() -> bool {
    let desktop = unsafe { OpenInputDesktop(0, 0, DESKTOP_READOBJECTS) };
    if desktop.is_null() {
        return false;
    }
    let mut name = [0u16; 32];
    let mut needed = 0u32;
    let ok = unsafe {
        GetUserObjectInformationW(
            desktop,
            UOI_NAME,
            name.as_mut_ptr().cast(),
            size_of_val(&name) as u32,
            &mut needed,
        )
    };
    unsafe { CloseDesktop(desktop) };
    let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    ok != 0 && String::from_utf16_lossy(&name[..end]).eq_ignore_ascii_case("Default")
}

/// Windows' notification about the device's removal.
struct Notification(HCMNOTIFICATION);

// SAFETY: a registration handle, usable from any thread.
unsafe impl Send for Notification {}

impl Notification {
    /// Asks to be told before the device behind `handle` goes away. `shared` must outlive the
    /// registration (the injector unregisters before it lets go of it).
    fn register(handle: HANDLE, shared: &Arc<Shared>) -> Option<Notification> {
        let filter = CM_NOTIFY_FILTER {
            cbSize: size_of::<CM_NOTIFY_FILTER>() as u32,
            Flags: 0,
            FilterType: CM_NOTIFY_FILTER_TYPE_DEVICEHANDLE,
            Reserved: 0,
            u: CM_NOTIFY_FILTER_0 { DeviceHandle: CM_NOTIFY_FILTER_0_1 { hTarget: handle } },
        };
        let mut notification: HCMNOTIFICATION = null_mut();
        let status = unsafe {
            CM_Register_Notification(
                &filter,
                Arc::as_ptr(shared).cast(),
                Some(on_device_change),
                &mut notification,
            )
        };
        if status != CR_SUCCESS {
            // Removing the device (a driver update) then waits for a restart while we run.
            log::warn!("no removal notification for the driver's device (CONFIGRET {status})");
            return None;
        }
        Some(Notification(notification))
    }
}

impl Drop for Notification {
    fn drop(&mut self) {
        // Waits for a callback in progress.
        unsafe { CM_Unregister_Notification(self.0) };
    }
}

unsafe extern "system" fn on_device_change(
    _notification: HCMNOTIFICATION,
    context: *const c_void,
    action: CM_NOTIFY_ACTION,
    _data: *const CM_NOTIFY_EVENT_DATA,
    _size: u32,
) -> u32 {
    if matches!(
        action,
        CM_NOTIFY_ACTION_DEVICEQUERYREMOVE
            | CM_NOTIFY_ACTION_DEVICEREMOVEPENDING
            | CM_NOTIFY_ACTION_DEVICEREMOVECOMPLETE
    ) {
        // SAFETY: the registration's context, alive until it is unregistered.
        let shared = unsafe { &*context.cast::<Shared>() };
        let _ = catch_unwind(AssertUnwindSafe(|| shared.removing()));
    }
    ERROR_SUCCESS
}

impl Injector for DriverInjector {
    fn name(&self) -> &'static str {
        if self.is_lost() { self.fallback.name() } else { NAME }
    }

    fn supports(&self, key: Key) -> bool {
        if self.is_lost() { self.fallback.supports(key) } else { usage(key).is_some() }
    }

    fn repeats_held_keys(&self) -> bool {
        // kbdhid repeats a held key of a HID keyboard at the user's typematic settings.
        !self.is_lost()
    }

    fn max_text_chunk(&self) -> Option<usize> {
        self.fallback.max_text_chunk()
    }

    fn key_down(&mut self, key: Key) -> Result<()> {
        if self.is_lost() || self.fallback.holds_key(key) {
            return self.fallback.key_down(key);
        }
        let usage = usage(key).ok_or_else(|| OutputError::Unsupported(key.label(), NAME))?;
        self.may_press()?;
        match self.drive(|link| link.press(key, usage)) {
            Ok(()) => Ok(()),
            Err(Fail::Refused(error)) => Err(error),
            Err(_) => self.fallback.key_down(key),
        }
    }

    fn key_up(&mut self, key: Key) -> Result<()> {
        if self.fallback.holds_key(key) {
            return self.fallback.key_up(key);
        }
        match self.drive(|link| link.release(key)) {
            Err(Fail::Refused(error)) => Err(error),
            // Lost: what the driver held was released then.
            _ => Ok(()),
        }
    }

    fn text(&mut self, text: &str) -> Result<()> {
        self.settle();
        self.fallback.text(text)
    }

    fn mouse_button(&mut self, button: MouseButton, down: bool) -> Result<()> {
        if self.is_lost() || self.fallback.holds_button(button) {
            return self.fallback.mouse_button(button, down);
        }
        if down {
            self.may_press()?;
        }
        match self.drive(|link| link.button(button, down)) {
            Ok(()) => Ok(()),
            Err(Fail::Refused(error)) => Err(error),
            Err(_) if down => self.fallback.mouse_button(button, true),
            Err(_) => Ok(()),
        }
    }

    fn mouse_move_relative(&mut self, dx: i32, dy: i32) -> Result<()> {
        if dx == 0 && dy == 0 {
            return Ok(());
        }
        if self.is_lost() {
            return self.fallback.mouse_move_relative(dx, dy);
        }
        self.may_press()?;
        match self.drive(|link| link.motion(dx, dy, 0, 0)) {
            Ok(()) => Ok(()),
            Err(Fail::Refused(error)) => Err(error),
            Err(_) => self.fallback.mouse_move_relative(dx, dy),
        }
    }

    fn mouse_move_absolute(&mut self, x: i32, y: i32) -> Result<()> {
        self.settle();
        self.fallback.mouse_move_absolute(x, y)
    }

    fn scroll(&mut self, dx: i32, dy: i32) -> Result<()> {
        if dx == 0 && dy == 0 {
            return Ok(());
        }
        if self.is_lost() {
            return self.fallback.scroll(dx, dy);
        }
        self.may_press()?;
        match self.drive(|link| link.motion(0, 0, dy, dx)) {
            Ok(()) => Ok(()),
            Err(Fail::Refused(error)) => Err(error),
            Err(_) => self.fallback.scroll(dx, dy),
        }
    }
}
