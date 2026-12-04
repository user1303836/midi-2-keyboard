use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn main() {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("gnu") {
            keep_only_tauris_manifest();
        }
        // Before tauri_build, which checks and copies the resources.
        stage_driver_package();
    }
    tauri_build::build()
}

/// The driver package files, as driver/windows/build.ps1 leaves them in `driver/windows/package`.
/// `m2kvhid.cer` is there only when the catalog is signed (it is the certificate that signed it).
const DRIVER_FILES: [&str; 4] = ["m2kvhid.inf", "m2kvhid.dll", "m2kvhid.cat", "m2kvhid.cer"];

/// Windows only: fills `driver-package/` (git-ignored), which tauri.windows.conf.json bundles as
/// the app's `driver/` resource directory, with the driver package of this checkout when there is
/// one. Without a package (it is a separate build: C and the Windows Driver Kit) the directory
/// holds only a note, the build still succeeds, and the app says the driver is not part of it.
///
/// Never silently: an unsigned package (Windows refuses to install it) is left out unless
/// `M2K_BUNDLE_UNSIGNED_DRIVER` is set. One signed with build.ps1's self-signed development
/// certificate makes the machine that installs it trust that certificate, whose key lives on the
/// machine that built it: a release build bundles it only with `M2K_BUNDLE_DEV_DRIVER` set (a
/// build for one's own machine), and says so; debug builds and `tauri dev` take it as it is.
fn stage_driver_package() {
    let manifest =
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is set"));
    let source = manifest.join("../driver/windows/package");
    let staged = manifest.join("driver-package");
    // The whole driver directory: the package appearing (or being rebuilt) shows up in it.
    println!("cargo:rerun-if-changed=../driver/windows");
    println!("cargo:rerun-if-env-changed=M2K_BUNDLE_UNSIGNED_DRIVER");
    println!("cargo:rerun-if-env-changed=M2K_BUNDLE_DEV_DRIVER");
    let _ = fs::remove_dir_all(&staged);
    fs::create_dir_all(&staged).expect("create driver-package/");

    let present = |file: &str| source.join(file).is_file();
    let complete = DRIVER_FILES[..3].iter().all(|file| present(file));
    let signed = present("m2kvhid.cer");
    let unsigned_wanted = env::var_os("M2K_BUNDLE_UNSIGNED_DRIVER").is_some();
    let release = env::var("PROFILE").as_deref() == Ok("release");
    let development = signed && development_signed(&source.join("m2kvhid.cer"));
    let development_wanted = !release || env::var_os("M2K_BUNDLE_DEV_DRIVER").is_some();
    let why_not = if !complete {
        if source.exists() {
            warn(
                "driver/windows/package is incomplete (it needs m2kvhid.inf, .dll and .cat): \
                 the driver is not bundled.",
            );
        }
        "driver/windows/package did not exist when it was built"
    } else if !signed && !unsigned_wanted {
        warn(
            "driver/windows/package is not signed (Windows would refuse to install it): the \
             driver is not bundled. Sign it (driver/windows/build.ps1), or set \
             M2K_BUNDLE_UNSIGNED_DRIVER=1 to bundle it anyway.",
        );
        "its package was not signed"
    } else if development && !development_wanted {
        warn(
            "driver/windows/package is signed with the self-signed development certificate, \
             which the installing machine would come to trust: not bundled in a release build. \
             Set M2K_BUNDLE_DEV_DRIVER=1 for a build meant for this machine only.",
        );
        "its package was signed for development only"
    } else {
        for file in DRIVER_FILES.iter().filter(|file| present(file)) {
            fs::copy(source.join(file), staged.join(file)).expect("copy the driver package");
        }
        if !signed {
            warn(
                "bundling an UNSIGNED driver package (M2K_BUNDLE_UNSIGNED_DRIVER): Windows \
                 refuses to install it unless test signing is on.",
            );
        } else if development && release {
            warn(
                "bundling a driver package signed with the self-signed development certificate \
                 (M2K_BUNDLE_DEV_DRIVER): a machine that installs it trusts this machine's \
                 certificate. For your own machine only.",
            );
        }
        return;
    };
    let note = format!("This build of MIDI 2 Keyboard does not include the driver ({why_not}).\n");
    fs::write(staged.join("README.txt"), note).expect("write driver-package/README.txt");
}

/// The package was signed by build.ps1's self-signed certificate ("... driver (development)").
fn development_signed(certificate: &Path) -> bool {
    let der = fs::read(certificate).unwrap_or_default();
    der.windows(13).any(|window| window == b"(development)")
}

fn warn(message: &str) {
    println!("cargo:warning={message}");
}

/// GNU toolchain only: MinGW's GCC adds its own `default-manifest.o` to every program. The WinLibs
/// build tags that manifest en-US instead of language-neutral, so ld cannot tell it is only a
/// default: it keeps it next to Tauri's ("multiple non-default manifests") and Windows happens to
/// use Tauri's, the first. GCC looks for the file in `-B` directories before its own, so an empty
/// stand-in there leaves Tauri's manifest (Common Controls v6, which the message dialogs'
/// `TaskDialogIndirect` needs) as the only one, as in an MSVC build.
fn keep_only_tauris_manifest() {
    let dir =
        PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR is set")).join("no-default-manifest");
    fs::create_dir_all(&dir).expect("create the manifest stand-in's directory");
    // An empty archive: the linker accepts it and takes nothing from it.
    fs::write(dir.join("default-manifest.o"), b"!<arch>\n").expect("write the manifest stand-in");
    // GCC prepends -B to file names: forward slashes, and one at the end.
    let prefix = dir.to_string_lossy().replace('\\', "/");
    println!("cargo:rustc-link-arg-bins=-B{prefix}/");
}
