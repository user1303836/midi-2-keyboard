//! Platform probes used by the engine and the UI.
//!
//! CONTRACT (keep stable): [`foreground_app`] and [`permissions`]. Both must be cheap enough to
//! poll a few times per second and must never panic.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;

use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// The application that currently has keyboard focus.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, TS)]
pub struct ForegroundApp {
    /// Executable / process name without directory, e.g. `"Photoshop.exe"`, `"Ableton Live 12"`,
    /// `"firefox"`. Empty when unknown.
    pub process: String,
    /// Title of the focused window. Empty when unknown or unavailable.
    pub title: String,
    /// Platform specific stable identifier when one exists (macOS bundle id, X11 WM_CLASS).
    pub app_id: String,
    /// Process id, 0 when unknown.
    pub pid: u32,
    /// The application runs with higher privileges than midi-2-keyboard (Windows: as
    /// administrator), so Windows refuses to deliver our input into it until midi-2-keyboard
    /// runs as administrator too. Always `false` on other platforms.
    #[serde(default)]
    pub elevated: bool,
}

/// State of the OS permissions input injection depends on.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, TS)]
pub struct Permissions {
    /// `true` when injected input will actually reach other applications.
    pub can_inject: bool,
    /// `true` when the foreground application can be detected (per-app profiles/conditions).
    pub can_detect_foreground: bool,
    /// Human readable, actionable explanation when something is missing, otherwise empty.
    /// (macOS: Accessibility permission; Linux: /dev/uinput access, Wayland limitations.)
    pub hint: String,
}

/// Returns the application that currently has keyboard focus, if it can be determined.
///
/// Windows: the process owning the foreground window (for UWP apps hosted by
/// `ApplicationFrameHost.exe`, the app's own process); `app_id` is the AppUserModelID of
/// packaged apps. macOS: `NSWorkspace`'s frontmost application (`app_id` = bundle id), the
/// window title only with the Accessibility permission. Linux X11: the EWMH active window
/// (`app_id` = WM_CLASS class); Wayland: always `None`.
pub fn foreground_app() -> Option<ForegroundApp> {
    catch_unwind(imp::foreground_app).unwrap_or(None)
}

/// Applications that have a visible top-level window, one entry per application (process),
/// sorted by name: the choices for "pick an application" lists. Takes a few milliseconds, so
/// call it on demand rather than in a polling loop; never panics.
///
/// Windows: visible, unowned, non-tool, non-cloaked windows (UWP apps resolved like in
/// [`foreground_app`]). macOS: the regular (Dock) applications, without window titles. Linux
/// X11: the window manager's client list without docks, desktops and windows hidden from the
/// taskbar. Wayland: empty (clients cannot see other windows there).
pub fn running_apps() -> Vec<ForegroundApp> {
    catch_unwind(imp::running_apps).unwrap_or_default()
}

/// Reports whether the permissions needed for input injection are in place.
pub fn permissions() -> Permissions {
    catch_unwind(imp::permissions).unwrap_or_else(|_| Permissions {
        can_inject: false,
        can_detect_foreground: false,
        hint: "The permission check failed unexpectedly.".into(),
    })
}

/// Asks the OS to show its permission prompt / settings pane when one exists (macOS
/// Accessibility). No-op elsewhere.
pub fn request_permissions() {
    let _ = catch_unwind(AssertUnwindSafe(imp::request_permissions));
}

/// Whether midi-2-keyboard itself runs with elevated privileges (Windows: as administrator,
/// which it needs to send input into other elevated programs). Read once, so it is free to
/// call often. Always `false` elsewhere.
pub fn is_elevated() -> bool {
    catch_unwind(imp::is_elevated).unwrap_or(false)
}

/// Whether MIDI 2 Keyboard's own input driver (Windows, `WindowsKeyMode::Driver`) can be used.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum DriverState {
    /// There is no such driver on this platform (everywhere but Windows).
    Unsupported,
    /// No device of the driver is present: it is not installed, or its device is not running
    /// (disabled, or waiting for a restart).
    NotInstalled,
    /// Installed and answering. `version` is the protocol it speaks, the one this build speaks.
    Ready { version: u32 },
    /// Installed, but it speaks protocol `version` and this build of the app needs `expected`.
    Incompatible { version: u32, expected: u32 },
    /// The device is there but could not be used: opening it, or asking it for its version,
    /// failed.
    Failed { error: String },
}

