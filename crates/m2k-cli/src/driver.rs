//! `m2k driver status | install [dir] [--force] | remove` — the Windows virtual HID driver
//! (`driver/windows`). Installing and removing need a command prompt opened as administrator.

use std::path::PathBuf;

use m2k_output::platform::{self, DRIVER_HARDWARE_ID, DriverOutcome, DriverState};

const USAGE: &str = "usage: m2k driver status [dir | m2kvhid.inf]
                          (with a package: is it newer than the installed driver)
       m2k driver install [dir | m2kvhid.inf] [--force]
                          (default dir: `driver` next to m2k.exe; --force reinstalls the
                          package even when the installed driver is as new)
       m2k driver remove";

pub fn run(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("status") if args.len() <= 2 => status(args.get(1).map(PathBuf::from)),
        Some("install") => {
            let force = args.iter().any(|arg| arg == "--force");
            let paths: Vec<&String> = args[1..].iter().filter(|arg| *arg != "--force").collect();
            let package = match paths.as_slice() {
                [] => match default_package() {
                    Some(dir) => dir,
                    None => {
                        eprintln!("cannot find the directory of m2k.exe: name the package");
                        return 2;
                    }
                },
                [path] => PathBuf::from(path),
                _ => {
                    eprintln!("{USAGE}");
                    return 2;
                }
            };
            println!("installing from {}", package.display());
            report(platform::install_driver(&package, force))
        }
        Some("remove") if args.len() == 1 => report(platform::remove_driver()),
        _ => {
            eprintln!("{USAGE}");
            2
        }
    }
}

fn default_package() -> Option<PathBuf> {
    Some(std::env::current_exe().ok()?.parent()?.join("driver"))
}

fn report(result: Result<DriverOutcome, String>) -> i32 {
    match result {
        Ok(outcome) => {
            println!("{}", outcome.message);
            0
        }
        Err(error) => {
            eprintln!("{error}");
            1
        }
    }
}

fn status(package: Option<PathBuf>) -> i32 {
    if !cfg!(windows) {
        println!("The MIDI 2 Keyboard driver exists only for Windows.");
        return 0;
    }
    let installation = platform::driver_installation();
    println!("hardware id  {DRIVER_HARDWARE_ID}");
    let state = match platform::driver_state() {
        DriverState::Ready { version } => format!("ready: the app can use it (protocol {version})"),
        DriverState::NotInstalled => "not installed, or its device is not running".into(),
        DriverState::Incompatible { version, expected } => {
            format!("speaks protocol {version}, this build needs {expected}")
        }
        DriverState::Failed { error } => format!("cannot be used: {error}"),
        DriverState::Unsupported => "not available on this platform".into(),
    };
    println!("state        {state}");
    if installation.devices.is_empty() {
        println!("device       none");
    }
    for device in &installation.devices {
        let state = if !device.present {
            "not there (Windows remembers it)".to_string()
        } else if !device.problem.is_empty() {
            device.problem.clone()
        } else if device.restart_needed {
            "needs a restart".to_string()
        } else {
            "working".to_string()
        };
        let driver = match device.driver_version() {
            None => "no driver".to_string(),
            Some(driver) => format!("driver {} {} ({})", driver.version, driver.date, device.inf),
        };
        println!("device       {}  {driver}  {state}", device.instance_id);
    }
    if installation.packages.is_empty() {
        println!("package      none in the driver store");
    }
    for package in &installation.packages {
        println!("package      {}  {} ({})", package.inf, package.version, package.date);
    }
    match installation.certificate_stores.as_slice() {
        [] => println!("certificate  none in the machine's stores"),
        stores => println!("certificate  in the machine's {} stores", stores.join(" and ")),
    }
    if let Some(package) = package {
        let Some(bundled) = platform::driver_package_version(&package) else {
            eprintln!("no driver package with a DriverVer at {}", package.display());
            return 1;
        };
        let installed = installation.devices.iter().find_map(|device| device.driver_version());
        let verdict = match &installed {
            None => "not installed",
            Some(installed) if bundled.is_newer_than(installed) => "newer: install updates",
            Some(installed) if installed.is_newer_than(&bundled) => "older than the installed one",
            Some(_) => "the same as the installed one",
        };
        println!("this package {} {}  {verdict}", bundled.version, bundled.date);
    }
    0
}
