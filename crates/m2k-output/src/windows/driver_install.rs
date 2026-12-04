//! Installing and removing the virtual HID driver of `driver/windows`: one root-enumerated device
//! with the hardware id [`DRIVER_HARDWARE_ID`], the driver package in the driver store and, for a
//! package signed with a certificate of its own, that certificate in the machine's Root and
//! TrustedPublisher stores.
//!
//! Install follows devcon (`setup/devcon/cmds.cpp` in Windows-driver-samples):
//! 1. `m2kvhid.cer` next to the INF, when there is one, into both certificate stores, marked with
//!    [`CERT_MARK`] as its friendly name. Only a certificate limited to
//!    signing code: a trusted root that could also vouch for web sites would be a risk of its own.
//! 2. When no device with our hardware id is there: `SetupDiGetINFClass` →
//!    `SetupDiCreateDeviceInfoList` → `SetupDiCreateDeviceInfo(DICD_GENERATE_ID)` →
//!    `SPDRP_HARDWAREID` → `DIF_REGISTERDEVICE`. Devices Windows remembers but that are not there,
//!    and every device beyond the first, are removed: there is one device at most.
//! 3. `UpdateDriverForPlugAndPlayDevices`: stages the package in the driver store and puts it on
//!    the device when Windows ranks it better than the driver there (or always, with `force`).
//!    `ERROR_NO_MORE_ITEMS` means the driver there is the same or newer.
//! 4. The device's state afterwards: a problem code is an error, "needs a restart" is reported.
//! 5. Older copies of the package that no device uses any more are deleted from the store.
//!
//! A device created by a failed install is removed again, so a retry starts clean.
//!
//! Remove: `DiUninstallDevice` for every device with our hardware id, present or not, then
//! `SetupUninstallOEMInf` for every `oemNN.inf` in the store that names our hardware id (found by
//! reading them, not by guessing the number), then our certificate out of both stores: the ones
//! marked, and ones whose subject starts with [`CERT_MARK`] (the development certificate is
//! "MIDI 2 Keyboard driver (development)"), which also finds one added by hand.
//!
//! Everything needs administrator rights; without them nothing is touched.

use std::collections::HashSet;
use std::ffi::{CStr, OsStr};
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_DevNode_Status, CM_PROB_DISABLED, CM_PROB_DRIVER_FAILED_LOAD, CM_PROB_FAILED_ADD,
    CM_PROB_FAILED_DRIVER_ENTRY, CM_PROB_FAILED_INSTALL, CM_PROB_FAILED_START,
    CM_PROB_NEED_RESTART, CM_PROB_UNSIGNED_DRIVER, CR_SUCCESS, DICD_GENERATE_ID,
    DIF_REGISTERDEVICE, DIGCF_ALLCLASSES, DN_HAS_PROBLEM, DN_NEED_RESTART, DiUninstallDevice,
    HDEVINFO, INSTALLFLAG_FORCE, MAX_CLASS_NAME_LEN, SP_DEVINFO_DATA, SPDRP_HARDWAREID,
    SUOI_FORCEDELETE, SetupDiCallClassInstaller, SetupDiCreateDeviceInfoList,
    SetupDiCreateDeviceInfoW, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo,
    SetupDiGetClassDevsW, SetupDiGetDeviceInstanceIdW, SetupDiGetDevicePropertyW,
    SetupDiGetDeviceRegistryPropertyW, SetupDiGetINFClassW, SetupDiSetDeviceRegistryPropertyW,
    SetupUninstallOEMInfW, UpdateDriverForPlugAndPlayDevicesW,
};
use windows_sys::Win32::Devices::Properties::{
    DEVPKEY_Device_DriverDate, DEVPKEY_Device_DriverInfPath, DEVPKEY_Device_DriverVersion,
    DEVPROP_TYPE_FILETIME, DEVPROPTYPE,
};
use windows_sys::Win32::Foundation::{
    DEVPROPKEY, ERROR_ACCESS_DENIED, ERROR_AUTHENTICODE_DISALLOWED,
    ERROR_AUTHENTICODE_PUBLISHER_NOT_TRUSTED, ERROR_AUTHENTICODE_TRUST_NOT_ESTABLISHED,
    ERROR_CANCELLED, ERROR_DRIVER_BLOCKED, ERROR_DRIVER_INSTALL_BLOCKED,
    ERROR_DRIVER_STORE_ADD_FAILED, ERROR_DRIVER_STORE_DELETE_FAILED,
    ERROR_FILE_HASH_NOT_IN_CATALOG, ERROR_GENERAL_SYNTAX, ERROR_IN_WOW64,
    ERROR_INF_IN_USE_BY_DEVICES, ERROR_INSUFFICIENT_BUFFER, ERROR_NO_CATALOG_FOR_OEM_INF,
    ERROR_NO_COMPAT_DRIVERS, ERROR_NO_DRIVER_SELECTED, ERROR_NO_MORE_ITEMS, ERROR_NO_SUCH_DEVINST,
    ERROR_SECTION_NOT_FOUND, ERROR_WRONG_INF_TYPE, GetLastError,
};
use windows_sys::Win32::Security::Cryptography::{
    CERT_CONTEXT, CERT_FRIENDLY_NAME_PROP_ID, CERT_NAME_SIMPLE_DISPLAY_TYPE,
    CERT_STORE_ADD_USE_EXISTING, CERT_STORE_OPEN_EXISTING_FLAG, CERT_STORE_PROV_SYSTEM_W,
    CERT_SYSTEM_STORE_LOCAL_MACHINE, CRYPT_INTEGER_BLOB, CRYPT_STRING_BASE64HEADER, CTL_USAGE,
    CertAddEncodedCertificateToStore, CertCloseStore, CertCreateCertificateContext,
    CertDeleteCertificateFromStore, CertDuplicateCertificateContext, CertEnumCertificatesInStore,
    CertFreeCertificateContext, CertGetCertificateContextProperty, CertGetEnhancedKeyUsage,
    CertGetNameStringW, CertOpenStore, CertSetCertificateContextProperty, CryptStringToBinaryA,
    HCERTSTORE, PKCS_7_ASN_ENCODING, X509_ASN_ENCODING,
};
use windows_sys::core::GUID;