/// Looks for MIDI 2 Keyboard's input driver and asks it for its protocol version. Takes a few
/// milliseconds (it lists the HID devices), so call it on demand or on a slow timer; never
/// panics.
pub fn driver_state() -> DriverState {
    #[cfg(windows)]
    {
        catch_unwind(crate::windows::driver::state).unwrap_or_else(|_| DriverState::Failed {
            error: "The driver check failed unexpectedly.".into(),
        })
    }
    #[cfg(not(windows))]
    DriverState::Unsupported
}

/// Why the injector that was using MIDI 2 Keyboard's input driver lost it (the device was
/// removed, disabled or updated, or stopped answering), from then on until an injector opens
/// the device again. That injector sends everything the Automatic way in the meantime. Cheap;
/// always `None` but on Windows.
pub fn driver_lost() -> Option<String> {
    #[cfg(windows)]
    {
        crate::windows::driver::lost()
    }
    #[cfg(not(windows))]
    None
}

/// Starts this program again with administrator rights, passing `args` (Windows: the UAC
/// prompt, which only the user can answer; this call waits for that answer). On `Ok` the
/// elevated copy is starting: the caller should exit promptly, and the new instance must not be
/// turned away by single-instance handling. `Err` says why nothing started (the user declined
/// the prompt, ...). Not available on macOS and Linux.
pub fn relaunch_elevated(args: &[String]) -> Result<(), String> {
    catch_unwind(AssertUnwindSafe(|| imp::relaunch_elevated(args)))
        .unwrap_or_else(|_| Err("Restarting as administrator failed unexpectedly.".into()))
}

/// The hardware id the Windows driver package (`driver/windows`) installs on: a root-enumerated
/// device, not one on a bus. Same as `M2K_HARDWARE_ID` in `driver/windows/protocol.h`.
pub const DRIVER_HARDWARE_ID: &str = r"Root\M2KVirtualHid";

/// The driver package's setup information file. The package directory holds it with its catalog
/// and binary (`m2kvhid.cat`, `m2kvhid.dll`), and, when the package is signed with a certificate
/// of its own, that certificate as `m2kvhid.cer`.
pub const DRIVER_INF: &str = "m2kvhid.inf";

/// What [`install_driver`] or [`remove_driver`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum DriverChange {
    /// The device was created and the driver installed on it.
    Installed,
    /// The device was there; the package replaced its driver (Windows ranked it newer, or the
    /// install was forced).
    Updated,
    /// The device was there and its driver is this package's version or newer: nothing changed.
    AlreadyCurrent,
    /// The device, every copy of the package in the driver store and the certificate the install
    /// added are gone.
    Removed,
    /// There was nothing to remove.
    NotInstalled,
}

/// The outcome of [`install_driver`] or [`remove_driver`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct DriverOutcome {
    pub change: DriverChange,
    /// Windows has to restart before the change takes full effect.
    pub restart_needed: bool,
    /// The above in a sentence or two for the user ("The driver is updated. Restart Windows to
    /// finish.").
    pub message: String,
}

/// What of the driver is on this machine: its devices, its packages in the driver store and the
/// certificate stores holding its certificate. For diagnostics (`m2k driver
/// status`); whether the driver can be used right now is [`driver_state`]'s business.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, TS)]
pub struct DriverInstallation {
    pub devices: Vec<DriverDevice>,
    pub packages: Vec<DriverPackage>,
    /// "Root", "TrustedPublisher": the machine certificate stores holding a certificate of the
    /// driver's (one an install added, or one named "MIDI 2 Keyboard driver …").
    pub certificate_stores: Vec<String>,
}

/// A device with the driver's hardware id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct DriverDevice {
    /// E.g. `ROOT\HIDCLASS\0000`.
    pub instance_id: String,
    /// `false`: Windows remembers the device, but it is not there.
    pub present: bool,
    /// What Device Manager would report as the device's problem; empty when there is none.
    pub problem: String,
    pub restart_needed: bool,
    /// The driver store's name of the package installed on it (`oem12.inf`); empty when none.
    pub inf: String,
    /// The installed driver's version; empty when none.
    pub version: String,
    /// The installed driver's date (`MM/DD/YYYY`); empty when none.
    pub date: String,
}

