//! `m2k driver status | install [dir] [--force] | remove` — the Windows virtual HID driver
//! (`driver/windows`). Installing and removing need a command prompt opened as administrator.

use std::path::PathBuf;

use m2k_output::platform::{self, DRIVER_HARDWARE_ID, DriverOutcome};

const USAGE: &str = "usage: m2k driver status
       m2k driver install [dir | m2kvhid.inf] [--force]
                          (default dir: `driver` next to m2k.exe; --force reinstalls the
                          package even when the installed driver is as new)
       m2k driver remove";

pub fn run(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("status") if args.len() == 1 => status(),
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

fn status() -> i32 {
    if !cfg!(windows) {
        println!("The MIDI 2 Keyboard driver exists only for Windows.");
        return 0;
    }
    let installation = platform::driver_installation();
    println!("hardware id  {DRIVER_HARDWARE_ID}");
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
        let driver = match (device.version.as_str(), device.inf.as_str()) {
            ("", "") => "no driver".to_string(),
            (version, inf) => format!("driver {version} ({inf})"),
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
    0
}