use crate::platform::{
    DRIVER_HARDWARE_ID, DRIVER_INF, DriverChange, DriverDevice, DriverInstallation, DriverOutcome,
    DriverPackage, DriverVersion, inf_driver_version, inf_text,
};

/// The friendly name an install gives the package's certificate in the machine's stores, and
/// the start of the subject name of the certificates the driver is signed with.
const CERT_MARK: &str = "MIDI 2 Keyboard driver";

/// The machine certificate stores a self-signed driver package needs: Root makes the signature
/// valid, TrustedPublisher lets Windows install it without asking.
const CERT_STORES: [&str; 2] = ["Root", "TrustedPublisher"];

const CODE_SIGNING: &str = "1.3.6.1.5.5.7.3.3";
/// Usages that would let a trusted root vouch for more than code: web sites, anything.
const TOO_BROAD: [&str; 3] = ["1.3.6.1.5.5.7.3.1", "1.3.6.1.5.5.7.3.2", "2.5.29.37.0"];

const NO_ADMIN: &str = "needs administrator rights: run it from MIDI 2 Keyboard's settings (it \
                        asks Windows for them) or from a command prompt opened as administrator.";

pub(crate) fn install(package: &Path, force: bool) -> Result<DriverOutcome, String> {
    if !super::platform::is_elevated() {
        return Err(format!("Installing the driver {NO_ADMIN}"));
    }
    let inf = inf_path(package)?;
    let certificate = inf.with_extension("cer");
    if certificate.is_file() {
        trust(&code_signing_certificate(&certificate)?)?;
    }
    let inf_wide = wide(inf.as_os_str());

    // One device at most: keep the first one that is there, remove the rest.
    let mut restart = false;
    let mut have_device = false;
    {
        let set = DeviceSet::root()?;
        for device in set.ours() {
            if device.state.is_some() && !have_device {
                have_device = true;
                continue;
            }
            restart |= set
                .uninstall(&device.data)
                .map_err(|error| failure("Removing a second copy of the driver's device", error))?;
        }
    }
    let created = if have_device { None } else { Some(Created::new(&inf_wide)?) };

    let id = wide(OsStr::new(DRIVER_HARDWARE_ID));
    let mut reboot = 0;
    let flags = if force { INSTALLFLAG_FORCE } else { 0 };
    // SAFETY: both strings are NUL-terminated and outlive the call.
    let installed = unsafe {
        UpdateDriverForPlugAndPlayDevicesW(
            null_mut(),
            id.as_ptr(),
            inf_wide.as_ptr(),
            flags,
            &mut reboot,
        )
    } != 0;
    let error = if installed { 0 } else { last_error() };
    let change = match (installed, error, &created) {
        (true, _, Some(_)) => DriverChange::Installed,
        (true, _, None) => DriverChange::Updated,
        // A new device: Windows already put a copy of the package it had in the store on it.
        (false, ERROR_NO_MORE_ITEMS, Some(_)) => DriverChange::Installed,
        (false, ERROR_NO_MORE_ITEMS, None) => DriverChange::AlreadyCurrent,
        (false, error, created) => {
            if let Some(created) = created {
                created.remove();
            }
            return Err(failure("Installing the driver", error));
        }
    };
    restart |= reboot != 0;
    drop(created);

    let set = DeviceSet::root()?;
    let devices = set.ours();
    match devices.iter().find(|device| device.state.is_some()) {
        Some(device) => {
            if let Some(problem) = device.problem() {
                return Err(format!(
                    "The driver is installed, but its device does not work: {}",
                    describe_problem(problem)
                ));
            }
            restart |= device.restart_needed();
        }
        None if restart => {}
        None => return Err("The driver is installed, but its device is not there.".into()),
    }
    if !restart {
        prune(&devices);
    }
    Ok(outcome(change, restart))
}