impl DriverDevice {
    /// The installed driver's version and date, to compare with [`driver_package_version`];
    /// `None` when the device has no driver.
    pub fn driver_version(&self) -> Option<DriverVersion> {
        (!self.version.is_empty())
            .then(|| DriverVersion { version: self.version.clone(), date: self.date.clone() })
    }
}

/// A driver's `DriverVer`, which is what Windows ranks drivers for the same device by: the date
/// first, then the version number.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize, TS)]
pub struct DriverVersion {
    /// E.g. `1.0.0.0`.
    pub version: String,
    /// `MM/DD/YYYY`, as INF files write it.
    pub date: String,
}

impl DriverVersion {
    /// Whether Windows takes a driver of this version over one of `other`: a later date, or the
    /// same date and a higher version. [`install_driver`] (without `force`) leaves exactly this
    /// decision to Windows, so "an update is available" and what an install then does agree.
    /// Parts that do not parse count as 0.
    pub fn is_newer_than(&self, other: &DriverVersion) -> bool {
        (date_key(&self.date), version_key(&self.version))
            > (date_key(&other.date), version_key(&other.version))
    }
}

/// `MM/DD/YYYY` → (year, month, day).
fn date_key(date: &str) -> (u32, u32, u32) {
    let mut parts = date.split(['/', '-']).map(|part| part.trim().parse().unwrap_or(0));
    let (month, day, year) =
        (parts.next().unwrap_or(0), parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    (year, month, day)
}

/// `a.b.c.d` → [a, b, c, d], missing parts 0.
fn version_key(version: &str) -> [u32; 4] {
    let mut key = [0; 4];
    for (slot, part) in key.iter_mut().zip(version.split('.')) {
        *slot = part.trim().parse().unwrap_or(0);
    }
    key
}

/// The version of the driver package at `package` (its directory, or the path of its
/// [`DRIVER_INF`]): its INF's `DriverVer`. `None` when there is no such INF or it states none.
/// Reads one small file: cheap enough for every look at the driver's settings.
pub fn driver_package_version(package: &Path) -> Option<DriverVersion> {
    let inf = if package.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("inf")) {
        package.to_path_buf()
    } else {
        package.join(DRIVER_INF)
    };
    inf_driver_version(&inf_text(&std::fs::read(inf).ok()?))
}

/// An INF file's text: UTF-16 with a byte order mark, otherwise UTF-8 or ANSI (read as UTF-8,
/// which keeps the ASCII that matters here).
pub(crate) fn inf_text(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let units: Vec<u16> =
            rest.as_chunks::<2>().0.iter().map(|pair| u16::from_le_bytes(*pair)).collect();
        return String::from_utf16_lossy(&units);
    }
    String::from_utf8_lossy(bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)).into_owned()
}

/// `DriverVer = 12/04/2026,1.0.0.0` (comments and spacing allowed) → its version and date.
pub(crate) fn inf_driver_version(text: &str) -> Option<DriverVersion> {
    text.lines().find_map(|line| {
        let line = line.split(';').next().unwrap_or_default();
        let (key, value) = line.split_once('=')?;
        if !key.trim().eq_ignore_ascii_case("DriverVer") {
            return None;
        }
        let (date, version) = value.split_once(',').unwrap_or((value, ""));
        Some(DriverVersion { version: version.trim().to_string(), date: date.trim().to_string() })
    })
}

/// A copy of the driver package in the driver store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct DriverPackage {
    /// The driver store's name for it, e.g. `oem12.inf`.
    pub inf: String,
    /// Its version (`DriverVer`), e.g. `1.0.0.0`, as [`DriverDevice::version`] gives it.
    pub version: String,
    /// The date of its `DriverVer`, as the INF states it (`MM/DD/YYYY`).
    pub date: String,
}

