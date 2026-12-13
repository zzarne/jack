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

    // --- build provenance metadata (startup banner) -----------------------
    // Captured at *build* time so the binary can identify itself without
    // guessing which revision/build it is. Emitted before the feature gate so
    // it is always available regardless of features. Every value degrades to
    // "unknown" rather than failing the build (best-effort: git may be absent
    // or the tree may not be a repo).
    //
    // Re-run when HEAD moves (commit / branch switch) so the baked revision
    // stays current; if `.git/HEAD` is absent (e.g. a linked worktree) cargo
    // conservatively re-runs the script, which is cheap here.
    println!("cargo:rerun-if-changed=.git/HEAD");
    let rev = git(&["rev-parse", "--short=8", "HEAD"]).unwrap_or_else(|| "unknown".to_string());
    // "dirty" = tracked sources differ from HEAD (modified/staged but not
    // committed). Untracked working files are ignored so a clean commit does
    // not read as dirty just because scratch docs sit beside the tree.
    let dirty = match git(&["status", "--porcelain", "--untracked-files=no"]) {
        Some(s) if !s.trim().is_empty() => "dirty",
        Some(_) => "clean",
        None => "unknown",
    };
    let branch =
        git(&["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=JACK_GIT_REVISION={rev}");
    println!("cargo:rustc-env=JACK_GIT_DIRTY={dirty}");
    println!("cargo:rustc-env=JACK_GIT_BRANCH={branch}");
    println!("cargo:rustc-env=JACK_BUILD_TIMESTAMP={}", utc_timestamp());
    println!(
        "cargo:rustc-env=JACK_BUILD_PROFILE={}",
        env::var("PROFILE").unwrap_or_else(|_| "unknown".to_string())
    );
    println!(
        "cargo:rustc-env=JACK_BUILD_TARGET={}",
        env::var("TARGET").unwrap_or_else(|_| "unknown".to_string())
    );
    println!("cargo:rustc-env=JACK_FEATURES={}", feature_list());
    println!("cargo:rustc-env=JACK_RUSTC_VERSION={}", rustc_version());
    // copyright year = the year of the last commit (committer date); falls
    // back to 2026 when git is unavailable or the tree is not a repo
    let copyright_year = git(&["log", "-1", "--date=format:%Y", "--format=%cd"])
        .filter(|s| s.len() == 4 && s.chars().all(|c| c.is_ascii_digit()))
        .unwrap_or_else(|| "2026".to_string());
    println!("cargo:rustc-env=JACK_COPYRIGHT_YEAR={copyright_year}");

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

/// Run `git <args>`, returning trimmed stdout on success, or None on any
/// failure (git missing, not a repo, …) — build metadata is best-effort and
/// must never break the build.
fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The rustc compiler version (semver + host/date), e.g.
/// "1.100.1 (abc1234 2026-05-06)", via the compiler cargo is using (`RUSTC`
/// env) or `rustc` on PATH; best-effort (degrades to "unknown").
fn rustc_version() -> String {
    let rustc = env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());
    match Command::new(&rustc).arg("--version").output() {
        Ok(out) if out.status.success() => {
            let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
            // "rustc 1.100.1 (...)" → "1.100.1 (...)" (avoid a redundant label)
            v.strip_prefix("rustc ").unwrap_or(&v).to_string()
        }
        _ => "unknown".to_string(),
    }
}

/// The enabled cargo features (from the `CARGO_FEATURE_*` env vars cargo sets
/// for the build script), kebab-cased, sorted and comma-joined — or "none".
/// Lets the banner state which backends are compiled in (e.g. system-paranoia).
fn feature_list() -> String {
    let mut feats: Vec<String> = env::vars()
        .filter_map(|(k, _)| k.strip_prefix("CARGO_FEATURE_").map(str::to_string))
        .map(|f| f.to_ascii_lowercase().replace('_', "-"))
        .collect();
    feats.sort();
    feats.dedup();
    if feats.is_empty() {
        "none".to_string()
    } else {
        feats.join(",")
    }
}

/// The current UTC time as RFC3339 (`YYYY-MM-DDTHH:MM:SSZ`), computed without
/// external crates (the build script stays dependency-free).
fn utc_timestamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (y, m, d) = days_to_ymd(secs / 86400);
    let tod = secs % 86400;
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        tod / 3600,
        (tod % 3600) / 60,
        tod % 60
    )
}

/// Civil calendar date (y, m, d) from days since 1970-01-01 — Howard Hinnant's
/// `days_to_civil` algorithm (era-shifted so leap years fall at era ends).
fn days_to_ymd(z: u64) -> (u64, u64, u64) {
    let z = z + 719468; // 1970-01-01 shifted to the start of a March era
    let era = z / 146097;
    let doe = z % 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}
