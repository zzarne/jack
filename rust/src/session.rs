//! Multi-rip session management for the web UI.
//!
//! A session owns the global config plus a list of rip *tabs* — one per disc.
//! Each tab carries its own TOC, transient options (seeded from the global
//! config when the tab is created), the matched release + cover art, and a
//! lifecycle state. Rips run **sequentially**: only one tab is active at a
//! time, so [`SessionManager::start`] gates on no other tab being active.
//!
//! The web UI drives a session: `+` adds a tab (reading the drive's TOC),
//! Start runs the tab's rip, `x` closes it (cancelling a current rip). The
//! terminal (non-serve) flow is unchanged — it runs a single rip directly
//! (see `main`).
//!
//! Lifecycle of one tab:
//!
//! ```text
//! Filling ──▶ Ready ──▶ Running ──▶ Finished
//!               │          │
//!               │          ▼ abort
//!               └── Ready (resume / re-rip)
//! ```
//!
//! - **Filling**: metadata + cover art are being filled (cache-first query);
//!   Start is disabled ("Preparing…").
//! - **Ready**: fill done; Start enabled.
//! - **Running**: the rip pipeline runs; the button shows Abort.
//! - **Finished / Failed**: the rip ended; Start re-rips. Abort stops a run
//!   and returns it to Ready, so a later Start resumes the incomplete tracks.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value};
use thiserror::Error;
use tokio::sync::{broadcast, mpsc};

use crate::albumart::{self, AlbumArt, FetchedArt};
use crate::config::{Options, RcEntry};
use crate::db::Db;
use crate::discid;
use crate::metadata::{self, MetadataResult};
use crate::pipeline::{Control, Pipeline, StatusSnapshot, build_track_statuses};
use crate::toc::{self, Toc};
use crate::todo;
use crate::workdir;

/// The editable ripping/encoding settings exposed by the web UI (rc keys).
/// The global tab edits the full set; the CD tab edits [`CD_EDITABLE`].
pub const EDITABLE: &[&str] = &[
    "device",
    "auto_read",
    "encoder_name",
    "targets",
    "vbr",
    "quality",
    "bitrate",
    "encoders",
    "ripper_mode",
    "paranoia",
    "read_ahead",
    "nice",
    "max_load",
    "keep_wavs",
    "only_dae",
    "otf",
    "create_dirs",
    "artifacts_with_tracks",
    "rename_fmt",
    "dir_template",
    "append_year",
    "rename_fmt_va",
    "various",
    "unusable_chars",
    "replacement_chars",
    "set_tag",
    "fetch_albumart",
    "embed_albumart",
    "discogs_token",
];

/// The rip-relevant subset of [`EDITABLE`] shown on a per-disc (CD) tab. The
/// rest (device, workdir search, terminal, …) stay global.
pub const CD_EDITABLE: &[&str] = &[
    "encoder_name",
    "targets",
    "keep_wavs",
    "vbr",
    "quality",
    "bitrate",
    "encoders",
    "create_dirs",
    "artifacts_with_tracks",
    "dir_template",
    "rename_fmt",
    "rename_fmt_va",
    "append_year",
    "various",
    "set_tag",
    "fetch_albumart",
    "embed_albumart",
    "discogs_token",
];

/// The lifecycle state of one rip (tab).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RipState {
    /// Preparing: metadata + art are being filled (Start disabled).
    Filling,
    /// Ready to start.
    Ready,
    /// Rip running.
    Running,
    /// Rip finished (Start re-rips).
    Finished,
    /// Rip failed (Start retries).
    Failed,
}

impl RipState {
    /// Whether this tab currently has an active rip (running).
    pub fn is_active(&self) -> bool {
        matches!(self, RipState::Running)
    }
}

/// Errors from session operations.
#[derive(Debug, Error)]
pub enum SessionError {
    #[error("cannot read the drive TOC: {0}")]
    Toc(String),
    #[error("a rip is already running — finish or close it before starting another")]
    Busy,
    #[error("this rip is still preparing (filling metadata/art) — wait for it to be ready")]
    Preparing,
    #[error("no tab for disc '{0}'")]
    UnknownDisc(String),
    #[error("provenance database error: {0}")]
    Db(String),
    #[error("locked by another Jack instance: {0}")]
    Locked(String),
    #[error("invalid artifact path: {0}")]
    Path(String),
}

/// Errors from settings edits.
#[derive(Debug)]
pub enum SettingsError {
    /// A key/value was invalid (one message per bad edit).
    Invalid(Vec<String>),
    /// The disc tab was not found.
    UnknownDisc(String),
    /// The rc file could not be written (global edits only).
    Rc(String),
}

/// One rip = one web-UI tab.
#[derive(Debug)]
pub struct RipTab {
    /// MusicBrainz disc id (the dedup key).
    pub disc_id: String,
    /// The disc's TOC (read from the drive when the tab was added).
    pub toc: Toc,
    /// Transient options, seeded from the global config at creation; edits
    /// here do not touch the rc.
    pub opts: Mutex<Options>,
    /// The metadata query result (filled during the fill stage); drives the
    /// album-dir naming, the tags, and the alongside-the-tracks form file.
    pub query_result: Mutex<Option<MetadataResult>>,
    /// Fetched cover-art files (filled during the fill stage); saved
    /// alongside the tracks with the `artifacts_with_tracks` layout.
    pub art_files: Mutex<Vec<FetchedArt>>,
    /// Shared cover-art state: seeded during fill, embedded by the pipeline,
    /// and served at `GET /cover?disc=`. Shared with the pipeline so a
    /// runtime art refresh updates what is served.
    pub art: Arc<Mutex<Option<AlbumArt>>>,
    /// Lifecycle state.
    pub state: Mutex<RipState>,
    /// Status stream (the pipeline emits snapshots; the web subscribes per
    /// tab). Created with the tab so the SSE endpoint always has a sender to
    /// subscribe to (silent until the rip runs).
    pub status_tx: broadcast::Sender<StatusSnapshot>,
    /// The latest snapshot (so `/api/status?disc=` answers clients connecting
    /// mid-run or after completion), kept current by a tracker task.
    pub latest: Arc<Mutex<Option<StatusSnapshot>>>,
    /// Control channel for the running rip (created at start; `None` before).
    pub control_tx: Mutex<Option<mpsc::UnboundedSender<Control>>>,
    /// The tab's background task (fill or rip), for cancellation on close.
    pub handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl RipTab {
    fn new(toc: Toc, global: Options) -> Self {
        let (status_tx, _) = broadcast::channel(64);
        let disc_id = discid::from_toc(&toc).musicbrainz;
        Self {
            disc_id,
            toc,
            // seeded from the global config at creation (transient thereafter)
            opts: Mutex::new(global),
            query_result: Mutex::new(None),
            art_files: Mutex::new(Vec::new()),
            art: Arc::new(Mutex::new(None)),
            state: Mutex::new(RipState::Filling),
            status_tx,
            latest: Arc::new(Mutex::new(None)),
            control_tx: Mutex::new(None),
            handle: Mutex::new(None),
        }
    }

    /// The matched release, if the fill stage found one.
    pub fn release(&self) -> Option<crate::metadata::Release> {
        self.query_result
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|r| r.releases.first().cloned())
    }

    /// A short label for the tab bar (album — artist, or the disc id).
    pub fn label(&self) -> String {
        match self.release() {
            Some(r) if !r.album.is_empty() => {
                if r.artist.is_empty() {
                    r.album
                } else {
                    format!("{} — {}", r.album, r.artist)
                }
            }
            _ => self.disc_id.clone(),
        }
    }
}

/// A tab as rendered in the web UI's tab bar.
#[derive(serde::Serialize)]
pub struct TabInfo {
    pub disc_id: String,
    pub state: RipState,
    pub label: String,
    pub track_count: usize,
}

/// Owns the global config and the rip tabs; the web UI drives it.
pub struct SessionManager {
    global: Mutex<Options>,
    rc_path: PathBuf,
    tabs: Mutex<Vec<Arc<RipTab>>>,
    /// Provenance database (shared by every tab's rip).
    db: Arc<Db>,
    /// Cached drive state (the uevent watcher's probes refresh it;
    /// `GET /api/drive` reads it — cheap, never touches the drive).
    drive: Mutex<crate::drive::DriveState>,
}

/// Outcome of a Start request: the rip spawned, or a stale-tab disc
/// guard confirmation the page resolves (switch/add + start) first.
#[derive(Debug)]
pub enum StartOutcome {
    Started(Arc<RipTab>),
    Confirm(serde_json::Value),
}

impl SessionManager {
    /// A new session: `global` is the default config (seeded into every tab at
    /// creation), `rc_path` is the user rc that global edits persist to, and
    /// `db` is the provenance database each tab's rip records artifacts to.
    pub fn new(global: Options, rc_path: PathBuf, db: Arc<Db>) -> Self {
        Self {
            global: Mutex::new(global),
            rc_path,
            tabs: Mutex::new(Vec::new()),
            db,
            drive: Mutex::new(crate::drive::DriveState::default()),
        }
    }

    /// The cached drive state (cheap read — never touches the drive).
    pub fn drive(&self) -> crate::drive::DriveState {
        self.drive.lock().unwrap().clone()
    }

    /// Replace the cached drive state (the watcher's probe results).
    pub fn set_drive(&self, state: crate::drive::DriveState) {
        *self.drive.lock().unwrap() = state;
    }

    /// The drive source for probes: the configured device, TOC effort and
    /// the auto_read flag. The watcher re-reads these per probe, so
    /// settings edits take effect without a restart.
    pub fn drive_source(&self) -> (String, crate::config::TocEffort, bool) {
        let opts = self.global.lock().unwrap();
        (opts.device.clone(), opts.toc_effort.clone(), opts.auto_read)
    }

    /// Whether any tab has an active rip (the watcher defers its probes;
    /// the drive button offers Stop).
    pub fn any_running(&self) -> bool {
        self.running_disc().is_some()
    }

    /// The disc id of the running tab (the global Stop target), if any.
    pub fn running_disc(&self) -> Option<String> {
        self.tabs
            .lock()
            .unwrap()
            .iter()
            .find(|t| t.state.lock().unwrap().is_active())
            .map(|t| t.disc_id.clone())
    }

    /// The provenance database shared by every tab's rip (read access for
    /// callers outside the crate, e.g. the web layer seeding artifacts).
    pub fn db(&self) -> &Arc<Db> {
        &self.db
    }

    /// The configured workdir (the library root the Library scans).
    pub fn workdir(&self) -> PathBuf {
        self.global.lock().unwrap().workdir.clone()
    }

    /// Resolve a stored artifact path against the workdir root. Artifact paths
    /// are recorded workdir-relative (so the library is movable); filesystem
    /// operations resolve them here. An already-absolute path (a legacy row) is
    /// returned as-is.
    fn resolve_artifact_path(&self, path: &str) -> PathBuf {
        let p = PathBuf::from(path);
        if p.is_absolute() {
            p
        } else {
            self.workdir().join(p)
        }
    }

    /// Resolve a stored artifact path for **serving** over HTTP through the
    /// authorized-root policy: resolve it against the workdir, enforce
    /// containment (reject `..`/symlink escapes — DB records are not trusted
    /// path authorities), and require a regular file. A legacy/absolute record
    /// that escapes the workdir is rejected rather than served.
    pub fn resolve_serving_path(&self, path: &str) -> Result<PathBuf, SessionError> {
        let resolved = self.resolve_artifact_path(path);
        crate::fsafety::assert_contained(&self.workdir(), &resolved)
            .map_err(|e| SessionError::Path(e.to_string()))?;
        crate::fsafety::check_regular_file(&resolved)
            .map_err(|e| SessionError::Path(e.to_string()))?;
        Ok(resolved)
    }