pub(crate) fn remove() -> Result<DriverOutcome, String> {
    if !super::platform::is_elevated() {
        return Err(format!("Removing the driver {NO_ADMIN}"));
    }
    let mut restart = false;
    let mut removed = false;
    {
        let set = DeviceSet::root()?;
        for device in set.ours() {
            restart |= set
                .uninstall(&device.data)
                .map_err(|error| failure("Removing the driver's device", error))?;
            removed = true;
        }
    }
    let mut left = Vec::new();
    for package in packages() {
        let name = wide(OsStr::new(&package.inf));
        // SAFETY: `name` is NUL-terminated; the reserved argument must be null.
        if unsafe { SetupUninstallOEMInfW(name.as_ptr(), SUOI_FORCEDELETE, null()) } != 0 {
            removed = true;
        } else {
            let error = last_error();
            if !restart {
                return Err(failure(
                    &format!("Deleting {} from the driver store", package.inf),
                    error,
                ));
            }
            left.push(package.inf);
        }
    }
    for store in CERT_STORES {
        removed |= marked_certificates(store, true)
            .map_err(|error| failure("Removing the driver's certificate", error))?
            > 0;
    }
    let mut result =
        outcome(if removed { DriverChange::Removed } else { DriverChange::NotInstalled }, restart);
    if !left.is_empty() {
        result.message.push_str(&format!(
            " The driver package stays in the driver store ({}) until it is removed again after \
             the restart.",
            left.join(", ")
        ));
    }
    Ok(result)
}

pub(crate) fn installation() -> DriverInstallation {
    let devices = DeviceSet::root()
        .map(|set| {
            set.ours()
                .into_iter()
                .map(|device| DriverDevice {
                    problem: device.problem().map(describe_problem).unwrap_or_default(),
                    restart_needed: device.restart_needed(),
                    present: device.state.is_some(),
                    instance_id: device.instance_id,
                    inf: device.inf,
                    version: device.version,
                    date: device.date,
                })
                .collect()
        })
        .unwrap_or_default();
    let certificate_stores = CERT_STORES
        .iter()
        .filter(|store| marked_certificates(store, false).is_ok_and(|count| count > 0))
        .map(|store| store.to_string())
        .collect();
    DriverInstallation { devices, packages: packages(), certificate_stores }
}

fn outcome(change: DriverChange, restart_needed: bool) -> DriverOutcome {
    let mut message = match change {
        DriverChange::Installed => "The driver is installed.",
        DriverChange::Updated => "The driver is updated.",
        DriverChange::AlreadyCurrent => {
            "The driver is already installed, in this version or a newer one: nothing changed."
        }
        DriverChange::Removed => "The driver is removed.",
        DriverChange::NotInstalled => "The driver is not installed: there was nothing to remove.",
    }
    .to_string();
    if restart_needed {
        message.push_str(" Restart Windows to finish.");
    }
    DriverOutcome { change, restart_needed, message }
}

/// The INF of the package at `package` (its directory, or the INF itself), as a full path.
fn inf_path(package: &Path) -> Result<PathBuf, String> {
    let inf = if package.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("inf")) {
        package.to_path_buf()
    } else {
        package.join(DRIVER_INF)
    };
    let inf = std::path::absolute(&inf).map_err(|error| {
        format!("The driver package path {} is not usable: {error}", inf.display())
    })?;
    if !inf.is_file() {
        return Err(format!("There is no driver package here: {} is missing.", inf.display()));
    }
    Ok(inf)
}

// ----- devices -----

/// A SetupAPI device information set, destroyed on drop.
struct DeviceSet(HDEVINFO);

/// A device with our hardware id.
struct Device {
    data: SP_DEVINFO_DATA,
    instance_id: String,
    /// The devnode's status and problem; `None` when Windows remembers the device but it is not
    /// there.
    state: Option<(u32, u32)>,
    inf: String,
    version: String,
    /// The installed driver's date, `MM/DD/YYYY`.
    date: String,
}

