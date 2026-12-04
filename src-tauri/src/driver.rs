//! The Windows virtual HID driver, seen from the app: where it stands, and installing or removing
//! it through a one-off elevated helper.
//!
//! The helper is this same executable, started through the UAC prompt with `--driver-helper=`.
//! `main` hands such a process to [`run_helper_if_asked`] before anything else starts (Tauri, the
//! single-instance guard, which would otherwise pass it on to the running instance and quit). It
//! installs or removes the driver, writes what came of it to the result file it was given (JSON:
//! `{"Ok": DriverOutcome}` or `{"Err": "a sentence"}`) and exits. The running app waits for it on a
//! blocking thread, never the UI's, and with no time limit: for a publisher Windows does not trust
//! yet, Windows asks its own question from the helper and waits for the answer.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use m2k_core::{DriverResult, DriverStatus};
use m2k_output::platform::{self, DriverOutcome, ElevationError};
use tauri::{AppHandle, Manager};

const HELPER: &str = "--driver-helper=";
const RESULT: &str = "--result=";
const PACKAGE: &str = "--package=";
const FORCE: &str = "--force";

/// The app's side of the driver: one install or removal at a time, and what the last one said
/// about restarting Windows.
#[derive(Default)]
pub struct Driver {
    restart_needed: AtomicBool,
    busy: Mutex<()>,
}

#[derive(Clone, Copy)]
pub enum Task {
    Install { force: bool },
    Remove,
}

impl Driver {
    /// Where the driver stands. Takes some milliseconds (the probe, and the device list and
    /// driver store for versions and problems): only when Settings asks.
    pub fn status(&self, app: &AppHandle) -> DriverStatus {
        let package = package_dir(app);
        let installation = platform::driver_installation();
        // The device that is there (Windows also remembers ones that are gone).
        let device = installation.devices.iter().find(|device| device.present);
        let installed = device.and_then(|device| device.driver_version());
        let bundled = package.as_deref().and_then(platform::driver_package_version);
        DriverStatus {
            driver: platform::driver_state(),
            packaged: package.is_some(),
            restart_needed: self.restart_needed.load(Ordering::Relaxed)
                || installation.devices.iter().any(|device| device.restart_needed),
            // Ranked as Windows ranks them (date first, then version): "update available" is
            // exactly when Install, without force, would update.
            update_available: matches!((&bundled, &installed), (Some(bundled), Some(installed))
                if bundled.is_newer_than(installed)),
            installed_version: installed.map(|version| version.version).unwrap_or_default(),
            bundled_version: bundled.map(|version| version.version).unwrap_or_default(),
            problem: device.map(|device| device.problem.clone()).unwrap_or_default(),
        }
    }

    /// Runs the elevated helper for `task` and waits for it. Blocks: call it off the UI thread.
    pub fn run(&self, app: &AppHandle, task: Task) -> DriverResult {
        let failed = |status: DriverStatus, error: String| DriverResult {
            status,
            outcome: None,
            cancelled: false,
            error,
        };
        let Ok(_one_at_a_time) = self.busy.try_lock() else {
            return failed(
                self.status(app),
                "The driver is being installed or removed already.".into(),
            );
        };
        let mut args = Vec::new();
        match task {
            Task::Install { force } => {
                let Some(package) = package_dir(app) else {
                    return failed(
                        self.status(app),
                        "This build of MIDI 2 Keyboard does not include the driver.".into(),
                    );
                };
                args.push(format!("{HELPER}install"));
                args.push(format!("{PACKAGE}{}", package.display()));
                if force {
                    args.push(FORCE.into());
                }
            }
            Task::Remove => args.push(format!("{HELPER}remove")),
        }
        let result_file = std::env::temp_dir().join(format!(
            "m2k-driver-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        args.push(format!("{RESULT}{}", result_file.display()));

        let ran = platform::run_elevated(&args);
        let written = std::fs::read_to_string(&result_file);
        let _ = std::fs::remove_file(&result_file);
        let outcome = match ran {
            Err(ElevationError::Cancelled) => {
                return DriverResult {
                    status: self.status(app),
                    outcome: None,
                    cancelled: true,
                    error: String::new(),
                };
            }
            Err(ElevationError::Failed(error)) => Err(error),
            Ok(code) => match written
                .ok()
                .and_then(|text| serde_json::from_str::<Result<DriverOutcome, String>>(&text).ok())
            {
                Some(outcome) => outcome,
                None => Err(format!(
                    "The administrator helper ended without saying what it did (exit code {code})."
                )),
            },
        };
        match outcome {
            Ok(outcome) => {
                self.restart_needed.store(outcome.restart_needed, Ordering::Relaxed);
                DriverResult {
                    status: self.status(app),
                    outcome: Some(outcome),
                    cancelled: false,
                    error: String::new(),
                }
            }
            Err(error) => {
                log::warn!("driver helper: {error}");
                failed(self.status(app), error)
            }
        }
    }
}

/// The driver package of this build: `driver/` in the app's resources (and, in a debug build,
/// the one built in the checkout). `None` when this build does not carry it.
fn package_dir(app: &AppHandle) -> Option<PathBuf> {
    let bundled = app.path().resource_dir().ok().map(|dir| dir.join("driver"));
    let built = cfg!(debug_assertions)
        .then(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../driver/windows/package"));
    [bundled, built].into_iter().flatten().find(|dir| dir.join(platform::DRIVER_INF).is_file())
}

/// When this process was started as the elevated helper: does its one task and returns the exit
/// code to end with. `None` for a normal start. Must come first in `main`.
pub fn run_helper_if_asked() -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let value =
        |prefix: &str| args.iter().find_map(|arg| arg.strip_prefix(prefix)).map(str::to_owned);
    let task = value(HELPER)?;
    let package = value(PACKAGE).map(PathBuf::from);
    let force = args.iter().any(|arg| arg == FORCE);
    let outcome = std::panic::catch_unwind(|| match (task.as_str(), &package) {
        ("install", Some(package)) => platform::install_driver(package, force),
        ("install", None) => Err("The driver package to install was not given.".to_owned()),
        ("remove", _) => platform::remove_driver(),
        (other, _) => Err(format!("Unknown driver task \"{other}\".")),
    })
    .unwrap_or_else(|_| Err("The driver helper failed unexpectedly.".to_owned()));
    let ok = outcome.is_ok();
    let written = value(RESULT).is_some_and(|file| {
        serde_json::to_string(&outcome).is_ok_and(|json| std::fs::write(file, json).is_ok())
    });
    Some(match (written, ok) {
        (true, _) => 0,
        (false, true) => 1,
        (false, false) => 2,
    })
}