    /// Add a tab for the disc in `toc`. Dedups by disc id: if a tab for this
    /// disc already exists, returns it (the UI selects it); otherwise creates
    /// one (seeded from the global config) and kicks off the fill stage.
    pub fn add_tab(&self, toc: Toc) -> Result<Arc<RipTab>, SessionError> {
        let disc_id = discid::from_toc(&toc).musicbrainz;
        let mut tabs = self.tabs.lock().unwrap();
        if let Some(tab) = tabs.iter().find(|t| t.disc_id == disc_id) {
            return Ok(tab.clone()); // dedup: select the existing tab
        }
        let global = self.global.lock().unwrap().clone();
        let tab = Arc::new(RipTab::new(toc, global));
        // seed the selection from the DB when the tracks setting didn't
        // override it (default None = all selected): mirror the disc's stored
        // `selected` state so reopening a tab restores the user's last choice.
        // An explicit tracks setting (--tracks / rc) wins and is left alone.
        if tab.opts.lock().unwrap().tracks.is_none() {
            if let Ok(selection) = self.db.track_selection(&disc_id) {
                let deselected: Vec<u32> = selection
                    .into_iter()
                    .filter(|(_, selected)| !selected)
                    .map(|(n, _)| n)
                    .collect();
                if !deselected.is_empty() {
                    let audio: Vec<u32> = tab
                        .toc
                        .entries
                        .iter()
                        .filter(|e| e.is_ripped())
                        .map(|e| e.number)
                        .collect();
                    let selected_tracks: Vec<u32> = audio
                        .into_iter()
                        .filter(|n| !deselected.contains(n))
                        .collect();
                    if !selected_tracks.is_empty() {
                        tab.opts.lock().unwrap().tracks =
                            Some(todo::tracks_to_spec(&selected_tracks));
                    }
                }
            }
        }
        tabs.push(tab.clone());
        drop(tabs);
        // keep the latest snapshot fresh for /api/status (independent of any
        // SSE client); the task ends when the tab is closed (status_tx drops)
        let mut rx = tab.status_tx.subscribe();
        let latest = tab.latest.clone();
        tokio::spawn(async move {
            while let Ok(snap) = rx.recv().await {
                *latest.lock().unwrap() = Some(snap);
            }
        });
        // the fill stage (metadata + art) runs in the background; its handle
        // is stored so close() can cancel it
        let fill = tokio::spawn(Self::fill(tab.clone(), self.db().clone()));
        *tab.handle.lock().unwrap() = Some(fill);
        Ok(tab)
    }

    /// Add a tab from the drive (the `+` button): a new tab always reads the
    /// disc from a cdrom, ignoring `from_tocfile` / `from_image` — it is a
    /// device-based rip. The cdrom is `device_override` when given (e.g. the
    /// `+` request names a different drive), otherwise the configured
    /// `device`. If the drive cannot be read (headless / test setups), fall
    /// back to the configured `from_tocfile`.
    pub async fn add_new_tab(
        &self,
        device_override: Option<String>,
    ) -> Result<Arc<RipTab>, SessionError> {
        let (from_tocfile, device, toc_effort) = {
            let opts = self.global.lock().unwrap();
            (
                opts.from_tocfile.clone(),
                device_override.unwrap_or_else(|| opts.device.clone()),
                opts.toc_effort.clone(),
            )
        };
        // validate the (possibly web-supplied) device before it reaches argv /
        // the drive (argument-injection defense)
        crate::config::validate_device(&device).map_err(SessionError::Toc)?;
        // read the disc from the drive; fall back to the toc file when there
        // is no drive to query (headless / test setups)
        let device_toc =
            tokio::task::spawn_blocking(move || toc::read_device_toc(&device, toc_effort))
                .await
                .map_err(|e| SessionError::Toc(e.to_string()))?;
        let toc = match device_toc {
            Ok(t) => t,
            Err(_) => match from_tocfile {
                Some(path) => tokio::task::spawn_blocking(move || toc::parse_cdrdao_toc(&path))
                    .await
                    .map_err(|e| SessionError::Toc(e.to_string()))?
                    .map_err(|e| SessionError::Toc(e.to_string()))?,
                None => {
                    return Err(SessionError::Toc(
                        "could not read the drive's TOC and no from_tocfile is set".to_string(),
                    ));
                }
            },
        };
        let tab = self.add_tab(toc)?;
        // a + tab rips from the drive (device mode), not from an image/toc file
        {
            let mut opts = tab.opts.lock().unwrap();
            opts.from_image = None;
            opts.from_tocfile = None;
        }
        Ok(tab)
    }

    /// Open a rip tab for `disc_id` (from the Library). Selects the existing
    /// tab when it is already open; otherwise reopens the disc from its stored
    /// `jack.toc` (found under the workdir). With no stored TOC, falls back to
    /// reading the drive (the `+` button's source), so a click always yields a
    /// tab.
    pub async fn open_disc(&self, disc_id: &str) -> Result<Arc<RipTab>, SessionError> {
        if let Ok(tab) = self.find(disc_id) {
            return Ok(tab);
        }
        let (root, scan_dirs) = {
            let opts = self.global.lock().unwrap();
            (opts.workdir.clone(), opts.scan_dirs)
        };
        let disc = disc_id.to_string();
        let found = tokio::task::spawn_blocking(move || {
            workdir::find_dir_for_disc(&root, &disc, scan_dirs.max(2))
        })
        .await
        .map_err(|e| SessionError::Toc(e.to_string()))?;
        match found {
            Some(dir) => {
                let toc_dir = dir.clone();
                let toc = tokio::task::spawn_blocking(move || {
                    toc::parse_cdrdao_toc(&toc_dir.join(workdir::TOC_FILE))
                })
                .await
                .map_err(|e| SessionError::Toc(e.to_string()))?
                .map_err(|e| SessionError::Toc(e.to_string()))?;
                let tab = self.add_tab(toc)?;
                // seed artifacts from the album dir's existing audio files so
                // the play/delete controls work for an album that wasn't ripped
                // in this session (e.g. one imported from the library)
                self.seed_existing_artifacts(&tab, &dir);
                Ok(tab)
            }
            None => self.add_new_tab(None).await,
        }
    }

