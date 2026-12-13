//! Build script: auto-detect the system libparanoia and compile the
//! file-backed test shim.
//!
//! With the `system-paranoia` feature (on by default) the in-process `lib`
//! DAE backend links against the system `libcdda_interface` +
//! `libcdda_paranoia` libraries (Debian/Ubuntu naming; the upstream split).
//! Detection tries `pkg-config` first (for distros that ship a `.pc`), then
//! falls back to a link probe against the split libraries. On success it
//! emits `cargo:rustc-cfg=system_paranoia` plus the link flags and compiles
//! `native/cdda_test_shim.c` (which supplies `cdda_identify_test`, missing
//! from the system libs because they are built without `CDDA_TEST`).
//!
//! Without the feature the lib backend is compiled out (no C is built, no
//! cfg is emitted) and device reads fall back to the external `cdparanoia`
//! binary; image-mode DAE is pure Rust either way.

use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    // Re-run when the build script or the shim changes.
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=native/cdda_test_shim.c");

    // Declare the custom cfg so `#[cfg(system_paranoia)]` does not warn.
    println!("cargo:rustc-check-cfg=cfg(system_paranoia)");

    // The `system-paranoia` feature is on by default. When it is off, skip
    // all C detection: the lib backend is compiled out via cfg(system_paranoia).
    if env::var_os("CARGO_FEATURE_SYSTEM_PARANOIA").is_none() {
        return;
    }

    // Hard-require: detect the system libparanoia, failing with an actionable
    // message if it is absent.
    let detected = detect().unwrap_or_else(|| {
        panic!(
            "jack-rs: system libparanoia not found.\n\
             Install the development package, e.g.:\n\
             \x20   apt install libcdparanoia-dev      (Debian/Ubuntu)\n\
             \x20   dnf install cdparanoia-devel       (Fedora/RHEL)\n\
             \x20   pacman -S cdparanoia               (Arch)\n\
             or build without the in-process lib backend (binary ripper only):\n\
             \x20   cargo build --no-default-features"
        )
    });

    // Gate the lib backend in the Rust code.
    println!("cargo:rustc-cfg=system_paranoia");

    // Propagate any library search paths and link the system libraries.
    for dir in &detected.link_search {
        println!("cargo:rustc-link-search={dir}");
    }
    for lib in &detected.link_libs {
        println!("cargo:rustc-link-lib={lib}");
    }

    // Compile the file-backed test shim (provides cdda_identify_test, which
    // the system libraries do not export). Pass any include dirs from
    // pkg-config so the shim finds <cdda_interface.h>.
    let mut shim = cc::Build::new();
    shim.file("native/cdda_test_shim.c");
    shim.std("c11"); /* _Static_assert (layout guard) needs C11 */
    for inc in &detected.include_dirs {
        shim.include(inc);
    }
    shim.compile("cdda_test_shim");
}

/// What the detection found: include dirs (for the shim), library search
/// paths, and library names to link.
struct Detected {
    include_dirs: Vec<String>,
    link_search: Vec<String>,
    link_libs: Vec<String>,
}

fn detect() -> Option<Detected> {
    // 1. pkg-config (portable; some distros ship a .pc file).
    let mut d = if let Some(d) = pkg_config("paranoia").or_else(|| pkg_config("cdparanoia")) {
        d
    } else if link_probe() {
        // 2. link probe against the Debian/Ubuntu split libraries.
        Detected {
            include_dirs: vec![],
            link_search: vec![],
            link_libs: vec!["cdda_interface".to_string(), "cdda_paranoia".to_string()],
        }
    } else {
        return None;
    };
    // Make sure the final link can find the libraries even when the linker's
    // default search paths are limited: rust-lld (used via -fuse-ld=lld) does
    // not search the Debian multiarch directory (e.g.
    // /usr/lib/x86_64-linux-gnu), so add the directory each lib resolves to.
    for lib in &d.link_libs {
        if let Some(dir) = library_dir(lib) {
            let dir = dir.to_string_lossy().into_owned();
            if !d.link_search.contains(&dir) {
                d.link_search.push(dir);
            }
        }
    }
    Some(d)
}

