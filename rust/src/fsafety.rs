//! Filesystem-safety primitives.
//!
//! Centralises jack's filesystem mutations so the safety invariants (see
//! `SAFETY-RULES.md`) hold in one place: metadata-derived paths stay inside
//! the authorised workdir, scratch/temp paths are exclusively created,
//! publishes are atomic, and destructive operations surface their errors
//! instead of being silently swallowed. The other modules call into this one
//! rather than touching `std::fs` directly for these operations.

use std::path::{Component, Path, PathBuf};

use thiserror::Error;

/// Errors from filesystem-safety operations.
#[derive(Debug, Error)]
pub enum FsafetyError {
    /// A metadata/template-derived path escaped the authorised root.
    #[error("path '{path}' escapes the root '{root}'")]
    Escape { path: PathBuf, root: PathBuf },
    /// A no-clobber publish found the destination already occupied: the
    /// destination was left byte-identical and the caller must resolve the
    /// conflict (merge under a new name, or fail closed) rather than
    /// overwrite.
    #[error("destination '{dest}' already exists (no-clobber publish)")]
    AlreadyExists { dest: PathBuf },
    /// The path does not name a **regular file** (a directory, symlink or
    /// other non-regular entry, or nothing at all): identity cannot be
    /// verified for hashing, reading or publishing.
    #[error("'{path}' is not a regular file")]
    NotRegular { path: PathBuf },
    /// An I/O error on a filesystem mutation.
    #[error("cannot {op} '{path}': {source}")]
    Io {
        op: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },
}

/// Maximum length (in bytes) of a single path component (the common
/// 255-byte limit on ext4/btrfs/xfs and most filesystems).
const MAX_COMPONENT_BYTES: usize = 255;

/// Normalise `s` into a single safe path component, enforcing the structural
/// invariants a user naming table does not guarantee: no path separators, no
/// `.`/`..` traversal, no control characters, no leading/trailing dots,
/// dashes or spaces, and a bounded length. Separators and control characters
/// fold to `-`; an empty or fully-stripped result falls back to `fallback`.
///
/// This is a safety net applied *after* the user's [`crate::naming`]
/// substitution table, so the user's character choices are preserved and only
/// the structural hazards are corrected.
pub fn safe_component(s: &str, fallback: &str) -> String {
    let mut out = String::with_capacity(s.len().min(MAX_COMPONENT_BYTES + 8));
    for c in s.chars() {
        // Path separators and control characters are never safe inside a
        // single component; fold them to '-' so the rest of the name lives.
        if c == '/' || c == '\\' || c.is_control() {
            out.push('-');
        } else {
            out.push(c);
        }
    }
    // Trim surrounding whitespace, then strip leading/trailing dots, dashes
    // and spaces: avoids "." / ".." traversal, hidden or trailing-dot names,
    // and the dangling '-' a leading separator would leave.
    let out = out
        .trim()
        .trim_start_matches(|c| c == '.' || c == '-' || c == ' ')
        .trim_end_matches(|c| c == '.' || c == '-' || c == ' ')
        .trim();
    if out.is_empty() {
        return fallback.to_string();
    }
    // Enforce the component length limit on a char boundary.
    let mut end = out.len().min(MAX_COMPONENT_BYTES);
    while end > 0 && !out.is_char_boundary(end) {
        end -= 1;
    }
    out[..end].to_string()
}

/// Lexically normalise a path (process `.`/`..` components) without touching
/// the filesystem. Used as a fallback when canonicalisation is impossible.
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::Prefix(pre) => out.push(pre.as_os_str()),
            Component::RootDir => out.push(std::path::MAIN_SEPARATOR_STR),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(c) => out.push(c),
        }
    }
    out
}