    /// Discover an album dir's existing audio files and record them as
    /// artifacts (idempotent upserts), so the play/delete controls work for an
    /// album that wasn't ripped in this session (e.g. one imported from the
    /// library). Each audio file maps to a TOC track in sorted order (the
    /// pipeline names files `NN.Title`, so sorted == track order): a `wav` is
    /// the DAE artifact, anything else the encoded (ENC) artifact. Paths are
    /// workdir-relative, matching the rest of the provenance DB.
    fn seed_existing_artifacts(&self, tab: &Arc<RipTab>, dir: &std::path::Path) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut audio: Vec<std::path::PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && crate::library::is_audio(&p.to_string_lossy()))
            .collect();
        audio.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
        let tracks: Vec<u32> = tab
            .toc
            .entries
            .iter()
            .filter(|e| e.is_ripped())
            .map(|e| e.number)
            .collect();
        let workdir = self.global.lock().unwrap().workdir.clone();
        for (file, track) in audio.into_iter().zip(tracks) {
            let ext = file
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_string();
            let is_wav = ext.eq_ignore_ascii_case("wav");
            let rel = file
                .strip_prefix(&workdir)
                .unwrap_or(&file)
                .to_string_lossy()
                .into_owned();
            // Record with a real checksum when computable: the checksum is
            // the identity gate for later replacement/deletion, so an
            // imported artifact without one could never be identity-verified
            // (a computation failure is logged — the import still proceeds,
            // and destructive ops fail closed or backfill on a None
            // checksum).
            let checksum = match crate::db::sha256_file(&file) {
                Ok(h) => Some(h),
                Err(e) => {
                    eprintln!(" *warning* checksum unavailable for imported '{rel}': {e}");
                    None
                }
            };
            if let Err(e) = self.db.record_artifact(&crate::db::ArtifactRecord {
                disc_id: tab.disc_id.clone(),
                track_number: track,
                // wav → the DAE artifact; anything else → the encoded artifact
                artifact: if is_wav { "wav".into() } else { ext.clone() },
                path: rel,
                checksum,
                encoder: if is_wav { None } else { Some(ext) },
                settings: None,
                selected: Some(true),
                parent_path: None,
            }) {
                eprintln!(" *warning* provenance db (import): {e}");
            }
        }
    }

    /// Wait until the tab's fill stage is done (its state leaves `Filling`), so
    /// the rip can be started. Used by `--start-now` (auto-start the first
    /// rip); the fill stage always completes (best-effort), so this terminates.
    pub async fn wait_filled(&self, disc_id: &str) -> Result<(), SessionError> {
        let tab = self.find(disc_id)?;
        loop {
            let state = *tab.state.lock().unwrap();
            if state != RipState::Filling {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }

    /// Start the rip for `disc_id`. Gates on one active rip at a time: the tab
    /// must be startable (Ready/Finished/Failed) and no other tab may be
    /// running. Sets the tab Running and spawns the rip task.
    /// Start with the stale-tab disc guard: the drive may hold a different
    /// disc than the tab's TOC (swapped between + and Start), which would
    /// mis-rip at the old offsets. Device-mode tabs only; image-mode tabs
    /// and an unreadable drive (empty tray) skip the check.
    pub fn start_checked(&self, disc_id: &str) -> Result<StartOutcome, SessionError> {
        let tab = self.find(disc_id)?;
        if let Some(confirm) = self.disc_guard(&tab)? {
            return Ok(StartOutcome::Confirm(confirm));
        }
        Ok(StartOutcome::Started(self.start(disc_id)?))
    }

    /// Disc identity for the guard: layout only (track numbers, starts,
    /// lengths, pregaps, leadout). `to_cdrdao` round-trips a Cd TOC through
    /// `jack.toc` as image mode (`media`/`image_name` flip), so raw
    /// `PartialEq` would miss matches between drive reads and stored TOCs.
    fn toc_layout_eq(a: &Toc, b: &Toc) -> bool {
        a.end_pos == b.end_pos
            && a.entries.len() == b.entries.len()
            && a.entries.iter().zip(b.entries.iter()).all(|(x, y)| {
                x.number == y.number
                    && x.start == y.start
                    && x.length == y.length
                    && x.pregap == y.pregap
            })
    }

    /// The guard's confirm payload when the drive disc ≠ this tab's TOC:
    /// another open tab holds it (`known`), a DB release's `jack.toc` matches
    /// (`db`), or nothing does (`unknown`). `None` when the disc matches.
    fn disc_guard(&self, tab: &Arc<RipTab>) -> Result<Option<serde_json::Value>, SessionError> {
        let opts = tab.opts.lock().unwrap().clone();
        if opts.from_image.is_some() || opts.from_tocfile.is_some() {
            return Ok(None);
        }
        let drive = match toc::read_device_toc(&opts.device, opts.toc_effort.clone()) {
            Ok(t) => t,
            Err(_) => return Ok(None),
        };
        if Self::toc_layout_eq(&drive, &tab.toc) {
            return Ok(None);
        }
        {
            let tabs = self.tabs.lock().unwrap();
            if let Some(other) = tabs
                .iter()
                .find(|t| !Arc::ptr_eq(t, &tab) && Self::toc_layout_eq(&drive, &t.toc))
            {
                return Ok(Some(serde_json::json!({
                    "kind": "known",
                    "disc_id": other.disc_id,
                    "label": other.label(),
                })));
            }
        }
        for r in self.db().all_releases().unwrap_or_default() {
            let path = std::path::Path::new(&r.record.dir).join(crate::workdir::TOC_FILE);
            if toc::parse_cdrdao_toc(&path)
                .map(|t| Self::toc_layout_eq(&t, &drive))
                .unwrap_or(false)
            {
                return Ok(Some(serde_json::json!({
                    "kind": "db",
                    "disc_id": r.record.disc_id,
                    "artist": r.record.artist,
                    "album": r.record.album,
                    "last_changed": r.last_changed,
                })));
            }
        }
        Ok(Some(serde_json::json!({
            "kind": "unknown",
            "disc_id": discid::from_toc(&drive).musicbrainz,
            "detail": format!("{} tracks, leadout {}", drive.entries.len(), drive.end_pos),
        })))
    }

    pub fn start(&self, disc_id: &str) -> Result<Arc<RipTab>, SessionError> {
        let tab = self.find(disc_id)?;
        {
            let s = *tab.state.lock().unwrap();
            match s {
                RipState::Running => return Err(SessionError::Busy),
                RipState::Filling => return Err(SessionError::Preparing),
                RipState::Ready | RipState::Finished | RipState::Failed => {}
            }
        }
        // one active rip at a time (sequential): no other tab may be active
        {
            let tabs = self.tabs.lock().unwrap();
            if tabs
                .iter()
                .any(|t| !Arc::ptr_eq(t, &tab) && t.state.lock().unwrap().is_active())
            {
                return Err(SessionError::Busy);
            }
        }
        // a fresh control channel per rip (the old one, if any, is replaced so
        // the previous rip's control handler winds down)
        let (control_tx, control_rx) = mpsc::unbounded_channel::<Control>();
        *tab.control_tx.lock().unwrap() = Some(control_tx);
        // clone what the rip task needs; the tab keeps its own copies for
        // display / re-rip. A re-rip (from Finished/Failed) *resumes* by
        // default: completed tracks are kept, incomplete ones are re-ripped
        // (no implicit overwrite — the user can still set `overwrite`
        // explicitly in the rc file or via the settings API).
        let toc = tab.toc.clone();
        let opts = tab.opts.lock().unwrap().clone();
        let query_result = tab.query_result.lock().unwrap().clone();
        let art_files = tab.art_files.lock().unwrap().clone();
        let art = tab.art.clone();
        let status_tx = tab.status_tx.clone();
        // interprocess locks (WK): the namespace lock (workdir root) and the
        // drive lock (device-named, also workdir root) are acquired here and
        // *moved into the rip task* — held until the workers and cleanup
        // finish, so a close-then-start or retry never races a previous run's
        // locks. Contention → Locked (another Jack instance works in this
        // namespace or on this drive). The lock files are created without
        // truncation and never unlinked (see the `lock` module).
        if let Err(e) = std::fs::create_dir_all(&opts.workdir) {
            return Err(SessionError::Locked(format!(
                "cannot create workdir '{}': {e}",
                opts.workdir.display()
            )));
        }
        let ns_lock =
            crate::lock::FileLock::try_lock(&opts.workdir.join(crate::lock::NAMESPACE_LOCK))
                .map_err(|e| {
                    SessionError::Locked(format!(
                        "namespace lock '{}': {e}",
                        crate::lock::NAMESPACE_LOCK
                    ))
                })?
                .ok_or_else(|| {
                    SessionError::Locked(
                        "another Jack instance holds this workdir's namespace lock".to_string(),
                    )
                })?;
        let drive_lock = crate::lock::FileLock::try_lock(
            &opts
                .workdir
                .join(crate::lock::drive_lock_name(&opts.device)),
        )
        .map_err(|e| SessionError::Locked(format!("drive lock '{}': {e}", opts.device)))?
        .ok_or_else(|| {
            SessionError::Locked(format!(
                "another Jack instance is ripping '{}' (drive lock)",
                opts.device
            ))
        })?;
        // mark Running synchronously so the UI sees it immediately
        *tab.state.lock().unwrap() = RipState::Running;
        let tab_for_task = tab.clone();
        let db = self.db.clone();
        let handle = tokio::spawn(async move {
            run_rip(
                tab_for_task,
                toc,
                opts,
                query_result,
                art_files,
                art,
                status_tx,
                control_rx,
                db,
                ns_lock,
                drive_lock,
            )
            .await;
        });
        *tab.handle.lock().unwrap() = Some(handle);
        Ok(tab)
    }

    /// Close the tab for `disc_id`, gracefully winding down any in-flight
    /// fill/rip task. Returns only once the task has finished, so the
    /// interprocess locks (namespace + drive) are released before the next
    /// start — a close-then-start retry never races the previous run.
    pub async fn close(&self, disc_id: &str) -> Result<(), SessionError> {
        // signal the task through its control channel, then await it — with
        // no lock guards held across the await (the future must stay Send for
        // the web handlers). A filling tab has no control channel; the fill
        // stage always completes on its own.
        let (tx, handle) = {
            let mut tabs = self.tabs.lock().unwrap();
            let pos = tabs
                .iter()
                .position(|t| t.disc_id == disc_id)
                .ok_or_else(|| SessionError::UnknownDisc(disc_id.to_string()))?;
            let tab = tabs.remove(pos);
            drop(tabs);
            // take both the control channel and the task handle from the
            // removed tab (the handle must be taken *before* any await so the
            // task — and its locks — are joined before close() returns)
            (
                tab.control_tx.lock().unwrap().clone(),
                tab.handle.lock().unwrap().take(),
            )
        };
        if let Some(tx) = tx {
            // the send only fails if the task already ended (receiver gone),
            // which is exactly the state we want — not an error
            let _ = tx.send(Control::Abort);
        }
        // await the task handle so the locks are released before close()
        // returns. Join errors (e.g. a panicked task) are logged, never
        // swallowed: the tab is gone either way, but the reason must not be.
        if let Some(handle) = handle {
            if let Err(e) = handle.await {
                eprintln!(" *warning* rip task join on close: {e}");
            }
        }
        Ok(())
    }

    /// Send a control command to the running rip for `disc_id`.
    pub fn control(&self, disc_id: &str, cmd: Control) -> Result<(), SessionError> {
        let tab = self.find(disc_id)?;
        let guard = tab.control_tx.lock().unwrap();
        match guard.as_ref() {
            Some(tx) => tx
                .send(cmd)
                .map_err(|_| SessionError::UnknownDisc(disc_id.to_string())),
            None => Err(SessionError::UnknownDisc(format!(
                "{disc_id} (no active rip to control)"
            ))),
        }
    }

    /// Toggle a track's selection (the web UI checkbox). Rewrites the tab's
    /// `tracks` spec (the selection source of truth — the `tracks` rc/CLI
    /// setting seeds it), records the choice to the provenance DB, and
    /// refreshes the live snapshot so the checkbox state sticks. Selection is
    /// per-tab (transient); only selected tracks are processed.
    pub fn select_track(
        &self,
        disc_id: &str,
        track: u32,
        selected: bool,
    ) -> Result<(), SessionError> {
        let tab = self.find(disc_id)?;
        // the audio tracks (the toggleable set)
        let audio: Vec<u32> = tab
            .toc
            .entries
            .iter()
            .filter(|e| e.is_ripped())
            .map(|e| e.number)
            .collect();
        let last = audio.last().copied().unwrap_or(0);
        // 1. rewrite the `tracks` spec: parse the current selection, toggle,
        //    re-serialize (an absent/bad spec means "all selected")
        let new_spec = {
            let opts = tab.opts.lock().unwrap();
            let mut set: Vec<u32> = match opts.tracks.as_deref() {
                Some(spec) => todo::parse_track_spec(spec, last)
                    .map(|v| v.into_iter().filter(|n| audio.contains(n)).collect())
                    .unwrap_or_else(|_| audio.clone()),
                None => audio.clone(),
            };
            if selected {
                if !set.contains(&track) {
                    set.push(track);
                }
            } else {
                set.retain(|&n| n != track);
            }
            set.retain(|n| audio.contains(n));
            set.sort_unstable();
            todo::tracks_to_spec(&set)
        };
        {
            let mut opts = tab.opts.lock().unwrap();
            opts.tracks = Some(new_spec);
        }
        // 2. record the choice to the provenance DB (existing artifact rows;
        //    a no-op before the track has artifacts)
        let _ = self.db.set_selected(disc_id, track, selected);
        // 3. refresh the live snapshot so the checkbox state persists
        let running = tab.control_tx.lock().unwrap().is_some();
        if running {
            // a rip is running: steer the pipeline's shared snapshot via control
            if let Some(tx) = tab.control_tx.lock().unwrap().as_ref() {
                let _ = tx.send(Control::Select { track, selected });
            }
        } else if let Some(mut snap) = tab.latest.lock().unwrap().clone() {
            // idle: update the latest snapshot + emit (the tracker task keeps
            // `latest` fresh for /api/status and the SSE stream)
            if let Some(t) = snap.tracks.iter_mut().find(|t| t.number == track) {
                t.selected = selected;
            }
            let _ = tab.status_tx.send(snap);
        }
        Ok(())
    }

    /// The provenance timeline for one track of a disc: its artifact rows
    /// (DAE wav → encoded artifact, …) in chronological order. Validates the
    /// disc exists, then reads the provenance DB; a track with no artifact
    /// rows yet (not ripped) yields an empty list rather than an error.
    pub fn track_details(
        &self,
        disc_id: &str,
        track: u32,
    ) -> Result<Vec<crate::db::ArtifactRow>, SessionError> {
        let _tab = self.find(disc_id)?;
        self.db
            .track_artifacts(disc_id, track)
            .map_err(|e| SessionError::Db(e.to_string()))
    }

    /// The path of the track's playable audio artifact — the latest non-deleted
    /// encoded file (e.g. flac), falling back to the WAV when nothing is encoded
    /// yet. `None` when the track has no live artifact. The caller serves the
    /// file (and 404s when it is missing on disk).
    pub fn track_audio_path(
        &self,
        disc_id: &str,
        track: u32,
    ) -> Result<Option<PathBuf>, SessionError> {
        let _tab = self.find(disc_id)?;
        let rows = self
            .db
            .track_artifacts(disc_id, track)
            .map_err(|e| SessionError::Db(e.to_string()))?;
        let live: Vec<&crate::db::ArtifactRow> = rows.iter().filter(|r| !r.deleted).collect();
        // prefer the latest encoded artifact, falling back to the wav; a record
        // that doesn't resolve (stale/missing, e.g. an enc row from a dead
        // workdir) is skipped so a dead enc record can't hide a playable wav
        let pick = live
            .iter()
            .rev()
            .filter(|r| r.artifact != "wav")
            .chain(live.iter().rev().filter(|r| r.artifact == "wav"))
            .find_map(|r| self.resolve_serving_path(&r.path).ok());
        Ok(pick)
    }

    /// Delete one of a track's artifacts: remove the file from disk and mark it
    /// deleted in the provenance DB. `kind` is `"dae"` (the WAV) or `"enc"` (the
    /// encoded file). A no-op when the track has no live artifact of that kind.
    pub fn delete_artifact(
        &self,
        disc_id: &str,
        track: u32,
        kind: &str,
    ) -> Result<(), SessionError> {
        let _tab = self.find(disc_id)?;
        let rows = self
            .db
            .track_artifacts(disc_id, track)
            .map_err(|e| SessionError::Db(e.to_string()))?;
        // the latest live artifact of the requested kind
        let want_wav = kind == "dae";
        let pick = rows.iter().rev().filter(|r| !r.deleted).find(|r| {
            if want_wav {
                r.artifact == "wav"
            } else {
                r.artifact != "wav"
            }
        });
        if let Some(r) = pick {
            // The stored path is workdir-relative, so resolve it against the
            // root. Verify artifact identity and containment *before* the
            // database-driven delete: a stale entry pointing at a replaced
            // file must not delete that replacement, and a path that escapes
            // the workdir must not reach outside it.
            let file = self.resolve_artifact_path(&r.path);
            let root = self.workdir();
            let contained = crate::fsafety::assert_contained(&root, &file).is_ok();
            // Regular-file policy: only a regular file is deleted (a symlink
            // or directory at the artifact path is refused — identity cannot
            // be verified through it).
            let regular = crate::fsafety::check_regular_file(&file).is_ok();
            if contained && regular {
                // Identity (fail closed): when a checksum is recorded, the
                // file must match it — a mismatch means the file was
                // replaced, so the replacement is left alone (never deleted).
                // A record *without* a checksum cannot be verified against
                // provenance: backfill the record with the computed checksum
                // (restoring future verifiability) and proceed; if the
                // checksum cannot be computed at all, the deletion is
                // refused.
                let identity_ok = match &r.checksum {
                    Some(expected) => {
                        crate::db::sha256_file(&file).map_or(false, |got| got == *expected)
                    }
                    None => match crate::db::sha256_file(&file) {
                        Ok(got) => {
                            // Backfill: re-record the artifact with its
                            // computed checksum (an upsert that clears
                            // `deleted`); the deletion then proceeds on the
                            // now-verified record.
                            let rec = crate::db::ArtifactRecord {
                                disc_id: r.disc_id.clone(),
                                track_number: r.track_number,
                                artifact: r.artifact.clone(),
                                path: r.path.clone(),
                                checksum: Some(got),
                                encoder: r.encoder.clone(),
                                settings: r.settings.clone(),
                                selected: r.selected,
                                parent_path: r.parent_path.clone(),
                            };
                            self.db.record_artifact(&rec).is_ok()
                        }
                        Err(_) => false, // fail closed: refuse the deletion
                    },
                };
                if identity_ok {
                    match std::fs::remove_file(&file) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => return Err(SessionError::Db(format!("remove {}: {e}", r.path))),
                    }
                }
            }
            // else: the path escapes the workdir or there is no file to remove —
            // nothing is deleted. The DB mark is always safe (a flag only) and
            // uses the stored (relative) path, matching the row.
            self.db
                .mark_deleted(disc_id, track, &r.path)
                .map_err(|e| SessionError::Db(e.to_string()))?;
        }
        Ok(())
    }

    /// Find a tab by disc id.
    pub fn find(&self, disc_id: &str) -> Result<Arc<RipTab>, SessionError> {
        let tabs = self.tabs.lock().unwrap();
        tabs.iter()
            .find(|t| t.disc_id == disc_id)
            .cloned()
            .ok_or_else(|| SessionError::UnknownDisc(disc_id.to_string()))
    }

    /// All tabs, for the tab bar.
    pub fn list_tabs(&self) -> Vec<TabInfo> {
        let tabs = self.tabs.lock().unwrap();
        tabs.iter()
            .map(|t| TabInfo {
                disc_id: t.disc_id.clone(),
                state: *t.state.lock().unwrap(),
                label: t.label(),
                track_count: t.toc.entries.iter().filter(|e| e.is_ripped()).count(),
            })
            .collect()
    }

    /// The latest status snapshot for a tab (for `/api/status?disc=`).
    pub fn get_status(&self, disc_id: &str) -> Result<Option<StatusSnapshot>, SessionError> {
        let tab = self.find(disc_id)?;
        Ok(tab.latest.lock().unwrap().clone())
    }

    /// Subscribe to a tab's status stream (for the per-tab SSE endpoint).
    pub fn subscribe(
        &self,
        disc_id: &str,
    ) -> Result<broadcast::Receiver<StatusSnapshot>, SessionError> {
        let tab = self.find(disc_id)?;
        Ok(tab.status_tx.subscribe())
    }

    /// The cover art for a tab (for `/cover?disc=`); `None` when none was
    /// fetched.
    pub fn art(&self, disc_id: &str) -> Result<Option<AlbumArt>, SessionError> {
        let tab = self.find(disc_id)?;
        Ok(tab.art.lock().unwrap().clone())
    }

    /// Settings for a context (`None` = global, `Some` = a disc tab).
    pub fn get_settings(&self, disc_id: Option<&str>) -> Result<Map<String, Value>, SessionError> {
        match disc_id {
            Some(id) => {
                let tab = self.find(id)?;
                let opts = tab.opts.lock().unwrap();
                Ok(settings_map(&opts, CD_EDITABLE))
            }
            None => {
                let opts = self.global.lock().unwrap();
                Ok(settings_map(&opts, EDITABLE))
            }
        }
    }

    /// Apply settings edits for a context. Global edits persist to the rc;
    /// disc-tab edits are transient (seeded from the global, never written to
    /// the rc). An invalid value rejects the whole batch without committing.
    pub fn set_settings(
        &self,
        disc_id: Option<&str>,
        edits: &HashMap<String, String>,
    ) -> Result<Map<String, Value>, SettingsError> {
        let keys = if disc_id.is_some() {
            CD_EDITABLE
        } else {
            EDITABLE
        };
        // validate + apply to a copy; commit only if every edit is valid
        let mut new_opts = match disc_id {
            Some(id) => self
                .find(id)
                .map_err(|_| SettingsError::UnknownDisc(id.to_string()))?
                .opts
                .lock()
                .unwrap()
                .clone(),
            None => self.global.lock().unwrap().clone(),
        };
        let mut errors = Vec::new();
        let mut applied: Vec<RcEntry> = Vec::new();
        for (key, value) in edits {
            if !keys.contains(&key.as_str()) {
                errors.push(format!("unknown option '{key}'"));
                continue;
            }
            // write-only secret: the masked placeholder means "unchanged" —
            // keep the existing secret rather than overwriting it with the
            // placeholder (so a form round-trip preserves the real token)
            if SECRET_KEYS.contains(&key.as_str()) && value == SECRET_PLACEHOLDER {
                continue;
            }
            match new_opts.apply_rc(&RcEntry::new(key.clone(), Some(value.clone()))) {
                Ok(()) => applied.push(RcEntry::new(key.clone(), Some(value.clone()))),
                Err(e) => errors.push(e),
            }
        }
        if !errors.is_empty() {
            return Err(SettingsError::Invalid(errors));
        }
        // persist global edits (merge into the existing rc, preserving others)
        if disc_id.is_none()
            && let Err(e) = persist_settings(&self.rc_path, &applied)
        {
            return Err(SettingsError::Rc(e.to_string()));
        }
        let result = settings_map(&new_opts, keys);
        // commit
        match disc_id {
            Some(id) => {
                let tab = self
                    .find(id)
                    .map_err(|_| SettingsError::UnknownDisc(id.to_string()))?;
                *tab.opts.lock().unwrap() = new_opts;
            }
            None => *self.global.lock().unwrap() = new_opts,
        }
        Ok(result)
    }

    /// The fill stage: query metadata (cache-first) and fetch cover art (per
    /// the tab's options), seeding the tab's release + art. Best-effort — a
    /// failed query leaves the tab ready to start with working names.
    async fn fill(tab: Arc<RipTab>, db: Arc<Db>) {
        let (server, fetch_albumart, discogs_token, force_fresh) = {
            let opts = tab.opts.lock().unwrap();
            (
                opts.server.clone(),
                opts.fetch_albumart,
                opts.discogs_token.clone(),
                // the tab's initial query honors refresh_metadata (cache-first
                // by default; fresh when set)
                opts.refresh_metadata,
            )
        };
        let ids = discid::from_toc(&tab.toc);
        let cache = metadata::Cache::xdg();
        if let Ok(result) = metadata::query(server, &ids, &tab.toc, &cache, force_fresh).await
            && let Some(release) = result.releases.first()
        {
            let mut art_files = Vec::new();
            if fetch_albumart {
                art_files = albumart::fetch_cover_art_files(release, &discogs_token)
                    .await
                    .unwrap_or_default();
            }
            // seed the shared art with the first (best) file
            if let Some(first) = art_files.first() {
                *tab.art.lock().unwrap() = Some(first.art.clone());
            }
            *tab.query_result.lock().unwrap() = Some(result);
            *tab.art_files.lock().unwrap() = art_files;
        }
        // emit an initial snapshot so the UI can render this tab (tracks, disc
        // id, release) before its rip starts — otherwise /api/status stays null
        // until the pipeline runs and the page keeps showing the previous tab
        Self::emit_initial_snapshot(&tab, db.as_ref());
        // fill done: ready to start (even if the query found nothing)
        *tab.state.lock().unwrap() = RipState::Ready;
    }

    /// Build and emit the tab's first status snapshot (before its rip runs) so
    /// the web UI can render tracks, disc id and release right away. The
    /// workdir here is a placeholder (the root) — the rip finalizes the album
    /// dir and emits an updated snapshot.
    fn emit_initial_snapshot(tab: &RipTab, db: &Db) {
        let (track_spec, opts) = {
            let opts = tab.opts.lock().unwrap();
            (opts.tracks.clone(), opts.clone())
        };
        let workdir = opts.workdir.clone();
        // best-effort: a bad --tracks spec just skips the initial snapshot
        let Ok(mut items) = todo::build_todo(&tab.toc, track_spec.as_deref()) else {
            return;
        };
        let release = tab
            .query_result
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|r| r.releases.first().cloned());
        let disc_id = tab.disc_id.clone();
        // seed resume state from on-disk artifacts so pre-Start badges match
        // what is actually there (a leftover WAV shows DAE=done, not pending)
        if let Ok(spec) = crate::pipeline::encoder_spec(&opts.encoder_name) {
            crate::pipeline::seed_resume(
                &mut items,
                &tab.toc,
                &opts,
                &spec,
                release.as_ref(),
                &disc_id,
            );
        }
        let tracks = build_track_statuses(&tab.toc, &items, release.as_ref(), &disc_id, Some(db));
        let snap = StatusSnapshot {
            workdir,
            disc_id,
            release,
            tracks,
            no_paranoia: opts.paranoia == crate::config::ParanoiaMode::Disable,
            last_error: None,
        };
        let _ = tab.status_tx.send(snap);
    }
}