/// Installs the Windows driver from the package directory `package` (or the path of its
/// [`DRIVER_INF`]), or updates it in place. Needs administrator rights (an `Err` saying so,
/// before anything is touched, without them). Idempotent: one device at most, created only when
/// there is none; the package goes onto it only when Windows ranks it newer than the installed
/// driver, unless `force`. A `m2kvhid.cer` next to the INF is first added to the machine's Root
/// and TrustedPublisher certificate stores (only a certificate limited to signing code). Blocks
/// for seconds, and as long as the user takes to answer Windows' own prompt when it asks whether
/// to trust the publisher. `Err` is a sentence for the user. Windows only.
pub fn install_driver(package: &Path, force: bool) -> Result<DriverOutcome, String> {
    #[cfg(windows)]
    return catch_unwind(AssertUnwindSafe(|| {
        crate::windows::driver_install::install(package, force)
    }))
    .unwrap_or_else(|_| Err("Installing the driver failed unexpectedly.".into()));
    #[cfg(not(windows))]
    {
        let _ = (package, force);
        Err(NO_DRIVER.into())
    }
}

/// Removes the Windows driver: every device with [`DRIVER_HARDWARE_ID`] (also ones that are not
/// there), every copy of the package in the driver store, and its certificate (see
/// [`DriverInstallation::certificate_stores`]).
/// Needs administrator rights. `Err` is a sentence for the user. Windows only.
pub fn remove_driver() -> Result<DriverOutcome, String> {
    #[cfg(windows)]
    return catch_unwind(crate::windows::driver_install::remove)
        .unwrap_or_else(|_| Err("Removing the driver failed unexpectedly.".into()));
    #[cfg(not(windows))]
    Err(NO_DRIVER.into())
}

/// What of the driver is installed (see [`DriverInstallation`]). Takes some milliseconds (it
/// lists the root-enumerated devices and reads the driver store's INF files): call it on demand.
/// Empty outside Windows.
pub fn driver_installation() -> DriverInstallation {
    #[cfg(windows)]
    return catch_unwind(crate::windows::driver_install::installation).unwrap_or_default();
    #[cfg(not(windows))]
    DriverInstallation::default()
}

#[cfg(not(windows))]
const NO_DRIVER: &str = "The MIDI 2 Keyboard driver exists only for Windows.";

/// Why [`run_elevated`] did not run its program to the end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElevationError {
    /// The user declined the UAC prompt: nothing ran.
    Cancelled,
    /// Windows could not start it (or this is not Windows); a sentence for the user.
    Failed(String),
}

/// Runs this program once more with administrator rights, passing `args`, and waits for it to
/// end: a one-off elevated helper, not a restart (Windows: the UAC prompt, which only the user
/// can answer). Returns the helper's exit code. Blocks for as long as the helper runs, so call
/// it off the UI thread. Windows only.
pub fn run_elevated(args: &[String]) -> Result<u32, ElevationError> {
    #[cfg(windows)]
    {
        catch_unwind(AssertUnwindSafe(|| imp::run_elevated(args))).unwrap_or_else(|_| {
            Err(ElevationError::Failed(
                "Running the administrator helper failed unexpectedly.".into(),
            ))
        })
    }
    #[cfg(not(windows))]
    {
        let _ = args;
        Err(ElevationError::Failed(NO_ELEVATION.into()))
    }
}

#[cfg(target_os = "linux")]
use crate::linux::platform as imp;
#[cfg(target_os = "macos")]
use crate::macos::platform as imp;
#[cfg(windows)]
use crate::windows::platform as imp;

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
mod imp {
    use super::{ForegroundApp, Permissions};

    pub fn foreground_app() -> Option<ForegroundApp> {
        None
    }

    pub fn running_apps() -> Vec<ForegroundApp> {
        Vec::new()
    }

    pub fn permissions() -> Permissions {
        Permissions { can_inject: true, can_detect_foreground: false, hint: String::new() }
    }

    pub fn request_permissions() {}

    pub fn is_elevated() -> bool {
        false
    }

    pub fn relaunch_elevated(_args: &[String]) -> Result<(), String> {
        Err(super::NO_ELEVATION.into())
    }
}

/// `relaunch_elevated` where there is no such thing.
#[cfg_attr(windows, allow(dead_code))]
pub(crate) const NO_ELEVATION: &str =
    "Restarting with administrator rights is not available on this platform.";
