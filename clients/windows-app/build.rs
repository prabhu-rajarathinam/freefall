//! Embed `assets/freefall.ico` as the executable's own icon resource when a
//! resource compiler is available: `windres` for GNU targets, `rc.exe` for
//! MSVC. Without one the build still succeeds: the app loads the same icon at
//! run time from the bytes compiled into the program (`src/icon.rs`), so only
//! the file icon Explorer shows for the .exe stays the stock one.

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/freefall.rc");
    println!("cargo:rerun-if-changed=assets/freefall.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"));
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
    let resource = if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("gnu") {
        windres(&manifest, &out)
    } else {
        rc(&manifest, &out)
    };
    match resource {
        Some(path) => println!("cargo:rustc-link-arg-bins={}", path.display()),
        None => println!(
            "cargo:warning=freefall-windows-app: no resource compiler (windres or rc.exe) was found, so the \
             .exe's own file icon stays the stock one; the window and tray icons still load at run time"
        ),
    }
}

/// Tools to try, in order: the usual environment override, then the names the
/// toolchains put on PATH.
fn candidates(env: &str, names: &[&str]) -> Vec<String> {
    std::env::var(env)
        .ok()
        .into_iter()
        .chain(names.iter().map(|n| (*n).to_string()))
        .filter(|t| !t.trim().is_empty())
        .collect()
}

/// What an attempted compile means: a missing tool is skipped, a tool that
/// ran and failed stops the build with its own message.
enum Attempt {
    Missing,
    Failed(String),
    Built,
}

fn attempt(tool: &str, args: &[&str], cwd: &Path) -> Attempt {
    match Command::new(tool).current_dir(cwd).args(args).output() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Attempt::Missing,
        Err(e) => Attempt::Failed(format!("cannot run {tool}: {e}")),
        Ok(o) if o.status.success() => Attempt::Built,
        Ok(o) => Attempt::Failed(format!(
            "{tool} could not compile assets/freefall.rc ({}){}",
            o.status,
            if o.stderr.is_empty() {
                String::new()
            } else {
                format!(": {}", String::from_utf8_lossy(&o.stderr).trim())
            }
        )),
    }
}

/// GNU: windres compiles the .rc into a COFF object that ld links.
fn windres(manifest: &Path, out: &Path) -> Option<PathBuf> {
    let obj = out.join("freefall-icon.o");
    let assets = manifest.join("assets");
    for tool in candidates("WINDRES", &["windres", "x86_64-w64-mingw32-windres"]) {
        let args = [
            "-i",
            "freefall.rc",
            "-o",
            obj.to_str().expect("OUT_DIR is UTF-8"),
            "-O",
            "coff",
        ];
        match attempt(&tool, &args, &assets) {
            Attempt::Missing => continue,
            Attempt::Built => return Some(obj),
            Attempt::Failed(why) => panic!("{why}"),
        }
    }
    None
}

/// MSVC: rc.exe compiles the .rc into a .res that link.exe links.
fn rc(manifest: &Path, out: &Path) -> Option<PathBuf> {
    let res = out.join("freefall-icon.res");
    let assets = manifest.join("assets");
    for tool in candidates("RC", &["rc", "rc.exe"]) {
        let args = ["/nologo", "/fo", res.to_str().expect("OUT_DIR is UTF-8"), "freefall.rc"];
        match attempt(&tool, &args, &assets) {
            Attempt::Missing => continue,
            Attempt::Built => return Some(res),
            Attempt::Failed(why) => panic!("{why}"),
        }
    }
    None
}