/// Resolve symlinks in the deepest *existing* ancestor of `candidate`, then
/// re-append the (still non-existent) tail lexically. This lets the
/// containment check see through symlinked directories without requiring the
/// whole path to exist yet.
fn resolve_existing(candidate: &Path) -> PathBuf {
    let mut existing = candidate.to_path_buf();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if existing.exists() {
            break;
        }
        if let Some(name) = existing.file_name() {
            tail.push(name.to_os_string());
        }
        if !existing.pop() {
            break; // walked off the front without finding an existing ancestor
        }
    }
    let base = existing.canonicalize().unwrap_or(existing);
    let mut out = base;
    for name in tail.iter().rev() {
        out.push(name);
    }
    out
}

/// Resolve `p` to an absolute, symlink-aware path: normalise lexically first
/// (process `.` / `..` so traversal in the input is accounted for), then
/// canonicalise existing paths (resolving symlinks and making absolute);
/// non-existent paths get their deepest existing ancestor canonicalised with
/// the tail re-appended.
fn absolute(p: &Path) -> PathBuf {
    let normalized = normalize(p);
    if normalized.exists() {
        normalized.canonicalize().unwrap_or(normalized)
    } else {
        resolve_existing(&normalized)
    }
}

/// Assert `candidate` stays within `root` (it may equal `root`). Symlinks are
/// resolved for the existing portion of both paths, so a symlinked directory
/// that redirects writes outside `root` is rejected rather than followed.
pub fn assert_contained(root: &Path, candidate: &Path) -> Result<(), FsafetyError> {
    let root_real = absolute(root);
    let cand_real = absolute(candidate);
    if cand_real.starts_with(&root_real) || cand_real == root_real {
        Ok(())
    } else {
        Err(FsafetyError::Escape {
            path: cand_real,
            root: root_real,
        })
    }
}

/// A short, unique suffix for exclusive directory creation (time XOR pid,
/// hex). Collisions are handled by the retry loop in [`unique_dir`].
fn nonce() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id() as u128;
    let mixed = (nanos ^ (pid << 32)) & 0x0000_0000_00FF_FFFF;
    format!("{mixed:06x}")
}

/// Create a uniquely-named directory under `root`: `root/<base>` if free,
/// otherwise `root/<base>-<nonce>`, retrying exclusively until one succeeds.
/// `root` is created if missing. Guarantees the invariant that every rip gets
/// an exclusively-created scratch directory (no clobbering of a same-named
/// existing directory).
pub fn unique_dir(root: &Path, base: &str) -> Result<PathBuf, FsafetyError> {
    std::fs::create_dir_all(root).map_err(|source| FsafetyError::Io {
        op: "create_dir_all",
        path: root.to_path_buf(),
        source,
    })?;
    for attempt in 0..8 {
        let name = if attempt == 0 {
            base.to_string()
        } else {
            format!("{}-{}", base, nonce())
        };
        let path = root.join(name);
        match std::fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(FsafetyError::Io {
                    op: "create_dir",
                    path,
                    source: e,
                })
            }
        }
    }
    Err(FsafetyError::Io {
        op: "create_dir",
        path: root.to_path_buf(),
        source: std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not create a unique directory after 8 attempts",
        ),
    })
}

/// A unique temporary sibling path for `name` under `dir`: a hidden,
/// nonce-suffixed file path (`.name.<nonce>.part`). Used by the atomic
/// write-then-publish pattern — the caller writes to this path, then
/// publishes (renames) it to its final home. The returned path is
/// guaranteed *not to exist* when returned (bounded retry with a fresh
/// nonce on collision), so staging never clobbers a pre-existing file;
/// the file itself is *not* created here.
pub fn temp_path(dir: &Path, name: &str) -> PathBuf {
    for attempt in 0..16 {
        let candidate = if attempt == 0 {
            dir.join(format!(".{name}.{}.part", nonce()))
        } else {
            dir.join(format!(".{name}.{}.part-{attempt}", nonce()))
        };
        match std::fs::symlink_metadata(&candidate) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return candidate,
            Ok(_) => continue, // occupied: retry with a fresh nonce
            // unverifiable (e.g. the parent is unreadable): return the
            // candidate anyway — the caller's write surfaces the error.
            Err(_) => return candidate,
        }
    }
    // Pathological exhaustion: the attempt-counter suffix keeps candidates
    // distinct, so this is unreachable in practice.
    dir.join(format!(".{name}.{}.part-16", nonce()))
}

