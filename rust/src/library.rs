//! Library scan cache: a filesystem snapshot of the workdir for the Library
//! tab, stored as JSON in the XDG cache dir (`library-scan.json`), keyed by
//! workdir path (so multiple library roots can coexist). It is *derived,
//! recomputable* state — when missing, empty, or stale it is rescanned on
//! demand, so it is safe to wipe.
//!
//! The snapshot answers two questions per album dir (workdir-relative): which
//! files still exist (live vs. gone) and which images could be the cover. It
//! deliberately does **not** store absolute workdir paths, so the library is
//! movable.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// One album directory's snapshot: the workdir-relative paths of its files and
/// (the image subset of them) its cover candidates.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AlbumScan {
    /// Every file under the album dir, workdir-relative (e.g.
    /// `Front 242 - Headhunter/01.Title.flac`).
    pub files: Vec<String>,
    /// The image subset of `files` (cover candidates).
    pub images: Vec<String>,
}

/// A workdir's scan snapshot: when it was scanned + each album dir's files.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScanSnapshot {
    /// RFC3339 UTC timestamp of the scan (so the UI can show freshness).
    pub scanned_at: String,
    /// Album dir (workdir-relative) → its files/images. The top-level "." key
    /// holds files directly under the workdir root (a flat layout).
    pub albums: BTreeMap<String, AlbumScan>,
}

/// The on-disk cache: one JSON document whose top level is keyed by workdir
/// path, each value a [`ScanSnapshot`]. Sits beside the metadata + art caches
/// under `$XDG_CACHE_HOME/jack`.
#[derive(Debug, Clone)]
pub struct ScanCache {
    dir: PathBuf,
}

impl ScanCache {
    /// The cache under the XDG cache dir (`$XDG_CACHE_HOME/jack`, default
    /// `~/.cache/jack`) — the same base as the metadata + art caches.
    pub fn xdg() -> Self {
        let base = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
            .unwrap_or_else(|| PathBuf::from(".cache"));
        Self {
            dir: base.join("jack"),
        }
    }

    /// A cache under an explicit directory (for tests).
    pub fn with_dir(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn file(&self) -> PathBuf {
        self.dir.join("library-scan.json")
    }

    /// The snapshot for `workdir`, if cached (`None` when absent or corrupt).
    pub fn load(&self, workdir: &Path) -> Option<ScanSnapshot> {
        let data = std::fs::read_to_string(self.file()).ok()?;
        let all: BTreeMap<String, ScanSnapshot> = serde_json::from_str(&data).ok()?;
        all.get(&workdir.to_string_lossy().into_owned()).cloned()
    }

    /// Save `workdir`'s snapshot, merging into the top-level map (other
    /// workdirs' entries are preserved). Best-effort (write errors ignored).
    pub fn save(&self, workdir: &Path, snap: &ScanSnapshot) {
        let mut all = self.read_all();
        all.insert(workdir.to_string_lossy().into_owned(), snap.clone());
        self.write_all(&all);
    }

    /// Drop `workdir`'s entry (invalidate on rip, so the next load rescans).
    /// Best-effort.
    pub fn invalidate(&self, workdir: &Path) {
        let mut all = self.read_all();
        if all
            .remove(&workdir.to_string_lossy().into_owned())
            .is_some()
        {
            self.write_all(&all);
        }
    }

    /// The snapshot for `workdir`: the cached one when present (and not
    /// forced), otherwise scan + save. `force` rescans even when cached (the
    /// Refresh button); an empty/missing cache auto-scans.
    pub fn ensure(&self, workdir: &Path, force: bool) -> ScanSnapshot {
        if !force {
            if let Some(snap) = self.load(workdir) {
                if !snap.albums.is_empty() {
                    return snap;
                }
            }
        }
        let snap = scan_workdir(workdir);
        self.save(workdir, &snap);
        snap
    }

    fn read_all(&self) -> BTreeMap<String, ScanSnapshot> {
        std::fs::read_to_string(self.file())
            .ok()
            .and_then(|d| serde_json::from_str(&d).ok())
            .unwrap_or_default()
    }

    fn write_all(&self, all: &BTreeMap<String, ScanSnapshot>) {
        if let Some(parent) = self.file().parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(all) {
            let _ = std::fs::write(self.file(), json);
        }
    }
}

/// Scan a workdir: each top-level directory is an album (its files + images,
/// workdir-relative, recursed); files directly under the root group under the
/// "." key. Hidden entries are skipped.
pub fn scan_workdir(workdir: &Path) -> ScanSnapshot {
    let mut albums: BTreeMap<String, AlbumScan> = BTreeMap::new();
    let mut root = AlbumScan::default();
    if let Ok(entries) = std::fs::read_dir(workdir) {
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            if path.is_dir() {
                let mut scan = AlbumScan::default();
                collect_under(&path, workdir, &mut scan);
                albums.insert(name, scan);
            } else if path.is_file() {
                add_file(&mut root, &path, workdir);
            }
        }
    }
    albums.insert(".".to_string(), root);
    ScanSnapshot {
        scanned_at: now_rfc3339(),
        albums,
    }
}