impl Device {
    fn problem(&self) -> Option<u32> {
        match self.state {
            Some((status, problem))
                if status & DN_HAS_PROBLEM != 0 && problem != CM_PROB_NEED_RESTART =>
            {
                Some(problem)
            }
            _ => None,
        }
    }

    fn restart_needed(&self) -> bool {
        matches!(self.state, Some((status, problem))
            if status & DN_NEED_RESTART != 0
                || (status & DN_HAS_PROBLEM != 0 && problem == CM_PROB_NEED_RESTART))
    }
}

impl DeviceSet {
    /// Every root-enumerated device Windows knows, present or not.
    fn root() -> Result<DeviceSet, String> {
        let root = wide(OsStr::new("ROOT"));
        // SAFETY: `root` is NUL-terminated; the set is destroyed by `Drop`.
        let set =
            unsafe { SetupDiGetClassDevsW(null(), root.as_ptr(), null_mut(), DIGCF_ALLCLASSES) };
        if set == -1 {
            return Err(failure("Listing the devices", last_error()));
        }
        Ok(DeviceSet(set))
    }

    /// The devices of the set with our hardware id.
    fn ours(&self) -> Vec<Device> {
        let mut found = Vec::new();
        for index in 0u32.. {
            let mut data = devinfo_data();
            // SAFETY: `data` is a sized SP_DEVINFO_DATA; ends with ERROR_NO_MORE_ITEMS.
            if unsafe { SetupDiEnumDeviceInfo(self.0, index, &mut data) } == 0 {
                break;
            }
            let ids = self.hardware_ids(&data);
            if !ids.iter().any(|id| id.eq_ignore_ascii_case(DRIVER_HARDWARE_ID)) {
                continue;
            }
            let (mut status, mut problem) = (0u32, 0u32);
            // SAFETY: plain out parameters; a devnode that is not there gives CR_NO_SUCH_DEVINST.
            let there =
                unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, data.DevInst, 0) }
                    == CR_SUCCESS;
            found.push(Device {
                data,
                instance_id: self.instance_id(&data),
                state: there.then_some((status, problem)),
                inf: self.property(&data, &DEVPKEY_Device_DriverInfPath),
                version: self.property(&data, &DEVPKEY_Device_DriverVersion),
                date: self.date(&data, &DEVPKEY_Device_DriverDate),
            });
        }
        found
    }

    fn hardware_ids(&self, data: &SP_DEVINFO_DATA) -> Vec<String> {
        let buffer = read_wide(|buffer, bytes, required| {
            let mut kind = 0u32;
            // SAFETY: `buffer` holds `bytes` bytes.
            unsafe {
                SetupDiGetDeviceRegistryPropertyW(
                    self.0,
                    data,
                    SPDRP_HARDWAREID,
                    &mut kind,
                    buffer,
                    bytes,
                    required,
                )
            }
        });
        buffer
            .split(|unit| *unit == 0)
            .filter(|id| !id.is_empty())
            .map(String::from_utf16_lossy)
            .collect()
    }

    fn instance_id(&self, data: &SP_DEVINFO_DATA) -> String {
        let mut buffer = [0u16; 512];
        let mut required = 0u32;
        // SAFETY: the size is given in characters.
        let ok = unsafe {
            SetupDiGetDeviceInstanceIdW(
                self.0,
                data,
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                &mut required,
            )
        } != 0;
        if ok { from_wide(&buffer) } else { String::new() }
    }

    /// A string property of the device; empty when it has none.
    fn property(&self, data: &SP_DEVINFO_DATA, key: &DEVPROPKEY) -> String {
        let buffer = read_wide(|buffer, bytes, required| {
            let mut kind: DEVPROPTYPE = 0;
            // SAFETY: `buffer` holds `bytes` bytes.
            unsafe {
                SetupDiGetDevicePropertyW(self.0, data, key, &mut kind, buffer, bytes, required, 0)
            }
        });
        from_wide(&buffer)
    }

    /// A date property of the device as `MM/DD/YYYY` (how INF files write dates); empty when it
    /// has none. Windows keeps the INF's date as a FILETIME of that day's midnight, unshifted.
    fn date(&self, data: &SP_DEVINFO_DATA, key: &DEVPROPKEY) -> String {
        let mut filetime = [0u8; 8];
        let mut kind: DEVPROPTYPE = 0;
        // SAFETY: the buffer holds 8 bytes, a FILETIME.
        let ok = unsafe {
            SetupDiGetDevicePropertyW(
                self.0,
                data,
                key,
                &mut kind,
                filetime.as_mut_ptr(),
                8,
                null_mut(),
                0,
            )
        } != 0;
        if !ok || kind != DEVPROP_TYPE_FILETIME {
            return String::new();
        }
        // 100 ns ticks since 1601-01-01; 134774 days from there to 1970-01-01.
        let days = (u64::from_le_bytes(filetime) / 864_000_000_000) as i64 - 134_774;
        let (year, month, day) = civil_from_days(days);
        format!("{month:02}/{day:02}/{year:04}")
    }

    /// Removes the device (and its children). `Ok(true)`: Windows needs a restart to finish.
    fn uninstall(&self, data: &SP_DEVINFO_DATA) -> Result<bool, u32> {
        let mut reboot = 0;
        // SAFETY: `data` belongs to this set.
        if unsafe { DiUninstallDevice(null_mut(), self.0, data, 0, &mut reboot) } == 0 {
            return Err(last_error());
        }
        Ok(reboot != 0)
    }
}

