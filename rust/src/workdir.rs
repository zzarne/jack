//! Workdir discovery and creation.
//!
//! Mirrors the original's `find_workdir` (prepare.py): look for existing
//! directories containing a `jack.toc` whose disc ID matches the current TOC
//! (a bounded BFS scan of the search dirs), use the unique match, or create a
//! fresh `jack-<discid>` directory under the workdir option. The port returns
//! the path instead of `chdir`-ing (owned state beats global cwd).

use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::config::Options;
use crate::discid;
use crate::toc::{self, Toc};

/// Name of the TOC file inside a workdir (original `_toc_file`).
pub const TOC_FILE: &str = "jack.toc";

/// Name of the source-TOC backup inside a workdir (original `_def_toc_orig`).
pub const TOC_ORIG_FILE: &str = "jack.toc.orig";

#[derive(Debug, Error)]
pub enum WorkdirError {
    #[error("found more than one matching workdir: {}", describe(.0))]
    Multiple(Vec<PathBuf>),
    /// A destination name is occupied (or type-mismatched) and the placement
    /// was refused without deleting anything: the existing entry is
    /// preserved and the scratch workdir is retained for the caller to
    /// resolve (rename the conflicting entry, choose another template, or
    /// authorize an overwrite explicitly).
    #[error("destination conflict at '{path}': {detail}")]
    Conflict { path: PathBuf, detail: &'static str },
    #[error("cannot access '{path}': {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("filesystem safety: {0}")]
    Fsafety(#[from] crate::fsafety::FsafetyError),
}

fn describe(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Workdir {
    pub path: PathBuf,
    /// Whether the directory (and its `jack.toc`) were just created.
    pub created: bool,
}

/// Find an existing workdir for `toc` or create a fresh one.
///
/// Scans each of `opts.search` (a BFS `opts.scan_dirs` levels deep; with
/// `scan_dirs == 0` the search list is used as-is) for directories containing
/// a `jack.toc` that parses to the same MusicBrainz disc ID. On exactly one
/// match, that directory is the workdir. Otherwise, if `opts.create_dirs`, a
/// new `jack-<musicbrainz-id>` directory is created under `opts.workdir` and
/// a `jack.toc` is written into it; with `create_dirs` off, `opts.workdir`
/// itself is used (created if missing).
pub fn find_or_create(toc: &Toc, opts: &Options) -> Result<Workdir, WorkdirError> {
    let want = discid::from_toc(toc).musicbrainz;
    let mut candidates = Vec::new();
    if opts.scan_dirs == 0 {
        for dir in &opts.search {
            candidates.push(PathBuf::from(dir));
        }
    } else {
        for dir in &opts.search {
            collect_matches(&PathBuf::from(dir), opts.scan_dirs, &want, &mut candidates);
        }
    }
    // de-dupe by canonicalised path (the original uses os.path.samefile)
    let mut unique: Vec<PathBuf> = Vec::new();
    for c in candidates {
        let key = c.canonicalize().unwrap_or_else(|_| c.clone());
        if !unique.contains(&key) {
            unique.push(key);
        }
    }
    match unique.len() {
        0 => create(toc, opts),
        1 => Ok(Workdir {
            path: unique.into_iter().next().unwrap(),
            created: false,
        }),
        _ => Err(WorkdirError::Multiple(unique)),
    }
}

/// Recursively collect directories (up to `depth` levels below `dir`) whose
/// `jack.toc` parses to disc ID `want`. Unreadable directories are skipped.
fn collect_matches(dir: &Path, depth: u32, want: &str, out: &mut Vec<PathBuf>) {
    let toc_path = dir.join(TOC_FILE);
    if toc_path.is_file() {
        if let Ok(parsed) = toc::parse_cdrdao_toc(&toc_path) {
            if discid::from_toc(&parsed).musicbrainz == want {
                out.push(dir.to_path_buf());
            }
        }
    }
    if depth > 0 {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    collect_matches(&path, depth - 1, want, out);
                }
            }
        }
    }
}

/// Find the album directory whose `jack.toc` parses to `disc_id` (a BFS up to
/// `depth` levels below `workdir`). `None` when no match — the disc has no
/// stored TOC under the workdir. Used by the Library to reopen a disc's rip
/// tab from its stored TOC.
pub fn find_dir_for_disc(workdir: &Path, disc_id: &str, depth: u32) -> Option<PathBuf> {
    let mut matches = Vec::new();
    collect_matches(workdir, depth, disc_id, &mut matches);
    matches.into_iter().next()
}