/// Atomically publish `temp` to `dest` by renaming within the same
/// filesystem. A free destination receives the artifact; an occupied one
/// is *replaced* — so use this for verified or Jack-owned destinations
/// (ownership/identity/authorization checked by the caller, or a path in
/// Jack's mutable internal namespace). For publishing a *new* artifact
/// without clobbering, use [`publish_no_clobber`]. Surfaces errors (never
/// silently ignores); the caller is responsible for `temp` and `dest`
/// being on the same filesystem so the rename is atomic.
pub fn publish(temp: &Path, dest: &Path) -> Result<(), FsafetyError> {
    std::fs::rename(temp, dest).map_err(|source| FsafetyError::Io {
        op: "rename",
        path: dest.to_path_buf(),
        source,
    })
}

/// Atomically publish `temp` to `dest` **without clobbering**: if `dest`
/// already exists the publish fails with [`FsafetyError::AlreadyExists`]
/// and `dest` is left byte-identical (`temp` is untouched, so the caller
/// may resolve the conflict or retry). The primary primitive is Linux's
/// `renameat2(RENAME_NOREPLACE)`; where the kernel/filesystem does not
/// support it, a `link`+`unlink` fallback is used — still no-clobber
/// (`hard_link` fails with `EEXIST` on an occupied destination). The
/// publish never silently falls back to a clobbering rename.
///
/// `temp` and `dest` must be on the same filesystem (the same constraint
/// as [`publish`]); a cross-device placement surfaces as an I/O error.
pub fn publish_no_clobber(temp: &Path, dest: &Path) -> Result<(), FsafetyError> {
    #[cfg(target_os = "linux")]
    {
        let old = c_path(temp, "renameat2")?;
        let new = c_path(dest, "renameat2")?;
        // SAFETY: `old`/`new` are valid NUL-terminated C strings owned by
        // this scope; AT_FDCWD resolves them against the process cwd;
        // renameat2 is a plain syscall wrapper with no aliasing
        // constraints beyond the paths themselves.
        let ret = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                old.as_ptr(),
                libc::AT_FDCWD,
                new.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if ret == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::AlreadyExists {
            return Err(FsafetyError::AlreadyExists {
                dest: dest.to_path_buf(),
            });
        }
        // Kernel or filesystem without renameat2 support (ENOSYS/EINVAL/
        // EOPNOTSUPP): fall through to the link+unlink fallback, which is
        // still no-clobber. Any other error surfaces from the fallback.
        if !matches!(
            err.raw_os_error(),
            Some(libc::ENOSYS) | Some(libc::EINVAL) | Some(libc::EOPNOTSUPP)
        ) {
            return Err(FsafetyError::Io {
                op: "renameat2",
                path: dest.to_path_buf(),
                source: err,
            });
        }
    }
    // Fallback (and every non-Linux target): link+unlink. `hard_link`
    // fails with EEXIST on an occupied destination, so the no-clobber
    // guarantee holds; the transient state where both names exist is
    // harmless (temp is the caller's staging path).
    match std::fs::hard_link(temp, dest) {
        Ok(()) => std::fs::remove_file(temp).map_err(|source| FsafetyError::Io {
            op: "unlink_published_temp",
            path: temp.to_path_buf(),
            source,
        }),
        Err(source) if source.kind() == std::io::ErrorKind::AlreadyExists => {
            Err(FsafetyError::AlreadyExists {
                dest: dest.to_path_buf(),
            })
        }
        Err(source) => Err(FsafetyError::Io {
            op: "link",
            path: dest.to_path_buf(),
            source,
        }),
    }
}

/// A `CString` for a path (used by the Linux `renameat2` publish path),
/// mapping an embedded NUL to an I/O error. The path's raw bytes are
/// preserved exactly (no lossy UTF-8 conversion).
#[cfg(target_os = "linux")]
fn c_path(p: &Path, op: &'static str) -> Result<std::ffi::CString, FsafetyError> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(p.as_os_str().as_bytes().to_vec()).map_err(|source| {
        FsafetyError::Io {
            op,
            path: p.to_path_buf(),
            source: std::io::Error::new(std::io::ErrorKind::InvalidInput, source),
        }
    })
}

