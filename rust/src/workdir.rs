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

#[derive(Debug, Error)]
pub enum WorkdirError {
    #[error("found more than one matching workdir: {}", describe(.0))]
    Multiple(Vec<PathBuf>),
    #[error("cannot access '{path}': {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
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

/// Create the workdir (and its `jack.toc`) when nothing matching was found.
fn create(toc: &Toc, opts: &Options) -> Result<Workdir, WorkdirError> {
    let base = &opts.workdir;
    let path = if opts.create_dirs {
        let id = discid::from_toc(toc).musicbrainz;
        base.join(format!("jack-{id}"))
    } else {
        base.clone()
    };
    std::fs::create_dir_all(&path).map_err(|source| WorkdirError::Io {
        path: path.clone(),
        source,
    })?;
    let toc_path = path.join(TOC_FILE);
    if !toc_path.exists() {
        std::fs::write(&toc_path, toc.to_cdrdao()).map_err(|source| WorkdirError::Io {
            path: toc_path,
            source,
        })?;
    }
    Ok(Workdir { path, created: true })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Options;
    use crate::toc::{Media, TrackType, Toc, TocEntry};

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
            },
        ];
        Toc {
            entries,
            end_pos: 5000,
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
            }],
            end_pos: 999,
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
}