/// Create the workdir (and its `jack.toc`) when nothing matching was found.
fn create(toc: &Toc, opts: &Options) -> Result<Workdir, WorkdirError> {
    let base = &opts.workdir;
    let path = if opts.create_dirs {
        let id = discid::from_toc(toc).musicbrainz;
        // Exclusively-created unique scratch dir (a nonce is appended on
        // collision) so concurrent / re-rips of the same disc cannot clobber
        // each other. `unique_dir` also creates `base` if missing.
        crate::fsafety::unique_dir(base, &format!("jack-{id}"))?
    } else {
        // use the workdir itself as the album dir: create it if missing
        std::fs::create_dir_all(base).map_err(|source| WorkdirError::Io {
            path: base.clone(),
            source,
        })?;
        base.clone()
    };
    let toc_path = path.join(TOC_FILE);
    if !toc_path.exists() {
        std::fs::write(&toc_path, toc.to_cdrdao()).map_err(|source| WorkdirError::Io {
            path: toc_path,
            source,
        })?;
    }
    // back up the source TOC once, as the original does (`_def_toc_orig`)
    if let Some(src) = &opts.from_tocfile {
        let orig = path.join(TOC_ORIG_FILE);
        if !orig.exists() && src.is_file() {
            std::fs::copy(src, &orig).map_err(|source| WorkdirError::Io { path: orig, source })?;
        }
    }
    Ok(Workdir {
        path,
        created: true,
    })
}

/// Rename a freshly created scratch workdir (`jack-<discid>`) to its final
/// album directory — `<root>/<dir_template>` rendered from the release — as
/// the original does once metadata is known (`_rename_dir`). The whole
/// scratch dir (TOC, progress, WAVs) moves with it. With an empty template
/// (flat layout) or when the scratch dir *is* the root (`create_dirs` off),
/// there is nothing to rename and the scratch path is returned unchanged.
///
/// The placement is **non-destructive** (SAFETY-RULES): an existing
/// destination is never deleted to make a rename succeed. A free target
/// receives the scratch dir via an atomic no-clobber rename (a concurrent
/// creator falling in first degrades to the merge path instead of being
/// clobbered); an existing target directory receives the scratch *entries*
/// individually — same-named entries merge, collisions and type mismatches
/// are refused with a clear [`WorkdirError::Conflict`] and the scratch dir
/// is retained, so no source artifact is lost and a retry converges.
pub fn rename_to_template(
    root: &Path,
    scratch: &Path,
    opts: &Options,
    release: &crate::metadata::Release,
) -> Result<PathBuf, WorkdirError> {
    let meta = crate::pipeline::track_meta(Some(release), 1, "");
    let rules = opts.naming_rules();
    let parts = crate::naming::dir_parts(&rules.dir_template, &meta, 1, &rules);
    if parts.is_empty() {
        // flat layout: the scratch dir stays as-is
        return Ok(scratch.to_path_buf());
    }
    let target = parts
        .iter()
        .fold(root.to_path_buf(), |p, part| p.join(part));
    if target == scratch || scratch == root {
        // nothing to move (the template *is* the scratch dir, or the scratch
        // dir is the root itself — renaming it into its own subdirectory
        // would be nonsensical)
        return Ok(scratch.to_path_buf());
    }
    // The metadata-derived target must stay inside the workdir root (no
    // ".." escape, no symlink redirection outside it).
    crate::fsafety::assert_contained(root, &target)?;
    let io = |path: PathBuf, source: std::io::Error| WorkdirError::Io { path, source };

    // Preflight the destination name: free, occupied by a directory (merge),
    // or occupied by something else (conflict). Preflight alone is not race
    // safe — the placements below are atomic no-clobber operations, so a
    // concurrent creator can never be clobbered.
    match std::fs::symlink_metadata(&target) {
        Ok(m) if m.file_type().is_dir() => {
            merge_scratch_into(root, scratch, &target)?;
        }
        Ok(m) if m.file_type().is_symlink() => {
            // A symlink at the target: merge only when it resolves to a
            // directory (inside the root — containment was checked above);
            // a dangling link is refused, preserving the link.
            match std::fs::canonicalize(&target) {
                Ok(resolved) if resolved.is_dir() => {
                    merge_scratch_into(root, scratch, &target)?;
                }
                Ok(_) => {
                    return Err(WorkdirError::Conflict {
                        path: target,
                        detail: "destination symlink resolves to a non-directory; the scratch workdir is a directory — placement refused (symlink preserved)",
                    });
                }
                Err(source) => return Err(io(target, source)),
            }
        }
        Ok(_) => {
            // Occupied by a non-directory (a file, …): the scratch workdir
            // is a directory — a type mismatch; refuse without deleting
            // the destination.
            return Err(WorkdirError::Conflict {
                path: target,
                detail: "destination is occupied by a non-directory; the scratch workdir is a directory — placement refused (destination preserved)",
            });
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // Free: place the scratch dir atomically; if a concurrent
            // creator got there first, merge instead of clobbering.
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(|source| io(parent.to_path_buf(), source))?;
            }
            match crate::fsafety::publish_no_clobber(scratch, &target) {
                Ok(()) => {}
                Err(crate::fsafety::FsafetyError::AlreadyExists { .. }) => {
                    merge_scratch_into(root, scratch, &target)?;
                }
                Err(e) => return Err(e.into()),
            }
        }
        Err(e) => return Err(io(target, e)),
    }
    // The scratch dir is now empty (every entry was published); remove it —
    // non-recursively, errors surface. Idempotent on the rename path (the
    // scratch path is already gone there).
    crate::fsafety::remove(scratch)?;
    Ok(target)
}

