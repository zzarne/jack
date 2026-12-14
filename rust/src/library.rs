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
        // The scan cache is Jack's mutable internal state: the update is
        // atomic (exclusive temp + rename), and failures are logged rather
        // than silently ignored (a lost snapshot degrades to a re-scan;
        // nothing user-facing is at stake).
        let file = self.file();
        if let Some(parent) = file.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                eprintln!(" *warning* library cache dir: {e}");
                return;
            }
        }
        let json = match serde_json::to_string_pretty(all) {
            Ok(j) => j,
            Err(e) => {
                eprintln!(" *warning* library cache serialize: {e}");
                return;
            }
        };
        let Some(parent) = file.parent() else { return };
        let temp = crate::fsafety::temp_path(parent, "library-scan");
        if let Err(e) = std::fs::write(&temp, json).and_then(|()| std::fs::rename(&temp, file)) {
            eprintln!(" *warning* library cache write: {e}");
            let _ = crate::fsafety::remove(&temp);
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

/// Whether an album dir has at least one file (live vs. gone). Scan files
/// are workdir-relative with the album-dir prefix, so a release row's dir
/// (even nested, e.g. `Front 242/Rhythm of Time`) matches directly — pass it
/// through [`rel_to_workdir`] first if the row stored an absolute path.
pub fn album_has_files(snap: &ScanSnapshot, dir: &str) -> bool {
    let prefix = dir_prefix(dir);
    snap.albums
        .values()
        .flat_map(|a| a.files.iter())
        .any(|f| f.starts_with(&prefix))
}

/// Relativize a release-row dir against the workdir: rows may store
/// absolute paths (the pipeline persists resolved paths) while the scan
/// snapshot is workdir-relative. Already-relative dirs pass through; an
/// absolute dir outside the workdir passes through unchanged.
pub fn rel_to_workdir(dir: &str, workdir: &Path) -> String {
    let p = Path::new(dir);
    if !p.is_absolute() {
        return dir.to_string();
    }
    let wd = workdir
        .canonicalize()
        .unwrap_or_else(|_| workdir.to_path_buf());
    p.strip_prefix(&wd)
        .map(|r| r.to_string_lossy().into_owned())
        .unwrap_or_else(|_| dir.to_string())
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

/// An album detected on disk but **not yet imported** (no `releases` row).
/// Derived best-effort from the album dir's jack* files, or — when those are
/// absent — from the track tags (grouped, so one dir can yield several).
/// `cover` is whether a cover image resolved (the UI serves it by `dir`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UntrackedAlbum {
    /// Album dir, workdir-relative.
    pub dir: String,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub year: Option<String>,
    pub genre: Option<String>,
    pub cover: bool,
}

/// Detect the untracked albums under one album dir. Best-effort:
///
/// 1. trust `jack.musicbrainz` when present — one album, metadata from the
///    form file (`result.releases[0]`, tolerating both the raw-MB and the
///    parsed-`MetadataResult` field shapes);
/// 2. else read the track tags (lofty) and **group by (artist, album)** — so
///    one dir can yield multiple albums. With no readable tags, the dir name
///    is the album.
///
/// Read-only (no DB writes); `files`/`images` are the dir's scanned entries.
pub fn detect_untracked(
    workdir: &Path,
    dir: &str,
    files: &[String],
    images: &[String],
) -> Vec<UntrackedAlbum> {
    let album_path = workdir.join(dir);
    let cover = pick_cover(images).is_some();
    // 1. trust jack.musicbrainz when it is present
    if let Ok(json) = std::fs::read_to_string(album_path.join("jack.musicbrainz")) {
        if let Some((artist, album, year, genre)) = form_file_metadata(&json) {
            return vec![UntrackedAlbum {
                dir: dir.to_string(),
                artist,
                album,
                year,
                genre,
                cover,
            }];
        }
    }
    // 2. else: read the track tags and group by (artist, album)
    let mut groups: Vec<(String, String, Option<String>, Option<String>)> = Vec::new();
    for rel in files.iter().filter(|f| is_audio(f)) {
        let (artist, album, year, genre) = read_track_tags(&album_path.join(rel));
        let artist = artist.unwrap_or_default();
        let album = album.unwrap_or_else(|| fallback_name(workdir, dir));
        match groups
            .iter_mut()
            .find(|(a, b, _, _)| *a == artist && *b == album)
        {
            Some(g) => {
                if g.2.is_none() {
                    g.2 = year;
                }
                if g.3.is_none() {
                    g.3 = genre;
                }
            }
            None => groups.push((artist, album, year, genre)),
        }
    }
    // no readable tags at all → the dir name is the album (best effort), but
    // only when the dir actually has audio — a dir of stray files (e.g. just
    // the DB) is not an album
    if groups.is_empty() && files.iter().any(|f| is_audio(f)) {
        groups.push((String::new(), fallback_name(workdir, dir), None, None));
    }
    groups
        .into_iter()
        .map(|(artist, album, year, genre)| UntrackedAlbum {
            dir: dir.to_string(),
            artist: if artist.is_empty() {
                None
            } else {
                Some(artist)
            },
            album: Some(album),
            year,
            genre,
            cover,
        })
        .collect()
}

/// The album name for a dir without readable tags: the dir name, or — for a
/// flat (`.`/empty) layout — the workdir's own name.
fn fallback_name(workdir: &Path, dir: &str) -> String {
    if dir == "." || dir.is_empty() {
        workdir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("Album")
            .to_string()
    } else {
        dir.to_string()
    }
}

/// A file is an audio track (tag-readable) when its extension is a common
/// audio container.
pub fn is_audio(path: &str) -> bool {
    matches!(
        Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("flac")
            | Some("mp3")
            | Some("ogg")
            | Some("oga")
            | Some("m4a")
            | Some("aac")
            | Some("wav")
            | Some("opus")
            | Some("wv")
            | Some("ape")
            | Some("mp4")
    )
}

/// Read (artist, album, year, genre) off one audio file's tags (lofty),
/// best-effort (`None`s when absent / unreadable).
fn read_track_tags(
    path: &Path,
) -> (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
) {
    use lofty::prelude::{ItemKey, TaggedFileExt};
    let tagged = match lofty::read_from_path(path) {
        Ok(t) => t,
        Err(_) => return (None, None, None, None),
    };
    let Some(tag) = tagged.primary_tag() else {
        return (None, None, None, None);
    };
    let text = |k: ItemKey| {
        tag.get_string(k)
            .map(str::to_string)
            .filter(|s| !s.is_empty())
    };
    (
        text(ItemKey::TrackArtist),
        text(ItemKey::AlbumTitle),
        text(ItemKey::RecordingDate),
        text(ItemKey::Genre),
    )
}

/// Extract (artist, album, year, genre) from a `jack.musicbrainz` form file.
/// Tolerates both shapes: the raw MusicBrainz release (`title`,
/// `artist-credit[].name`, `date` / `release-events[].date`, `genres`) and the
/// parsed `MetadataResult` (`album`, `artist`, `year`, `genre`).
fn form_file_metadata(
    json: &str,
) -> Option<(
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
)> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    // releases live under `result.releases` (form file) or top-level `releases`
    let releases = v
        .get("result")
        .and_then(|r| r.get("releases"))
        .or_else(|| v.get("releases"))
        .and_then(|r| r.as_array())?;
    let rel = releases.first()?;
    let album = text(rel, "title").or_else(|| text(rel, "album"));
    let artist = rel
        .get("artist-credit")
        .and_then(|ac| ac.as_array())
        .and_then(|c| c.first())
        .and_then(|c| text(c, "name"))
        .or_else(|| text(rel, "artist"));
    let year = text(rel, "date")
        .or_else(|| {
            rel.get("release-events")
                .and_then(|re| re.as_array())
                .and_then(|evs| evs.first())
                .and_then(|e| text(e, "date"))
        })
        .or_else(|| text(rel, "year"));
    let genre = text(rel, "genre")
        .or_else(|| first_genre_name(rel.get("genres")))
        .or_else(|| first_genre_name(rel.get("release-group").and_then(|rg| rg.get("genres"))));
    // need at least an album or artist to be a useful entry
    if album.is_none() && artist.is_none() {
        return None;
    }
    Some((artist, album, year, genre))
}