/// Verify that `path` names a **regular file** (symlink-aware). The
/// deliberate safe policy for artifact paths: a symlink is *not* a regular
/// file, so identity is verified against real content rather than a link
/// that may redirect. Use before hashing, reading or publishing an
/// artifact; a missing path is also `NotRegular` (nothing to verify).
pub fn check_regular_file(path: &Path) -> Result<(), FsafetyError> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => Ok(()),
        Ok(_) | Err(_) => Err(FsafetyError::NotRegular {
            path: path.to_path_buf(),
        }),
    }
}

/// Remove a file, symlink, or empty directory at `path`, surfacing real errors
/// (never silently swallowing them). Idempotent: a missing path is success.
/// Symlinks are removed as links (their targets are untouched). A non-empty
/// directory is *not* recursively deleted — the caller decides how to handle
/// one (merge or replace) so unrelated contents are never lost by surprise.
pub fn remove(path: &Path) -> Result<(), FsafetyError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            let result = if meta.file_type().is_dir() {
                std::fs::remove_dir(path)
            } else {
                std::fs::remove_file(path)
            };
            result.map_err(|source| FsafetyError::Io {
                op: "remove",
                path: path.to_path_buf(),
                source,
            })
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(FsafetyError::Io {
            op: "remove",
            path: path.to_path_buf(),
            source: e,
        }),
    }
}