/// Merge a scratch workdir's entries into an existing album directory,
/// **non-destructively**: every entry is placed individually with atomic
/// no-clobber operations; same-type entries merge, and collisions or type
/// mismatches are refused with a clear error (the destination is never
/// deleted to make a rename succeed). On failure the scratch dir is
/// retained, so no source artifact is lost and a retry converges.
fn merge_scratch_into(
    root: &Path,
    scratch: &Path,
    target: &Path,
) -> Result<(), WorkdirError> {
    let io = |path: PathBuf, source: std::io::Error| WorkdirError::Io { path, source };
    let entries =
        std::fs::read_dir(scratch).map_err(|source| io(scratch.to_path_buf(), source))?;
    for entry in entries {
        let entry = entry.map_err(|source| io(scratch.to_path_buf(), source))?;
        merge_entry(&entry.path(), &target.join(entry.file_name()), root)?;
    }
    Ok(())
}

/// Place one scratch entry at `dest` (inside `root`), non-destructively:
/// - a free destination receives the entry via an atomic no-clobber rename;
/// - two directories merge recursively — every nested entry is placed by
///   the same rules, with the containment check at **every** level (a
///   top-level canonicalization check alone is insufficient), and the
///   now-empty source dir is removed afterwards;
/// - a name collision or a type mismatch is refused with
///   [`WorkdirError::Conflict`]: the existing destination is preserved,
///   never deleted to make the rename succeed.
fn merge_entry(src: &Path, dest: &Path, root: &Path) -> Result<(), WorkdirError> {
    // Per-level containment: a symlinked subdirectory redirecting outside
    // the root is refused rather than followed.
    crate::fsafety::assert_contained(root, dest)?;
    let io = |path: PathBuf, source: std::io::Error| WorkdirError::Io { path, source };
    let src_meta =
        std::fs::symlink_metadata(src).map_err(|source| io(src.to_path_buf(), source))?;
    let src_is_dir = src_meta.file_type().is_dir();
    match std::fs::symlink_metadata(dest) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            crate::fsafety::publish_no_clobber(src, dest)?;
            Ok(())
        }
        Ok(dest_meta) => {
            // Resolve the destination's effective type, seeing through
            // symlinks; a dangling link cannot resolve and is refused
            // (the link itself is preserved).
            let dest_is_dir = if dest_meta.file_type().is_symlink() {
                match std::fs::canonicalize(dest) {
                    Ok(resolved) => resolved.is_dir(),
                    Err(_) => {
                        return Err(WorkdirError::Conflict {
                            path: dest.to_path_buf(),
                            detail: "destination is a dangling symlink — placement refused (symlink preserved)",
                        });
                    }
                }
            } else {
                dest_meta.file_type().is_dir()
            };
            match (src_is_dir, dest_is_dir) {
                (true, true) => {
                    // Recursive merge: move the source's entries into the
                    // destination dir, then remove the now-empty source dir
                    // (non-recursively, errors surface).
                    let entries =
                        std::fs::read_dir(src).map_err(|source| io(src.to_path_buf(), source))?;
                    for entry in entries {
                        let entry = entry.map_err(|source| io(src.to_path_buf(), source))?;
                        merge_entry(&entry.path(), &dest.join(entry.file_name()), root)?;
                    }
                    crate::fsafety::remove(src)?;
                    Ok(())
                }
                (false, false) => Err(WorkdirError::Conflict {
                    path: dest.to_path_buf(),
                    detail: "a file already exists at the destination — placement refused (destination preserved, no-clobber)",
                }),
                (true, false) => Err(WorkdirError::Conflict {
                    path: dest.to_path_buf(),
                    detail: "type mismatch: the entry is a directory, the destination is a file — placement refused (destination preserved)",
                }),
                (false, true) => Err(WorkdirError::Conflict {
                    path: dest.to_path_buf(),
                    detail: "type mismatch: the entry is a file, the destination is a directory — placement refused (destination preserved)",
                }),
            }
        }
        Err(e) => Err(io(dest.to_path_buf(), e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Options;
    use crate::toc::{CdText, Media, Toc, TocEntry, TrackType};

    fn sample_toc() -> Toc {
        let entries = vec![
            TocEntry {
                number: 1,
                track_type: TrackType::Audio,
                copy: true,
                preemphasis: false,
                channels: 2,
                media: Media::Image,
                image_name: Some("data.bin".into()),
                image_offset: 0,
                start: 0,
                length: 3000,
                pregap: 0,
                mcn: None,
                isrc: None,
                cdtext: CdText::default(),
            },
            TocEntry {
                number: 2,
                track_type: TrackType::Audio,
                copy: true,
                preemphasis: false,
                channels: 2,
                media: Media::Image,
                image_name: Some("data.bin".into()),
                image_offset: 3000,
                start: 3000,
                length: 2000,
                pregap: 0,
                mcn: None,
                isrc: None,
                cdtext: CdText::default(),
            },
        ];
        Toc {
            entries,
            end_pos: 5000,
            cdtext: CdText::default(),
        }
    }

    fn temp_home(name: &str) -> PathBuf {
        crate::fsafety::test_temp_dir(&format!("workdir-{name}"))
    }

    #[test]
    fn creates_jack_discid_dir() {
        let home = temp_home("create");
        let mut opts = Options::default();
        opts.workdir = home.clone();
        opts.create_dirs = true;
        let toc = sample_toc();
        let want = discid::from_toc(&toc).musicbrainz;
        let wd = find_or_create(&toc, &opts).unwrap();
        assert!(wd.created);
        assert_eq!(wd.path, home.join(format!("jack-{want}")));
        assert!(wd.path.join(TOC_FILE).is_file());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn reuses_existing_matching_workdir() {
        let home = temp_home("reuse");
        let toc = sample_toc();
        let want = discid::from_toc(&toc).musicbrainz;
        // pre-create a matching workdir
        let wd_path = home.join(format!("jack-{want}"));
        std::fs::create_dir_all(&wd_path).unwrap();
        std::fs::write(wd_path.join(TOC_FILE), toc.to_cdrdao()).unwrap();

        let mut opts = Options::default();
        opts.workdir = home.clone();
        opts.search = vec![".".to_string()];
        opts.scan_dirs = 2;
        // point the search at the home dir by using an absolute search path
        opts.search = vec![home.display().to_string()];
        let wd = find_or_create(&toc, &opts).unwrap();
        assert!(!wd.created);
        assert_eq!(wd.path, wd_path.canonicalize().unwrap());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn no_create_dirs_uses_workdir_itself() {
        let home = temp_home("nodedirs");
        let mut opts = Options::default();
        opts.workdir = home.join("plain");
        opts.create_dirs = false;
        let toc = sample_toc();
        let wd = find_or_create(&toc, &opts).unwrap();
        assert!(wd.created);
        assert_eq!(wd.path, home.join("plain"));
        assert!(wd.path.join(TOC_FILE).is_file());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn ignores_non_matching_toc() {
        let home = temp_home("ignore");
        // a workdir with a different TOC (one track, different geometry)
        let other = Toc {
            entries: vec![TocEntry {
                number: 1,
                track_type: TrackType::Audio,
                copy: true,
                preemphasis: false,
                channels: 2,
                media: Media::Image,
                image_name: Some("other.bin".into()),
                image_offset: 0,
                start: 0,
                length: 999,
                pregap: 0,
                mcn: None,
                isrc: None,
                cdtext: CdText::default(),
            }],
            end_pos: 999,
            cdtext: CdText::default(),
        };
        let other_path = home.join("jack-other");
        std::fs::create_dir_all(&other_path).unwrap();
        std::fs::write(other_path.join(TOC_FILE), other.to_cdrdao()).unwrap();

        let mut opts = Options::default();
        opts.search = vec![home.display().to_string()];
        opts.scan_dirs = 1;
        opts.create_dirs = true;
        opts.workdir = home.clone();
        let toc = sample_toc();
        let want = discid::from_toc(&toc).musicbrainz;
        let wd = find_or_create(&toc, &opts).unwrap();
        // the non-matching dir is ignored; a fresh one is created
        assert!(wd.created);
        assert_eq!(wd.path, home.join(format!("jack-{want}")));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn create_backs_up_source_toc() {
        let home = temp_home("tocorig");
        let src = home.join("data.toc");
        std::fs::write(&src, sample_toc().to_cdrdao()).unwrap();
        let mut opts = Options::default();
        opts.workdir = home.join("lib");
        opts.create_dirs = true;
        opts.from_tocfile = Some(src.clone());
        let wd = find_or_create(&sample_toc(), &opts).unwrap();
        assert!(wd.path.join(TOC_ORIG_FILE).is_file());
        assert_eq!(
            std::fs::read(wd.path.join(TOC_ORIG_FILE)).unwrap(),
            std::fs::read(&src).unwrap()
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn rename_to_template_moves_scratch() {
        let home = temp_home("renametpl");
        let root = home.join("lib");
        let scratch = root.join("jack-scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::write(scratch.join(TOC_FILE), "toc").unwrap();
        let release = crate::metadata::Release {
            artist: "Front 242".into(),
            album: "Headhunter 2000".into(),
            ..Default::default()
        };
        let opts = Options::default(); // dir_template "%a/%l"
        let target = rename_to_template(&root, &scratch, &opts, &release).unwrap();
        assert_eq!(target, root.join("Front 242").join("Headhunter 2000"));
        assert!(target.join(TOC_FILE).is_file());
        assert!(!scratch.exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn rename_to_template_flat_keeps_scratch() {
        let home = temp_home("renametpl-flat");
        let root = home.join("lib");
        let scratch = root.join("jack-scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        let mut opts = Options::default();
        opts.dir_template = String::new(); // flat: no album dir
        let release = crate::metadata::Release::default();
        let target = rename_to_template(&root, &scratch, &opts, &release).unwrap();
        assert_eq!(target, scratch);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn rename_to_template_merges_existing_target() {
        let home = temp_home("renametpl-merge");
        let root = home.join("lib");
        let scratch = root.join("jack-scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::write(scratch.join(TOC_FILE), "toc").unwrap();
        // a pre-existing target (e.g. from a manually moved earlier rip)
        let target = root.join("Front 242").join("Headhunter 2000");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("old.txt"), "old").unwrap();
        let release = crate::metadata::Release {
            artist: "Front 242".into(),
            album: "Headhunter 2000".into(),
            ..Default::default()
        };
        let opts = Options::default();
        let got = rename_to_template(&root, &scratch, &opts, &release).unwrap();
        assert_eq!(got, target);
        assert!(target.join("old.txt").is_file()); // kept
        assert!(target.join(TOC_FILE).is_file()); // moved in
        assert!(!scratch.exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn rename_to_template_merges_directories_recursively() {
        // checklist #1: an existing album directory with unrelated files
        // survives a naming collision — a same-named subdirectory merges
        // (unrelated sub-entries kept, new ones added) instead of being
        // deleted wholesale
        let home = temp_home("renametpl-merge-dir");
        let root = home.join("lib");
        let scratch = root.join("jack-scratch");
        std::fs::create_dir_all(scratch.join("sub")).unwrap();
        std::fs::write(scratch.join("sub").join("new.txt"), "new").unwrap();
        std::fs::write(scratch.join(TOC_FILE), "toc").unwrap();
        // a pre-existing target with a "sub" dir holding unrelated content
        let target = root.join("Front 242").join("Headhunter 2000");
        std::fs::create_dir_all(target.join("sub")).unwrap();
        std::fs::write(target.join("sub").join("old.txt"), "old").unwrap();
        let release = crate::metadata::Release {
            artist: "Front 242".into(),
            album: "Headhunter 2000".into(),
            ..Default::default()
        };
        let opts = Options::default();
        let got = rename_to_template(&root, &scratch, &opts, &release).unwrap();
        assert_eq!(got, target);
        // unrelated sub-entry kept, new sub-entry merged in
        assert!(target.join("sub").join("old.txt").is_file());
        assert!(target.join("sub").join("new.txt").is_file());
        assert!(target.join(TOC_FILE).is_file());
        assert!(!scratch.exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn rename_to_template_rejects_symlink_escape() {
        // checklist #4: a symlinked album directory that redirects writes
        // outside the workdir is rejected by the containment check
        let home = temp_home("renametpl-symlink");
        let root = home.join("lib");
        std::fs::create_dir_all(&root).unwrap();
        let outside = temp_home("renametpl-symlink-outside");
        // root/Artist is a symlink pointing outside the workdir root
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, root.join("Artist")).unwrap();
        let scratch = root.join("jack-scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        let release = crate::metadata::Release {
            artist: "Artist".into(),
            album: "Album".into(),
            ..Default::default()
        };
        let opts = Options::default();
        // target = root/Artist/Album resolves through the symlink to outside
        // the root, so the containment check rejects it
        assert!(rename_to_template(&root, &scratch, &opts, &release).is_err());
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn rename_to_template_refuses_file_dir_collisions() {
        // WD-1: a type mismatch is refused without deleting the destination
        // — in both directions. Non-colliding scratch entries are still
        // placed; the colliding entry stays in the scratch dir (source
        // artifacts are retained for the caller to resolve).
        for (scratch_is_dir, case) in [(true, "dir-into-file"), (false, "file-into-dir")] {
            let home = temp_home(&format!("collide-{case}"));
            let root = home.join("lib");
            let scratch = root.join("jack-scratch");
            std::fs::create_dir_all(&scratch).unwrap();
            std::fs::write(scratch.join(TOC_FILE), "toc").unwrap();
            let target = root.join("Front 242").join("Headhunter 2000");
            std::fs::create_dir_all(&target).unwrap();
            let collide = "cover";
            if scratch_is_dir {
                // scratch: directory; destination: file
                std::fs::create_dir(scratch.join(collide)).unwrap();
                std::fs::write(scratch.join(collide).join("inner.txt"), "new").unwrap();
                std::fs::write(target.join(collide), "old-file").unwrap();
            } else {
                // scratch: file; destination: directory
                std::fs::write(scratch.join(collide), "new-file").unwrap();
                std::fs::create_dir(target.join(collide)).unwrap();
                std::fs::write(target.join(collide).join("old.txt"), "old").unwrap();
            }
            let release = crate::metadata::Release {
                artist: "Front 242".into(),
                album: "Headhunter 2000".into(),
                ..Default::default()
            };
            let opts = Options::default();
            let err = rename_to_template(&root, &scratch, &opts, &release).unwrap_err();
            // the collision is refused with a clear conflict...
            assert!(matches!(err, WorkdirError::Conflict { .. }), "{err:?}");
            // ...the pre-existing destination bytes survive ...
            if scratch_is_dir {
                assert_eq!(
                    std::fs::read(target.join(collide)).unwrap(),
                    b"old-file"
                );
            } else {
                assert_eq!(
                    std::fs::read(target.join(collide).join("old.txt")).unwrap(),
                    b"old"
                );
            }
            // ...and the scratch workdir is retained (nothing was deleted
            // to make the rename succeed).
            assert!(scratch.join(collide).exists());
            let _ = std::fs::remove_dir_all(&home);
        }
    }

    #[test]
    fn rename_to_template_nested_sentinels_survive() {
        // WD: nested unrelated bytes survive a merge into an existing
        // target — deep sentinel files, and a recursive directory merge
        // (same-named `disc/` dirs) that keeps both sides' entries.
        let home = temp_home("nested-sentinels");
        let root = home.join("lib");
        let scratch = root.join("jack-scratch");
        std::fs::create_dir_all(scratch.join("disc")).unwrap();
        std::fs::write(scratch.join("disc").join("new.txt"), "new").unwrap();
        std::fs::write(scratch.join(TOC_FILE), "toc").unwrap();
        let target = root.join("Front 242").join("Headhunter 2000");
        std::fs::create_dir_all(target.join("deep").join("a").join("b")).unwrap();
        std::fs::write(
            target.join("deep").join("a").join("b").join("sentinel.txt"),
            "KEEP-ME",
        )
        .unwrap();
        std::fs::write(target.join("deep").join("top.txt"), "TOP-KEEP").unwrap();
        // a same-named dir that merges recursively with the scratch's `disc/`
        std::fs::create_dir_all(target.join("disc")).unwrap();
        std::fs::write(target.join("disc").join("old.txt"), "OLD-KEEP").unwrap();
        let release = crate::metadata::Release {
            artist: "Front 242".into(),
            album: "Headhunter 2000".into(),
            ..Default::default()
        };
        let opts = Options::default();
        let got = rename_to_template(&root, &scratch, &opts, &release).unwrap();
        assert_eq!(got, target);
        // every pre-existing unrelated byte survives, byte-for-byte
        assert_eq!(
            std::fs::read(target.join("deep").join("a").join("b").join("sentinel.txt"))
                .unwrap(),
            b"KEEP-ME"
        );
        assert_eq!(
            std::fs::read(target.join("deep").join("top.txt")).unwrap(),
            b"TOP-KEEP"
        );
        assert_eq!(
            std::fs::read(target.join("disc").join("old.txt")).unwrap(),
            b"OLD-KEEP"
        );
        // the new entries merged in alongside
        assert_eq!(
            std::fs::read(target.join("disc").join("new.txt")).unwrap(),
            b"new"
        );
        assert!(target.join(TOC_FILE).is_file());
        // the scratch dir is gone (every entry was published)
        assert!(!scratch.exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn rename_to_template_merges_through_contained_symlink() {
        // WD-2: a symlinked subdirectory *inside* the root at a merge level
        // is merged through — entries land in the resolved directory and the
        // symlink itself is preserved (never replaced).
        let home = temp_home("symlink-merge");
        let root = home.join("lib");
        let scratch = root.join("jack-scratch");
        std::fs::create_dir_all(scratch.join("sub")).unwrap();
        std::fs::write(scratch.join("sub").join("new.txt"), "new").unwrap();
        std::fs::write(scratch.join(TOC_FILE), "toc").unwrap();
        let target = root.join("Front 242").join("Headhunter 2000");
        std::fs::create_dir_all(&target).unwrap();
        let store = root.join("store");
        std::fs::create_dir_all(&store).unwrap();
        // target/sub -> root/store (contained): the merge follows the link
        #[cfg(unix)]
        std::os::unix::fs::symlink(&store, target.join("sub")).unwrap();
        let release = crate::metadata::Release {
            artist: "Front 242".into(),
            album: "Headhunter 2000".into(),
            ..Default::default()
        };
        let opts = Options::default();
        let got = rename_to_template(&root, &scratch, &opts, &release).unwrap();
        assert_eq!(got, target);
        // the entry landed via the symlink (visible through the link path
        // and in the resolved directory)
        assert_eq!(std::fs::read(store.join("new.txt")).unwrap(), b"new");
        assert_eq!(
            std::fs::read(target.join("sub").join("new.txt")).unwrap(),
            b"new"
        );
        // the symlink itself is preserved
        #[cfg(unix)]
        {
            let md = std::fs::symlink_metadata(target.join("sub")).unwrap();
            assert!(md.file_type().is_symlink());
        }
        assert!(target.join(TOC_FILE).is_file());
        assert!(!scratch.exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn rename_to_template_refuses_dangling_symlink_destination() {
        // WD-2: a dangling symlink at a merge destination is refused as a
        // conflict — the link is preserved, not replaced by the rename.
        let home = temp_home("dangling-dest");
        let root = home.join("lib");
        let scratch = root.join("jack-scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::write(scratch.join("entry"), b"x").unwrap();
        std::fs::write(scratch.join(TOC_FILE), "toc").unwrap();
        let target = root.join("A").join("Album");
        std::fs::create_dir_all(&target).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("nowhere"), target.join("entry")).unwrap();
        let release = crate::metadata::Release {
            artist: "A".into(),
            album: "Album".into(),
            ..Default::default()
        };
        let opts = Options::default();
        let err = rename_to_template(&root, &scratch, &opts, &release).unwrap_err();
        assert!(matches!(err, WorkdirError::Conflict { .. }), "{err:?}");
        // the dangling symlink is preserved as a link
        #[cfg(unix)]
        {
            let md = std::fs::symlink_metadata(target.join("entry")).unwrap();
            assert!(md.file_type().is_symlink());
        }
        // the scratch workdir is retained (source artifacts not lost)
        assert!(scratch.join("entry").exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn rename_to_template_injected_rename_failure_retains_source() {
        // WD-4: an injected placement failure (a read-only destination
        // subdir) surfaces as an error; the scratch workdir is retained,
        // published entries stay in the target, existing bytes are
        // untouched — and a retry converges to the full album dir.
        let home = temp_home("rename-fail");
        let root = home.join("lib");
        let scratch = root.join("jack-scratch");
        std::fs::create_dir_all(scratch.join("sub")).unwrap();
        std::fs::write(scratch.join("sub").join("inner.txt"), "new").unwrap();
        std::fs::write(scratch.join("a.txt"), b"A").unwrap();
        std::fs::write(scratch.join(TOC_FILE), "toc").unwrap();
        let target = root.join("Front 242").join("Headhunter 2000");
        std::fs::create_dir_all(target.join("sub")).unwrap();
        std::fs::write(target.join("existing.txt"), b"KEEP").unwrap();
        // make the destination subdir read-only: placements into it fail
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                target.join("sub"),
                std::fs::Permissions::from_mode(0o555),
            )
            .unwrap();
        }
        let release = crate::metadata::Release {
            artist: "Front 242".into(),
            album: "Headhunter 2000".into(),
            ..Default::default()
        };
        let opts = Options::default();
        let err = rename_to_template(&root, &scratch, &opts, &release).unwrap_err();
        // the failure surfaces (never silently swallowed) ...
        assert!(
            matches!(err, WorkdirError::Io { .. }) || matches!(err, WorkdirError::Fsafety(_)),
            "{err:?}"
        );
        // ... the scratch workdir is retained with its artifacts ...
        assert!(scratch.join("sub").join("inner.txt").exists());
        // ... and the pre-existing destination bytes are untouched.
        assert_eq!(std::fs::read(target.join("existing.txt")).unwrap(), b"KEEP");
        // a retry converges: restore writability, re-run, everything lands.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                target.join("sub"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        let got = rename_to_template(&root, &scratch, &opts, &release).unwrap();
        assert_eq!(got, target);
        assert!(target.join("sub").join("inner.txt").is_file());
        assert!(target.join(TOC_FILE).is_file());
        assert!(!scratch.exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn rename_to_template_two_discs_same_artist_album() {
        // WD: two discs rendering to the same album dir — the second merge
        // must not destroy the first disc's bytes. The colliding jack.toc
        // is refused as a conflict: existing bytes survive and the second
        // scratch dir is retained for resolution.
        let home = temp_home("two-discs");
        let root = home.join("lib");
        let release = crate::metadata::Release {
            artist: "Front 242".into(),
            album: "Rhythm of Time".into(),
            ..Default::default()
        };
        let opts = Options::default();
        // disc 1: a fresh placement into a free target
        let scratch1 = root.join("jack-disc1");
        std::fs::create_dir_all(&scratch1).unwrap();
        std::fs::write(scratch1.join(TOC_FILE), "toc-disc-1").unwrap();
        let target = rename_to_template(&root, &scratch1, &opts, &release).unwrap();
        assert_eq!(target, root.join("Front 242").join("Rhythm of Time"));
        assert_eq!(std::fs::read(target.join(TOC_FILE)).unwrap(), b"toc-disc-1");
        // disc 2: same artist/album, different discid — its scratch carries
        // a colliding jack.toc
        let scratch2 = root.join("jack-disc2");
        std::fs::create_dir_all(&scratch2).unwrap();
        std::fs::write(scratch2.join(TOC_FILE), "toc-disc-2").unwrap();
        std::fs::write(scratch2.join("track_01.wav"), b"WAV").unwrap();
        let err = rename_to_template(&root, &scratch2, &opts, &release).unwrap_err();
        // the collision is refused with a clear conflict ...
        assert!(matches!(err, WorkdirError::Conflict { .. }), "{err:?}");
        // ... disc 1's bytes survive byte-for-byte ...
        assert_eq!(
            std::fs::read(target.join(TOC_FILE)).unwrap(),
            b"toc-disc-1"
        );
        // ... and disc 2's scratch dir is retained (source artifacts kept).
        assert!(scratch2.join(TOC_FILE).exists());
        let _ = std::fs::remove_dir_all(&home);
    }
}