/// Recursively collect a directory's files into `scan` (workdir-relative).
fn collect_under(dir: &Path, workdir: &Path, scan: &mut AlbumScan) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            if path.is_dir() {
                collect_under(&path, workdir, scan);
            } else if path.is_file() {
                add_file(scan, &path, workdir);
            }
        }
    }
}

/// Add one file to `scan`: its workdir-relative path goes into `files`, and
/// into `images` too when it is an image (cover candidate).
fn add_file(scan: &mut AlbumScan, path: &Path, workdir: &Path) {
    let rel = path
        .strip_prefix(workdir)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned();
    if is_image(&rel) {
        scan.images.push(rel.clone());
    }
    scan.files.push(rel);
}

/// Whether a path has a recognized image extension (cover candidates).
fn is_image(path: &str) -> bool {
    matches!(
        Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("jpg")
            | Some("jpeg")
            | Some("png")
            | Some("gif")
            | Some("webp")
            | Some("bmp")
            | Some("tif")
            | Some("tiff")
    )
}

/// The workdir-relative image paths under an album dir (cover candidates),
/// sorted. `dir` is `.`/empty for the workdir root itself.
pub fn album_images(snap: &ScanSnapshot, dir: &str) -> Vec<String> {
    let prefix = dir_prefix(dir);
    let mut v: Vec<String> = snap
        .albums
        .values()
        .flat_map(|a| a.images.iter())
        .filter(|f| f.starts_with(&prefix))
        .cloned()
        .collect();
    v.sort();
    v
}

/// Whether an album dir has at least one file (live vs. gone).
pub fn album_has_files(snap: &ScanSnapshot, dir: &str) -> bool {
    let prefix = dir_prefix(dir);
    snap.albums
        .values()
        .flat_map(|a| a.files.iter())
        .any(|f| f.starts_with(&prefix))
}

/// The path prefix an album dir's files start with (`dir`/empty → the root).
fn dir_prefix(dir: &str) -> String {
    if dir.is_empty() || dir == "." {
        String::new()
    } else {
        format!("{dir}/")
    }
}

/// Pick the cover image from an album's image list, per the agreed rules:
///
/// 1. exactly one image → it;
/// 2. more → prefer a `cover.*` stem (a user-placed main cover);
/// 3. still more → the MusicBrainz record carries no art, so prefer the
///    pipeline's main-art convention (`jack.caa.front.*`, the front art it
///    embeds); else the first sorted image.
///
/// `None` when there are no images (the UI shows a placeholder).
pub fn pick_cover(images: &[String]) -> Option<&str> {
    if images.is_empty() {
        return None;
    }
    // rule 1: exactly one
    if images.len() == 1 {
        return Some(&images[0]);
    }
    // rule 2: prefer cover.* (case-insensitive stem)
    let covers: Vec<&String> = images.iter().filter(|f| is_cover_stem(f)).collect();
    if !covers.is_empty() {
        let mut sorted = covers;
        sorted.sort();
        return Some(sorted[0]);
    }
    // rule 3: the pipeline's main-art convention (jack.caa.front.*)
    let main: Vec<&String> = images.iter().filter(|f| is_main_art(f)).collect();
    if !main.is_empty() {
        let mut sorted = main;
        sorted.sort();
        return Some(sorted[0]);
    }
    // else: first sorted
    let mut sorted: Vec<&String> = images.iter().collect();
    sorted.sort();
    Some(sorted[0])
}

/// Whether a path's file stem is `cover` (case-insensitive).
fn is_cover_stem(path: &str) -> bool {
    Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("cover"))
}

/// Whether a path is the pipeline's main/front art (`jack.caa.front.*`).
fn is_main_art(path: &str) -> bool {
    Path::new(path)
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.to_ascii_lowercase().starts_with("jack.caa.front."))
}