/// A non-empty string field, if present.
fn text(v: &serde_json::Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(|t| t.as_str())
        .map(str::to_string)
        .filter(|s| !s.is_empty())
}

/// The first genre `name` from an MB `genres` list (`[{name}]`), if any.
fn first_genre_name(v: Option<&serde_json::Value>) -> Option<String> {
    v?.as_array()?
        .first()?
        .get("name")?
        .as_str()
        .map(str::to_string)
}

/// The disc id for an album being imported: from its `jack.toc` when present
/// (the real MusicBrainz disc id), else a deterministic synthetic `local-<hash>`
/// from `dir+artist+album` (stable, so re-importing refreshes rather than
/// duplicates).
pub fn disc_id_for(workdir: &Path, dir: &str, artist: &str, album: &str) -> String {
    let toc_path = workdir.join(dir).join(crate::workdir::TOC_FILE);
    if let Ok(toc) = crate::toc::parse_cdrdao_toc(&toc_path) {
        return crate::discid::from_toc(&toc).musicbrainz;
    }
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(format!("{dir}\0{artist}\0{album}"));
    let digest = h.finalize();
    format!("local-{}", hex(&digest[..8]))
}

/// Lowercase hex of a byte slice.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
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
    #[test]
    fn album_has_files_nested_row_dir() {
        // a release row's dir nested inside a scanned album: scan files are
        // workdir-relative with the album prefix, so the direct prefix
        // matches the nested row dir too
        let mut snap = ScanSnapshot::default();
        snap.scanned_at = "t".into();
        snap.albums.insert(
            "Front 242".to_string(),
            AlbumScan {
                files: vec!["Front 242/Rhythm of Time/track_02.wav".to_string()],
                images: vec![],
            },
        );
        assert!(album_has_files(&snap, "Front 242/Rhythm of Time"));
        assert!(album_has_files(&snap, "Front 242"));
        assert!(!album_has_files(&snap, "Other Album"));
    }

    #[test]
    fn rel_to_workdir_strips_absolute_prefix() {
        let wd = std::env::current_dir().unwrap().canonicalize().unwrap();
        let abs = format!("{}/Front 242/Rhythm of Time", wd.display());
        assert_eq!(rel_to_workdir(&abs, &wd), "Front 242/Rhythm of Time");
        // already-relative dirs pass through; outside the workdir too
        assert_eq!(rel_to_workdir("Front 242", &wd), "Front 242");
        assert_eq!(rel_to_workdir("/other/place", &wd), "/other/place");
    }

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
        let dir = crate::fsafety::test_temp_dir("lib-scan");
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
        let dir = crate::fsafety::test_temp_dir("lib-cache");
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
        let work = crate::fsafety::test_temp_dir("lib-work");
        let cache_dir = crate::fsafety::test_temp_dir("lib-cache2");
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

    #[test]
    fn form_file_metadata_reads_both_shapes() {
        // Python-jack shape: result.releases[0] with raw-MB field names
        let raw = r#"{
            "query_id": "x",
            "result": {
                "releases": [{
                    "title": "Russian Roulette",
                    "date": "2002-05-21",
                    "artist-credit": [{"name": "Accept"}],
                    "genres": [],
                    "release-group": {"genres": [{"name": "Rock"}]}
                }]
            }
        }"#;
        let (artist, album, year, genre) = form_file_metadata(raw).unwrap();
        assert_eq!(artist.as_deref(), Some("Accept"));
        assert_eq!(album.as_deref(), Some("Russian Roulette"));
        assert_eq!(year.as_deref(), Some("2002-05-21"));
        assert_eq!(genre.as_deref(), Some("Rock"));

        // Rust shape: result.releases[0] with parsed field names
        let parsed = r#"{
            "result": {
                "releases": [{
                    "artist": "Front 242",
                    "album": "Headhunter 2000",
                    "year": "1999",
                    "genre": "Electronic"
                }]
            }
        }"#;
        let (artist, album, year, genre) = form_file_metadata(parsed).unwrap();
        assert_eq!(artist.as_deref(), Some("Front 242"));
        assert_eq!(album.as_deref(), Some("Headhunter 2000"));
        assert_eq!(year.as_deref(), Some("1999"));
        assert_eq!(genre.as_deref(), Some("Electronic"));

        // top-level releases (no `result` wrapper) also works
        let toplevel = r#"{"releases": [{"title": "T", "artist-credit": []}]}"#;
        let (artist, album, _, _) = form_file_metadata(toplevel).unwrap();
        assert_eq!(album.as_deref(), Some("T"));
        assert_eq!(artist, None);

        // garbage / empty → None
        assert!(form_file_metadata("not json").is_none());
        assert!(form_file_metadata("{}").is_none());
        assert!(form_file_metadata(r#"{"releases": []}"#).is_none());
    }

    #[test]
    fn detect_untracked_trusts_form_file_when_present() {
        let dir = crate::fsafety::test_temp_dir("lib-untracked-form");
        std::fs::create_dir_all(dir.join("Accept - 2002 - Russian Roulette")).unwrap();
        std::fs::write(
            dir.join("Accept - 2002 - Russian Roulette/jack.musicbrainz"),
            r#"{"result": {"releases": [{
                "title": "Russian Roulette",
                "date": "2002-05-21",
                "artist-credit": [{"name": "Accept"}]
            }]}}"#,
        )
        .unwrap();
        std::fs::write(dir.join("Accept - 2002 - Russian Roulette/front.jpg"), b"x").unwrap();
        std::fs::write(dir.join("Accept - 2002 - Russian Roulette/01.t.flac"), b"x").unwrap();

        let files = vec![
            "Accept - 2002 - Russian Roulette/01.t.flac".to_string(),
            "Accept - 2002 - Russian Roulette/front.jpg".to_string(),
        ];
        let images = vec!["Accept - 2002 - Russian Roulette/front.jpg".to_string()];
        let albums = detect_untracked(&dir, "Accept - 2002 - Russian Roulette", &files, &images);
        // one album from the form file (not one per track)
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].dir, "Accept - 2002 - Russian Roulette");
        assert_eq!(albums[0].artist.as_deref(), Some("Accept"));
        assert_eq!(albums[0].album.as_deref(), Some("Russian Roulette"));
        assert_eq!(albums[0].year.as_deref(), Some("2002-05-21"));
        assert!(albums[0].cover, "front.jpg resolves a cover");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detect_untracked_falls_back_to_dir_name_without_jack_files() {
        let dir = crate::fsafety::test_temp_dir("lib-untracked-tags");
        std::fs::create_dir_all(dir.join("Mystery Dir")).unwrap();
        // junk-byte audio files: tag reading fails, so the dir name is the album
        std::fs::write(dir.join("Mystery Dir/01.a.flac"), b"junk").unwrap();
        std::fs::write(dir.join("Mystery Dir/02.b.flac"), b"junk").unwrap();

        let files = vec![
            "Mystery Dir/01.a.flac".to_string(),
            "Mystery Dir/02.b.flac".to_string(),
        ];
        let albums = detect_untracked(&dir, "Mystery Dir", &files, &[]);
        assert_eq!(albums.len(), 1);
        assert_eq!(albums[0].dir, "Mystery Dir");
        assert_eq!(albums[0].artist, None);
        assert_eq!(albums[0].album.as_deref(), Some("Mystery Dir"));
        assert!(!albums[0].cover, "no images → placeholder");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disc_id_for_toc_or_synthetic() {
        let dir = crate::fsafety::test_temp_dir("lib-discid");

        // no jack.toc → deterministic synthetic local-<hash> id
        std::fs::create_dir_all(dir.join("No Toc Album")).unwrap();
        let a = disc_id_for(&dir, "No Toc Album", "Some Artist", "Some Album");
        let b = disc_id_for(&dir, "No Toc Album", "Some Artist", "Some Album");
        assert_eq!(a, b, "synthetic id is stable across calls");
        assert!(a.starts_with("local-"), "synthetic id: {a}");
        assert_ne!(
            a,
            disc_id_for(&dir, "No Toc Album", "Other Artist", "Some Album")
        );

        // with jack.toc → the real MusicBrainz disc id (not synthetic)
        std::fs::create_dir_all(dir.join("With Toc")).unwrap();
        std::fs::write(
            dir.join("With Toc/jack.toc"),
            r#"CD_DA

TRACK AUDIO
FILE "data.bin" 0 05:00:00
TRACK AUDIO
FILE "data.bin" 05:00:00 04:00:00
"#,
        )
        .unwrap();
        let id = disc_id_for(&dir, "With Toc", "A", "B");
        assert!(!id.starts_with("local-"), "toc-derived id: {id}");
        assert!(!id.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