/// Create an *exclusively owned* temporary directory for regression tests:
/// `jackrs-<name>` under the system temp dir, created atomically (a nonce
/// suffix is appended on collision). Tests using this never destroy a
/// pre-existing directory, so parallel test runs cannot stomp on each other
/// (SAFETY-RULES: exclusively created, unique temporary directories).
#[cfg(test)]
pub fn test_temp_dir(name: &str) -> PathBuf {
    unique_dir(&std::env::temp_dir(), &format!("jackrs-{name}"))
        .expect("create exclusive test temp dir")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_home(name: &str) -> PathBuf {
        test_temp_dir(&format!("fsafety-{name}"))
    }

    #[test]
    fn safe_component_folds_separators_and_traversal() {
        assert_eq!(safe_component("Front 242", "album"), "Front 242");
        assert_eq!(safe_component("a/b", "album"), "a-b");
        assert_eq!(safe_component("a\\b", "album"), "a-b");
        // ".." and "." collapse to the fallback
        assert_eq!(safe_component("..", "album"), "album");
        assert_eq!(safe_component(".", "album"), "album");
        assert_eq!(safe_component("", "album"), "album");
        // leading separator folds, then the dangling dash is trimmed
        assert_eq!(safe_component("/abs/path", "album"), "abs-path");
        // surrounding whitespace trimmed
        assert_eq!(safe_component("  spaced  ", "album"), "spaced");
        // control characters fold to '-'
        assert_eq!(safe_component("a\u{1}b", "album"), "a-b");
    }

    #[test]
    fn safe_component_bounds_length_on_char_boundary() {
        // 300 ASCII chars -> truncated to 255 bytes
        let long = "x".repeat(300);
        let got = safe_component(&long, "album");
        assert_eq!(got.len(), 255);
        // a multi-byte char is not cut in half
        let wide = "é".repeat(200); // 2 bytes each -> 400 bytes
        let got = safe_component(&wide, "album");
        assert!(got.len() <= 255);
        assert!(got.chars().all(|c| c == 'é'));
    }

    #[test]
    fn safe_component_preserves_internal_structure() {
        // internal dashes/spaces/dots are kept; only structural hazards fixed
        assert_eq!(safe_component("AC-DC", "album"), "AC-DC");
        assert_eq!(safe_component("Album (Deluxe)", "album"), "Album (Deluxe)");
        assert_eq!(safe_component("a..b", "album"), "a..b"); // not traversal
    }

    #[test]
    fn assert_contained_accepts_inside() {
        let home = temp_home("contained");
        assert!(assert_contained(&home, &home.join("Album")).is_ok());
        assert!(assert_contained(&home, &home.join("Album").join("Disc 1")).is_ok());
        assert!(assert_contained(&home, &home).is_ok()); // equal is allowed
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn assert_contained_rejects_escape() {
        let home = temp_home("escape");
        // ".." traversal beyond the root
        let escape = home.join("Album").join("..").join("..").join("elsewhere");
        assert!(assert_contained(&home, &escape).is_err());
        // a plain sibling outside the root
        let sibling = PathBuf::from("/tmp/jackrs-fsafety-escape-outside");
        assert!(assert_contained(&home, &sibling).is_err());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn assert_contained_sees_through_symlink() {
        let home = temp_home("symlink");
        let outside = temp_home("symlink-outside");
        // home/Album -> outside (a symlinked album dir)
        std::fs::create_dir_all(home.join("sub")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, home.join("Album")).unwrap();
        // The symlink resolves outside the root -> rejected.
        assert!(assert_contained(&home, &home.join("Album")).is_err());
        // A real (non-symlink) subdirectory is fine.
        assert!(assert_contained(&home, &home.join("sub")).is_ok());
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn unique_dir_creates_base_then_nonce_on_collision() {
        let home = temp_home("uniq");
        let a = unique_dir(&home, "jack-abc").unwrap();
        assert_eq!(a, home.join("jack-abc"));
        // second call with the same base collides -> a nonce-suffixed sibling
        let b = unique_dir(&home, "jack-abc").unwrap();
        assert_ne!(b, a);
        assert_eq!(b.parent(), Some(home.as_path()));
        assert!(b
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("jack-abc-"));
        assert!(a.is_dir() && b.is_dir());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn unique_dir_creates_missing_root() {
        let home = temp_home("uniq-root");
        let root = home.join("deep").join("root"); // does not exist yet
        let dir = unique_dir(&root, "jack-xyz").unwrap();
        assert_eq!(dir, root.join("jack-xyz"));
        assert!(dir.is_dir());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn publish_renames_atomically() {
        let home = temp_home("publish");
        let temp = home.join("track.flac.part");
        let dest = home.join("track.flac");
        std::fs::write(&temp, b"audio").unwrap();
        publish(&temp, &dest).unwrap();
        assert!(dest.is_file());
        assert!(!temp.exists());
        assert_eq!(std::fs::read(&dest).unwrap(), b"audio");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn publish_no_clobber_publishes_when_dest_free() {
        let home = temp_home("publish-nc-free");
        let temp = home.join("track.part");
        let dest = home.join("track.flac");
        std::fs::write(&temp, b"audio").unwrap();
        publish_no_clobber(&temp, &dest).unwrap();
        assert!(dest.is_file());
        // the staging file was consumed by the publish
        assert!(!temp.exists());
        assert_eq!(std::fs::read(&dest).unwrap(), b"audio");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn publish_no_clobber_refuses_occupied_dest_untouched() {
        let home = temp_home("publish-nc-busy");
        let temp = home.join("track.part");
        let dest = home.join("track.flac");
        std::fs::write(&temp, b"new audio").unwrap();
        std::fs::write(&dest, b"existing audio").unwrap();
        let err = publish_no_clobber(&temp, &dest).unwrap_err();
        assert!(matches!(err, FsafetyError::AlreadyExists { .. }), "{err:?}");
        // the destination is byte-identical and the staging file survives
        // (the caller may resolve the conflict or retry)
        assert_eq!(std::fs::read(&dest).unwrap(), b"existing audio");
        assert!(temp.is_file());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn check_regular_file_policy() {
        let home = temp_home("regular");
        let f = home.join("f.txt");
        std::fs::write(&f, b"x").unwrap();
        assert!(check_regular_file(&f).is_ok());
        // a directory is not a regular file
        let d = home.join("d");
        std::fs::create_dir(&d).unwrap();
        assert!(matches!(
            check_regular_file(&d),
            Err(FsafetyError::NotRegular { .. })
        ));
        // a symlink is rejected (deliberate policy: verify real content)
        #[cfg(unix)]
        {
            let target = home.join("target.txt");
            std::fs::write(&target, b"y").unwrap();
            let link = home.join("link.txt");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(matches!(
                check_regular_file(&link),
                Err(FsafetyError::NotRegular { .. })
            ));
        }
        // a missing path provides no regular file to verify
        assert!(matches!(
            check_regular_file(&home.join("missing")),
            Err(FsafetyError::NotRegular { .. })
        ));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn temp_path_is_exclusive_and_unique() {
        let home = temp_home("temppath");
        let a = temp_path(&home, "track_01.flac");
        let b = temp_path(&home, "track_01.flac");
        // distinct candidates, and neither exists on return (staging never
        // clobbers a pre-existing file)
        assert_ne!(a, b);
        assert!(!a.exists() && !b.exists());
        // a file appearing at a previously returned path does not stop the
        // next candidate from being a different, free path
        std::fs::write(&a, b"stale").unwrap();
        let c = temp_path(&home, "track_01.flac");
        assert_ne!(c, a);
        assert!(!c.exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn publish_no_clobber_two_concurrent_publishers() {
        // Two publishers race for the same destination (deterministic
        // barrier: both stage first, then publish simultaneously) — exactly
        // one wins and the destination holds the winner's bytes; the loser
        // gets AlreadyExists (never a silent clobber).
        let home = temp_home("publish-nc-concurrent");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let results = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let dest = home.join("dest.dat");
        let handles: Vec<_> = (0..2u8)
            .map(|i| {
                let home = home.clone();
                let barrier = std::sync::Arc::clone(&barrier);
                let results = std::sync::Arc::clone(&results);
                std::thread::spawn(move || {
                    // stage an exclusive temp file with this publisher's payload
                    let temp = temp_path(&home, &format!("pub{i}"));
                    std::fs::write(&temp, format!("payload-{i}")).unwrap();
                    // deterministic rendezvous: publish concurrently after this
                    barrier.wait();
                    let dest = home.join("dest.dat");
                    let ok = publish_no_clobber(&temp, &dest).is_ok();
                    results.lock().unwrap().push((i, ok));
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let mut res = results.lock().unwrap().clone();
        res.sort();
        assert_eq!(res.len(), 2);
        assert_eq!(
            res.iter().filter(|(_, ok)| *ok).count(),
            1,
            "exactly one publisher wins the destination"
        );
        // the destination holds the winner's bytes (one of the two payloads)
        let won = std::fs::read(&dest).unwrap();
        assert!(won == b"payload-0" || won == b"payload-1");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn remove_handles_files_dirs_symlinks_and_missing() {
        let home = temp_home("remove");
        // file
        let f = home.join("f.txt");
        std::fs::write(&f, b"x").unwrap();
        remove(&f).unwrap();
        assert!(!f.exists());
        // idempotent on missing
        remove(&f).unwrap();
        // empty dir
        let d = home.join("d");
        std::fs::create_dir(&d).unwrap();
        remove(&d).unwrap();
        assert!(!d.exists());
        // symlink is removed as a link, target untouched
        let target = home.join("target.txt");
        std::fs::write(&target, b"keep").unwrap();
        #[cfg(unix)]
        {
            let link = home.join("link.txt");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            remove(&link).unwrap();
            assert!(!link.exists());
            assert!(target.exists()); // target survived
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn remove_surfaces_nonempty_dir() {
        let home = temp_home("remove-nonempty");
        let d = home.join("full");
        std::fs::create_dir(&d).unwrap();
        std::fs::write(d.join("inner.txt"), b"x").unwrap();
        // remove() does not recurse: a non-empty dir is left in place and the
        // caller decides how to handle it.
        assert!(remove(&d).is_err());
        assert!(d.join("inner.txt").exists());
        let _ = std::fs::remove_dir_all(&home);
    }
}