/// Current UTC time as an RFC3339 string (same format as the DB timestamps).
fn now_rfc3339() -> String {
    use time::format_description::well_known::Rfc3339;
    time::OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(entries: &[(&str, &[&str])]) -> ScanSnapshot {
        // entries: (album dir, bare filenames) — mirrors the real scan, where
        // files under an album dir are stored workdir-relative (`<dir>/<name>`)
        let mut albums = BTreeMap::new();
        for (dir, names) in entries {
            let prefix = if dir.is_empty() || *dir == "." {
                String::new()
            } else {
                format!("{dir}/")
            };
            let files: Vec<String> = names.iter().map(|s| format!("{prefix}{s}")).collect();
            let images: Vec<String> = files.iter().filter(|f| is_image(f)).cloned().collect();
            albums.insert(dir.to_string(), AlbumScan { files, images });
        }
        ScanSnapshot {
            scanned_at: now_rfc3339(),
            albums,
        }
    }

    #[test]
    fn scan_workdir_groups_albums_and_images() {
        let dir = std::env::temp_dir().join("jackrs-lib-scan");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("Album/sub")).unwrap();
        std::fs::write(dir.join("Album/01.t.flac"), b"x").unwrap();
        std::fs::write(dir.join("Album/cover.jpg"), b"x").unwrap();
        std::fs::write(dir.join("Album/sub/notes.txt"), b"x").unwrap();
        std::fs::write(dir.join("root.txt"), b"x").unwrap();

        let snap = scan_workdir(&dir);
        // the album dir is keyed by name, with recursed files
        let album = snap.albums.get("Album").unwrap();
        assert!(album.files.contains(&"Album/01.t.flac".to_string()));
        assert!(album.files.contains(&"Album/sub/notes.txt".to_string()));
        assert!(album.images.contains(&"Album/cover.jpg".to_string()));
        // top-level files group under "."
        assert!(
            snap.albums
                .get(".")
                .unwrap()
                .files
                .contains(&"root.txt".to_string())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_cache_round_trip_per_workdir() {
        let dir = std::env::temp_dir().join("jackrs-lib-cache");
        let _ = std::fs::remove_dir_all(&dir);
        let cache = ScanCache::with_dir(dir.clone());
        let w1 = Path::new("/lib/one");
        let w2 = Path::new("/lib/two");
        cache.save(w1, &snap(&[("A", &["cover.jpg"])]));
        cache.save(w2, &snap(&[("B", &["x.jpg"])]));
        // each workdir keeps its own snapshot
        assert!(cache.load(w1).unwrap().albums.contains_key("A"));
        assert!(cache.load(w2).unwrap().albums.contains_key("B"));
        // invalidate drops only that workdir's entry
        cache.invalidate(w1);
        assert!(cache.load(w1).is_none());
        assert!(cache.load(w2).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_autoscans_when_empty_and_honors_force() {
        let work = std::env::temp_dir().join("jackrs-lib-work");
        let cache_dir = std::env::temp_dir().join("jackrs-lib-cache2");
        let _ = std::fs::remove_dir_all(&work);
        let _ = std::fs::remove_dir_all(&cache_dir);
        std::fs::create_dir_all(work.join("Album")).unwrap();
        std::fs::write(work.join("Album/t.flac"), b"x").unwrap();
        let cache = ScanCache::with_dir(cache_dir.clone());
        // empty cache → ensure scans + saves
        let snap = cache.ensure(&work, false);
        assert!(snap.albums.contains_key("Album"));
        assert!(cache.load(&work).is_some(), "ensure persisted the snapshot");
        // a cached (non-empty) snapshot is returned without rescanning
        let again = cache.ensure(&work, false);
        assert_eq!(again.scanned_at, snap.scanned_at);
        // force rescans (a new timestamp)
        std::thread::sleep(std::time::Duration::from_millis(10));
        let forced = cache.ensure(&work, true);
        assert_ne!(forced.scanned_at, snap.scanned_at);
        let _ = std::fs::remove_dir_all(&work);
        let _ = std::fs::remove_dir_all(&cache_dir);
    }

    #[test]
    fn album_live_and_images_by_dir() {
        let snap = snap(&[(
            "Front 242 - Headhunter",
            &["01.flac", "cover.jpg", "back.png"],
        )]);
        assert!(album_has_files(&snap, "Front 242 - Headhunter"));
        assert!(!album_has_files(&snap, "Gone Album"));
        // images under the dir, sorted (the .flac is not a cover candidate)
        let imgs = album_images(&snap, "Front 242 - Headhunter");
        assert_eq!(
            imgs,
            vec![
                "Front 242 - Headhunter/back.png",
                "Front 242 - Headhunter/cover.jpg"
            ]
        );
    }

    #[test]
    fn pick_cover_follows_the_rules() {
        // rule 1: exactly one
        assert_eq!(pick_cover(&["only.jpg".into()]), Some("only.jpg"));
        // rule 2: prefer cover.* among many
        assert_eq!(
            pick_cover(&["a.jpg".into(), "cover.jpg".into(), "b.png".into()]),
            Some("cover.jpg")
        );
        // rule 3: no cover.* → the pipeline's main art (jack.caa.front.*)
        assert_eq!(
            pick_cover(&[
                "jack.itunes.x.jpg".into(),
                "jack.caa.front.large.jpg".into()
            ]),
            Some("jack.caa.front.large.jpg")
        );
        // else: first sorted
        assert_eq!(pick_cover(&["z.jpg".into(), "a.jpg".into()]), Some("a.jpg"));
        // no images → None (placeholder)
        assert_eq!(pick_cover(&[]), None);
    }
}
