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
/// there is nothing to rename and the scratch path is returned unchanged. An
/// existing target is merged into (scratch entries overwrite it), so re-rips
/// stay idempotent.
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
    if !target.exists() {
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|source| io(parent.to_path_buf(), source))?;
        }
        std::fs::rename(scratch, &target).map_err(|source| io(target.clone(), source))?;
    } else {
        // Merge the scratch entries into the existing target, preserving
        // unrelated entries; a same-named directory collision merges
        // recursively rather than being deleted wholesale. Errors surface.
        std::fs::create_dir_all(&target).map_err(|source| io(target.clone(), source))?;
        let entries =
            std::fs::read_dir(scratch).map_err(|source| io(scratch.to_path_buf(), source))?;
        for entry in entries {
            let entry = entry.map_err(|source| io(scratch.to_path_buf(), source))?;
            merge_entry(&entry.path(), &target.join(entry.file_name()))?;
        }
        // remove the now-empty scratch dir, surfacing errors
        crate::fsafety::remove(scratch)?;
    }
    Ok(target)
}

/// Merge a scratch entry into the album directory, preserving unrelated
/// entries: a missing destination is a plain rename; two directories merge
/// recursively; any other collision replaces the destination (the re-rip
/// "newest wins" rule). Errors surface, never get swallowed.
fn merge_entry(src: &Path, dest: &Path) -> Result<(), WorkdirError> {
    let io = |path: PathBuf, source: std::io::Error| WorkdirError::Io { path, source };
    if !dest.exists() {
        return std::fs::rename(src, dest).map_err(|source| io(dest.to_path_buf(), source));
    }
    if src.is_dir() && dest.is_dir() {
        // merge recursively: move src's entries into dest (preserving
        // unrelated dest entries), then remove the now-empty src dir
        let entries = std::fs::read_dir(src).map_err(|source| io(src.to_path_buf(), source))?;
        for entry in entries {
            let entry = entry.map_err(|source| io(src.to_path_buf(), source))?;
            merge_entry(&entry.path(), &dest.join(entry.file_name()))?;
        }
        crate::fsafety::remove(src)?;
        Ok(())
    } else {
        // file or type-mismatch collision: replace dest with src. A non-empty
        // directory destination is removed recursively (it is being replaced);
        // any other destination is removed as a single entry.
        if dest.is_dir() {
            std::fs::remove_dir_all(dest).map_err(|source| io(dest.to_path_buf(), source))?;
        } else {
            crate::fsafety::remove(dest)?;
        }
        std::fs::rename(src, dest).map_err(|source| io(dest.to_path_buf(), source))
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
        let dir = std::env::temp_dir().join(format!("jackrs-workdir-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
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
}