/// The rip task: finalize the workdir (scratch → album dir), save the
/// alongside-the-tracks artifacts, then run the pipeline. Marks the tab
/// Finished (or Failed on a fatal pipeline error) when done.
///
/// `ns_lock` / `drive_lock` are the interprocess locks acquired by
/// [`SessionManager::start`]: they are *held for the lifetime of the rip*
/// (dropped when this function returns, after the workers and cleanup
/// finish), so the next start/close-then-start never races them.
#[allow(clippy::too_many_arguments)]
async fn run_rip(
    tab: Arc<RipTab>,
    toc: Toc,
    opts: Options,
    query_result: Option<MetadataResult>,
    art_files: Vec<FetchedArt>,
    art: Arc<Mutex<Option<AlbumArt>>>,
    status_tx: broadcast::Sender<StatusSnapshot>,
    control_rx: mpsc::UnboundedReceiver<Control>,
    db: Arc<Db>,
    ns_lock: crate::lock::FileLock,
    drive_lock: crate::lock::FileLock,
) {
    // hold the locks for the whole rip (documented intent: dropped only when
    // run_rip returns, i.e. after the pipeline's workers and cleanup finish)
    let _held_locks = (ns_lock, drive_lock);
    let ids = discid::from_toc(&toc);
    // finalize the workdir: a fresh scratch dir is renamed to the album dir
    // (`<root>/<dir_template>`) once the release is known
    let wd = match workdir::find_or_create(&toc, &opts) {
        Ok(wd) => wd,
        Err(e) => {
            // surface, never swallow: the reason goes to stderr *and* the
            // tab's status snapshot (last_error) so the UI shows why the rip
            // failed (SAFETY-RULES: don't report done on a failed setup).
            eprintln!(" *warning* workdir: {e}");
            let snap = StatusSnapshot {
                workdir: opts.workdir.clone(),
                disc_id: ids.musicbrainz.clone(),
                release: None,
                tracks: Vec::new(),
                no_paranoia: opts.paranoia == crate::config::ParanoiaMode::Disable,
                last_error: Some(e.to_string()),
            };
            let _ = status_tx.send(snap);
            *tab.state.lock().unwrap() = RipState::Failed;
            return;
        }
    };
    let release = query_result
        .as_ref()
        .and_then(|r| r.releases.first().cloned());
    // mirror the terminal mode's gate (main.rs): rename the scratch dir to
    // the album template both for a freshly created workdir *and* for a
    // found one still carrying the generic `jack-` scratch name, so a re-rip
    // normalises the dir name (a user-chosen dir name is left alone). A
    // failed rename falls back to the scratch name with the error logged
    // (never silently swallowed).
    let scratch_named = wd
        .path
        .file_name()
        .map(|n| n.to_string_lossy().starts_with("jack-"))
        .unwrap_or(false);
    let out_dir = if opts.artifacts_with_tracks && (wd.created || scratch_named) {
        match &release {
            Some(rel) => match workdir::rename_to_template(&opts.workdir, &wd.path, &opts, rel) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!(" *warning* output dir: {e}");
                    wd.path.clone()
                }
            },
            None => wd.path.clone(),
        }
    } else {
        wd.path.clone()
    };
    // provenance: record the release (a library entry) — one cheap write per
    // disc. `dir` is the album dir relative to the workdir root (so the library
    // is movable); the metadata fields are NULL until MusicBrainz resolves
    // them. Also invalidate the library scan cache so the next Library load
    // rescans (this rip is changing the workdir's files).
    {
        let dir_rel = out_dir.strip_prefix(&opts.workdir).unwrap_or(&out_dir);
        let dir = if dir_rel.as_os_str().is_empty() {
            ".".to_string()
        } else {
            dir_rel.to_string_lossy().into_owned()
        };
        let rec = crate::db::ReleaseRecord {
            disc_id: ids.musicbrainz.clone(),
            artist: release.as_ref().map(|r| r.artist.clone()),
            album: release.as_ref().map(|r| r.album.clone()),
            year: release.as_ref().and_then(|r| r.year.clone()),
            genre: release.as_ref().and_then(|r| r.genre.clone()),
            dir,
            art_path: None,
        };
        if let Err(e) = db.upsert_release(&rec) {
            eprintln!(" *warning* provenance db: {e}");
        }
        crate::library::ScanCache::xdg().invalidate(&opts.workdir);
    }
    // alongside-the-tracks artifacts (the original's layout)
    if opts.artifacts_with_tracks
        && let Some(result) = &query_result
    {
        let stem = match opts.server {
            crate::config::MetadataServer::Musicbrainz => "jack.musicbrainz",
            _ => "jack.freedb",
        };
        if let Err(e) = metadata::write_form_file(&out_dir, stem, &ids.musicbrainz, result) {
            eprintln!(" *warning* metadata form file: {e}");
        }
        if !art_files.is_empty() {
            if let Err(e) = albumart::save_art_files(&out_dir, &art_files) {
                eprintln!(" *warning* album art files: {e}");
            }
        }
    }
    // build + run the pipeline
    let mut pipe = Pipeline::new(&toc, &opts, &out_dir)
        .with_status_sender(status_tx)
        .with_shared_art(art)
        .with_db(db);
    if let Some(rel) = &release {
        pipe = pipe.with_release(rel.clone());
        // embed the first fetched file (CAA preferred, as the original does)
        if let Some(first) = art_files.first() {
            pipe = pipe.with_album_art(first.art.clone());
        }
    }
    pipe = pipe.with_control(control_rx);
    match pipe.run().await {
        Ok(report) => {
            // abort → back to Ready (a later Start resumes the incomplete
            // tracks); a clean run → Finished
            let state = if report.aborted {
                RipState::Ready
            } else {
                RipState::Finished
            };
            *tab.state.lock().unwrap() = state;
        }
        Err(_) => *tab.state.lock().unwrap() = RipState::Failed,
    }
}