impl Drop for DeviceSet {
    fn drop(&mut self) {
        // SAFETY: the set is valid and destroyed once.
        unsafe { SetupDiDestroyDeviceInfoList(self.0) };
    }
}

/// A device this install created, with the set it was created in.
struct Created {
    set: DeviceSet,
    data: SP_DEVINFO_DATA,
}

impl Created {
    /// Creates the root-enumerated device of the class the INF names, with our hardware id.
    fn new(inf: &[u16]) -> Result<Created, String> {
        let what = "Creating the driver's device";
        let mut class = GUID::from_u128(0);
        let mut class_name = [0u16; MAX_CLASS_NAME_LEN as usize];
        // SAFETY: `inf` is NUL-terminated; the name buffer's size is given in characters.
        let ok = unsafe {
            SetupDiGetINFClassW(
                inf.as_ptr(),
                &mut class,
                class_name.as_mut_ptr(),
                class_name.len() as u32,
                null_mut(),
            )
        } != 0;
        if !ok {
            return Err(failure("Reading the driver's INF file", last_error()));
        }
        // SAFETY: `class` is initialized; the set is destroyed by `Drop`.
        let set = unsafe { SetupDiCreateDeviceInfoList(&class, null_mut()) };
        if set == -1 {
            return Err(failure(what, last_error()));
        }
        let set = DeviceSet(set);
        let mut data = devinfo_data();
        // SAFETY: `class_name` is NUL-terminated (zeroed, filled by SetupDiGetINFClassW).
        let ok = unsafe {
            SetupDiCreateDeviceInfoW(
                set.0,
                class_name.as_ptr(),
                &class,
                null(),
                null_mut(),
                DICD_GENERATE_ID,
                &mut data,
            )
        } != 0;
        if !ok {
            return Err(failure(what, last_error()));
        }
        // A REG_MULTI_SZ: the one id, then an empty string.
        let mut ids = wide(OsStr::new(DRIVER_HARDWARE_ID));
        ids.push(0);
        // SAFETY: the buffer holds the given number of bytes.
        let ok = unsafe {
            SetupDiSetDeviceRegistryPropertyW(
                set.0,
                &mut data,
                SPDRP_HARDWAREID,
                ids.as_ptr().cast(),
                (ids.len() * 2) as u32,
            )
        } != 0;
        if !ok {
            return Err(failure(what, last_error()));
        }
        // SAFETY: `data` belongs to `set`.
        if unsafe { SetupDiCallClassInstaller(DIF_REGISTERDEVICE, set.0, &data) } == 0 {
            return Err(failure(what, last_error()));
        }
        Ok(Created { set, data })
    }

    /// Takes the device out again (after a failed install).
    fn remove(&self) {
        if let Err(error) = self.set.uninstall(&self.data) {
            log::warn!("could not remove the device of a failed driver install: {error:#x}");
        }
    }
}

/// The calendar date `days` after 1970-01-01 (Howard Hinnant's `civil_from_days`).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

fn devinfo_data() -> SP_DEVINFO_DATA {
    SP_DEVINFO_DATA { cbSize: size_of::<SP_DEVINFO_DATA>() as u32, ..Default::default() }
}

/// Calls a SetupAPI getter that fills a byte buffer, growing the buffer as asked; the result as
/// UTF-16 units (empty on failure).
fn read_wide(mut get: impl FnMut(*mut u8, u32, *mut u32) -> i32) -> Vec<u16> {
    let mut buffer = vec![0u16; 256];
    loop {
        let mut required = 0u32;
        let bytes = (buffer.len() * 2) as u32;
        if get(buffer.as_mut_ptr().cast(), bytes, &mut required) != 0 {
            if required > 0 {
                buffer.truncate((required as usize).div_ceil(2));
            }
            return buffer;
        }
        if last_error() != ERROR_INSUFFICIENT_BUFFER || required <= bytes || required > 1 << 20 {
            return Vec::new();
        }
        buffer = vec![0u16; (required as usize).div_ceil(2)];
    }
}