/// Find the directory containing `lib<name>.so` so a `cargo:rustc-link-search`
/// path can be emitted: the final link must find the library even when the
/// linker's default search paths are limited (rust-lld does not search the
/// Debian multiarch directory, e.g. /usr/lib/x86_64-linux-gnu).
fn library_dir(name: &str) -> Option<PathBuf> {
    // 1. Ask the compiler where it resolves the library, then canonicalize
    //    the directory (resolving `..` and symlinks).
    if let Some(dir) = compiler_resolved_dir(name) {
        return Some(dir);
    }
    // 2. Fallback: scan the common library directories directly.
    common_library_dir(name)
}

/// Ask the compiler where it resolves `lib<name>.so`; None if it cannot or
/// the output is not a usable path.
fn compiler_resolved_dir(name: &str) -> Option<PathBuf> {
    let out = Command::new("cc")
        .arg(format!("-print-file-name=lib{name}.so"))
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let path = String::from_utf8_lossy(&out.stdout);
    let path = path.trim();
    // If the compiler cannot resolve the library it echoes the bare name.
    if path.is_empty() || !path.contains('/') {
        return None;
    }
    let dir = std::path::Path::new(path).parent()?;
    std::fs::canonicalize(dir).ok()
}

/// Find the first common library directory containing `lib<name>.so` (or a
/// versioned variant). Covers Debian/Ubuntu multiarch and the usual 64-bit
/// locations, for toolchains whose default search paths miss them.
fn common_library_dir(name: &str) -> Option<PathBuf> {
    const DIRS: &[&str] = &[
        "/usr/lib/x86_64-linux-gnu",
        "/usr/lib64",
        "/usr/lib",
        "/lib/x86_64-linux-gnu",
        "/lib64",
        "/lib",
    ];
    for dir in DIRS {
        let dir = std::path::Path::new(dir);
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let fname = entry.file_name().to_string_lossy().into_owned();
            if fname == format!("lib{name}.so") || fname.starts_with(&format!("lib{name}.so.")) {
                return Some(dir.to_path_buf());
            }
        }
    }
    None
}

/// Ask pkg-config for `name`'s cflags/libs; None if it has no `.pc` file.
fn pkg_config(name: &str) -> Option<Detected> {
    let cflags = Command::new("pkg-config")
        .args(["--cflags", name])
        .output()
        .ok()?;
    if !cflags.status.success() {
        return None;
    }
    let libs = Command::new("pkg-config")
        .args(["--libs", name])
        .output()
        .ok()?;
    if !libs.status.success() {
        return None;
    }
    let cflags = String::from_utf8_lossy(&cflags.stdout);
    let libs = String::from_utf8_lossy(&libs.stdout);
    let include_dirs = cflags
        .split_whitespace()
        .filter_map(|f| f.strip_prefix("-I").map(String::from))
        .collect();
    let mut link_search = vec![];
    let mut link_libs = vec![];
    for flag in libs.split_whitespace() {
        if let Some(dir) = flag.strip_prefix("-L") {
            link_search.push(dir.to_string());
        } else if let Some(lib) = flag.strip_prefix("-l") {
            link_libs.push(lib.to_string());
        }
    }
    Some(Detected {
        include_dirs,
        link_search,
        link_libs,
    })
}

/// Compile+link a tiny probe against the split libraries; true if they are
/// present and linkable.
fn link_probe() -> bool {
    let Some(out_dir) = env::var_os("OUT_DIR") else {
        return false;
    };
    let out_dir = PathBuf::from(out_dir);
    let probe = out_dir.join("cdda_probe.c");
    if std::fs::write(&probe, PROBE_C).is_err() {
        return false;
    }
    let exe = out_dir.join("cdda_probe");
    Command::new("cc")
        .arg(&probe)
        .arg("-o")
        .arg(&exe)
        .arg("-lcdda_interface")
        .arg("-lcdda_paranoia")
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

const PROBE_C: &str = r#"
#include <cdda_interface.h>
#include <cdda_paranoia.h>
int main(void) {
    (void)cdda_version();
    (void)paranoia_version();
    return 0;
}
"#;