/// Build the settings JSON object (the given keys → current values).
/// Keys whose values are credentials: redacted in settings responses (shown
/// as [`SECRET_PLACEHOLDER`]) and write-only on update (the placeholder means
/// "unchanged", so a form round-trip never overwrites the real secret).
pub const SECRET_KEYS: &[&str] = &["discogs_token"];
/// The placeholder shown for a set secret in a settings response.
pub const SECRET_PLACEHOLDER: &str = "••••••";

fn settings_map(opts: &Options, keys: &[&str]) -> Map<String, Value> {
    let mut map = Map::new();
    for key in keys {
        if let Some(value) = opts.get(key) {
            // redact credentials: a set secret is shown as a placeholder
            // (write-only), never its real value
            let shown = if SECRET_KEYS.contains(key) && !value.is_empty() {
                SECRET_PLACEHOLDER.to_string()
            } else {
                value
            };
            map.insert((*key).to_string(), Value::String(shown));
        }
    }
    map
}

/// Merge edited entries into the existing rc file (creating it if absent),
/// preserving any other entries already present.
fn persist_settings(
    rc_path: &PathBuf,
    edits: &[RcEntry],
) -> Result<(), crate::config::ConfigError> {
    let mut entries = std::fs::read_to_string(rc_path)
        .map(|text| crate::config::parse_rc(&text).entries)
        .unwrap_or_default();
    for edit in edits {
        match entries.iter_mut().find(|e| e.key == edit.key) {
            Some(e) => e.value = edit.value.clone(),
            None => entries.push(edit.clone()),
        }
    }
    crate::config::write_rc(rc_path, &entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn start_checked_disc_guard_cases() {
        // the stale-tab footgun: + binds the tab to the drive TOC at that
        // moment; swap the disc and Start would mis-rip at the old offsets.
        // The guard compares the drive TOC against the tab's and every open
        // tab's / every release's jack.toc.
        let wd = temp_workdir("guard");
        let img_a = wd.join("a.bin");
        let img_b = wd.join("b.bin");
        for (path, blocks) in [(&img_a, 500u64), (&img_b, 700u64)] {
            let raw: Vec<u8> = (0..blocks * 2352).map(|i| ((i * 37) % 256) as u8).collect();
            std::fs::write(path, raw).unwrap();
        }
        let effort = Options::default().toc_effort;
        let toc_a = crate::toc::read_device_toc(img_a.to_str().unwrap(), effort.clone()).unwrap();
        let toc_b = crate::toc::read_device_toc(img_b.to_str().unwrap(), effort).unwrap();
        let db = Arc::new(crate::db::Db::open(&wd.join("jack.db")).unwrap());
        let mut opts = Options::default();
        opts.device = img_a.to_string_lossy().into_owned();
        let session = SessionManager::new(opts, wd.join("rc"), db.clone());
        let tab = session.add_tab(toc_a.clone()).unwrap();
        // simulate the swap: the tab still holds A, the drive now holds B
        {
            let mut o = tab.opts.lock().unwrap();
            o.device = img_b.to_string_lossy().into_owned();
            o.from_image = None;
            o.from_tocfile = None;
        }
        // unknown: no open tab and no db row holds B
        match session.start_checked(&tab.disc_id).unwrap() {
            StartOutcome::Confirm(c) => {
                assert_eq!(c["kind"], "unknown");
                assert_eq!(c["disc_id"], crate::discid::from_toc(&toc_b).musicbrainz);
            }
            other => panic!("expected a confirm, got {other:?}"),
        }
        // known: another open tab holds B
        let t2 = session.add_tab(toc_b.clone()).unwrap();
        match session.start_checked(&tab.disc_id).unwrap() {
            StartOutcome::Confirm(c) => {
                assert_eq!(c["kind"], "known");
                assert_eq!(c["disc_id"], t2.disc_id);
            }
            other => panic!("expected a confirm, got {other:?}"),
        }
        // db: no open tab holds B, but a release's jack.toc matches
        session.close(&t2.disc_id).await.unwrap();
        let dir = wd.join("ripped");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(crate::workdir::TOC_FILE), toc_b.to_cdrdao()).unwrap();
        assert!(
            SessionManager::toc_layout_eq(
                &crate::toc::parse_cdrdao_toc(&dir.join(crate::workdir::TOC_FILE)).unwrap(),
                &toc_b,
            ),
            "jack.toc round-trip preserves the layout"
        );
        db.upsert_release(&crate::db::ReleaseRecord {
            disc_id: "rel1".into(),
            artist: Some("Front 242".into()),
            album: Some("Rhythm of Time".into()),
            year: None,
            genre: None,
            dir: dir.to_string_lossy().into_owned(),
            art_path: None,
        })
        .unwrap();
        match session.start_checked(&tab.disc_id).unwrap() {
            StartOutcome::Confirm(c) => {
                assert_eq!(c["kind"], "db");
                assert_eq!(c["album"], "Rhythm of Time");
            }
            other => panic!("expected a confirm, got {other:?}"),
        }
        // matching disc (drive back to A): no guard, the rip starts. Wait
        // for the fill stage first (a Filling tab rejects Start: Preparing)
        session.wait_filled(&tab.disc_id).await.ok();
        {
            let mut o = tab.opts.lock().unwrap();
            o.device = img_a.to_string_lossy().into_owned();
        }
        match session.start_checked(&tab.disc_id).unwrap() {
            StartOutcome::Started(t) => assert!(Arc::ptr_eq(&t, &tab)),
            other => panic!("expected Started, got {other:?}"),
        }
    }

    fn sample_toc() -> Toc {
        // `cdparanoia -Q` table: per track "N. length begin" (the [MM:SS.cc]
        // annotations are ignored by the parser). Track lengths are compact
        // (3 audio tracks, ~2 min total) so the session harness's simulated
        // CDDA image stays small — tests exercise the pipeline, not disc
        // realism, and the real drive is never read (SAFETY-RULES: no
        // real hardware in destructive/security regression tests).
        toc::parse_cdparanoia_toc(
            r#"cdparanoia III release 10.2 (September 11, 2008)

  1. 4500 0
  2. 3600 4500
  3. 3000 8100
"#,
        )
        .unwrap()
    }

    fn temp_workdir(name: &str) -> PathBuf {
        crate::fsafety::test_temp_dir(&format!("session-{name}"))
    }

    fn session(name: &str) -> (SessionManager, PathBuf) {
        let wd = temp_workdir(name);
        let mut opts = Options::default();
        opts.workdir = wd.clone();
        opts.search = vec![wd.display().to_string()];
        // Avoid real CD-ROM access in tests (SAFETY-RULES: no real hardware
        // in regression tests): image-mode DAE from a deterministic simulated
        // CDDA image sized to the sample TOC, WAV-only output (no encoder
        // binary needed). The physical drive is never read or seeked.
        let blocks = sample_toc().end_pos;
        let raw: Vec<u8> = (0..blocks * 2352).map(|i| ((i * 37) % 256) as u8).collect();
        std::fs::write(wd.join("data.bin"), &raw).unwrap();
        opts.only_dae = true;
        opts.from_image = Some(Some(wd.join("data.bin")));
        let rc = wd.join("jack4rc");
        let db = Arc::new(Db::open(&wd.join("jack.db")).unwrap());
        (SessionManager::new(opts, rc.clone(), db), wd)
    }

    #[tokio::test]
    async fn add_tab_dedups_by_disc_id() {
        let (session, wd) = session("dedup");
        let toc = sample_toc();
        let t1 = session.add_tab(toc.clone()).unwrap();
        let t2 = session.add_tab(toc.clone()).unwrap(); // same disc
        assert!(
            Arc::ptr_eq(&t1, &t2),
            "same disc id must select the same tab"
        );
        assert_eq!(session.list_tabs().len(), 1);
        // a different TOC adds a second tab
        let other = toc::Toc {
            entries: vec![crate::toc::TocEntry {
                number: 1,
                track_type: crate::toc::TrackType::Audio,
                copy: true,
                preemphasis: false,
                channels: 2,
                media: crate::toc::Media::Cd,
                image_name: None,
                image_offset: 0,
                start: 0,
                length: 1500,
                pregap: 0,
                mcn: None,
                isrc: None,
                cdtext: crate::toc::CdText::default(),
            }],
            end_pos: 1500,
            cdtext: crate::toc::CdText::default(),
        };
        let t3 = session.add_tab(other).unwrap();
        assert_ne!(t1.disc_id, t3.disc_id);
        assert_eq!(session.list_tabs().len(), 2);
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn tab_opts_seeded_from_global() {
        let (_, wd) = session("seed");
        let mut global = Options::default();
        global.encoder_name = "flac".into();
        // rebuild the session with a known global
        let db = Arc::new(Db::open(&wd.join("jack.db")).unwrap());
        let session = SessionManager::new(global, wd.join("jack4rc"), db);
        let tab = session.add_tab(sample_toc()).unwrap();
        let opts = tab.opts.lock().unwrap();
        assert_eq!(opts.encoder_name, "flac", "tab opts seed from the global");
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn select_track_toggles_the_tracks_spec() {
        let (session, wd) = session("select");
        let tab = session.add_tab(sample_toc()).unwrap();
        let disc = tab.disc_id.clone();
        // sample_toc has 3 audio tracks; deselect track 1
        session.select_track(&disc, 1, false).unwrap();
        let spec = tab.opts.lock().unwrap().tracks.clone().unwrap();
        assert_eq!(
            todo::parse_track_spec(&spec, 99).unwrap(),
            vec![2, 3],
            "track 1 deselected: {spec}"
        );
        // re-select track 1 → back to all three
        session.select_track(&disc, 1, true).unwrap();
        let spec = tab.opts.lock().unwrap().tracks.clone().unwrap();
        assert_eq!(
            todo::parse_track_spec(&spec, 99).unwrap(),
            vec![1, 2, 3],
            "track 1 re-selected: {spec}"
        );
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn add_tab_seeds_selection_from_db() {
        let (session, wd) = session("seed_db");
        let toc = sample_toc(); // 3 audio tracks
        let disc_id = discid::from_toc(&toc).musicbrainz;
        // seed the DB: track 2 deselected, tracks 1 + 3 selected
        for (n, sel) in [(1, true), (2, false), (3, true)] {
            session
                .db
                .record_artifact(&crate::db::ArtifactRecord {
                    disc_id: disc_id.clone(),
                    track_number: n,
                    artifact: "flac".into(),
                    path: format!("/w/{n:02}.flac"),
                    checksum: None,
                    encoder: Some("flac".into()),
                    settings: None,
                    selected: Some(sel),
                    parent_path: None,
                })
                .unwrap();
        }
        // default tracks setting (None) → the tab mirrors the DB selection
        let tab = session.add_tab(toc).unwrap();
        let spec = tab
            .opts
            .lock()
            .unwrap()
            .tracks
            .clone()
            .expect("tracks spec seeded from the DB");
        assert_eq!(
            todo::parse_track_spec(&spec, 99).unwrap(),
            vec![1, 3],
            "track 2 deselected (DB state mirrored)"
        );
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn add_tab_tracks_setting_overrides_db() {
        let (session, wd) = session("seed_override");
        let toc = sample_toc();
        let disc_id = discid::from_toc(&toc).musicbrainz;
        // seed the DB with a selection that differs from the override
        session
            .db
            .record_artifact(&crate::db::ArtifactRecord {
                disc_id: disc_id.clone(),
                track_number: 1,
                artifact: "flac".into(),
                path: "/w/01.flac".into(),
                checksum: None,
                encoder: Some("flac".into()),
                settings: None,
                selected: Some(false), // track 1 deselected in the DB
                parent_path: None,
            })
            .unwrap();
        // an explicit tracks setting wins over the stored DB selection
        {
            let mut g = session.global.lock().unwrap();
            g.tracks = Some("2,3".into());
        }
        let tab = session.add_tab(toc).unwrap();
        assert_eq!(
            tab.opts.lock().unwrap().tracks.as_deref(),
            Some("2,3"),
            "explicit tracks overrides the DB state"
        );
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn open_disc_seeds_artifacts_from_existing_files() {
        let (session, wd) = session("seed_artifacts");
        // an album dir with a TOC + existing audio files (not ripped this session)
        let album = wd.join("Test Album");
        std::fs::create_dir_all(&album).unwrap();
        std::fs::write(
            album.join("jack.toc"),
            "CD_DA\n\n\
             TRACK AUDIO\nFILE \"data.bin\" 0 05:00:00\n\n\
             TRACK AUDIO\nFILE \"data.bin\" 05:00:00 04:00:00\n\n\
             TRACK AUDIO\nFILE \"data.bin\" 09:00:00 03:00:00\n",
        )
        .unwrap();
        for name in ["01.One.flac", "02.Two.flac", "03.Three.flac"] {
            std::fs::write(album.join(name), b"x").unwrap();
        }
        // the disc id the Library will look up (from the TOC just written)
        let toc = toc::parse_cdrdao_toc(&album.join("jack.toc")).unwrap();
        let disc_id = discid::from_toc(&toc).musicbrainz;

        // opening the disc from the Library seeds artifacts from the files on disk
        let tab = session.open_disc(&disc_id).await.unwrap();
        assert_eq!(tab.disc_id, disc_id);

        let arts = session.db.artifacts_for_disc(&disc_id).unwrap();
        assert_eq!(arts.len(), 3, "one artifact per track");
        let mut paths: Vec<String> = arts.iter().map(|a| a.path.clone()).collect();
        paths.sort();
        assert_eq!(
            paths,
            vec![
                "Test Album/01.One.flac",
                "Test Album/02.Two.flac",
                "Test Album/03.Three.flac"
            ],
            "workdir-relative artifact paths"
        );
        for a in &arts {
            assert_eq!(a.artifact, "flac", "flac → encoded artifact");
            assert_eq!(a.encoder.as_deref(), Some("flac"));
            assert!(!a.deleted);
        }
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn track_details_returns_timeline_for_a_track() {
        let (session, wd) = session("details");
        let toc = sample_toc(); // 3 audio tracks
        let disc_id = discid::from_toc(&toc).musicbrainz;
        // record a wav + flac for track 1 (its provenance timeline)
        session
            .db
            .record_artifact(&crate::db::ArtifactRecord {
                disc_id: disc_id.clone(),
                track_number: 1,
                artifact: "wav".into(),
                path: "/w/t1.wav".into(),
                checksum: None,
                encoder: None,
                settings: None,
                selected: Some(true),
                parent_path: None,
            })
            .unwrap();
        session
            .db
            .record_artifact(&crate::db::ArtifactRecord {
                disc_id: disc_id.clone(),
                track_number: 1,
                artifact: "flac".into(),
                path: "/w/t1.flac".into(),
                checksum: None,
                encoder: Some("flac".into()),
                settings: None,
                selected: Some(true),
                parent_path: Some("/w/t1.wav".into()),
            })
            .unwrap();
        // the tab must exist for track_details to validate the disc
        session.add_tab(toc).unwrap();
        let rows = session.track_details(&disc_id, 1).unwrap();
        assert_eq!(rows.len(), 2, "wav + flac timeline");
        assert_eq!(rows[0].artifact, "wav");
        assert_eq!(rows[1].artifact, "flac");
        assert_eq!(
            rows[1].parent_path.as_deref(),
            Some("/w/t1.wav"),
            "lineage recorded"
        );
        // a track with no rows yields an empty timeline (not an error)
        assert!(session.track_details(&disc_id, 9).unwrap().is_empty());
        // an unknown disc is rejected
        match session.track_details("p1.NOPE", 1) {
            Err(SessionError::UnknownDisc(_)) => {}
            other => panic!("unknown disc should be rejected, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn emit_initial_snapshot_renders_tab_before_rip() {
        let wd = temp_workdir("emit-snap");
        let mut opts = Options::default();
        opts.workdir = wd.clone();
        // a tab before its metadata query runs: the initial snapshot must still
        // carry the track list + disc id, so the web UI can render it (instead
        // of the previously-selected tab) before the rip starts
        let tab = RipTab::new(sample_toc(), opts);
        let disc_id = tab.disc_id.clone();
        let db = Arc::new(Db::open(&wd.join("jack.db")).unwrap());
        let mut rx = tab.status_tx.subscribe();
        SessionManager::emit_initial_snapshot(&tab, db.as_ref());
        let snap = rx
            .recv()
            .await
            .expect("emit_initial_snapshot sends a snapshot");
        assert_eq!(snap.tracks.len(), 3, "one TrackStatus per audio track");
        assert_eq!(snap.disc_id, disc_id);
        assert_eq!(
            snap.workdir, wd,
            "workdir placeholder is the root until the rip finalizes the album dir"
        );
        assert!(
            snap.release.is_none(),
            "no release before the metadata query"
        );
        assert_eq!(
            snap.tracks[0].name, "track_01",
            "generic working-stem names without a release"
        );
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn add_new_tab_is_device_based_with_tocfile_fallback() {
        let wd = temp_workdir("newtab");
        // a cdrdao toc file for the headless fallback: the drive read fails in
        // tests (no real device), so add_new_tab falls back to from_tocfile
        let toc_path = wd.join("disc.toc");
        std::fs::write(
            &toc_path,
            "CD_DA\n\nTRACK AUDIO\nFILE \"img.bin\" 0 05:00:00\n\nTRACK AUDIO\nFILE \"img.bin\" 05:00:00 04:00:00\n",
        )
        .unwrap();
        let mut opts = Options::default();
        opts.workdir = wd.clone();
        opts.search = vec![wd.display().to_string()];
        opts.from_tocfile = Some(toc_path);
        opts.device = "/nonexistent/cdrom".to_string();
        let db = Arc::new(Db::open(&wd.join("jack.db")).unwrap());
        let session = SessionManager::new(opts, wd.join("jack4rc"), db);

        let tab = session.add_new_tab(None).await.unwrap();
        // the drive read failed -> the toc file was used; the tab is device-
        // based (rips from the drive, not from an image / toc file)
        let tab_opts = tab.opts.lock().unwrap();
        assert_eq!(tab_opts.from_image, None, "+ tab rips from the drive");
        assert_eq!(tab_opts.from_tocfile, None, "+ tab is not toc-file based");
        assert_eq!(
            tab.toc.entries.len(),
            2,
            "toc parsed from the fallback file"
        );
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn add_new_tab_device_override_reads_the_given_drive() {
        let wd = temp_workdir("newtab-override");
        // two file-based "drives" of different sizes; the override points the
        // + read at dev2 rather than the session's configured dev1
        let dev1 = wd.join("disc1.bin");
        std::fs::write(&dev1, vec![0u8; (300 * 2352) as usize]).unwrap();
        let dev2 = wd.join("disc2.bin");
        std::fs::write(&dev2, vec![0u8; (500 * 2352) as usize]).unwrap();

        let mut opts = Options::default();
        opts.workdir = wd.clone();
        opts.search = vec![wd.display().to_string()];
        opts.device = dev1.to_str().unwrap().to_string();
        let db = Arc::new(Db::open(&wd.join("jack.db")).unwrap());
        let session = SessionManager::new(opts, wd.join("jack4rc"), db);

        let tab = session
            .add_new_tab(Some(dev2.to_str().unwrap().to_string()))
            .await
            .unwrap();
        let tab_opts = tab.opts.lock().unwrap();
        assert_eq!(tab_opts.from_image, None, "+ tab rips from the drive");
        assert_eq!(tab_opts.from_tocfile, None, "+ tab is not toc-file based");
        drop(tab_opts);
        // the inferred toc reflects dev2's size (500 sectors), not dev1's (300)
        assert_eq!(tab.toc.entries.len(), 1);
        assert_eq!(
            tab.toc.entries[0].length, 500,
            "toc inferred from the override device"
        );
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn start_is_gated_to_one_active_rip() {
        let (session, wd) = session("gate");
        let toc1 = sample_toc();
        let tab1 = session.add_tab(toc1.clone()).unwrap();
        let tab2 = session.add_tab(other_toc()).unwrap();
        // mark both ready (skip the async fill for the test)
        *tab1.state.lock().unwrap() = RipState::Ready;
        *tab2.state.lock().unwrap() = RipState::Ready;
        // start the first → Running
        session.start(&tab1.disc_id).unwrap();
        assert_eq!(*tab1.state.lock().unwrap(), RipState::Running);
        // starting the second while the first is active → Busy
        let err = session.start(&tab2.disc_id).unwrap_err();
        assert!(matches!(err, SessionError::Busy), "got {err:?}");
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn start_rejects_while_filling() {
        let (session, wd) = session("filling");
        let tab = session.add_tab(sample_toc()).unwrap();
        // a fresh tab is Filling; starting it is rejected
        let err = session.start(&tab.disc_id).unwrap_err();
        assert!(matches!(err, SessionError::Preparing), "got {err:?}");
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn close_removes_the_tab_and_winds_down() {
        // graceful close: signals the task (Abort) and awaits it, so the
        // tab is gone *and* the interprocess locks are released on return
        let (session, wd) = session("close");
        let tab = session.add_tab(sample_toc()).unwrap();
        let disc = tab.disc_id.clone();
        assert_eq!(session.list_tabs().len(), 1);
        session.close(&disc).await.unwrap();
        assert_eq!(session.list_tabs().len(), 0);
        // closing an unknown disc errors
        assert!(matches!(
            session.close(&disc).await.unwrap_err(),
            SessionError::UnknownDisc(_)
        ));
        let _ = std::fs::remove_dir_all(&wd);
    }

    /// All `*.wav` files under `dir` (recursive), sorted by path.
    fn wav_paths(dir: &std::path::Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            if let Ok(rd) = std::fs::read_dir(&d) {
                for e in rd.filter_map(|e| e.ok()) {
                    let p = e.path();
                    if p.is_dir() {
                        stack.push(p);
                    } else if p.extension().map_or(false, |x| x == "wav") {
                        out.push(p);
                    }
                }
            }
        }
        out.sort();
        out
    }

    #[tokio::test]
    async fn retry_defaults_to_resume_not_overwrite() {
        // a re-rip from Finished *resumes*: completed tracks are kept,
        // incomplete ones are re-ripped — no implicit full overwrite (the
        // assignment's retry/resume invariant). Image-mode + DAE-only: no
        // encoder binary or drive required.
        let wd = temp_workdir("retry-resume");
        let mut opts = Options::default();
        opts.workdir = wd.clone();
        opts.search = vec![wd.display().to_string()];
        opts.only_dae = true; // WAV output; no encoder binary required
        // deterministic raw CDDA image: 300 blocks × 2352 bytes
        let raw: Vec<u8> = (0..300u64 * 2352).map(|i| ((i * 37) % 256) as u8).collect();
        std::fs::write(wd.join("data.bin"), &raw).unwrap();
        opts.from_image = Some(Some(wd.join("data.bin")));
        let rc = wd.join("jack4rc");
        let db = Arc::new(Db::open(&wd.join("jack.db")).unwrap());
        let session = SessionManager::new(opts, rc, db);
        let toc = toc::parse_cdparanoia_toc(
            r#"cdparanoia III release 10.2 (September 11, 2008)

  1. 150 0
  2. 150 150
"#,
        )
        .unwrap();
        let tab = session.add_tab(toc).unwrap();
        let disc = tab.disc_id.clone();
        // bypass the (network-dependent) fill stage: set the state directly so
        // start() doesn't gate on Preparing. The orphaned fill task finishes
        // (or is cancelled at test end) on its own — the rip task's handle is
        // the reliable completion signal, not the tab state (which the
        // background fill may overwrite).
        *tab.state.lock().unwrap() = RipState::Ready;
        // first rip: completes (DAE-only, from the image)
        session.start(&disc).unwrap();
        let handle = tab
            .handle
            .lock()
            .unwrap()
            .take()
            .expect("start spawned the rip");
        handle
            .await
            .expect("the first rip task completed without panicking");
        // exactly two WAVs (one per track), published by the first run
        let wavs = wav_paths(&wd);
        assert_eq!(
            wavs.len(),
            2,
            "the first rip published one WAV per track: {wavs:?}"
        );
        // sentinel: make the first track's WAV look incomplete (wrong size) —
        // a retry must re-rip it while keeping the completed second track
        let sentinel_path = wavs[0].clone();
        let kept_content = std::fs::read(&wavs[1]).unwrap();
        std::fs::write(&sentinel_path, b"SENTINEL-INCOMPLETE").unwrap();
        // retry (from Finished): resumes — the sentinel track is re-ripped,
        // the completed track is kept (no implicit overwrite)
        session.start(&disc).unwrap();
        let handle = tab
            .handle
            .lock()
            .unwrap()
            .take()
            .expect("start spawned the retry");
        handle
            .await
            .expect("the retry task completed without panicking");
        let wavs2 = wav_paths(&wd);
        assert_eq!(
            wavs2.len(),
            2,
            "the retry kept one WAV per track (no orphans): {wavs2:?}"
        );
        // the sentinel track was re-ripped (complete size, not the sentinel)
        let re_ripped = std::fs::read(&sentinel_path).unwrap();
        assert_ne!(
            re_ripped, b"SENTINEL-INCOMPLETE",
            "the incomplete track was re-ripped"
        );
        assert!(
            re_ripped.len() >= (44 + todo::expected_wav_bytes(0, 150)) as usize,
            "the re-ripped track is complete: {} bytes",
            re_ripped.len()
        );
        // the completed track was kept byte-identical (resume, not overwrite)
        assert!(
            wavs2.contains(&wavs[1]),
            "the completed track's file was kept: {wavs2:?}"
        );
        assert_eq!(
            std::fs::read(&wavs[1]).unwrap(),
            kept_content,
            "the completed track is byte-identical (resume, not overwrite)"
        );
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn start_locked_by_external_holder() {
        // an external lock holder (another Jack instance) gates start():
        // contention → Locked (not a silent overwrite / double rip); once the
        // holder releases, start succeeds.
        let (session, wd) = session("lock-external");
        let _held = crate::lock::FileLock::try_lock(&wd.join(crate::lock::NAMESPACE_LOCK))
            .unwrap()
            .expect("the lock file is free");
        let tab = session.add_tab(sample_toc()).unwrap();
        *tab.state.lock().unwrap() = RipState::Ready; // bypass the fill stage
        let err = session.start(&tab.disc_id).unwrap_err();
        assert!(
            matches!(err, SessionError::Locked(_)),
            "a held namespace lock gates start: {err:?}"
        );
        // the drive lock is gated the same way
        drop(_held);
        let _held_drive = crate::lock::FileLock::try_lock(&wd.join(crate::lock::drive_lock_name(
            &session.global.lock().unwrap().device,
        )))
        .unwrap()
        .expect("the drive lock file is free");
        let tab2 = session.add_tab(sample_toc()).unwrap(); // dedup: same disc → same tab
        assert!(Arc::ptr_eq(&tab, &tab2));
        *tab.state.lock().unwrap() = RipState::Ready;
        let err = session.start(&tab.disc_id).unwrap_err();
        assert!(
            matches!(err, SessionError::Locked(_)),
            "a held drive lock gates start: {err:?}"
        );
        // release → start succeeds (the task holds the locks from here on)
        drop(_held_drive);
        session.start(&tab.disc_id).unwrap();
        session.close(&tab.disc_id).await.unwrap();
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn start_locked_by_second_instance_same_workdir() {
        // two SessionManagers (two Jack instances) sharing a workdir: the
        // first start acquires the namespace + drive locks (synchronously,
        // before the task runs); the second instance is locked out until the
        // first closes (graceful: the task — and its locks — are done).
        let wd = temp_workdir("lock-two-instance");
        // simulated CDDA image sized to the sample TOC (image-mode DAE; the
        // real drive is never read)
        let blocks = sample_toc().end_pos;
        let raw: Vec<u8> = (0..blocks * 2352).map(|i| ((i * 37) % 256) as u8).collect();
        std::fs::write(wd.join("data.bin"), &raw).unwrap();
        let mk = |name: &str| {
            let mut opts = Options::default();
            opts.workdir = wd.clone();
            opts.search = vec![wd.display().to_string()];
            opts.only_dae = true;
            opts.from_image = Some(Some(wd.join("data.bin")));
            let db = Arc::new(Db::open(&wd.join(format!("{name}.db"))).unwrap());
            SessionManager::new(opts, wd.join(format!("{name}rc")), db)
        };
        let s1 = mk("inst1");
        let s2 = mk("inst2");
        let t1 = s1.add_tab(sample_toc()).unwrap();
        let t2 = s2.add_tab(sample_toc()).unwrap();
        *t1.state.lock().unwrap() = RipState::Ready;
        *t2.state.lock().unwrap() = RipState::Ready;
        // s1's start acquires the locks synchronously (the task has not run
        // yet on the current-thread runtime — no race)
        s1.start(&t1.disc_id).unwrap();
        let err = s2.start(&t2.disc_id).unwrap_err();
        assert!(
            matches!(err, SessionError::Locked(_)),
            "a second instance in the same workdir is locked out: {err:?}"
        );
        // close s1 (awaits the task → locks released), then s2 can start
        s1.close(&t1.disc_id).await.unwrap();
        s2.start(&t2.disc_id).unwrap();
        s2.close(&t2.disc_id).await.unwrap();
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn close_releases_locks_for_restart() {
        // close() returns only once the rip task has finished, so the
        // namespace + drive locks are free for a close-then-start restart;
        // the lock *files* persist (no unlink/recreate race).
        let (session, wd) = session("close-relock");
        let tab = session.add_tab(sample_toc()).unwrap();
        let disc = tab.disc_id.clone();
        *tab.state.lock().unwrap() = RipState::Ready; // bypass the fill stage
        session.start(&disc).unwrap();
        // the lock files were created in the workdir root
        assert!(wd.join(crate::lock::NAMESPACE_LOCK).exists());
        // graceful close: awaits the rip task → locks released on return
        session.close(&disc).await.unwrap();
        // the lock files persist (kept, not unlinked) but are free …
        assert!(
            wd.join(crate::lock::NAMESPACE_LOCK).exists(),
            "the lock file is kept after release"
        );
        // … so a re-add + start does not contend
        let tab2 = session.add_tab(sample_toc()).unwrap(); // dedup: new tab (the old was closed)
        *tab2.state.lock().unwrap() = RipState::Ready;
        session.start(&tab2.disc_id).unwrap();
        session.close(&tab2.disc_id).await.unwrap();
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn control_routes_to_the_active_rip() {
        let (session, wd) = session("control");
        let tab = session.add_tab(sample_toc()).unwrap();
        *tab.state.lock().unwrap() = RipState::Ready;
        // before start there is no control channel
        assert!(session.control(&tab.disc_id, Control::Abort).is_err());
        session.start(&tab.disc_id).unwrap();
        // once running, control routes to the rip's channel
        assert!(session.control(&tab.disc_id, Control::Abort).is_ok());
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn global_settings_persist_and_tab_settings_are_transient() {
        let (session, wd) = session("settings");
        let tab = session.add_tab(sample_toc()).unwrap();
        // global edit persists to the rc
        let mut edits = HashMap::new();
        edits.insert("encoder_name".to_string(), "flac".to_string());
        session.set_settings(None, &edits).unwrap();
        let rc_text = std::fs::read_to_string(wd.join("jack4rc")).unwrap();
        assert!(
            rc_text.contains("encoder_name: flac"),
            "global edit persisted"
        );
        // tab edit is transient (not written to the rc)
        let mut tab_edits = HashMap::new();
        tab_edits.insert("quality".to_string(), "8".to_string());
        let map = session
            .set_settings(Some(&tab.disc_id), &tab_edits)
            .unwrap();
        assert_eq!(map.get("quality").unwrap(), "8");
        let rc_text2 = std::fs::read_to_string(wd.join("jack4rc")).unwrap();
        assert!(
            !rc_text2.contains("quality"),
            "tab edit must not touch the rc"
        );
        // an invalid value rejects the batch
        let mut bad = HashMap::new();
        bad.insert("quality".to_string(), "99".to_string()); // out of range
        assert!(matches!(
            session.set_settings(None, &bad).unwrap_err(),
            SettingsError::Invalid(_)
        ));
        let _ = std::fs::remove_dir_all(&wd);
    }

    fn other_toc() -> Toc {
        Toc {
            entries: vec![crate::toc::TocEntry {
                number: 1,
                track_type: crate::toc::TrackType::Audio,
                copy: true,
                preemphasis: false,
                channels: 2,
                media: crate::toc::Media::Cd,
                image_name: None,
                image_offset: 0,
                start: 0,
                length: 2000,
                pregap: 0,
                mcn: None,
                isrc: None,
                cdtext: crate::toc::CdText::default(),
            }],
            end_pos: 2000,
            cdtext: crate::toc::CdText::default(),
        }
    }

    // ---- Slice 3: DB-driven deletion verifies identity + containment ----

    #[tokio::test]
    async fn delete_artifact_removes_matching_file() {
        // happy path: the file matches the recorded checksum → it is removed
        // and the DB row marked deleted.
        let (session, wd) = session("delete-ok");
        let tab = session.add_tab(sample_toc()).unwrap();
        let disc_id = tab.disc_id.clone();
        // create the artifact file with known content + record its checksum
        let file = wd.join("track_01.wav");
        std::fs::write(&file, b"RIFF-WAVE-CONTENT").unwrap();
        let checksum = crate::db::sha256_file(&file).unwrap();
        session
            .db()
            .record_artifact(&crate::db::ArtifactRecord {
                disc_id: disc_id.clone(),
                track_number: 1,
                artifact: "wav".into(),
                path: "track_01.wav".into(),
                checksum: Some(checksum),
                encoder: None,
                settings: None,
                selected: None,
                parent_path: None,
            })
            .unwrap();
        session.delete_artifact(&disc_id, 1, "dae").unwrap();
        // the file is removed and the DB row marked deleted
        assert!(!file.exists(), "the matching file was deleted");
        let rows = session.db().track_artifacts(&disc_id, 1).unwrap();
        assert!(rows.iter().any(|r| r.deleted), "DB row marked deleted");
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn delete_artifact_stale_leaves_replacement() {
        // checklist #9: a stale DB entry (recorded checksum does not match the
        // file) must not delete the replacement file; the DB row is still
        // marked deleted.
        let (session, wd) = session("delete-stale");
        let tab = session.add_tab(sample_toc()).unwrap();
        let disc_id = tab.disc_id.clone();
        // the file was replaced with different content
        let file = wd.join("track_01.wav");
        std::fs::write(&file, b"REPLACEMENT-CONTENT").unwrap();
        // record a stale checksum (of content that is no longer there)
        session
            .db()
            .record_artifact(&crate::db::ArtifactRecord {
                disc_id: disc_id.clone(),
                track_number: 1,
                artifact: "wav".into(),
                path: "track_01.wav".into(),
                checksum: Some("0".repeat(64)), // wrong: does not match the file
                encoder: None,
                settings: None,
                selected: None,
                parent_path: None,
            })
            .unwrap();
        session.delete_artifact(&disc_id, 1, "dae").unwrap();
        // the replacement file is left alone
        assert!(file.is_file(), "the replacement file is left alone");
        assert_eq!(std::fs::read(&file).unwrap(), b"REPLACEMENT-CONTENT");
        // the DB row is still marked deleted
        let rows = session.db().track_artifacts(&disc_id, 1).unwrap();
        assert!(rows.iter().any(|r| r.deleted), "DB row marked deleted");
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn delete_artifact_containment_escape() {
        // invariant: a DB path that escapes the workdir must not reach outside
        // it — the outside file is left alone, the DB row is marked deleted.
        let wd = temp_workdir("delete-containment");
        let base = wd.join("project");
        let work = base.join("work");
        std::fs::create_dir_all(&work).unwrap();
        // a sentinel outside the workdir (but inside the project root)
        let outside = base.join("outside.wav");
        std::fs::write(&outside, b"OUTSIDE-SENTINEL").unwrap();
        let mut opts = Options::default();
        opts.workdir = work.clone();
        opts.search = vec![work.display().to_string()];
        let db = Arc::new(Db::open(&work.join("jack.db")).unwrap());
        let session = SessionManager::new(opts, work.join("jack4rc"), db.clone());
        let tab = session.add_tab(sample_toc()).unwrap();
        let disc_id = tab.disc_id.clone();
        // record an artifact whose path escapes the workdir
        db.record_artifact(&crate::db::ArtifactRecord {
            disc_id: disc_id.clone(),
            track_number: 1,
            artifact: "wav".into(),
            path: "../outside.wav".into(), // escapes work/ → base/outside.wav
            checksum: None,
            encoder: None,
            settings: None,
            selected: None,
            parent_path: None,
        })
        .unwrap();
        session.delete_artifact(&disc_id, 1, "dae").unwrap();
        // the outside file is not deleted (the path escaped the workdir)
        assert!(outside.is_file(), "the escaped file is left alone");
        // the DB row is marked deleted
        let rows = db.track_artifacts(&disc_id, 1).unwrap();
        assert!(rows.iter().any(|r| r.deleted), "DB row marked deleted");
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn delete_artifact_missing_checksum_backfills() {
        // a record without a checksum cannot be identity-verified against
        // provenance: the delete backfills the record with the computed
        // checksum (restoring future verifiability) and then removes the
        // file — the fail-closed path for missing checksums.
        let (session, wd) = session("delete-nochecksum");
        let tab = session.add_tab(sample_toc()).unwrap();
        let disc_id = tab.disc_id.clone();
        let file = wd.join("track_01.wav");
        std::fs::write(&file, b"RIFF-IMPORTED").unwrap();
        session
            .db()
            .record_artifact(&crate::db::ArtifactRecord {
                disc_id: disc_id.clone(),
                track_number: 1,
                artifact: "wav".into(),
                path: "track_01.wav".into(),
                checksum: None,
                encoder: None,
                settings: None,
                selected: None,
                parent_path: None,
            })
            .unwrap();
        session.delete_artifact(&disc_id, 1, "dae").unwrap();
        // the file was deleted after the backfill ...
        assert!(!file.exists(), "the file was deleted after backfill");
        // ... and the row is marked deleted with a checksum now recorded
        let rows = session.db().track_artifacts(&disc_id, 1).unwrap();
        let row = rows
            .iter()
            .find(|r| r.path == "track_01.wav")
            .expect("row present");
        assert!(row.deleted, "row marked deleted");
        assert!(row.checksum.is_some(), "checksum backfilled");
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn delete_artifact_refuses_symlink_destination() {
        // a symlink at the artifact path cannot be identity-verified (the
        // deliberate regular-file policy): the file deletion is refused —
        // link and target are left intact — while the flag-only DB mark
        // still proceeds.
        let (session, wd) = session("delete-symlink");
        let tab = session.add_tab(sample_toc()).unwrap();
        let disc_id = tab.disc_id.clone();
        let real = wd.join("real.wav");
        std::fs::write(&real, b"RIFF-REAL").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, wd.join("track_01.wav")).unwrap();
        session
            .db()
            .record_artifact(&crate::db::ArtifactRecord {
                disc_id: disc_id.clone(),
                track_number: 1,
                artifact: "wav".into(),
                path: "track_01.wav".into(),
                checksum: None,
                encoder: None,
                settings: None,
                selected: None,
                parent_path: None,
            })
            .unwrap();
        session.delete_artifact(&disc_id, 1, "dae").unwrap();
        // the symlink and its target are intact (deletion refused)
        #[cfg(unix)]
        {
            let m = std::fs::symlink_metadata(wd.join("track_01.wav")).unwrap();
            assert!(m.file_type().is_symlink(), "symlink preserved");
        }
        assert_eq!(std::fs::read(&real).unwrap(), b"RIFF-REAL");
        // the flag-only DB mark still proceeded
        let rows = session.db().track_artifacts(&disc_id, 1).unwrap();
        assert!(rows.iter().any(|r| r.deleted), "DB row marked deleted");
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[test]
    fn settings_redact_discogs_token() {
        let (session, wd) = session("redact");
        // a set secret is redacted in the settings response
        let edits: HashMap<String, String> =
            HashMap::from([("discogs_token".to_string(), "sekrit-token-abc".to_string())]);
        session.set_settings(None, &edits).unwrap();
        let shown = session.get_settings(None).unwrap();
        assert_eq!(
            shown.get("discogs_token").and_then(|v| v.as_str()),
            Some(SECRET_PLACEHOLDER),
            "secret is shown as the write-only placeholder"
        );
        let json = serde_json::to_string(&shown).unwrap();
        assert!(
            !json.contains("sekrit-token-abc"),
            "the real token never leaks into a response"
        );
        // a form round-trip (placeholder + another field) keeps the stored
        // secret — write-only semantics
        let edits2: HashMap<String, String> = HashMap::from([
            ("discogs_token".to_string(), SECRET_PLACEHOLDER.to_string()),
            ("encoder_name".to_string(), "flac".to_string()),
        ]);
        session.set_settings(None, &edits2).unwrap();
        let rc = std::fs::read_to_string(wd.join("jack4rc")).unwrap();
        assert!(
            rc.contains("sekrit-token-abc"),
            "the real token is preserved in the rc"
        );
        assert!(
            !rc.contains(SECRET_PLACEHOLDER),
            "the placeholder is never written to the rc"
        );
        let _ = std::fs::remove_dir_all(&wd);
    }
}