// ----- the driver store -----

/// The copies of our package in the driver store: every `oemNN.inf` that names our hardware id.
fn packages() -> Vec<DriverPackage> {
    let windows = std::env::var_os("SystemRoot")
        .or_else(|| std::env::var_os("windir"))
        .map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
    let Ok(entries) = std::fs::read_dir(windows.join("INF")) else {
        return Vec::new();
    };
    let id = DRIVER_HARDWARE_ID.to_ascii_lowercase();
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let lower = name.to_ascii_lowercase();
        if !lower.starts_with("oem") || !lower.ends_with(".inf") {
            continue;
        }
        let Ok(bytes) = std::fs::read(entry.path()) else { continue };
        let text = inf_text(&bytes);
        if text.to_ascii_lowercase().contains(&id) {
            let DriverVersion { version, date } = inf_driver_version(&text).unwrap_or_default();
            found.push(DriverPackage { inf: name, version, date });
        }
    }
    found.sort_by(|a, b| a.inf.cmp(&b.inf));
    found
}

/// Deletes the copies of our package no device uses any more (older versions an update left
/// behind). Windows refuses to delete one in use, so this cannot take the current one away.
fn prune(devices: &[Device]) {
    let in_use: HashSet<String> =
        devices.iter().map(|device| device.inf.to_ascii_lowercase()).collect();
    for package in packages() {
        if in_use.contains(&package.inf.to_ascii_lowercase()) {
            continue;
        }
        let name = wide(OsStr::new(&package.inf));
        // SAFETY: `name` is NUL-terminated; the reserved argument must be null.
        if unsafe { SetupUninstallOEMInfW(name.as_ptr(), 0, null()) } == 0 {
            log::debug!("left {} in the driver store: {:#x}", package.inf, last_error());
        }
    }
}

// ----- the certificate -----

/// The certificate in `path` (DER or Base64), when it is one limited to signing code.
fn code_signing_certificate(path: &Path) -> Result<Vec<u8>, String> {
    let name = path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let bytes = std::fs::read(path)
        .map_err(|error| format!("Cannot read the driver's certificate {name}: {error}"))?;
    let der = if bytes.starts_with(b"-----BEGIN") { from_base64(&bytes) } else { Some(bytes) };
    let der = der.ok_or_else(|| format!("The driver's certificate {name} is not readable."))?;
    let len = der.len() as u32;
    // SAFETY: `der` holds `len` bytes; the context is freed below.
    let context = unsafe { CertCreateCertificateContext(X509_ASN_ENCODING, der.as_ptr(), len) };
    if context.is_null() {
        return Err(format!("The driver's certificate {name} is not a valid certificate."));
    }
    let usages = enhanced_key_usages(context);
    // SAFETY: created above, freed once.
    unsafe { CertFreeCertificateContext(context) };
    match usages {
        Some(usages)
            if usages.iter().any(|usage| usage == CODE_SIGNING)
                && !usages.iter().any(|usage| TOO_BROAD.contains(&usage.as_str())) => {}
        _ => {
            return Err(format!(
                "The driver's certificate {name} is not limited to signing code, so it is not \
                 added to the computer's trusted certificates (it could vouch for web sites too)."
            ));
        }
    }
    Ok(der)
}

/// Adds the certificate `der` to the machine's Root and TrustedPublisher stores, marked as ours.
fn trust(der: &[u8]) -> Result<(), String> {
    let len = der.len() as u32;
    let mark = wide(OsStr::new(CERT_MARK));
    let blob =
        CRYPT_INTEGER_BLOB { cbData: (mark.len() * 2) as u32, pbData: mark.as_ptr() as *mut u8 };
    for store_name in CERT_STORES {
        let store = open_store(store_name, false).map_err(|error| {
            failure(&format!("Opening the {store_name} certificate store"), error)
        })?;
        let mut added: *mut CERT_CONTEXT = null_mut();
        // SAFETY: `der` holds `len` bytes; `added` receives a context freed below.
        let ok = unsafe {
            CertAddEncodedCertificateToStore(
                store.0,
                X509_ASN_ENCODING | PKCS_7_ASN_ENCODING,
                der.as_ptr(),
                len,
                CERT_STORE_ADD_USE_EXISTING,
                &mut added,
            )
        } != 0;
        if !ok {
            return Err(failure(
                &format!("Adding the driver's certificate to the {store_name} store"),
                last_error(),
            ));
        }
        // SAFETY: `added` is a valid context of the store; `blob` points at `mark`, alive.
        unsafe {
            CertSetCertificateContextProperty(
                added,
                CERT_FRIENDLY_NAME_PROP_ID,
                0,
                (&blob as *const CRYPT_INTEGER_BLOB).cast(),
            );
            CertFreeCertificateContext(added);
        }
    }
    Ok(())
}

/// The certificate's enhanced key usages (OIDs); `None` when it has no such restriction (good for
/// every use) or it cannot be read.
fn enhanced_key_usages(context: *const CERT_CONTEXT) -> Option<Vec<String>> {
    let mut size = 0u32;
    // SAFETY: size query.
    if unsafe { CertGetEnhancedKeyUsage(context, 0, null_mut(), &mut size) } == 0 || size == 0 {
        return None;
    }
    // u64s: the structure holds pointers, so the buffer must be aligned for them.
    let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
    let usage = buffer.as_mut_ptr().cast::<CTL_USAGE>();
    // SAFETY: the buffer holds `size` bytes, aligned.
    if unsafe { CertGetEnhancedKeyUsage(context, 0, usage, &mut size) } == 0 {
        return None;
    }
    // SAFETY: filled by the call above.
    let usage = unsafe { &*usage };
    if usage.cUsageIdentifier == 0 {
        // Good for every use (the error is CRYPT_E_NOT_FOUND) or for none: neither will do.
        return None;
    }
    let oids = (0..usage.cUsageIdentifier as usize)
        .map(|index| {
            // SAFETY: `cUsageIdentifier` NUL-terminated strings.
            unsafe { CStr::from_ptr((*usage.rgpszUsageIdentifier.add(index)).cast()) }
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    Some(oids)
}

/// Counts (and with `delete`, deletes) our certificates in a machine store.
fn marked_certificates(store_name: &str, delete: bool) -> Result<usize, u32> {
    let store = open_store(store_name, true)?;
    let mut count = 0;
    let mut context: *const CERT_CONTEXT = null();
    loop {
        // SAFETY: `context` is null or the previous context of this enumeration (consumed).
        context = unsafe { CertEnumCertificatesInStore(store.0, context) };
        if context.is_null() {
            break;
        }
        if friendly_name(context) != CERT_MARK && !subject_name(context).starts_with(CERT_MARK) {
            continue;
        }
        count += 1;
        if delete {
            // The deletion frees the context it is given: hand it a copy, the enumeration
            // continues from the original.
            // SAFETY: valid context; the duplicate is consumed by the deletion.
            if unsafe { CertDeleteCertificateFromStore(CertDuplicateCertificateContext(context)) }
                == 0
            {
                let error = last_error();
                // SAFETY: ends the enumeration early, so its context must be freed.
                unsafe { CertFreeCertificateContext(context) };
                return Err(error);
            }
        }
    }
    Ok(count)
}

fn friendly_name(context: *const CERT_CONTEXT) -> String {
    let mut buffer = [0u16; 128];
    let mut bytes = (buffer.len() * 2) as u32;
    // SAFETY: the buffer holds `bytes` bytes.
    let ok = unsafe {
        CertGetCertificateContextProperty(
            context,
            CERT_FRIENDLY_NAME_PROP_ID,
            buffer.as_mut_ptr().cast(),
            &mut bytes,
        )
    } != 0;
    if ok { from_wide(&buffer) } else { String::new() }
}

/// The subject's common name (or what stands in for it).
fn subject_name(context: *const CERT_CONTEXT) -> String {
    let mut buffer = [0u16; 256];
    // SAFETY: the size is given in characters; the result is NUL-terminated.
    let len = unsafe {
        CertGetNameStringW(
            context,
            CERT_NAME_SIMPLE_DISPLAY_TYPE,
            0,
            null(),
            buffer.as_mut_ptr(),
            buffer.len() as u32,
        )
    };
    if len > 1 { from_wide(&buffer) } else { String::new() }
}

/// A machine certificate store, closed on drop.
struct Store(HCERTSTORE);

impl Drop for Store {
    fn drop(&mut self) {
        // SAFETY: open, closed once.
        unsafe { CertCloseStore(self.0, 0) };
    }
}

fn open_store(name: &str, existing: bool) -> Result<Store, u32> {
    let name = wide(OsStr::new(name));
    let flags =
        CERT_SYSTEM_STORE_LOCAL_MACHINE | if existing { CERT_STORE_OPEN_EXISTING_FLAG } else { 0 };
    // SAFETY: `name` is NUL-terminated and outlives the call.
    let store =
        unsafe { CertOpenStore(CERT_STORE_PROV_SYSTEM_W, 0, 0, flags, name.as_ptr().cast()) };
    if store.is_null() { Err(last_error()) } else { Ok(Store(store)) }
}

fn from_base64(text: &[u8]) -> Option<Vec<u8>> {
    let mut size = 0u32;
    let len = text.len() as u32;
    // SAFETY: size query, then the buffer holds `size` bytes.
    unsafe {
        let ptr = text.as_ptr();
        if CryptStringToBinaryA(
            ptr,
            len,
            CRYPT_STRING_BASE64HEADER,
            null_mut(),
            &mut size,
            null_mut(),
            null_mut(),
        ) == 0
        {
            return None;
        }
        let mut der = vec![0u8; size as usize];
        if CryptStringToBinaryA(
            ptr,
            len,
            CRYPT_STRING_BASE64HEADER,
            der.as_mut_ptr(),
            &mut size,
            null_mut(),
            null_mut(),
        ) == 0
        {
            return None;
        }
        der.truncate(size as usize);
        Some(der)
    }
}

// ----- errors and strings -----

fn last_error() -> u32 {
    // SAFETY: always safe.
    unsafe { GetLastError() }
}

/// "<what> failed: <reason>." for a Windows error code.
fn failure(what: &str, error: u32) -> String {
    format!("{what} failed: {}", describe(error))
}

fn describe(error: u32) -> String {
    let known = match error {
        ERROR_ACCESS_DENIED => "access was denied (administrator rights are needed)",
        ERROR_CANCELLED => "it was cancelled",
        ERROR_AUTHENTICODE_PUBLISHER_NOT_TRUSTED | ERROR_AUTHENTICODE_TRUST_NOT_ESTABLISHED => {
            "Windows does not trust the driver's publisher (its certificate is missing, or \
             installing it was declined)"
        }
        ERROR_AUTHENTICODE_DISALLOWED => "the driver's publisher is blocked on this computer",
        ERROR_NO_CATALOG_FOR_OEM_INF => "the driver package has no catalog (m2kvhid.cat)",
        ERROR_FILE_HASH_NOT_IN_CATALOG => {
            "a file of the driver package does not match its catalog: the package is incomplete \
             or was changed after it was signed"
        }
        ERROR_DRIVER_STORE_ADD_FAILED => "Windows could not add the package to its driver store",
        ERROR_DRIVER_STORE_DELETE_FAILED => {
            "Windows could not delete the package from its driver store"
        }
        ERROR_DRIVER_INSTALL_BLOCKED | ERROR_DRIVER_BLOCKED => "Windows blocks this driver",
        ERROR_IN_WOW64 => "a 32-bit program cannot install drivers on 64-bit Windows",
        ERROR_NO_SUCH_DEVINST => "the driver's device is not there",
        ERROR_GENERAL_SYNTAX | ERROR_WRONG_INF_TYPE | ERROR_SECTION_NOT_FOUND => {
            "the driver's INF file is not valid"
        }
        ERROR_NO_COMPAT_DRIVERS | ERROR_NO_DRIVER_SELECTED => {
            "the driver package is not for this device (hardware id Root\\M2KVirtualHid)"
        }
        ERROR_INF_IN_USE_BY_DEVICES => "a device still uses the package",
        _ => "",
    };
    if !known.is_empty() {
        return format!("{known}.");
    }
    if error & 0xE000_0000 == 0xE000_0000 {
        // SetupAPI's own codes have no text in the system's message table.
        return format!("Windows setup error 0x{error:08X}.");
    }
    let text = std::io::Error::from_raw_os_error(error as i32).to_string();
    let text = text.split(" (os error").next().unwrap_or_default().trim_end_matches('.');
    format!("{text} (0x{error:08X}).")
}

fn describe_problem(problem: u32) -> String {
    let text = match problem {
        CM_PROB_UNSIGNED_DRIVER => "Windows cannot verify the driver's digital signature",
        CM_PROB_DISABLED => "it is disabled in Device Manager",
        CM_PROB_FAILED_START => "Windows could not start it",
        CM_PROB_FAILED_INSTALL => "the driver is not installed on it",
        CM_PROB_FAILED_ADD | CM_PROB_FAILED_DRIVER_ENTRY | CM_PROB_DRIVER_FAILED_LOAD => {
            "the driver could not be loaded"
        }
        _ => "Device Manager reports a problem",
    };
    format!("{text} (code {problem}).")
}

fn wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain(Some(0)).collect()
}

/// A NUL-terminated (or full) UTF-16 buffer as a string.
fn from_wide(buffer: &[u16]) -> String {
    let end = buffer.iter().position(|unit| *unit == 0).unwrap_or(buffer.len());
    String::from_utf16_lossy(&buffer[..end])
}
