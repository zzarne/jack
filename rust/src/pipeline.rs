//! Rip/encode orchestration: DAE workers produce WAVs, encoder workers
//! consume them, honouring `--encoders`, `--read-ahead`, `--max-load`,
//! `--nice`, and the format options.
//!
//! Replaces the original's single-threaded `select()` loop and global state
//! (main_loop.py) with tokio tasks and owned state. Concurrency is bounded by
//! semaphores (one per stage) plus a read-ahead budget; the run writes typed
//! progress events to `jack.progress` and returns a [`Report`].
//!
//! # Ripping backends
//!
//! The DAE stage offers two backends, selected by `ripper_mode` (default
//! `lib`): the **library** backend extracts in-process — image sources via
//! [`extract_track_to_wav`] (pure Rust, no external binary), device sources
//! via [`read_device_track_to_wav`] (reads the block device directly); the
//! **binary** backend shells out to the external ripper program (cdparanoia).
//! Both produce the same 44-byte-header PCM WAV via [`wav_from_pcm`], so the
//! encoded output is backend-independent.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use thiserror::Error;
use tokio::process::Command;
use tokio::sync::{Semaphore, broadcast, mpsc, oneshot, watch};
use tokio::task::JoinSet;

use crate::albumart::AlbumArt;
#[cfg(system_paranoia)]
use crate::cdda::CddaDrive;
use crate::cdtime::CDTime;
use crate::config::{MetadataServer, Options, RipperMode};
use crate::db::{ArtifactRecord, Db};
use crate::discid;
use crate::metadata::Release;
use crate::naming;
use crate::progress::{self, ProgressEvent, TrackKey, What};
use crate::tagging;
use crate::toc::{Toc, TocEntry};
use crate::todo::{self, DaeStatus, EncStatus, TodoItem};

/// Errors from the pipeline.
#[derive(Debug, Error)]
pub enum PipelineError {
    #[error("unknown encoder '{0}' (try oggenc, lame, flac, fdkaac)")]
    UnknownEncoder(String),
    #[error("cannot access '{path}': {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("CD read failed on '{device}': {message}")]
    Cdda { device: PathBuf, message: String },
    #[error("image format '{0}' not supported (need .wav, .bin, .raw, .cdr)")]
    BadImage(String),
    #[error("no image file: pass --from-image or a TOC with FILE statements")]
    NoImage,
    #[error("ripper failed for track {track}: {status}")]
    RipperFailed { track: u32, status: String },
    #[error("encoder failed for track {track}: {status}")]
    EncoderFailed { track: u32, status: String },
    #[error("audio validation failed for track {track}: {detail}")]
    ValidationFailed { track: u32, detail: String },
    #[error("todo error: {0}")]
    Todo(#[from] todo::TodoError),
    #[error("task join error: {0}")]
    Join(String),
    #[error("tagging error: {0}")]
    Tag(String),
    #[error("tracks {track} and {other} render to the same name '{path}'")]
    NameCollision {
        track: u32,
        other: u32,
        path: String,
    },
    #[error(
        "destination '{path}' already exists and is not a jack artifact of this disc (track {track})"
    )]
    DestinationNotOwned { track: u32, path: String },
    #[error(
        "destination '{path}' is occupied by a non-regular file (track {track}) — placement refused; the existing entry is preserved"
    )]
    DestinationNotRegular { track: u32, path: String },
    #[error("aborted")]
    Aborted,
}

/// Failure-injection points for testing the write/publish paths (the safety
/// rules require covering disk-full and failed-encoder conditions without
/// depending on a real device or encoder). `None` → no injection (production).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum FsFailure {
    /// No injected failure.
    #[default]
    None,
    /// Simulate a disk-full / write error while publishing the encoded output
    /// (the temp file is cleaned up; the final path is left untouched).
    EncodePublish,
    /// Simulate a disk-full / write error during WAV cleanup (the encoded
    /// output is already published; the WAV is left in place).
    WavCleanup,
}

impl From<crate::fsafety::FsafetyError> for PipelineError {
    fn from(e: crate::fsafety::FsafetyError) -> Self {
        match e {
            crate::fsafety::FsafetyError::Io { path, source, .. } => {
                PipelineError::Io { path, source }
            }
            crate::fsafety::FsafetyError::Escape { path, .. } => PipelineError::Io {
                path,
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "path escapes the workdir",
                ),
            },
            crate::fsafety::FsafetyError::AlreadyExists { dest } => PipelineError::Io {
                path: dest,
                source: std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "destination already exists (no-clobber publish)",
                ),
            },
            crate::fsafety::FsafetyError::NotRegular { path } => PipelineError::Io {
                path,
                source: std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"),
            },
        }
    }
}

/// Metadata for a track: the core fields (artist/album/title/genre/year) feed
/// the naming templates, and the rest feed the original's richer Vorbis tag
/// set (see `tagging`). All default to empty/zero, so a missing release just
/// omits the corresponding tags.
#[derive(Clone, Debug, Default)]
pub struct TrackMeta {
    pub artist: String,
    pub album: String,
    pub title: String,
    pub genre: String,
    pub year: String,
    // -- richer tagging fields --
    pub artist_sort: String,
    pub artists: Vec<String>,
    pub album_artist: String,
    pub album_artist_sort: String,
    pub original_date: String,
    pub original_year: String,
    pub label: Vec<String>,
    pub catalog_number: Vec<String>,
    pub barcode: String,
    pub release_status: String,
    pub release_types: Vec<String>,
    pub media: String,
    pub disc_number: u32,
    pub disc_total: u32,
    pub asin: String,
    pub release_country: String,
    pub script: String,
    pub language: String,
    // -- per-track MusicBrainz ids (the original's per-track tags) --
    pub release_id: String,
    pub disc_id: String,
    pub recording_id: String,
    pub track_id: String,
    pub artist_ids: Vec<String>,
    pub album_artist_ids: Vec<String>,
    pub release_group_id: String,
    pub isrcs: Vec<String>,
}

/// Build a track's [`TrackMeta`] from a matched release (or the default when
/// there is no metadata). The per-track fields (title, recording/track ids,
/// artist ids, isrcs) come from the release's track entry with the given
/// number; the rest from the release itself. `disc_id` is the MusicBrainz disc
/// id the metadata was queried with (the original tags it as
/// `MUSICBRAINZ_DISCID`). Shared by the resume check and the per-track task so
/// both agree on the templated file name and tags.
pub fn track_meta(release: Option<&Release>, number: u32, disc_id: &str) -> TrackMeta {
    release
        .map(|r| {
            let track = r.tracks.iter().find(|t| t.number == number);
            TrackMeta {
                artist: r.artist.clone(),
                album: r.album.clone(),
                title: track.map(|t| t.title.clone()).unwrap_or_default(),
                genre: r.genre.clone().unwrap_or_default(),
                year: r.year.clone().unwrap_or_default(),
                artist_sort: r.artist_sort.clone(),
                artists: r.artists.clone(),
                album_artist: r.album_artist.clone(),
                album_artist_sort: r.album_artist_sort.clone(),
                original_date: r.original_date.clone().unwrap_or_default(),
                original_year: r.original_year.clone().unwrap_or_default(),
                label: r.label.clone(),
                catalog_number: r.catalog_number.clone(),
                barcode: r.barcode.clone().unwrap_or_default(),
                release_status: r.release_status.clone().unwrap_or_default(),
                release_types: r.release_types.clone(),
                media: r.media.clone().unwrap_or_default(),
                disc_number: r.disc_number.unwrap_or(0),
                disc_total: r.disc_total.unwrap_or(0),
                asin: r.asin.clone().unwrap_or_default(),
                release_country: r.release_country.clone().unwrap_or_default(),
                script: r.script.clone().unwrap_or_default(),
                language: r.language.clone().unwrap_or_default(),
                release_id: r.id.clone(),
                disc_id: disc_id.to_string(),
                recording_id: track
                    .and_then(|t| t.recording_id.as_deref())
                    .unwrap_or_default()
                    .to_string(),
                track_id: track
                    .and_then(|t| t.track_id.as_deref())
                    .unwrap_or_default()
                    .to_string(),
                artist_ids: track.map(|t| t.artist_ids.clone()).unwrap_or_default(),
                album_artist_ids: r.album_artist_ids.clone(),
                release_group_id: r.release_group_id.clone().unwrap_or_default(),
                isrcs: track.map(|t| t.isrcs.clone()).unwrap_or_default(),
            }
        })
        .unwrap_or_default()
}

/// An encoder backend with its command templates (from the original's
/// helpers.py). Placeholders: `%o` output, `%i` input WAV (`-` for OTF),
/// `%n` track number, `%d` device, `%r` bitrate (× factor), `%q` VBR quality,
/// and pretags `%t/%a/%l/%g/%y` (only when `can_pretag`).
#[derive(Clone, Debug)]
pub struct EncoderSpec {
    pub name: &'static str,
    pub ext: &'static str,
    pub cbr_cmd: &'static str,
    pub vbr_cmd: &'static str,
    pub otf_cmd: &'static str,
    pub vbr_otf_cmd: &'static str,
    pub can_pretag: bool,
    pub bitrate_factor: u32,
    pub inverse_quality: bool,
}

/// Built-in encoder helpers (original helpers.py). `flac` has no CBR variant
/// upstream, so its CBR command falls back to the VBR one.
pub fn encoder_spec(name: &str) -> Result<EncoderSpec, PipelineError> {
    let spec = match name {
        "oggenc" => EncoderSpec {
            name: "oggenc",
            ext: ".ogg",
            cbr_cmd: "oggenc -o %o -b %r %i",
            vbr_cmd: "oggenc -o %o -q %q %i",
            otf_cmd: "oggenc -o %o -b %r -",
            vbr_otf_cmd: "oggenc -o %o -q %q -",
            can_pretag: true,
            bitrate_factor: 1,
            inverse_quality: false,
        },
        "lame" => EncoderSpec {
            name: "lame",
            ext: ".mp3",
            cbr_cmd: "lame --preset cbr %r --strictly-enforce-ISO %i %o",
            vbr_cmd: "lame --preset standard --vbr-new --nohist --strictly-enforce-ISO %i %o",
            otf_cmd: "lame --preset cbr %r --strictly-enforce-ISO - %o",
            vbr_otf_cmd: "lame --preset standard --vbr-new --nohist --strictly-enforce-ISO - %o",
            can_pretag: false,
            bitrate_factor: 1,
            inverse_quality: true,
        },
        "flac" => EncoderSpec {
            name: "flac",
            ext: ".flac",
            cbr_cmd: "flac -o %o %i",
            vbr_cmd: "flac -o %o %i",
            otf_cmd: "flac --force-raw-format --endian=big --sign=signed --channels 2 --bps 16 --sample-rate 44100 -o %o -",
            vbr_otf_cmd: "flac --force-raw-format --endian=big --sign=signed --channels 2 --bps 16 --sample-rate 44100 -o %o -",
            can_pretag: false,
            bitrate_factor: 1,
            inverse_quality: false,
        },
        "fdkaac" => EncoderSpec {
            name: "fdkaac",
            ext: ".m4a",
            cbr_cmd: "fdkaac --moov-before-mdat --bitrate-mode 0 --bitrate %r -o %o %i",
            vbr_cmd: "fdkaac --moov-before-mdat --bitrate-mode 5 -o %o %i",
            otf_cmd: "fdkaac --moov-before-mdat --bitrate-mode 0 --bitrate %r -o %o -",
            vbr_otf_cmd: "fdkaac --moov-before-mdat --bitrate-mode 5 -o %o -",
            can_pretag: false,
            bitrate_factor: 1,
            inverse_quality: false,
        },
        other => return Err(PipelineError::UnknownEncoder(other.to_string())),
    };
    Ok(spec)
}

/// A built-in encoder target: name, output ext, installed state here, and the
/// install hint for the detected package manager (apt/pacman/dnf; generic
/// "not installed" when none is found).
#[derive(Clone, Debug, serde::Serialize)]
pub struct EncoderTarget {
    pub name: &'static str,
    pub ext: &'static str,
    pub installed: bool,
    pub hint: String,
}

const ENCODER_TARGETS: &[(&str, &str, &str)] = &[
    ("oggenc", ".ogg", "vorbis-tools"),
    ("flac", ".flac", "flac"),
    ("lame", ".mp3", "lame"),
    ("fdkaac", ".m4a", "fdkaac"),
];

fn which(name: &str) -> bool {
    let Ok(path) = std::env::var("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|d| d.join(name).is_file())
}

/// The first available package manager + its install command prefix.
fn package_manager() -> Option<&'static str> {
    for pm in ["apt", "pacman", "dnf"] {
        if which(pm) {
            return Some(pm);
        }
    }
    None
}

fn pm_install_cmd(pm: &str) -> &'static str {
    match pm {
        "pacman" => "pacman -S",
        "dnf" => "dnf install",
        _ => "apt install",
    }
}

/// Probe the built-in encoder targets: installed state + PM-aware hint.
pub fn encoder_targets() -> Vec<EncoderTarget> {
    let pm = package_manager();
    ENCODER_TARGETS
        .iter()
        .map(|(name, ext, pkg)| EncoderTarget {
            name,
            ext,
            installed: which(name),
            hint: match pm {
                Some(pm) => format!("{} {pkg}", pm_install_cmd(pm)),
                None => format!("not installed ({pkg})"),
            },
        })
        .collect()
}

/// Substitute placeholders in a command template and build the argv vector.
/// `out` is the encoder's output path (`%o`) — callers pass a unique temp
/// path so the encode can be validated and then published atomically.
pub fn build_command(
    template: &str,
    item: &TodoItem,
    spec: &EncoderSpec,
    opts: &Options,
    meta: &TrackMeta,
    workdir: &Path,
    otf: bool,
    out: &Path,
) -> Vec<String> {
    let inp = if otf {
        "-".to_string()
    } else {
        item.wav_path(workdir).to_string_lossy().into_owned()
    };
    let quality = if spec.inverse_quality {
        (10 - opts.quality.clamp(-1, 10)).min(9) as f64
    } else {
        opts.quality as f64
    };
    let mut args = Vec::new();
    for token in template.split_whitespace() {
        let mut arg = token
            .replace("%o", &out.to_string_lossy())
            .replace("%i", &inp)
            .replace("%n", &item.number.to_string())
            .replace("%d", &opts.device)
            .replace("%r", &(opts.bitrate * spec.bitrate_factor).to_string())
            .replace("%q", &format!("{quality:.3}"));
        if spec.can_pretag {
            arg = arg
                .replace("%t", &meta.title)
                .replace("%a", &meta.artist)
                .replace("%l", &meta.album)
                .replace("%g", &meta.genre)
                .replace("%y", &meta.year);
        }
        args.push(arg);
    }
    args
}

/// Build the cdparanoia ripper command (device mode). `out` is the output WAV
/// path (`%o`); the OTF template pipes the ripper's stdout into the encoder
/// (no `%o`), so `out` is unused there.
pub fn rip_command(opts: &Options, item: &TodoItem, out: &Path, otf: bool) -> Vec<String> {
    // -Z disables all paranoia checking (the binary mirror of the lib
    // backend's DISABLE mode)
    let disable = if opts.paranoia == crate::config::ParanoiaMode::Disable {
        " -Z"
    } else {
        ""
    };
    let template = if otf {
        "cdparanoia --abort-on-skip -e -d %d %n -R -"
    } else {
        "cdparanoia --abort-on-skip -d %d %n %o"
    };
    let template = format!("{template}{disable}");
    template
        .split_whitespace()
        .map(|token| {
            token
                .replace("%d", &opts.device)
                .replace("%n", &item.number.to_string())
                .replace("%o", &out.to_string_lossy())
        })
        .collect()
}

/// Prefix an argv vector with `nice -n <level>` when `nice != 0`. The
/// original uses `os.nice()` in the child; the port uses the `nice` utility
/// (portable, no libc dependency).
pub fn apply_nice(mut args: Vec<String>, nice: i32) -> Vec<String> {
    if nice != 0 {
        let mut prefixed = vec!["nice".to_string(), "-n".to_string(), nice.to_string()];
        prefixed.append(&mut args);
        prefixed
    } else {
        args
    }
}

/// Parse the first field of `/proc/loadavg`-style text.
pub fn parse_loadavg(s: &str) -> Option<f64> {
    s.split_whitespace().next().and_then(|f| f.parse().ok())
}

/// Read the 1-minute load average; `None` where `/proc` is unavailable.
pub fn loadavg() -> Option<f64> {
    parse_loadavg(&std::fs::read_to_string("/proc/loadavg").ok()?)
}

/// Read one track from a CDDA image into a standard 44-byte-header PCM WAV.
///
/// Image formats: `.wav` (44.1 kHz/16-bit/stereo, PCM copied) and
/// `.bin`/`.raw`/`.cdr` (raw big-endian 16-bit stereo CDDA, byte-swapped to
/// little-endian for the WAV). The track's whole region (pregap + audio) is
/// written. Returns the number of PCM bytes written.
pub fn extract_track_to_wav(
    image: &Path,
    entry: &TocEntry,
    wav: &Path,
) -> Result<u64, PipelineError> {
    let ext = image
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !matches!(ext.as_str(), "wav" | "bin" | "raw" | "cdr") {
        return Err(PipelineError::BadImage(ext));
    }
    let is_wav_image = ext == "wav";
    let pcm_bytes = entry.region_length() * todo::CDDA_BLOCKSIZE;

    let data = std::fs::read(image).map_err(|source| PipelineError::Io {
        path: image.to_path_buf(),
        source,
    })?;
    let start = entry.region_start() * todo::CDDA_BLOCKSIZE + if is_wav_image { 44 } else { 0 };
    let end = start + pcm_bytes;
    if end > data.len() as u64 {
        return Err(PipelineError::Io {
            path: image.to_path_buf(),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "image too small for track {}: need {end} bytes, have {}",
                    entry.number,
                    data.len()
                ),
            ),
        });
    }
    let mut pcm = data[start as usize..end as usize].to_vec();
    // raw CDDA is big-endian; WAV PCM is little-endian → swap for raw images
    if !is_wav_image {
        for pair in pcm.chunks_exact_mut(2) {
            pair.swap(0, 1);
        }
    }

    let out = wav_from_pcm(&pcm);
    std::fs::write(wav, out).map_err(|source| PipelineError::Io {
        path: wav.to_path_buf(),
        source,
    })?;
    Ok(pcm.len() as u64)
}

/// Build a standard 44-byte-header PCM WAV (44.1 kHz / 16-bit / stereo) from
/// little-endian PCM bytes. Shared by the image and device library readers so
/// both produce identical WAV output.
pub fn wav_from_pcm(pcm: &[u8]) -> Vec<u8> {
    let data_size = pcm.len() as u32;
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + pcm.len() as u32).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&2u16.to_le_bytes()); // 2 channels
    out.extend_from_slice(&44100u32.to_le_bytes()); // sample rate
    out.extend_from_slice(&176400u32.to_le_bytes()); // byte rate
    out.extend_from_slice(&4u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_size.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

/// Read one track from a CD device into a standard WAV using the in-process
/// libparanoia backend (no external binary): identify + open the drive, then
/// delegate to [`read_track_to_wav`]. The library counterpart of the image
/// reader. Only available with the `system-paranoia` feature; without it,
/// device reads use the external ripper binary.
#[cfg(system_paranoia)]
/// Per-track live DAE progress: track number → (sectors read, total sectors).
/// Recorded from the paranoia read callback ([`read_track_to_wav`]) and
/// overlaid onto snapshots by the periodic progress emitter in [`Pipeline::run`]
/// while a track is reading.
pub type ProgressMap = std::collections::HashMap<u32, (usize, usize)>;

/// Correction-timeline bucket width in sectors (1 s of CDDA audio).
pub const CORR_BUCKET_SECTORS: u64 = 75;

/// Binned correction timeline: `(bucket, [(label, count), …])`, sorted by
/// bucket then label. The positional counterpart of the label histogram:
/// x = track-relative sector (`bucket * 75`), so the UI can show *where*
/// along the track paranoia corrected, not just how much.
pub type CorrBuckets = Vec<(u64, Vec<(String, usize)>)>;

/// Raw callback events `(track-relative bucket, label)` → [`CorrBuckets`].
fn bucketize(events: &[(u64, &'static str)]) -> CorrBuckets {
    let mut m: std::collections::BTreeMap<u64, std::collections::BTreeMap<String, usize>> =
        std::collections::BTreeMap::new();
    for &(b, l) in events {
        *m.entry(b).or_default().entry(l.to_string()).or_default() += 1;
    }
    m.into_iter()
        .map(|(b, labels)| (b, labels.into_iter().collect()))
        .collect()
}

/// Flat label histogram over all buckets (the share strip + summaries).
fn flat_counts(buckets: &CorrBuckets) -> Vec<(String, usize)> {
    let mut m: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for (_, labels) in buckets {
        for (l, c) in labels {
            *m.entry(l.clone()).or_default() += c;
        }
    }
    m.into_iter().collect()
}

/// Format paranoia correction counts ("read"/"verify" excluded — the fixup
/// events *are* the corrected reads) as `label=count, …`, sorted by label.
/// Empty input → empty string (nothing corrected).
fn fmt_corrections(buckets: &CorrBuckets) -> String {
    let mut v: Vec<(String, usize)> = flat_counts(buckets)
        .into_iter()
        .filter(|(l, _)| !matches!(l.as_str(), "read" | "verify"))
        .collect();
    v.sort_unstable_by_key(|(l, _)| l.clone());
    v.iter()
        .map(|(l, c)| format!("{l}={c}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Sector range (start, end) of the buckets carrying `worst`, clamped to
/// `total` — the progress line's worst region.
fn worst_region(buckets: &CorrBuckets, worst: &str, total: u64) -> Option<(u64, u64)> {
    let bs: Vec<u64> = buckets
        .iter()
        .filter(|(_, labels)| labels.iter().any(|(l, _)| l.as_str() == worst))
        .map(|&(b, _)| b)
        .collect();
    let first = *bs.iter().min()?;
    let last = *bs.iter().max()?;
    Some((
        first * CORR_BUCKET_SECTORS,
        ((last + 1) * CORR_BUCKET_SECTORS).min(total),
    ))
}

/// CDDA sector → `MM:SS` (75 sectors per second).
fn mmss(sector: u64) -> String {
    let s = sector / CORR_BUCKET_SECTORS;
    format!("{:02}:{:02}", s / 60, s % 60)
}

pub fn read_device_track_to_wav(
    device: &Path,
    entry: &TocEntry,
    wav: &Path,
    prog: &Arc<Mutex<ProgressMap>>,
    track: u32,
    abort_flag: &Arc<AtomicBool>,
    paranoia_mode: crate::cdda::ParanoiaMode,
    corr: &Arc<Mutex<Vec<(u64, &'static str)>>>,
) -> Result<u64, PipelineError> {
    let device_str = device.to_string_lossy();
    let mut drive = CddaDrive::identify(&device_str, false).map_err(|e| PipelineError::Cdda {
        device: device.to_path_buf(),
        message: e.to_string(),
    })?;
    drive.open().map_err(|e| PipelineError::Cdda {
        device: device.to_path_buf(),
        message: e.to_string(),
    })?;
    read_track_to_wav(
        &mut drive,
        entry,
        wav,
        prog,
        track,
        abort_flag,
        paranoia_mode,
        corr,
    )
}

/// Read `entry`'s region from an already-opened `drive` with full paranoia
/// error correction and write it as a standard WAV; returns the PCM byte
/// count. libparanoia returns samples normalized to the host endianness, so
/// they serialize directly as little-endian WAV PCM. Available with the
/// `system-paranoia` feature.
#[cfg(system_paranoia)]
pub fn read_track_to_wav(
    drive: &mut CddaDrive,
    entry: &TocEntry,
    wav: &Path,
    prog: &Arc<Mutex<ProgressMap>>,
    track: u32,
    abort_flag: &Arc<AtomicBool>,
    paranoia_mode: crate::cdda::ParanoiaMode,
    corr: &Arc<Mutex<Vec<(u64, &'static str)>>>,
) -> Result<u64, PipelineError> {
    use crate::cdda::CddaParanoia;

    let device_path = drive.device().to_path_buf();
    let cdda_err = |message: String| PipelineError::Cdda {
        device: device_path.clone(),
        message,
    };

    // run paranoia correction over the track's region (start block → length
    // blocks) at the configured level (full = default; disable = fast testing)
    let mut paranoia = CddaParanoia::init(drive).map_err(|e| cdda_err(e.to_string()))?;
    paranoia.modeset(paranoia_mode);
    // device gate: reads run on spawn_blocking threads and track tasks race
    // them against aborts, so an aborted run's reader can outlive its track
    // task (state Ready, locks released) and the next run's reader starts
    // seeking while the previous one still reads — the gate serializes disc
    // access so two readers never fight over the drive
    static DEVICE_GATE: Mutex<()> = Mutex::new(());
    let _gate = DEVICE_GATE.lock().unwrap_or_else(|e| e.into_inner());
    // interprocess + per-device: flock the device node itself (advisory),
    // held for the read's duration — the start-time drive lock can be
    // released while an aborted reader still seeks, and workdir-rooted
    // locks cannot exclude another workdir targeting the same device.
    // Best-effort: a missing/unopenable device warns and proceeds under
    // the in-process gate alone.
    let dev_flock = match crate::lock::FileLock::lock_blocking(&device_path) {
        Ok(l) => Some(l),
        Err(e) => {
            eprintln!(" *warning* device flock '{}': {e}", device_path.display());
            None
        }
    };
    let _dev_flock = dev_flock;
    // live progress: the per-sector loop index in read_track (the C callback
    // is atom-based, not per-sector); record the sector fraction for the
    // periodic snapshot overlay
    let prog_cb = prog.clone();
    // correction timeline: the C callback is event-driven (one call per
    // status event) and carries the event's sector — the only record of what
    // the disc forced paranoia to correct *and where*. Bucketed at 1 s,
    // track-relative (the read seeks to `region_start`). Cleared per track.
    corr.lock().unwrap().clear();
    let corr_cb = corr.clone();
    let samples = paranoia
        .read_track(
            entry.region_start() as i64,
            entry.region_length() as i64,
            &mut |ev, pos| {
                // libparanoia reports event positions in samples (sector ×
                // CD_FRAMEWORDS), including its own lookbehind before the
                // region: convert to track-relative sectors, then bucket
                let sec = (pos as u64) / crate::cdda_sys::CD_FRAMEWORDS as u64;
                let rel = sec.saturating_sub(entry.region_start());
                corr_cb
                    .lock()
                    .unwrap()
                    .push((rel / CORR_BUCKET_SECTORS, ev.label()));
            },
            &mut |done, total| {
                prog_cb.lock().unwrap().insert(track, (done, total));
                // an abort stops the device read mid-track instead of
                // waiting it out (the read runs in spawn_blocking, where the
                // watch race cannot cancel it)
                !abort_flag.load(Ordering::Relaxed)
            },
        )
        .map_err(|e| cdda_err(e.to_string()))?;

    // libparanoia hands back host-endian i16 samples; little-endian bytes are
    // standard WAV PCM.
    let pcm: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    let out = wav_from_pcm(&pcm);
    std::fs::write(wav, out).map_err(|source| PipelineError::Io {
        path: wav.to_path_buf(),
        source,
    })?;
    Ok(pcm.len() as u64)
}

/// Per-track final status for the run report.
#[derive(Clone, Debug)]
pub struct TrackReport {
    pub number: u32,
    pub name: String,
    pub dae: DaeStatus,
    pub enc: EncStatus,
}

/// Result of a pipeline run.
#[derive(Clone, Debug)]
pub struct Report {
    pub workdir: PathBuf,
    pub tracks: Vec<TrackReport>,
    pub errors: usize,
    /// Whether the run was aborted (the user stopped it): the tab returns to
    /// Ready so a later Start resumes the incomplete tracks.
    pub aborted: bool,
}

/// Per-track status for UI rendering.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct TrackStatus {
    pub number: u32,
    pub name: String,
    /// Track length from the TOC, formatted `MM:SS.FF` (CDDA frames as the
    /// fractional part) for display after the name.
    pub length: String,
    /// TOC block offset of the track's audio start — the absolute axis
    /// origin for the correction timeline's absolute-time axis.
    pub start: u64,
    /// Track length in TOC blocks — the timeline's x range.
    pub sectors: u64,
    pub dae: DaeStatus,
    pub enc: EncStatus,
    /// Live DAE progress (0.0..=1.0, the sector fraction reported by the
    /// paranoia read callback) while the track is reading; `None` otherwise.
    pub progress: Option<f64>,
    /// Paranoia correction summary for this track's read (fixup-event counts,
    /// `label=count, …`): what the disc forced paranoia to correct. Set while
    /// reading and kept once done; `None` when nothing was corrected.
    pub corrections: Option<String>,
    /// The full correction histogram as `[[label, count], …]` — the graphical
    /// strip's data (read included: the plain-read base). Same lifecycle as
    /// `corrections`; the library aggregates the persisted rows instead.
    pub correction_counts: Option<Vec<(String, usize)>>,
    /// Binned correction timeline (`[[bucket, [[label, count], …]], …]`):
    /// where along the track each class happened (bucket × 75 sectors, the
    /// read's own callback positions). Same lifecycle as `correction_counts`;
    /// the live strip and the post-rip modal render it.
    pub correction_timeline: Option<CorrBuckets>,
    /// Worst correction class for this track's read (severity order,
    /// [`crate::cdda::SEVERITY`]) — colors the track's circle. `None` when
    /// nothing was recorded.
    pub worst: Option<String>,
    /// The most recent stage failure reason for this track (e.g. "encoder
    /// failed for track 1: exit status: 127"), so the UI can show *why* it
    /// failed, not just that it did. `None` while no stage has failed.
    pub error: Option<String>,
    /// Whether the track is selected for processing (the web UI checkbox).
    pub selected: bool,
    /// Final (templated) workdir-relative path of the encoded file, set once
    /// the track is finalized; lets a runtime refresh find finished files to
    /// re-tag/re-embed. `None` until finalized.
    pub path: Option<PathBuf>,
}

/// A snapshot of the pipeline state, emitted on the status stream for UIs.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct StatusSnapshot {
    pub workdir: PathBuf,
    pub disc_id: String,
    pub release: Option<Release>,
    pub tracks: Vec<TrackStatus>,
    /// Whether the paranoia correction is disabled (fast testing mode): the
    /// UI shows a clear visual hint while it is on, because scratched discs
    /// then rip imperfectly.
    pub no_paranoia: bool,
    /// The most recent refresh/control error, if any (rendered as a
    /// dismissible banner by the web UI). `None` when the last operation
    /// succeeded (or nothing has failed yet).
    pub last_error: Option<String>,
}

/// Build the UI track list: one entry per **audio** track in the TOC (the
/// checkbox rows), flagged `selected` iff it's in the todo (being processed).
/// Unselected tracks show Pending (they're not processed this run). Names
/// resolve to the release title when known, else the working stem. Shared by
/// the pipeline's live snapshot and the session's initial snapshot.
pub fn build_track_statuses(
    toc: &Toc,
    items: &[TodoItem],
    release: Option<&Release>,
    disc_id: &str,
    db: Option<&crate::db::Db>,
) -> Vec<TrackStatus> {
    toc.entries
        .iter()
        .filter(|e| e.is_ripped())
        .map(|e| {
            let number = e.number;
            let item = items.iter().find(|i| i.number == number);
            let title = track_meta(release, number, disc_id).title;
            // seed persisted correction data (durable rows) so the circles
            // and strips survive a reload instead of going gray
            let (counts, timeline, worst) = db
                .and_then(|db| db.correction_for(disc_id, number))
                .map(|row| {
                    let counts: Vec<(String, usize)> =
                        serde_json::from_str(&row.counts).unwrap_or_default();
                    let timeline: CorrBuckets = row
                        .timeline
                        .as_deref()
                        .and_then(|t| serde_json::from_str(t).ok())
                        .unwrap_or_default();
                    let worst = crate::cdda::worst_label(counts.iter().map(|(l, _)| l.as_str()))
                        .map(|w| w.to_string());
                    (counts, timeline, worst)
                })
                .unwrap_or_default();
            TrackStatus {
                number,
                name: if title.is_empty() {
                    format!("track_{number:02}")
                } else {
                    title
                },
                length: CDTime::from_blocks(e.length).to_display_string(),
                start: e.start,
                sectors: e.length,
                dae: item.map(|i| i.dae).unwrap_or_default(),
                enc: item.map(|i| i.enc).unwrap_or_default(),
                progress: None,
                corrections: None,
                correction_counts: Some(counts).filter(|c| !c.is_empty()),
                correction_timeline: Some(timeline).filter(|t| !t.is_empty()),
                worst,
                selected: item.is_some(),
                error: None,
                path: None,
            }
        })
        .collect()
}

/// Seed todo items from on-disk artifacts (resume): a previous run's artifact
/// counts only if it validates as audio of the right format/length. Shared by
/// the pipeline run and the session's pre-Start snapshot so badges match disk.
pub fn seed_resume(
    items: &mut [TodoItem],
    toc: &Toc,
    opts: &Options,
    spec: &EncoderSpec,
    release: Option<&Release>,
    disc_id: &str,
) {
    let ext = spec.ext.trim_start_matches('.');
    let rules_full = opts.naming_rules();
    let mut rules = rules_full.clone();
    if opts.artifacts_with_tracks {
        // the album dir (the renamed template dir) already carries the
        // template: tracks are placed flat inside it
        rules.dir_template = String::new();
    }
    for item in items.iter_mut() {
        let meta = track_meta(release, item.number, disc_id);
        let entry = toc.entries.iter().find(|e| e.number == item.number);
        // candidate artifact locations: with artifacts_with_tracks the tracks
        // live in the album dir (the renamed template dir); the workdir root
        // is always checked too (a pipeline whose workdir *is* the root — a
        // scratch dir before the template rename — leaves artifacts flat)
        let mut bases = Vec::new();
        if opts.artifacts_with_tracks {
            bases.push(
                opts.workdir.join(
                    naming::dir_parts(&rules_full.dir_template, &meta, item.number, &rules_full)
                        .join("/"),
                ),
            );
        }
        bases.push(opts.workdir.clone());
        // the DAE region length (pregap + audio): the expected length the
        // validator checks against
        let expected_blocks = entry.map(|e| e.pregap + e.length).unwrap_or(0);
        // resume gate: a previous run's artifact counts only if it validates
        // as audio of the right format and expected length, not merely "exists
        // and looks complete" — a truncated or wrong-length leftover is
        // re-ripped instead of silently kept
        'resume: for base in &bases {
            let working = item.encoded_path(base, spec.ext);
            let templated = base.join(naming::track_rel_path(&rules, &meta, item.number, ext));
            if crate::audio::validate(&working, ext, expected_blocks).is_ok()
                || crate::audio::validate(&templated, ext, expected_blocks).is_ok()
            {
                item.dae = DaeStatus::Done;
                item.enc = EncStatus::Done;
                break 'resume;
            }
            if let Some(e) = entry {
                let wav = item.wav_path(base);
                let wav_templated =
                    base.join(naming::track_rel_path(&rules, &meta, item.number, "wav"));
                if crate::audio::validate(&wav, "wav", e.pregap + e.length).is_ok()
                    || crate::audio::validate(&wav_templated, "wav", e.pregap + e.length).is_ok()
                {
                    item.dae = DaeStatus::Done;
                    break 'resume;
                }
            }
        }
    }
}

/// Record a stage failure reason on the UI snapshot track, so the web UI can
/// show *why* a track failed (not just that it failed).
fn set_track_error(shared: &Arc<Mutex<StatusSnapshot>>, number: u32, msg: &str) {
    if let Some(t) = shared
        .lock()
        .unwrap()
        .tracks
        .iter_mut()
        .find(|t| t.number == number)
    {
        t.error = Some(msg.to_string());
    }
}

/// Control commands from the UI (curses keys / web controls) to the pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    /// Stop the rip (hard): cancel all in-flight and queued track work. The
    /// tab returns to Ready so a later Start resumes the incomplete tracks.
    Abort,
    /// Force a fresh metadata query (bypassing the cache), replace the live
    /// release, and re-process finished tracks (re-tag). On failure, report
    /// via `last_error` and keep the old metadata.
    RefreshMeta,
    /// Force a fresh cover-art fetch (bypassing the art cache), update the
    /// served/embedded art, and re-process finished tracks (re-embed). On
    /// failure, report via `last_error` and keep the old art.
    RefreshArt,
    /// Full refresh: metadata + cover art in one shot (the TUI `r` key).
    RefreshAll,
    /// Toggle a track's selection (the web UI checkbox): records which tracks
    /// are selected for processing. The pipeline's todo is already built, so
    /// this updates the live snapshot's selection state (it shapes the next
    /// run/resume, not the in-flight todo).
    Select { track: u32, selected: bool },
}

/// Shared abort state for the pipeline, driven by the UI's Abort control. Uses
/// a watch channel so track tasks can observe — and race against —
/// cancellation race-free.
#[derive(Clone)]
pub struct AbortState {
    tx: watch::Sender<bool>,
    /// Mirror of the watch flag as an AtomicBool: sync code (the device read
    /// loop, which races the abort inside `spawn_blocking` where a watch
    /// receiver is not practical) polls this instead.
    flag: Arc<AtomicBool>,
}

impl AbortState {
    pub fn new() -> Self {
        let (tx, _) = watch::channel(false);
        Self {
            tx,
            flag: Arc::new(AtomicBool::new(false)),
        }
    }
    /// Trigger the abort (cancels in-flight and queued track work). Uses
    /// `send_replace` so the value updates even before any subscriber exists.
    pub fn abort(&self) {
        self.flag.store(true, Ordering::Relaxed);
        self.tx.send_replace(true);
    }
    /// Whether the abort has been triggered.
    pub fn is_aborted(&self) -> bool {
        self.flag.load(Ordering::Relaxed)
    }
    /// A shared flag for sync code that cannot await a watch receiver.
    pub fn flag(&self) -> Arc<AtomicBool> {
        self.flag.clone()
    }
    /// A receiver to race against (one per task).
    pub fn subscribe(&self) -> watch::Receiver<bool> {
        self.tx.subscribe()
    }
}

impl Default for AbortState {
    fn default() -> Self {
        Self::new()
    }
}

/// Wait until the pipeline is aborted; resolves when the abort flag is set (or
/// the channel closes, in which case we return rather than hang). Used to race
/// track work against cancellation.
async fn wait_abort(mut rx: watch::Receiver<bool>) {
    while !*rx.borrow_and_update() {
        if rx.changed().await.is_err() {
            break;
        }
    }
}

/// A finished track to re-process (re-tag/re-embed) during a refresh.
struct ReprocessTrack {
    number: u32,
    meta: TrackMeta,
    path: PathBuf,
    art: Option<AlbumArt>,
    total: u32,
}

/// Apply a refresh control command: re-query / re-fetch (bypassing the
/// metadata and art caches), update the shared live state, and re-process the
/// already-finished tracks (re-tag/re-embed) so they match the refreshed data.
/// Failures are recorded in `last_error` (keeping the previous metadata/art)
/// rather than aborting the run; a success clears `last_error`.
///
/// `want_meta` forces a fresh metadata query; `want_art` forces a fresh
/// cover-art fetch. Finished tracks are re-tagged with the current release and
/// art (embedding gated by `embed_albumart`).
#[allow(clippy::too_many_arguments)]
async fn apply_refresh(
    want_meta: bool,
    want_art: bool,
    toc: &Toc,
    server: MetadataServer,
    opts: &Options,
    workdir: &Path,
    shared: &Arc<Mutex<StatusSnapshot>>,
    art_shared: &Arc<Mutex<Option<AlbumArt>>>,
    status_tx: &broadcast::Sender<StatusSnapshot>,
) {
    let ids = discid::from_toc(toc);
    let disc_id = ids.musicbrainz.clone();
    let mut errors: Vec<String> = Vec::new();

    // metadata: force a fresh query (bypass the cache)
    let new_release = if want_meta {
        let cache = crate::metadata::Cache::xdg();
        match crate::metadata::query(server, &ids, toc, &cache, true).await {
            Ok(result) => match result.releases.first() {
                Some(r) => Some(r.clone()),
                None => {
                    errors.push("metadata query matched no releases".to_string());
                    None
                }
            },
            Err(e) => {
                errors.push(format!("metadata refresh failed: {e}"));
                None
            }
        }
    } else {
        None
    };

    // art: force a fresh fetch (bypass the art cache), using the fresh release
    // when available, else the current one
    let new_art = if want_art {
        let release = new_release
            .clone()
            .or_else(|| shared.lock().unwrap().release.clone());
        match release {
            Some(rel) => {
                match crate::albumart::fetch_cover_art_files_fresh(&rel, &opts.discogs_token).await
                {
                    Some(files) => files.into_iter().next().map(|f| f.art),
                    None => {
                        errors.push("no cover art found from any provider".to_string());
                        None
                    }
                }
            }
            None => None, // no release to query art for
        }
    } else {
        None
    };

    // update the shared art state + decide the art to tag with
    if let Some(art) = &new_art {
        *art_shared.lock().unwrap() = Some(art.clone());
    }
    let art_for_tag = new_art
        .clone()
        .or_else(|| art_shared.lock().unwrap().clone());

    // apply to the shared snapshot + collect the finished tracks to re-process
    let (reprocess, snap) = {
        let mut s = shared.lock().unwrap();
        if let Some(rel) = new_release {
            s.release = Some(rel);
        }
        // keep the displayed track names in sync with the (possibly new) release
        let rel = s.release.clone();
        for t in s.tracks.iter_mut() {
            let title = track_meta(rel.as_ref(), t.number, &disc_id).title;
            if !title.is_empty() {
                t.name = title;
            }
        }
        s.last_error = if errors.is_empty() {
            None
        } else {
            Some(errors.join("; "))
        };
        let total = s.tracks.len() as u32;
        let reprocess = s
            .tracks
            .iter()
            .filter(|t| t.enc == EncStatus::Done)
            .filter_map(|t| t.path.clone().map(|path| (t.number, path)))
            .map(|(number, path)| ReprocessTrack {
                number,
                meta: track_meta(s.release.as_ref(), number, &disc_id),
                path,
                art: art_for_tag.clone(),
                total,
            })
            .collect::<Vec<_>>();
        (reprocess, s.clone())
    };
    let _ = status_tx.send(snap);

    // re-process the finished tracks (re-tag/re-embed); tagging is blocking
    // (lofty), so run it off the async runtime
    for rt in reprocess {
        let ReprocessTrack {
            number,
            meta,
            path,
            art,
            total,
        } = rt;
        let file = workdir.join(&path);
        let embed = if opts.embed_albumart { art } else { None };
        let _ = tokio::task::spawn_blocking(move || {
            tagging::tag_file(&file, &meta, number, total, embed.as_ref())
        })
        .await;
    }
}

/// The rip/encode pipeline.
pub struct Pipeline<'a> {
    toc: &'a Toc,
    opts: &'a Options,
    workdir: &'a Path,
    release: Option<Release>,
    /// Shared cover-art state: the art embedded into tracks and served at
    /// `GET /cover`. Shared with the web server (so a runtime art refresh
    /// updates what `/cover` serves) and the pipeline's control handler.
    art_shared: Arc<Mutex<Option<AlbumArt>>>,
    status_tx: broadcast::Sender<StatusSnapshot>,
    /// UI control channel (curses abort/refresh), taken by `run`.
    control_rx: Mutex<Option<mpsc::UnboundedReceiver<Control>>>,
    /// Provenance database (record artifacts per disc/track). `None` → the
    /// pipeline runs without recording (e.g. in tests).
    db: Option<Arc<Db>>,
    /// Failure-injection point for testing the write/publish paths.
    fs_failure: FsFailure,
}

impl<'a> Pipeline<'a> {
    pub fn new(toc: &'a Toc, opts: &'a Options, workdir: &'a Path) -> Self {
        let (status_tx, _) = broadcast::channel(64);
        Self {
            toc,
            opts,
            workdir,
            release: None,
            art_shared: Arc::new(Mutex::new(None)),
            status_tx,
            control_rx: Mutex::new(None),
            db: None,
            fs_failure: FsFailure::None,
        }
    }

    /// Attach the matched release (for pretags: artist/album/title/genre/year).
    pub fn with_release(mut self, release: Release) -> Self {
        self.release = Some(release);
        self
    }

    /// Attach cover art to embed into the encoded files (when `embed_albumart`).
    /// Seeds the shared art state (also served at `GET /cover`).
    pub fn with_album_art(self, art: AlbumArt) -> Self {
        *self.art_shared.lock().unwrap() = Some(art);
        self
    }

    /// Share the cover-art state with another component (e.g. the web server),
    /// so a runtime art refresh updates what it serves and embeds.
    pub fn with_shared_art(mut self, art_shared: Arc<Mutex<Option<AlbumArt>>>) -> Self {
        self.art_shared = art_shared;
        self
    }

    /// Emit status snapshots to an existing broadcast channel instead of a
    /// fresh one (used by the multi-rip session, where the tab owns the
    /// channel so the web UI can route per-disc SSE). Without this the
    /// pipeline creates its own channel in [`Pipeline::new`].
    pub fn with_status_sender(mut self, status_tx: broadcast::Sender<StatusSnapshot>) -> Self {
        self.status_tx = status_tx;
        self
    }

    /// Attach the UI control channel (curses abort/refresh keys). The
    /// receiver is taken by [`Pipeline::run`]; without it the pipeline runs
    /// unattended (no control keys).
    pub fn with_control(self, rx: mpsc::UnboundedReceiver<Control>) -> Self {
        *self.control_rx.lock().unwrap() = Some(rx);
        self
    }

    /// Attach the provenance database: the pipeline records each artifact it
    /// produces (and its removal) keyed by disc id + track number. Without it
    /// the pipeline runs without recording (provenance is best-effort).
    pub fn with_db(mut self, db: Arc<Db>) -> Self {
        self.db = Some(db);
        self
    }

    /// Set a failure-injection point (for testing the write/publish paths —
    /// see [`FsFailure`]). Production leaves it at [`FsFailure::None`].
    pub fn with_fs_failure(mut self, failure: FsFailure) -> Self {
        self.fs_failure = failure;
        self
    }

    /// Subscribe to the status stream (for UIs to render live progress).
    pub fn subscribe(&self) -> broadcast::Receiver<StatusSnapshot> {
        self.status_tx.subscribe()
    }

    /// Clone of the status channel's sender (for long-lived consumers such as
    /// the web server, which subscribes a fresh receiver per client).
    pub fn status_sender(&self) -> broadcast::Sender<StatusSnapshot> {
        self.status_tx.clone()
    }

    /// Resolve the image file path (image mode) or `None` (device mode).
    fn image_path(&self) -> Option<PathBuf> {
        match &self.opts.from_image {
            Some(Some(p)) => Some(p.clone()),
            Some(None) => self.toc.image_file().map(|p| p.to_path_buf()),
            None => None,
        }
    }

    /// Run the full pipeline. Per-track failures are captured in the report
    /// (marked `Failed`) rather than aborting the run.
    pub async fn run(&self) -> Result<Report, PipelineError> {
        // staging GC: remove jack staging temps (the `.<name>.<nonce>.part[-n]`
        // shape) left behind by crashed or interrupted runs before new work —
        // best-effort: errors are logged (a leftover temp only wastes disk;
        // nothing user-facing is at stake). Unrelated dotfiles are untouched.
        if let Ok(entries) = std::fs::read_dir(&self.workdir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if is_staging_temp(&name)
                    && let Err(e) = std::fs::remove_file(entry.path())
                {
                    eprintln!(" *warning* staging gc ({name}): {e}");
                }
            }
        }
        let spec = encoder_spec(&self.opts.encoder_name)?;
        let mut items = todo::build_todo(self.toc, self.opts.tracks.as_deref())?;
        // the MusicBrainz disc id the metadata is queried with; tagged as
        // MUSICBRAINZ_DISCID on every file
        let disc_id = discid::from_toc(self.toc).musicbrainz;
        // Detect name collisions before ripping: two tracks that render to
        // the same destination path would silently overwrite one another, so
        // surface an error rather than losing a track.
        {
            let ext = spec.ext.trim_start_matches('.');
            let mut rules = self.opts.naming_rules();
            if self.opts.artifacts_with_tracks {
                // the album dir carries the template: tracks are placed flat
                rules.dir_template = String::new();
            }
            let tracks: Vec<(u32, TrackMeta)> = items
                .iter()
                .map(|item| {
                    (
                        item.number,
                        track_meta(self.release.as_ref(), item.number, &disc_id),
                    )
                })
                .collect();
            if let Some((a, b, rel)) = naming::find_name_collision(&rules, &tracks, ext) {
                return Err(PipelineError::NameCollision {
                    track: b,
                    other: a,
                    path: rel,
                });
            }
        }
        // resume: skip tracks whose artifacts already exist (unless overwriting).
        // Check both the pre-metadata working name and the templated name, since
        // a previous run may have renamed the files.
        if !self.opts.overwrite {
            seed_resume(
                &mut items,
                self.toc,
                &self.opts,
                &spec,
                self.release.as_ref(),
                &disc_id,
            );
        }
        let image = self.image_path();
        let progress_path = self.workdir.join("jack.progress");
        // on-the-fly piping only makes sense when there is no image to read
        let otf = self.opts.otf && image.is_none();
        // lineage source for the provenance DB: the image (image mode) or the
        // device (device mode) the audio is read from
        let source_path = match image.as_deref() {
            Some(p) => p.to_string_lossy().into_owned(),
            None => self.opts.device.clone(),
        };
        let db = self.db.clone();

        let track_sem = Arc::new(Semaphore::new(
            (self.opts.read_ahead + self.opts.encoders).max(1) as usize,
        ));
        let dae_sem = Arc::new(Semaphore::new(self.opts.rippers.max(1) as usize));
        let enc_sem = Arc::new(Semaphore::new(self.opts.encoders.max(1) as usize));
        let release = self.release.clone();
        // shared live state for UI subscribers
        let shared = Arc::new(Mutex::new(StatusSnapshot {
            workdir: self.workdir.to_path_buf(),
            disc_id: disc_id.clone(),
            release: release.clone(),
            tracks: build_track_statuses(
                &self.toc,
                &items,
                release.as_ref(),
                &disc_id,
                db.as_deref(),
            ),
            no_paranoia: self.opts.paranoia == crate::config::ParanoiaMode::Disable,
            last_error: None,
        }));
        let _ = self.status_tx.send(shared.lock().unwrap().clone());

        // live DAE progress: the paranoia read callback records per-track
        // sector fractions in `prog`; a periodic task overlays them onto the
        // shared snapshot while a track is reading (stage-transition emits
        // carry no progress). Stops when the run returns.
        let prog = Arc::new(Mutex::new(ProgressMap::new()));
        // live correction timeline: (bucket, label) events recorded by the
        // read callback, overlaid onto snapshots like `prog`
        let corr = Arc::new(Mutex::new(Vec::<(u64, &'static str)>::new()));
        let progress_stop = Arc::new(AtomicBool::new(false));
        {
            let prog = prog.clone();
            let corr = corr.clone();
            let shared = shared.clone();
            let status_tx = self.status_tx.clone();
            let stop = progress_stop.clone();
            tokio::spawn(async move {
                loop {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    let snap = {
                        let mut s = shared.lock().unwrap();
                        if !s.tracks.iter().any(|t| t.dae == DaeStatus::Reading) {
                            continue;
                        }
                        let m = prog.lock().unwrap();
                        let buckets = bucketize(&corr.lock().unwrap().clone());
                        let flat = flat_counts(&buckets);
                        for t in s.tracks.iter_mut() {
                            if t.dae == DaeStatus::Reading {
                                if let Some(&(r, tot)) = m.get(&t.number) {
                                    t.progress = (tot > 0).then_some(r as f64 / tot as f64);
                                }
                                // live correction timeline while reading;
                                // never cleared, so the strip and note stay
                                // after the track finishes
                                let s = fmt_corrections(&buckets);
                                if !s.is_empty() {
                                    t.corrections = Some(s);
                                }
                                t.correction_counts = Some(flat.clone());
                                if !buckets.is_empty() {
                                    t.correction_timeline = Some(buckets.clone());
                                    t.worst = crate::cdda::worst_label(
                                        buckets
                                            .iter()
                                            .flat_map(|(_, l)| l.iter().map(|(x, _)| x.as_str())),
                                    )
                                    .map(|w| w.to_string());
                                }
                            }
                        }
                        s.clone()
                    };
                    let _ = status_tx.send(snap);
                }
            });
        }

        // pipeline control (curses keys / web controls): a handler task applies
        // UI commands — abort cancels the track work; the refresh commands
        // re-query / re-fetch (bypassing the caches), update the live shared
        // state, and re-process finished tracks. Without a control channel the
        // pipeline runs unattended.
        let abort = AbortState::new();
        // The control handler must not outlive the run: it gets a oneshot
        // shutdown signal, and its JoinHandle is joined at the end of run()
        // (a refresh re-tagging still in flight would otherwise write after
        // the report is built).
        let mut handler: Option<tokio::task::JoinHandle<()>> = None;
        let (handler_shutdown_tx, mut handler_shutdown_rx) = oneshot::channel::<()>();
        if let Some(mut control_rx) = self.control_rx.lock().unwrap().take() {
            let handler_abort = abort.clone();
            let handler_shared = shared.clone();
            let handler_tx = self.status_tx.clone();
            let handler_toc = self.toc.clone();
            let handler_server = self.opts.server.clone();
            let handler_opts = self.opts.clone();
            let handler_workdir = self.workdir.to_path_buf();
            let handler_art = self.art_shared.clone();
            handler = Some(tokio::spawn(async move {
                loop {
                    // wait for the next control command, or for run()'s
                    // shutdown signal (the handler stops even if no command
                    // ever arrives — e.g. an aborted rip with no controls)
                    let cmd = tokio::select! {
                        cmd = control_rx.recv() => cmd,
                        // run() is finishing: stop even if no command ever
                        // arrives — e.g. an aborted rip with no controls
                        // (a oneshot Receiver is a Future; &mut keeps it
                        // usable across loop iterations)
                        _ = &mut handler_shutdown_rx => None,
                    };
                    let Some(cmd) = cmd else { break };
                    let (want_meta, want_art) = match cmd {
                        Control::Abort => {
                            handler_abort.abort();
                            continue;
                        }
                        Control::Select { track, selected } => {
                            // update the live snapshot's selection state (the
                            // todo is already built; this shapes the next
                            // run/resume and keeps the checkbox in sync)
                            let snap = {
                                let mut s = handler_shared.lock().unwrap();
                                if let Some(t) = s.tracks.iter_mut().find(|t| t.number == track) {
                                    t.selected = selected;
                                }
                                s.clone()
                            };
                            let _ = handler_tx.send(snap);
                            continue;
                        }
                        Control::RefreshMeta => (true, false),
                        Control::RefreshArt => (false, true),
                        Control::RefreshAll => (true, true),
                    };
                    apply_refresh(
                        want_meta,
                        want_art,
                        &handler_toc,
                        handler_server.clone(),
                        &handler_opts,
                        &handler_workdir,
                        &handler_shared,
                        &handler_art,
                        &handler_tx,
                    )
                    .await;
                }
            }));
        }

        // total track count, captured before `items` is consumed by the loop
        let total = items.len() as u32;
        let mut set: JoinSet<Result<TrackReport, PipelineError>> = JoinSet::new();
        // TOC-ordered starts: each track waits for the previous track's start
        // signal (a oneshot chain) before it begins, so tracks start 1→2→3…
        let mut pending_start_rx: Option<oneshot::Receiver<()>> = None;
        for item in items {
            let entry = self
                .toc
                .entries
                .iter()
                .find(|e| e.number == item.number)
                .cloned()
                .expect("todo item has a TOC entry");
            let opts = self.opts.clone();
            let spec = spec.clone();
            let workdir = self.workdir.to_path_buf();
            let image = image.clone();
            let progress_path = progress_path.clone();
            let disc_id = disc_id.clone();
            let status_tx = self.status_tx.clone();
            let shared = shared.clone();
            let prog = prog.clone();
            let corr = corr.clone();
            let abort_flag = abort.flag();
            let art_shared = self.art_shared.clone();
            let source_path = source_path.clone();
            let db = db.clone();
            let fs_failure = self.fs_failure;
            let abort_rx = abort.subscribe();
            let (track_sem, dae_sem, enc_sem) =
                (track_sem.clone(), dae_sem.clone(), enc_sem.clone());
            // TOC-ordered starts: this track waits for the previous track's
            // start signal (`wait_rx`) before it begins; `start_tx` wakes the
            // next track when this one starts.
            let wait_rx = pending_start_rx.take();
            let (start_tx, next_start_rx) = oneshot::channel();
            set.spawn(async move {
                // the snapshot emitter: updates the track's row in the shared
                // live state and broadcasts it. Defined up front so even a
                // gate-abort can report the aborted states.
                let emit = {
                    let status_tx = status_tx.clone();
                    let shared = shared.clone();
                    move |dae: DaeStatus, enc: EncStatus| {
                        let snap = {
                            let mut s = shared.lock().unwrap();
                            if let Some(t) = s.tracks.iter_mut().find(|t| t.number == item.number) {
                                t.dae = dae;
                                t.enc = enc;
                            }
                            s.clone()
                        };
                        let _ = status_tx.send(snap);
                    }
                };
                // TOC-ordered start gate: hold this track until the previous
                // one has started (or abort — it is cancelled before it begins)
                if let Some(mut rx) = wait_rx {
                    tokio::select! {
                        _ = &mut rx => {}
                        _ = wait_abort(abort_rx.clone()) => {
                            emit(DaeStatus::Aborted, EncStatus::Aborted);
                            return Ok(TrackReport {
                                number: item.number,
                                name: item.name.clone(),
                                dae: DaeStatus::Aborted,
                                enc: EncStatus::Aborted,
                            });
                        }
                    }
                }
                let _track = track_sem.acquire().await.expect("track semaphore");
                // signal: this track has started (wake the next track's gate)
                let _ = start_tx.send(());
                let mut report = TrackReport {
                    number: item.number,
                    name: item.name.clone(),
                    dae: item.dae,
                    enc: item.enc,
                };
                let wav = item.wav_path(&workdir);
                // read the live release so a runtime refresh (which updates the
                // shared state) is reflected in tracks that start after it
                let meta = {
                    let s = shared.lock().unwrap();
                    track_meta(s.release.as_ref(), item.number, &disc_id)
                };
                // the final report shows the resolved title, not the working stem
                if !meta.title.is_empty() {
                    report.name = meta.title.clone();
                }
                let ev = |what: What, data: &str| {
                    ProgressEvent::new(TrackKey::Track(item.number), what, data)
                };
                // DAE stage (skipped when already complete); raced against
                // abort so a hard stop cancels the read promptly (the ripper
                // child is kill_on_drop, so it is killed when the race is lost)
                if report.dae != DaeStatus::Done {
                    // in-progress: the track is queued for a ripper slot —
                    // emit before the work so the UI leaves `pending` while
                    // it waits for (and then holds) a ripper
                    report.dae = DaeStatus::Queued;
                    emit(report.dae, report.enc);
                    let enc_now = report.enc;
                    let dae_result = tokio::select! {
                        r = async {
                            let _dae = dae_sem.acquire().await.expect("dae semaphore");
                            // acquired a ripper slot — now actively reading
                            emit(DaeStatus::Reading, enc_now);
                            let _ =
                                progress::append(&progress_path, &ev(What::DaE, "reading"));
                            if otf {
                                do_otf(
                                    &item,
                                    &spec,
                                    &opts,
                                    &workdir,
                                    &meta,
                                    entry.pregap + entry.length,
                                    fs_failure,
                                )
                                .await
                            } else {
                                do_dae(
                                    &item,
                                    &entry,
                                    image.as_deref(),
                                    &opts,
                                    &workdir,
                                    &prog,
                                    &corr,
                                    &abort_flag,
                                )
                                .await
                            }
                        } => r,
                        _ = wait_abort(abort_rx.clone()) => Err(PipelineError::Aborted),
                    };
                    match dae_result {
                        Ok(()) => {
                            report.dae = DaeStatus::Done;
                            let _ = progress::append(&progress_path, &ev(What::DaE, "done"));
                            // persist + display the paranoia corrections this
                            // read needed: a progress line (the durable record,
                            // share summary + worst region), the persisted
                            // timeline (library + post-rip modal) and the live
                            // snapshot track fields (sticky after the track
                            // finishes)
                            let buckets = bucketize(&corr.lock().unwrap().clone());
                            if !buckets.is_empty() {
                                let flat = flat_counts(&buckets);
                                // durable record: the histogram (read included
                                // — the green base) + the positional timeline,
                                // queryable by the library view
                                if let Some(db) = db.as_ref() {
                                    if let (Ok(cj), Ok(tj)) = (
                                        serde_json::to_string(&flat),
                                        serde_json::to_string(&buckets),
                                    ) {
                                        let _ =
                                            db.set_corrections(&disc_id, item.number, &cj, &tj);
                                    }
                                }
                                let worst = crate::cdda::worst_label(
                                    flat.iter().map(|(l, _)| l.as_str()),
                                )
                                .map(|w| w.to_string());
                                // live/snapshot strips (rip view + library)
                                let mut sh = shared.lock().unwrap();
                                if let Some(t) = sh
                                    .tracks
                                    .iter_mut()
                                    .find(|t| t.number == item.number)
                                {
                                    t.corrections = Some(fmt_corrections(&buckets));
                                    t.correction_counts = Some(flat.clone());
                                    t.correction_timeline = Some(buckets.clone());
                                    t.worst = worst.clone();
                                }
                                drop(sh);
                                let s = fmt_corrections(&buckets);
                                if !s.is_empty() {
                                    let mut line = format!("corrections: {s}");
                                    let region = worst.as_deref().and_then(|w| {
                                        worst_region(&buckets, w, entry.region_length())
                                    });
                                    if let (Some(w), Some((a, b))) = (worst.as_deref(), region) {
                                        line += &format!(
                                            " | worst {w} @ sector {a}–{b} ({}–{})",
                                            mmss(a),
                                            mmss(b)
                                        );
                                    }
                                    let _ = progress::append(
                                        &progress_path,
                                        &ev(What::DaE, &line),
                                    );
                                }
                            }
                            // provenance: record the artifact the DAE stage
                            // produced. OTF encodes straight from the ripper
                            // (no WAV); the two-step path writes the WAV here
                            // (the encoded file is recorded at the ENC stage).
                            if otf {
                                let enc_path = item.encoded_path(&workdir, spec.ext);
                                let settings = serde_json::json!({
                                    "quality": opts.quality,
                                    "bitrate": opts.bitrate,
                                    "vbr": opts.vbr,
                                })
                                .to_string();
                                db_record_artifact(
                                    &db,
                                    &opts.workdir,
                                    &disc_id,
                                    item.number,
                                    spec.ext.trim_start_matches('.'),
                                    &enc_path,
                                    Some(opts.encoder_name.clone()),
                                    Some(settings),
                                    &source_path,
                                )
                                .await;
                            } else {
                                db_record_artifact(
                                    &db,
                                    &opts.workdir,
                                    &disc_id,
                                    item.number,
                                    "wav",
                                    &wav,
                                    None,
                                    None,
                                    &source_path,
                                )
                                .await;
                            }
                        }
                        Err(PipelineError::Aborted) => {
                            // hard abort: keep the partial WAV, mark aborted
                            report.dae = DaeStatus::Aborted;
                        }
                        Err(e) => {
                            report.dae = DaeStatus::Failed;
                            let msg = e.to_string();
                            set_track_error(&shared, item.number, &msg);
                            let _ = progress::append(&progress_path, &ev(What::Error, &msg));
                        }
                    }
                    emit(report.dae, report.enc);
                }
                // ENC stage (skipped when complete; only_dae skips it; OTF
                // encodes inside do_otf); raced against abort so a hard stop
                // cancels the encode promptly (the encoder child is
                // kill_on_drop, so it is killed when the race is lost)
                if report.dae == DaeStatus::Done
                    && report.enc != EncStatus::Done
                    && !opts.only_dae
                    && !otf
                {
                    // queued: the WAV is ready and waiting for an encoder slot
                    report.enc = EncStatus::Queued;
                    emit(report.dae, report.enc);
                    // multi-target: run each checked encoder target in turn;
                    // the WAV is kept when keep_wavs is set, else cleaned once
                    // after all targets succeed
                    let targets: Vec<String> = if opts.targets.is_empty() {
                        vec![opts.encoder_name.clone()]
                    } else {
                        opts.targets.clone()
                    };
                    let mut all_ok = true;
                    let mut aborted = false;
                    let mut aborted_ext = spec.ext.to_string();
                    let mut last_ok_ext = spec.ext.to_string();
                    for tname in &targets {
                        let ts = match encoder_spec(tname) {
                            Ok(s) => s,
                            Err(e) => {
                                all_ok = false;
                                let msg = e.to_string();
                                set_track_error(&shared, item.number, &msg);
                                let _ = progress::append(&progress_path, &ev(What::Error, &msg));
                                continue;
                            }
                        };
                        let enc_result = tokio::select! {
                            r = async {
                                let _enc = enc_sem.acquire().await.expect("enc semaphore");
                                // encoding: the encoder slot is held (the ENC
                                // stage only runs once the DAE is done)
                                emit(DaeStatus::Done, EncStatus::Encoding);
                                let _ = progress::append(&progress_path, &ev(What::Enc, "encoding"));
                                while loadavg().map_or(false, |l| l >= opts.max_load) {
                                    tokio::time::sleep(Duration::from_secs(1)).await;
                                }
                                do_enc(
                                    &item,
                                    &ts,
                                    &opts,
                                    &workdir,
                                    &meta,
                                    entry.pregap + entry.length,
                                    fs_failure,
                                )
                                .await
                            } => r,
                            _ = wait_abort(abort_rx.clone()) => Err(PipelineError::Aborted),
                        };
                        match enc_result {
                            Ok(()) => {
                                let _ = progress::append(&progress_path, &ev(What::Enc, "done"));
                                // provenance: record the encoded artifact (derived
                                // from the WAV) per target
                                let enc_path = item.encoded_path(&workdir, ts.ext);
                                last_ok_ext = ts.ext.to_string();
                                let settings = serde_json::json!({
                                    "quality": opts.quality,
                                    "bitrate": opts.bitrate,
                                    "vbr": opts.vbr,
                                })
                                .to_string();
                                db_record_artifact(
                                    &db,
                                    &opts.workdir,
                                    &disc_id,
                                    item.number,
                                    ts.ext.trim_start_matches('.'),
                                    &enc_path,
                                    Some(tname.clone()),
                                    Some(settings),
                                    wav.to_string_lossy().as_ref(),
                                )
                                .await;
                            }
                            Err(PipelineError::Aborted) => {
                                aborted = true;
                                aborted_ext = ts.ext.to_string();
                                break;
                            }
                            Err(e) => {
                                all_ok = false;
                                let msg = e.to_string();
                                set_track_error(&shared, item.number, &msg);
                                let _ = progress::append(&progress_path, &ev(What::Error, &msg));
                            }
                        }
                    }
                    if aborted {
                        // hard abort: remove the partial output, mark aborted.
                        // Cleanup-error policy (SAFETY-RULES: never silently
                        // ignore destructive-op errors): a missing partial output
                        // is success (idempotent); any other removal error is
                        // logged as an `err` progress event.
                        report.enc = EncStatus::Aborted;
                        let partial = item.encoded_path(&workdir, &aborted_ext);
                        match tokio::fs::remove_file(&partial).await {
                            Ok(()) => {}
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                            Err(e) => {
                                let _ = progress::append(
                                    &progress_path,
                                    &ev(
                                        What::Error,
                                        &format!("abort cleanup of {}: {e}", partial.display()),
                                    ),
                                );
                            }
                        }
                    } else if all_ok {
                        report.enc = EncStatus::Done;
                        // WAV cleanup (error-surfacing): a failure here is
                        // non-fatal — the encoded output is already published —
                        // so it is logged as an `err` event rather than failing
                        // the track. Skipped when the WAV is a requested target.
                        if !opts.keep_wavs {
                            let enc_path = item.encoded_path(&workdir, &last_ok_ext);
                            if let Err(e) = cleanup_wav(
                                &workdir,
                                &wav,
                                &enc_path,
                                &last_ok_ext,
                                entry.pregap + entry.length,
                                &opts,
                                &db,
                                &disc_id,
                                item.number,
                                fs_failure,
                            )
                            .await
                            {
                                let _ = progress::append(
                                    &progress_path,
                                    &ev(What::Error, &e.to_string()),
                                );
                            }
                        }
                    } else {
                        report.enc = EncStatus::Failed;
                    }
                    emit(report.dae, report.enc);
                } else if otf && report.dae == DaeStatus::Done && report.enc != EncStatus::Done {
                    report.enc = EncStatus::Done;
                }
                // Finalize: rename to the templated name + write tags. Gated on
                // stage success — a failed or aborted DAE/ENC stage is *not*
                // finalized (the track is left in its working state for a later
                // run to retry); abort is checked first. Non-fatal: a
                // naming/tagging failure is logged as an `err` progress event.
                // The shared art state is read here so a runtime art refresh
                // (before this track finalizes) is embedded.
                if !*abort_rx.borrow() && should_finalize(report.dae, report.enc, opts.only_dae) {
                    let art = art_shared.lock().unwrap().clone();
                    match finalize_track(
                        &item,
                        &spec,
                        &opts,
                        &workdir,
                        &meta,
                        total,
                        art.as_ref(),
                        &progress_path,
                        &db,
                        &disc_id,
                    )
                    .await
                    {
                        Ok(rel) => {
                            // record the final path so a runtime refresh can find
                            // this finished file to re-tag/re-embed
                            {
                                let mut s = shared.lock().unwrap();
                                if let Some(t) =
                                    s.tracks.iter_mut().find(|t| t.number == item.number)
                                {
                                    t.path = Some(rel.clone());
                                }
                            }
                            // provenance: move the artifacts to their final
                            // templated paths (finalize_track renamed the working
                            // names). Each rename is a no-op if no artifact row
                            // matches (e.g. only_dae has no encoded file).
                            let encoded_working = item.encoded_path(&workdir, spec.ext);
                            db_rename_artifact(
                                &db,
                                &opts.workdir,
                                &disc_id,
                                item.number,
                                &encoded_working,
                                &workdir.join(&rel),
                            )
                            .await;
                            let mut rules = opts.naming_rules();
                            if opts.artifacts_with_tracks {
                                rules.dir_template = String::new();
                            }
                            let wav_rel = naming::track_rel_path(&rules, &meta, item.number, "wav");
                            let wav_working = item.wav_path(&workdir);
                            db_rename_artifact(
                                &db,
                                &opts.workdir,
                                &disc_id,
                                item.number,
                                &wav_working,
                                &workdir.join(&wav_rel),
                            )
                            .await;
                        }
                        Err(e) => {
                            let _ =
                                progress::append(&progress_path, &ev(What::Error, &e.to_string()));
                        }
                    }
                }
                emit(report.dae, report.enc);
                Ok(report)
            });
            // the next track waits for this one's start signal
            pending_start_rx = Some(next_start_rx);
        }

        let mut tracks = Vec::new();
        let mut errors = 0;
        while let Some(res) = set.join_next().await {
            match res {
                Ok(Ok(report)) => {
                    if report.dae == DaeStatus::Failed || report.enc == EncStatus::Failed {
                        errors += 1;
                    }
                    tracks.push(report);
                }
                Ok(Err(e)) => {
                    errors += 1;
                    eprintln!(" *warning* pipeline task error: {e}");
                }
                Err(e) => {
                    errors += 1;
                    eprintln!(" *warning* pipeline task panicked: {e}");
                }
            }
        }
        tracks.sort_by_key(|t| t.number);
        // the control handler must not outlive the run: signal shutdown, then
        // join it (a refresh re-tagging still in flight finishes before the
        // report is returned). Join errors are logged, never swallowed.
        let _ = handler_shutdown_tx.send(());
        if let Some(h) = handler {
            if let Err(e) = h.await {
                eprintln!(" *warning* control handler join: {e}");
            }
        }
        let _ = progress::append(
            &progress_path,
            &ProgressEvent::new(TrackKey::All, What::AllDone, "all done"),
        );
        progress_stop.store(true, Ordering::Relaxed);
        Ok(Report {
            workdir: self.workdir.to_path_buf(),
            tracks,
            errors,
            aborted: abort.is_aborted(),
        })
    }
}

/// Record an artifact in the provenance DB (best-effort; never fails the rip).
/// Runs off the async runtime (the file read for the checksum + the SQLite
/// write happen in `spawn_blocking`). `artifact` is the kind (`"wav"` or the
/// encoder's extension); `parent` is the derivation source (lineage).
async fn db_record_artifact(
    db: &Option<Arc<Db>>,
    root: &Path,
    disc_id: &str,
    track: u32,
    artifact: &str,
    path: &Path,
    encoder: Option<String>,
    settings: Option<String>,
    parent: &str,
) {
    let Some(db) = db.clone() else { return };
    let disc_id = disc_id.to_string();
    let artifact = artifact.to_string();
    // store workdir-relative paths (so the library is movable); the checksum
    // is still computed from the absolute path.
    let abs = path.to_path_buf();
    let path = rel_path(root, path);
    let parent = rel_path(root, Path::new(parent));
    let _ = tokio::task::spawn_blocking(move || {
        // The checksum is the identity gate for later replacement/deletion
        // (SAFETY-RULES: fail closed on missing checksums). A computation
        // failure is logged and recorded as `None`: the record still
        // proceeds (non-destructive), but destructive operations on a
        // None-checksum record must fail closed or backfill first.
        let checksum = match crate::db::sha256_file(&abs) {
            Ok(h) => Some(h),
            Err(e) => {
                eprintln!(
                    " *warning* checksum unavailable for '{}': {e}",
                    abs.display()
                );
                None
            }
        };
        let rec = ArtifactRecord {
            disc_id,
            track_number: track,
            artifact,
            path,
            checksum,
            encoder,
            settings,
            selected: Some(true),
            parent_path: Some(parent),
        };
        if let Err(e) = db.record_artifact(&rec) {
            eprintln!(" *warning* provenance db: {e}");
        }
    })
    .await;
}

/// A path relative to `root` when under it (else the path as-is), as a String.
fn rel_path(root: &Path, p: &Path) -> String {
    p.strip_prefix(root)
        .unwrap_or(p)
        .to_string_lossy()
        .into_owned()
}

/// Flush a file's data to stable storage before it is published or its
/// directory entry is committed (SAFETY-RULES: durability where promised).
/// Best-effort: a sync failure is logged by the caller, not fatal (the data is
/// already written; the sync only guards against a crash losing it).
fn sync_file(path: &Path) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let file = std::fs::File::open(path)?;
    // SAFETY: `file` is a valid open fd; fdatasync flushes the file's data
    // (not necessarily its metadata) to stable storage.
    let rc = unsafe { libc::fdatasync(file.as_raw_fd()) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Flush a directory's metadata to stable storage so a rename/unlink inside it
/// survives a crash. Best-effort (logged by the caller, not fatal).
fn sync_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let file = std::fs::File::open(dir)?;
    // SAFETY: `file` is a valid open directory fd; fsync flushes the
    // directory's entries (the rename/unlink) to stable storage.
    let rc = unsafe { libc::fsync(file.as_raw_fd()) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Mark an artifact deleted in the provenance DB (best-effort).
async fn db_mark_deleted(
    db: &Option<Arc<Db>>,
    root: &Path,
    disc_id: &str,
    track: u32,
    path: &Path,
) {
    let Some(db) = db.clone() else { return };
    let disc_id = disc_id.to_string();
    let path = rel_path(root, path);
    let _ = tokio::task::spawn_blocking(move || {
        if let Err(e) = db.mark_deleted(&disc_id, track, &path) {
            eprintln!(" *warning* provenance db: {e}");
        }
    })
    .await;
}

/// Whether `dst_rel` (workdir-relative) is recorded in the provenance DB as a
/// live (non-deleted) jack artifact of this disc. Used by the finalize
/// ownership pre-check: jack may replace destinations it created and tracks.
/// **Fail closed** (SAFETY-RULES: missing provenance must not authorize a
/// destructive operation): with no DB, an unreadable DB, or a failed query /
/// join, ownership cannot be verified, so the destination is treated as
/// unowned — the caller refuses the replacement and preserves the existing
/// entry rather than overwriting on a guess.
async fn destination_is_owned(db: &Option<Arc<Db>>, disc_id: &str, dst_rel: &str) -> bool {
    let Some(db) = db.clone() else {
        // no DB: ownership cannot be verified — fail closed
        return false;
    };
    let disc_id = disc_id.to_string();
    let dst_rel = dst_rel.to_string();
    match tokio::task::spawn_blocking(move || {
        match db.artifacts_for_disc(&disc_id) {
            Ok(rows) => rows.iter().any(|r| !r.deleted && r.path == dst_rel),
            // DB unreadable: fail closed — ownership cannot be verified
            Err(_) => false,
        }
    })
    .await
    {
        Ok(owned) => owned,
        // join error: fail closed
        Err(_) => false,
    }
}

/// Move an artifact to its final path in the provenance DB (best-effort), used
/// at finalize when the working name is renamed to its templated home.
async fn db_rename_artifact(
    db: &Option<Arc<Db>>,
    root: &Path,
    disc_id: &str,
    track: u32,
    old: &Path,
    new: &Path,
) {
    let Some(db) = db.clone() else { return };
    let disc_id = disc_id.to_string();
    let old = rel_path(root, old);
    let new = rel_path(root, new);
    let _ = tokio::task::spawn_blocking(move || {
        if let Err(e) = db.rename_artifact(&disc_id, track, &old, &new) {
            eprintln!(" *warning* provenance db: {e}");
        }
    })
    .await;
}

/// DAE stage: read the image into a WAV, or run the ripper (device mode). The
/// WAV is extracted into a unique temp file and published atomically to the
/// working name: the DAE runs in a non-cancellable blocking task, so writing to
/// a unique temp path means a stale or abandoned read never races a restart's
/// write to the working name (cancellation waits for the fs-writing worker).
async fn do_dae(
    item: &TodoItem,
    entry: &TocEntry,
    image: Option<&Path>,
    opts: &Options,
    workdir: &Path,
    prog: &Arc<Mutex<ProgressMap>>,
    corr: &Arc<Mutex<Vec<(u64, &'static str)>>>,
    abort_flag: &Arc<AtomicBool>,
) -> Result<(), PipelineError> {
    // only the lib backend reports live read progress (the per-sector read
    // loop); the abort flag stops that read mid-track
    let _ = prog;
    let wav = item.wav_path(workdir);
    let temp_wav = crate::fsafety::temp_path(workdir, &format!("{}.wav", item.name));
    let extracted = async {
        match image {
            Some(img) => {
                let img = img.to_path_buf();
                let entry = entry.clone();
                let tw = temp_wav.clone();
                tokio::task::spawn_blocking(move || extract_track_to_wav(&img, &entry, &tw))
                    .await
                    .map_err(|e| PipelineError::Join(e.to_string()))?
                    .map(|_| ())
            }
            None => match &opts.ripper_mode {
                // With the lib backend available, read the disc in-process and
                // fall back to the external ripper on an I/O error.
                #[cfg(system_paranoia)]
                RipperMode::Lib => {
                    let device = PathBuf::from(&opts.device);
                    let entry = entry.clone();
                    let tw = temp_wav.clone();
                    let prog_cb = prog.clone();
                    let corr_cb = corr.clone();
                    let track_no = item.number;
                    let abort_cb = abort_flag.clone();
                    let paranoia_mode = match opts.paranoia {
                        crate::config::ParanoiaMode::Full => crate::cdda::ParanoiaMode::FULL,
                        crate::config::ParanoiaMode::Disable => crate::cdda::ParanoiaMode::DISABLE,
                    };
                    let lib = tokio::task::spawn_blocking(move || {
                        read_device_track_to_wav(
                            &device,
                            &entry,
                            &tw,
                            &prog_cb,
                            track_no,
                            &abort_cb,
                            paranoia_mode,
                            &corr_cb,
                        )
                    })
                    .await
                    .map_err(|e| PipelineError::Join(e.to_string()))?;
                    match lib {
                        // the read loop stopped mid-track on abort: the partial
                        // temp never publishes (a later run re-rips from
                        // scratch); the select already marked the track
                        // Aborted, so report the abort rather than the
                        // (guaranteed-failing) validation
                        Ok(_) if abort_flag.load(Ordering::Relaxed) => {
                            let _ = crate::fsafety::remove(&temp_wav);
                            Err(PipelineError::Aborted)
                        }
                        Ok(_) => Ok(()),
                        // libparanoia could not read the disc in-process — fall
                        // back to the external ripper (cdparanoia) as a safety
                        // net
                        Err(PipelineError::Cdda { .. }) => {
                            rip_with_binary(opts, item, &temp_wav).await
                        }
                        Err(e) => Err(e),
                    }
                }
                // Without the lib backend, Lib mode uses the external ripper.
                #[cfg(not(system_paranoia))]
                RipperMode::Lib => rip_with_binary(opts, item, &temp_wav).await,
                RipperMode::Binary => rip_with_binary(opts, item, &temp_wav).await,
            },
        }
    }
    .await;
    match extracted {
        Ok(()) => {
            // validate the extracted WAV (structure + PCM sample count vs the
            // expected track length) *before* publishing: a truncated or
            // header-only read never reaches the working name (the temp is
            // cleaned up and the error surfaced, never swallowed)
            let expected_blocks = entry.pregap + entry.length;
            if let Err(e) = crate::audio::validate(&temp_wav, "wav", expected_blocks) {
                let _ = crate::fsafety::remove(&temp_wav);
                return Err(PipelineError::ValidationFailed {
                    track: item.number,
                    detail: e.to_string(),
                });
            }
            // durability: sync the temp's data before the rename publishes it,
            // so a crash after publish does not leave a zero-length file
            if let Err(e) = sync_file(&temp_wav) {
                eprintln!(" *warning* wav sync: {e}");
            }
            // publish the temp WAV atomically to the working name
            crate::fsafety::publish(&temp_wav, &wav)?;
            Ok(())
        }
        Err(e) => {
            // clean up the temp WAV on failure (best effort — it is our own
            // temp file, not user data) so no orphan is left behind
            let _ = crate::fsafety::remove(&temp_wav);
            Err(e)
        }
    }
}

/// Rip one track with the external ripper program (cdparanoia) into `out`: the
/// binary backend, and the fallback when the in-process library read hits an
/// I/O error (some drives reject plain block reads of an audio disc).
async fn rip_with_binary(opts: &Options, item: &TodoItem, out: &Path) -> Result<(), PipelineError> {
    let args = apply_nice(rip_command(opts, item, out, false), opts.nice);
    let rip = run_command(&args).await?;
    if !rip.status.success() {
        return Err(PipelineError::RipperFailed {
            track: item.number,
            status: rip.status.to_string(),
        });
    }
    Ok(())
}

/// ENC stage: encode the track's WAV into a unique temp file, validate the
/// complete output, then publish it atomically to the working name. Encoding
/// into a temp file means a failure never leaves a partial file at the
/// working name; the WAV is left in place for the run loop to clean up once
/// the publish succeeds (a source is never deleted before its replacement is
/// validated and published).
async fn do_enc(
    item: &TodoItem,
    spec: &EncoderSpec,
    opts: &Options,
    workdir: &Path,
    meta: &TrackMeta,
    expected_blocks: u64,
    fs_failure: FsFailure,
) -> Result<(), PipelineError> {
    let ext = spec.ext.trim_start_matches('.');
    // encode into a unique temp file (write-then-publish) so a failed or
    // partial encode never touches the working name
    let temp_out = crate::fsafety::temp_path(workdir, &format!("{}.{}", item.name, ext));
    let template = if opts.vbr { spec.vbr_cmd } else { spec.cbr_cmd };
    let args = apply_nice(
        build_command(template, item, spec, opts, meta, workdir, false, &temp_out),
        opts.nice,
    );
    let out = match run_command(&args).await {
        Ok(out) => out,
        Err(e) => {
            // The encode did not complete (failure or abort): remove the
            // exclusive staging file — best-effort, but errors are logged,
            // never silently ignored — and surface the original error. The
            // working name was never touched.
            if let Err(re) = crate::fsafety::remove(&temp_out) {
                eprintln!(" *warning* staging cleanup: {re}");
            }
            return Err(e);
        }
    };
    if !out.status.success() {
        // clean up the temp output, then surface the encoder failure
        if let Err(re) = crate::fsafety::remove(&temp_out) {
            eprintln!(" *warning* staging cleanup: {re}");
        }
        return Err(PipelineError::EncoderFailed {
            track: item.number,
            status: out.status.to_string(),
        });
    }
    // validate + publish atomically (temp -> working name)
    publish_encoded(
        &temp_out,
        &item.encoded_path(workdir, spec.ext),
        ext,
        expected_blocks,
        item.number,
        fs_failure,
    )
}

/// Validate a temp encoded output and publish it atomically to `final_out`.
/// Validation is format-aware (structure + sample count / duration vs the
/// expected track length), so an incomplete or truncated encode never reaches
/// the working name. On validation failure or an injected disk-full, the temp
/// file is removed and the final path is left untouched (errors are surfaced,
/// never ignored). Before the publish the temp's data is synced, and after it
/// the directory is synced, so the rename survives a crash (durability).
fn publish_encoded(
    temp_out: &Path,
    final_out: &Path,
    ext: &str,
    expected_blocks: u64,
    track: u32,
    fs_failure: FsFailure,
) -> Result<(), PipelineError> {
    if let Err(e) = crate::audio::validate(temp_out, ext, expected_blocks) {
        let _ = crate::fsafety::remove(temp_out);
        return Err(PipelineError::ValidationFailed {
            track,
            detail: e.to_string(),
        });
    }
    if fs_failure == FsFailure::EncodePublish {
        // injected disk-full at publish: clean up the temp, leave final alone
        let _ = crate::fsafety::remove(temp_out);
        return Err(PipelineError::Io {
            path: final_out.to_path_buf(),
            source: std::io::Error::new(
                std::io::ErrorKind::StorageFull,
                "injected disk-full at publish",
            ),
        });
    }
    // durability: sync the temp's data before the rename publishes it
    if let Err(e) = sync_file(temp_out) {
        eprintln!(" *warning* encoded sync: {e}");
    }
    crate::fsafety::publish(temp_out, final_out)?;
    // durability: sync the directory so the rename survives a crash
    if let Some(parent) = final_out.parent() {
        if let Err(e) = sync_dir(parent) {
            eprintln!(" *warning* dir sync: {e}");
        }
    }
    Ok(())
}

/// Clean up a track's WAV after a successful encode: mark it deleted in the
/// provenance DB (best-effort) and remove the file (error-surfacing, never
/// swallowed). Skipped when `keep_wavs` is set. With
/// [`FsFailure::WavCleanup`] the removal is simulated to fail (disk-full): the
/// WAV is left in place and the error is returned rather than ignored, so the
/// caller can log it without losing the already-published encoded output.
async fn cleanup_wav(
    workdir: &Path,
    wav: &Path,
    encoded: &Path,
    ext: &str,
    expected_blocks: u64,
    opts: &Options,
    db: &Option<Arc<Db>>,
    disc_id: &str,
    track: u32,
    fs_failure: FsFailure,
) -> Result<(), PipelineError> {
    if opts.keep_wavs {
        return Ok(());
    }
    if fs_failure == FsFailure::WavCleanup {
        // injected disk-full during cleanup: the WAV is left in place
        return Err(PipelineError::Io {
            path: wav.to_path_buf(),
            source: std::io::Error::new(
                std::io::ErrorKind::StorageFull,
                "injected disk-full during WAV cleanup",
            ),
        });
    }
    // validation gate: before deleting the source WAV, confirm the encoded
    // artifact is valid audio (structure + expected length). If it does not
    // validate, the WAV — the only known-good copy — is kept and the error is
    // surfaced, never silently discarded.
    if let Err(e) = crate::audio::validate(encoded, ext, expected_blocks) {
        return Err(PipelineError::ValidationFailed {
            track,
            detail: format!("encoded artifact failed pre-cleanup validation: {e}"),
        });
    }
    // delete the source WAV first (physically): on failure the `?` surfaces
    // it and the DB is left untouched — the DB never claims a deletion that
    // did not happen.
    crate::fsafety::remove(wav)?;
    // persist the unlink before recording it, so the deletion survives a crash
    if let Some(parent) = wav.parent() {
        if let Err(e) = sync_dir(parent) {
            eprintln!(" *warning* cleanup dir sync: {e}");
        }
    }
    // only then record the deletion in the provenance DB
    db_mark_deleted(db, workdir, disc_id, track, wav).await;
    Ok(())
}

/// Place `src` at `dest` inside the workdir: a free destination receives the
/// artifact via an atomic no-clobber publish; an occupied destination (one
/// that passed the ownership pre-check) is atomically replaced. Neither
/// branch can silently clobber an unverified existing file: the occupied
/// case re-checks that the destination is still a regular file before the
/// replacing rename. (The interprocess lock — WK-3 — excludes other jack
/// instances; concurrent *external* namespace changes are a documented
/// limitation, not an atomic compare-and-swap.)
fn place_artifact(src: &Path, dest: &Path) -> Result<(), PipelineError> {
    match crate::fsafety::publish_no_clobber(src, dest) {
        Ok(()) => Ok(()),
        Err(crate::fsafety::FsafetyError::AlreadyExists { .. }) => {
            // Occupied: replace only while the destination is still a
            // regular file (ownership was verified by the pre-check).
            crate::fsafety::check_regular_file(dest)?;
            crate::fsafety::publish(src, dest).map_err(PipelineError::from)
        }
        Err(e) => Err(e.into()),
    }
}

/// Whether a track's processing succeeded enough to finalize (rename to the
/// templated name + tag): a failed or aborted DAE/ENC stage is *not* finalized
/// (the track is left in its working state for a later run to retry). `only_dae`
/// skips the ENC stage, so the WAV alone is the artifact there.
fn should_finalize(dae: DaeStatus, enc: EncStatus, only_dae: bool) -> bool {
    let dae_ok = matches!(dae, DaeStatus::Done);
    let enc_ok = matches!(enc, EncStatus::Done) || only_dae;
    dae_ok && enc_ok
}

/// Whether `name` is a jack *staging temp* file: the `.<name>.<nonce>.part[-n]`
/// shape produced by [`crate::fsafety::temp_path`] (a leading dot, at least
/// four dot-separated segments, and a trailing `part` or `part-<digits>`).
///
/// Used by the staging GC at the start of [`Pipeline::run`] to reclaim temps
/// left behind by a crashed or interrupted run. The shape check is
/// deliberately narrow so unrelated dotfiles (`.gitignore`, `.hidden.notes`)
/// survive; the GC only ever removes files matching it, never anything a
/// user or a previous successful run published.
fn is_staging_temp(name: &str) -> bool {
    let Some(rest) = name.strip_prefix('.') else {
        return false;
    };
    let segments: Vec<&str> = rest.split('.').collect();
    // `<name>.<nonce>.part` is the shortest matching shape (three segments);
    // require at least that, so a bare `.part` or `.foo.part` is not reclaimed.
    if segments.len() < 3 {
        return false;
    }
    let last = segments[segments.len() - 1];
    if last == "part" {
        return true;
    }
    // the bounded-retry suffix of temp_path: `part-<attempt>`
    last.strip_prefix("part-")
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Post-encode finalize: move the track's artifacts from the working name
/// (`track_%02d`, flat in the workdir) to their templated relative path
/// (`<dir parts>/<stem>.<ext>`), creating subdirectories as needed, and write
/// metadata tags. Before any move, both destinations (the encoded file and
/// the WAV) are ownership-checked: jack may overwrite a destination it
/// created and tracks in the provenance DB; an unrelated file at a colliding
/// name is a hard error, so nothing is half-renamed. A `ren` progress event
/// (`old-->new-relative-path`) is emitted per rename. WAVs are renamed too
/// when present (keep_wavs or only_dae) but are not tagged.
async fn finalize_track(
    item: &TodoItem,
    spec: &EncoderSpec,
    opts: &Options,
    workdir: &Path,
    meta: &TrackMeta,
    total: u32,
    art: Option<&AlbumArt>,
    progress_path: &Path,
    db: &Option<Arc<Db>>,
    disc_id: &str,
) -> Result<PathBuf, PipelineError> {
    // cover art is embedded only when `embed_albumart` is set
    let embed_art = if opts.embed_albumart { art } else { None };
    let ext = spec.ext.trim_start_matches('.');
    let mut rules = opts.naming_rules();
    if opts.artifacts_with_tracks {
        // the album dir (the renamed template dir) already carries the
        // template: tracks are placed flat inside it
        rules.dir_template = String::new();
    }
    // final relative path from the workdir: `<dir parts>/<stem>.<ext>`
    let rel = naming::track_rel_path(&rules, meta, item.number, ext);
    let wav_rel = naming::track_rel_path(&rules, meta, item.number, "wav");
    let working_rel = format!("{}.{}", item.name, ext);

    // Containment + ownership pre-check (fail closed), verified before any
    // move so a rejection leaves the working artifacts untouched (no
    // half-finalized state):
    // - the template-derived destinations must stay inside the authorized
    //   workdir root (metadata cannot steer them outside);
    // - an occupied destination must be a regular file AND a live jack
    //   artifact of this disc in the provenance DB. No DB, an unreadable
    //   DB, or a non-regular occupant (directory, symlink) means ownership
    //   cannot be verified — the placement is refused and the existing
    //   entry is preserved (never deleted or clobbered on a guess).
    for dst_rel in [&rel, &wav_rel] {
        let dst = workdir.join(dst_rel);
        crate::fsafety::assert_contained(workdir, &dst)?;
        match std::fs::symlink_metadata(&dst) {
            Ok(m) if m.file_type().is_file() => {
                // Ownership is checked against the provenance DB, which stores
                // artifact paths relative to the *library root* (opts.workdir),
                // not the output dir — so translate dst into that coordinate
                // system before the lookup. Comparing the out_dir-relative name
                // would miss every record whenever out_dir != opts.workdir
                // (e.g. artifacts_with_tracks puts them in an album subdir),
                // wrongly refusing a verified replacement (SAFETY-RULES: a
                // matching path alone is insufficient — but a *coordinate
                // mismatch* must not fake a miss either).
                let db_rel = rel_path(&opts.workdir, &dst);
                if !destination_is_owned(db, disc_id, &db_rel).await {
                    return Err(PipelineError::DestinationNotOwned {
                        track: item.number,
                        path: dst_rel.clone(),
                    });
                }
            }
            Ok(_) => {
                return Err(PipelineError::DestinationNotRegular {
                    track: item.number,
                    path: dst_rel.clone(),
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(PipelineError::Io {
                    path: dst,
                    source: e,
                });
            }
        }
    }

    // ensure the destination subdirectory exists (idempotent; a no-op for a
    // flat layout where the parent is the workdir itself)
    if let Some(parent) = workdir.join(&rel).parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| PipelineError::Io {
                path: parent.to_path_buf(),
                source: e,
            })?;
    }

    let mut renamed = false;

    // Place the encoded file (if it exists) at its templated relative path:
    // a free destination receives it via an atomic no-clobber publish; a
    // destination that passed the ownership pre-check is atomically replaced
    // (a verified-artifact replacement — a re-rip replaces the previous
    // run's file at the templated path), so no orphan working-named file is
    // left behind.
    let encoded_src = item.encoded_path(workdir, spec.ext);
    let mut target = encoded_src.clone();
    if encoded_src.exists() && rel != working_rel {
        let dst = workdir.join(&rel);
        place_artifact(&encoded_src, &dst)?;
        target = dst;
        renamed = true;
    }

    // Place the WAV too when it exists as an artifact (keep_wavs / only_dae).
    // Errors surface like the encoded-file placement (never swallowed).
    let wav_src = item.wav_path(workdir);
    let wav_dst = workdir.join(&wav_rel);
    if wav_src.exists() && wav_rel != format!("{}.wav", item.name) {
        place_artifact(&wav_src, &wav_dst)?;
        renamed = true;
    }

    // Emit a ren progress event when we renamed an artifact: the working name
    // becomes the new workdir-relative path.
    if renamed {
        let _ = progress::append(
            progress_path,
            &ProgressEvent::new(
                TrackKey::Track(item.number),
                What::Ren,
                format!("{}-->{rel}", item.name),
            ),
        );
    }

    // Tag the encoded file (when present; WAVs are not tagged here).
    if opts.set_tag && target.exists() {
        tagging::tag_file(&target, meta, item.number, total, embed_art)
            .map_err(|e| PipelineError::Tag(e.to_string()))?;
    }
    // the final workdir-relative path of the encoded file (for the snapshot)
    Ok(PathBuf::from(rel))
}

/// OTF stage (device mode): pipe the ripper's stdout into the encoder's
/// stdin, so no intermediate WAV is written. The encoder writes into a
/// unique temp file, which is validated and then published atomically.
async fn do_otf(
    item: &TodoItem,
    spec: &EncoderSpec,
    opts: &Options,
    workdir: &Path,
    meta: &TrackMeta,
    expected_blocks: u64,
    fs_failure: FsFailure,
) -> Result<(), PipelineError> {
    let ext = spec.ext.trim_start_matches('.');
    // encode into a unique temp file (write-then-publish)
    let temp_out = crate::fsafety::temp_path(workdir, &format!("{}.{}", item.name, ext));
    // OTF pipes the ripper's stdout into the encoder (no `%o`), so the output
    // path is a placeholder here
    let rip_args = apply_nice(
        rip_command(opts, item, &item.wav_path(workdir), true),
        opts.nice,
    );
    let enc_template = if opts.vbr {
        spec.vbr_otf_cmd
    } else {
        spec.otf_cmd
    };
    let enc_args = apply_nice(
        build_command(
            enc_template,
            item,
            spec,
            opts,
            meta,
            workdir,
            true,
            &temp_out,
        ),
        opts.nice,
    );

    let mut rip = Command::new(&rip_args[0]);
    rip.args(&rip_args[1..])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        // kill the child if the OTF future is dropped (abort race lost)
        .kill_on_drop(true);
    let mut rip_child = rip.spawn().map_err(|e| PipelineError::Io {
        path: PathBuf::from(&rip_args[0]),
        source: e,
    })?;
    let mut enc = Command::new(&enc_args[0]);
    enc.args(&enc_args[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut enc_child = enc.spawn().map_err(|e| PipelineError::Io {
        path: PathBuf::from(&enc_args[0]),
        source: e,
    })?;

    // pipe the ripper's stdout into the encoder's stdin (no intermediate WAV)
    let mut ripper_out = rip_child
        .stdout
        .take()
        .ok_or_else(|| PipelineError::Join("ripper stdout unavailable".to_string()))?;
    let mut encoder_in = enc_child
        .stdin
        .take()
        .ok_or_else(|| PipelineError::Join("encoder stdin unavailable".to_string()))?;
    let copier = tokio::spawn(async move {
        let _ = tokio::io::copy(&mut ripper_out, &mut encoder_in).await;
    });

    let rip_status = rip_child
        .wait()
        .await
        .map_err(|e| PipelineError::Join(e.to_string()))?;
    copier.await.ok();
    if !rip_status.success() {
        let _ = crate::fsafety::remove(&temp_out);
        return Err(PipelineError::RipperFailed {
            track: item.number,
            status: rip_status.to_string(),
        });
    }
    let enc_out = enc_child
        .wait_with_output()
        .await
        .map_err(|e| PipelineError::Join(e.to_string()))?;
    if !enc_out.status.success() {
        let _ = crate::fsafety::remove(&temp_out);
        return Err(PipelineError::EncoderFailed {
            track: item.number,
            status: enc_out.status.to_string(),
        });
    }
    // validate + publish atomically (temp -> working name)
    publish_encoded(
        &temp_out,
        &item.encoded_path(workdir, spec.ext),
        ext,
        expected_blocks,
        item.number,
        fs_failure,
    )
}

/// Run a command (argv[0] = program) capturing stdout/stderr; error on a
/// non-zero exit.
async fn run_command(args: &[String]) -> Result<std::process::Output, PipelineError> {
    let mut cmd = Command::new(&args[0]);
    cmd.args(&args[1..])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // kill the child if the command future is dropped (abort race lost)
        .kill_on_drop(true);
    cmd.output().await.map_err(|e| PipelineError::Io {
        path: PathBuf::from(&args[0]),
        source: e,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::toc::{CdText, Media, TocEntry, TrackType};

    fn item(n: u32) -> TodoItem {
        TodoItem::new(n)
    }

    fn sample_entry() -> TocEntry {
        TocEntry {
            number: 1,
            track_type: TrackType::Audio,
            copy: true,
            preemphasis: false,
            channels: 2,
            media: Media::Image,
            image_name: Some("data.bin".into()),
            image_offset: 0,
            start: 11,
            length: 100,
            pregap: 11,
            mcn: None,
            isrc: None,
            cdtext: CdText::default(),
        }
    }

    /// A minimal structurally-valid FLAC: `fLaC` magic + a STREAMINFO block
    /// (18 bytes, 44.1 kHz / 2 ch / 16-bit, total_samples unknown so the
    /// sample-count check is skipped) + a tiny audio-frames section. Passes
    /// [`crate::audio::validate`] for any expected length.
    fn valid_flac() -> Vec<u8> {
        let mut out = b"fLaC".to_vec();
        // STREAMINFO block header: is_last=0, type=0, length=18
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x12]);
        // min block (4096), max block (4096), min frame (0), max frame (0)
        out.extend_from_slice(&[0x10, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
        // packed stream parameters: sample_rate 44100 (20b) << 44,
        // channels-1 = 1 (3b) << 41, bps-1 = 15 (5b) << 36, total_samples 0
        let packed: u64 = (44100u64 << 44) | (1u64 << 41) | (15u64 << 36);
        out.extend_from_slice(&packed.to_be_bytes());
        // terminating metadata block: is_last=1, type=1 (PADDING), length 0
        out.extend_from_slice(&[0x81, 0x00, 0x00, 0x00, 0x00]);
        // audio-frames section (non-empty, so the structural check passes)
        out.extend_from_slice(&[0x00, 0x00, 0x00]);
        out
    }

    #[test]
    fn fmt_corrections_filters_and_sorts() {
        // read/verify are the plain passes; the fixup events are the
        // corrected reads
        let b: CorrBuckets = vec![
            (1, vec![("read".to_string(), 9), ("verify".to_string(), 3)]),
            (
                2,
                vec![("scratch".to_string(), 1), ("repair".to_string(), 2)],
            ),
        ];
        assert_eq!(fmt_corrections(&b), "repair=2, scratch=1");
        let clean: CorrBuckets = vec![(0, vec![("read".to_string(), 5)])];
        assert_eq!(fmt_corrections(&clean), "");
    }

    #[test]
    fn bucketize_worst_region_and_time() {
        let events = vec![
            (4u64, "overlap"),
            (4u64, "overlap"),
            (7u64, "read"),
            (100u64, "scratch"),
        ];
        let b = bucketize(&events);
        assert_eq!(b[0], (4, vec![("overlap".to_string(), 2)]));
        assert_eq!(
            flat_counts(&b),
            vec![
                ("overlap".to_string(), 2),
                ("read".to_string(), 1),
                ("scratch".to_string(), 1)
            ]
        );
        // scratch (rank 4) outranks overlap (rank 5) in SEVERITY
        assert_eq!(
            crate::cdda::worst_label(flat_counts(&b).iter().map(|(l, _)| l.as_str())),
            Some("scratch")
        );
        assert_eq!(worst_region(&b, "overlap", 10_000), Some((300, 375)));
        assert_eq!(mmss(300), "00:04");
        assert_eq!(mmss(3_600), "00:48");
    }

    #[test]
    fn encoder_targets_probe_shapes() {
        let t = crate::pipeline::encoder_targets();
        assert_eq!(t.len(), 4, "the four built-in encoder targets");
        let exts: Vec<&str> = t.iter().map(|x| x.ext).collect();
        for want in [".ogg", ".flac", ".mp3", ".m4a"] {
            assert!(exts.contains(&want), "target ext {want}");
        }
        for x in &t {
            assert!(!x.hint.is_empty(), "install hint present for {}", x.name);
            assert_eq!(
                x.installed,
                crate::pipeline::which(x.name),
                "installed reflects PATH for {}",
                x.name
            );
        }
    }

    #[test]
    fn encoder_specs_have_extensions() {
        for name in ["oggenc", "lame", "flac", "fdkaac"] {
            let spec = encoder_spec(name).unwrap();
            assert!(!spec.ext.is_empty());
            assert!(!spec.vbr_cmd.is_empty());
        }
        assert!(encoder_spec("nope").is_err());
    }

    #[test]
    fn build_command_substitutes() {
        let opts = Options::default(); // vbr=true, quality=6, bitrate=160
        let spec = encoder_spec("oggenc").unwrap();
        let item = item(3);
        let meta = TrackMeta::default();
        let out = Path::new("/w/track_03.ogg").to_path_buf();
        let args = build_command(
            spec.vbr_cmd,
            &item,
            &spec,
            &opts,
            &meta,
            Path::new("/w"),
            false,
            &out,
        );
        // "oggenc -o %o -q %q %i"
        assert_eq!(args[0], "oggenc");
        assert_eq!(args[1], "-o");
        assert_eq!(args[2], "/w/track_03.ogg");
        assert_eq!(args[3], "-q");
        assert_eq!(args[4], "6.000");
        assert_eq!(args[5], "/w/track_03.wav");

        // OTF replaces the input with stdin
        let args = build_command(
            spec.vbr_otf_cmd,
            &item,
            &spec,
            &opts,
            &meta,
            Path::new("/w"),
            true,
            &out,
        );
        assert!(args.contains(&"-".to_string()));
    }

    #[test]
    fn build_command_cbr_and_pretag() {
        let mut opts = Options::default();
        opts.vbr = false;
        let spec = encoder_spec("fdkaac").unwrap();
        let out = Path::new("/w/track_01.m4a").to_path_buf();
        let args = build_command(
            spec.cbr_cmd,
            &item(1),
            &spec,
            &opts,
            &TrackMeta::default(),
            Path::new("/w"),
            false,
            &out,
        );
        // bitrate 160 substituted for %r
        assert!(args.contains(&"160".to_string()));
        // oggenc (can_pretag) fills pretag placeholders
        let ogg = encoder_spec("oggenc").unwrap();
        let meta = TrackMeta {
            title: "Song".into(),
            artist: "Artist".into(),
            album: "Album".into(),
            genre: "Rock".into(),
            year: "2020".into(),
            ..Default::default()
        };
        let args = build_command(
            "enc %t %a %l %g %y %o %i",
            &item(2),
            &ogg,
            &opts,
            &meta,
            Path::new("/w"),
            false,
            &Path::new("/w/track_02.ogg").to_path_buf(),
        );
        assert_eq!(args[1], "Song");
        assert_eq!(args[2], "Artist");
    }

    #[test]
    fn rip_command_device() {
        let opts = Options::default();
        // `out` is the output WAV path (%o); the device is opts.device
        let args = rip_command(&opts, &item(2), Path::new("/w/track_02.wav"), false);
        // "cdparanoia --abort-on-skip -d %d %n %o"
        assert_eq!(args[0], "cdparanoia");
        assert!(args.contains(&"-d".to_string()));
        assert!(args.contains(&"/dev/cdrom".to_string()));
        assert!(args.contains(&"2".to_string()));
        assert!(args.contains(&"/w/track_02.wav".to_string()));
        // full paranoia (default): no disable flag
        assert!(!args.contains(&"-Z".to_string()));
        // disable: the binary mirror of the lib DISABLE mode
        let mut o = opts.clone();
        o.paranoia = crate::config::ParanoiaMode::Disable;
        let args = rip_command(&o, &item(2), Path::new("/w/track_02.wav"), false);
        assert!(args.contains(&"-Z".to_string()));
    }

    #[test]
    fn apply_nice_prefixes() {
        let args = vec!["prog".to_string(), "x".to_string()];
        assert_eq!(apply_nice(args, 0), vec!["prog", "x"]);
        let niced = apply_nice(vec!["prog".to_string()], 12);
        assert_eq!(niced, vec!["nice", "-n", "12", "prog"]);
    }

    #[test]
    fn parse_loadavg_first_field() {
        assert_eq!(parse_loadavg("0.42 1.00 2.00 1/123 456"), Some(0.42));
        assert_eq!(parse_loadavg(""), None);
    }

    #[test]
    fn extract_raw_image_to_wav() {
        let dir = crate::fsafety::test_temp_dir("pipeline-img");
        // raw big-endian image: region (11 + 100) blocks = 111 * 2352 bytes
        let entry = sample_entry();
        let blocks = entry.region_length();
        let mut raw = Vec::new();
        for i in 0..blocks {
            // a known big-endian sample pattern: 0x1234 per sample
            let sample: u16 = 0x1234;
            raw.extend_from_slice(&[(i & 0xff) as u8, sample.to_be_bytes()[0]]);
            raw.extend_from_slice(&[0x00, (sample.to_be_bytes()[1])]);
        }
        // pad to full region size (each block = 2352 bytes = 1176 samples)
        raw.resize(blocks as usize * 2352, 0);
        let img = dir.join("data.bin");
        std::fs::write(&img, &raw).unwrap();

        let wav = dir.join("track_01.wav");
        let written = extract_track_to_wav(&img, &entry, &wav).unwrap();
        assert_eq!(written, blocks * 2352);
        let data = std::fs::read(&wav).unwrap();
        assert_eq!(&data[0..4], b"RIFF");
        assert_eq!(&data[8..12], b"WAVE");
        assert_eq!(&data[36..40], b"data");
        // PCM size in header == written
        let pcm_size = u32::from_le_bytes([data[40], data[41], data[42], data[43]]) as usize;
        assert_eq!(pcm_size, written as usize);
        assert_eq!(data.len(), 44 + pcm_size);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_rejects_bad_extension() {
        let dir = crate::fsafety::test_temp_dir("pipeline-bad");
        let img = dir.join("data.xyz");
        std::fs::write(&img, b"x").unwrap();
        assert!(matches!(
            extract_track_to_wav(&img, &sample_entry(), &dir.join("o.wav")),
            Err(PipelineError::BadImage(_))
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wav_from_pcm_header() {
        // the shared WAV builder: 44-byte header (44.1k/16-bit/stereo PCM)
        let pcm = vec![0x01u8, 0x02, 0x03, 0x04];
        let wav = wav_from_pcm(&pcm);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes([wav[4], wav[5], wav[6], wav[7]]), 36 + 4);
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(u32::from_le_bytes([wav[16], wav[17], wav[18], wav[19]]), 16);
        assert_eq!(u16::from_le_bytes([wav[20], wav[21]]), 1); // PCM
        assert_eq!(u16::from_le_bytes([wav[22], wav[23]]), 2); // channels
        assert_eq!(
            u32::from_le_bytes([wav[24], wav[25], wav[26], wav[27]]),
            44100
        );
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(u32::from_le_bytes([wav[40], wav[41], wav[42], wav[43]]), 4);
        assert_eq!(&wav[44..48], &pcm);
        assert_eq!(wav.len(), 44 + 4);
    }

    #[cfg(system_paranoia)]
    #[test]
    fn read_device_track_to_wav_from_fake_device() {
        let dir = crate::fsafety::test_temp_dir("pipeline-dev");
        // a track with a non-zero region start: pregap 15 + audio 100 blocks
        let entry = TocEntry {
            number: 2,
            track_type: TrackType::Audio,
            copy: true,
            preemphasis: false,
            channels: 2,
            media: Media::Cd,
            image_name: None,
            image_offset: 0,
            start: 115,
            length: 100,
            pregap: 15,
            mcn: None,
            isrc: None,
            cdtext: CdText::default(),
        };
        let region_start = entry.region_start(); // 100
        let region_blocks = entry.region_length(); // 115
        // a file standing in for the block device: big-endian CDDA, each
        // sample encodes its block so a wrong seek offset would show up
        let mut dev = Vec::new();
        for i in 0..(region_start + region_blocks) {
            for s in 0..1176u32 {
                let value = ((i as u32 * 3 + s) as u16) | 0x8000;
                dev.extend_from_slice(&value.to_be_bytes());
            }
        }
        let device = dir.join("fake_device");
        std::fs::write(&device, &dev).unwrap();

        let wav = dir.join("track.wav");
        // exercise the read+encode path through libparanoia's file-backed
        // test interface (no real hardware needed)
        let mut drive = crate::cdda::CddaDrive::identify_test(&device.to_string_lossy()).unwrap();
        drive.open().unwrap();
        let prog = Arc::new(Mutex::new(ProgressMap::new()));
        let corr = Arc::new(Mutex::new(Vec::<(u64, &'static str)>::new()));
        let written = read_track_to_wav(
            &mut drive,
            &entry,
            &wav,
            &prog,
            1,
            &Arc::new(AtomicBool::new(false)),
            crate::cdda::ParanoiaMode::FULL,
            &corr,
        )
        .unwrap();
        // the read callback recorded live progress (all sectors read) and
        // the correction timeline (read events at minimum, bucketed)
        let (reads, total) = *prog.lock().unwrap().get(&1).expect("recorded");
        assert!(reads > 0 && reads <= total, "progress {reads}/{total}");
        let events = corr.lock().unwrap().clone();
        assert!(
            events.iter().any(|(_, l)| *l == "read"),
            "timeline has read"
        );
        // buckets are track-relative: an absolute-pos read would push the
        // tail of the region (start 100 + 115 blocks) into bucket 2+
        assert!(
            events
                .iter()
                .all(|&(b, _)| b < region_blocks / CORR_BUCKET_SECTORS + 1),
            "buckets stay track-relative"
        );
        assert_eq!(written, region_blocks * 2352);
        let data = std::fs::read(&wav).unwrap();
        assert_eq!(&data[0..4], b"RIFF");
        assert_eq!(&data[8..12], b"WAVE");
        assert_eq!(&data[36..40], b"data");
        let pcm_size = u32::from_le_bytes([data[40], data[41], data[42], data[43]]) as usize;
        assert_eq!(pcm_size, written as usize);
        assert_eq!(data.len(), 44 + pcm_size);
        // first sample = value(region_start=100, s=0) = (300 as u16)|0x8000 =
        // 0x812C, byte-swapped BE→LE so the WAV holds the LE bytes [0x2C,0x81]
        let first = u16::from_le_bytes([data[44], data[45]]);
        assert_eq!(first, 0x812C);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_track_stops_when_progress_returns_false() {
        // an abort interrupts the device read mid-track: on_progress returning
        // false stops the loop and the partial samples come back Ok
        let dir = crate::fsafety::test_temp_dir("pipeline-abort");
        let entry = TocEntry {
            number: 2,
            track_type: TrackType::Audio,
            copy: true,
            preemphasis: false,
            channels: 2,
            media: Media::Cd,
            image_name: None,
            image_offset: 0,
            start: 115,
            length: 100,
            pregap: 15,
            mcn: None,
            isrc: None,
            cdtext: CdText::default(),
        };
        let region_start = entry.region_start();
        let region_blocks = entry.region_length();
        let mut dev = Vec::new();
        for i in 0..(region_start + region_blocks) {
            for s in 0..1176u32 {
                let value = ((i as u32 * 3 + s) as u16) | 0x8000;
                dev.extend_from_slice(&value.to_be_bytes());
            }
        }
        let device = dir.join("fake_device");
        std::fs::write(&device, &dev).unwrap();
        let mut drive = crate::cdda::CddaDrive::identify_test(&device.to_string_lossy()).unwrap();
        drive.open().unwrap();
        let mut paranoia = crate::cdda::CddaParanoia::init(&drive).unwrap();
        paranoia.modeset(crate::cdda::ParanoiaMode::FULL);
        let mut last = 0usize;
        let samples = paranoia
            .read_track(
                entry.region_start() as i64,
                entry.region_length() as i64,
                &mut |_, _| {},
                &mut |done, _total| {
                    last = done;
                    done < 50
                },
            )
            .unwrap();
        assert_eq!(last, 50, "the loop stopped at the abort point");
        assert_eq!(samples.len(), 50 * 1176, "only the read sectors came back");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn abort_state_set_and_query() {
        let abort = AbortState::new();
        assert!(!abort.is_aborted());
        abort.abort();
        assert!(abort.is_aborted());
        // a subscriber sees the current state
        let mut rx = abort.subscribe();
        assert!(*rx.borrow_and_update());
    }

    #[tokio::test]
    async fn wait_abort_blocks_until_abort() {
        let abort = AbortState::new();
        let rx = abort.subscribe();
        let waiter = tokio::spawn(async move {
            wait_abort(rx).await;
        });
        // give the waiter a moment to block on the not-aborted state
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiter.is_finished(), "should block while not aborted");
        abort.abort();
        waiter.await.unwrap(); // completes once aborted
    }

    #[tokio::test]
    async fn wait_abort_returns_immediately_when_already_aborted() {
        let abort = AbortState::new();
        abort.abort(); // already aborted
        let rx = abort.subscribe();
        // already aborted → completes without blocking
        tokio::time::timeout(Duration::from_millis(50), wait_abort(rx))
            .await
            .expect("should not block when already aborted");
    }

    #[tokio::test]
    async fn abort_then_resume_matches_continuous_rip() {
        // minimal 2-track TOC with short tracks; `only_dae` so the rip yields
        // WAV artifacts directly (no encoder binary needed) and the parity
        // check compares the DAE output
        let toc_entry = |number: u32, start: u64| TocEntry {
            number,
            track_type: TrackType::Audio,
            copy: true,
            preemphasis: false,
            channels: 2,
            media: Media::Image,
            image_name: Some("data.bin".into()),
            image_offset: start,
            start,
            length: 150,
            pregap: 0,
            mcn: None,
            isrc: None,
            cdtext: CdText::default(),
        };
        let toc = Toc {
            entries: vec![toc_entry(1, 0), toc_entry(2, 150)],
            end_pos: 300,
            cdtext: CdText::default(),
        };
        // deterministic raw CDDA image: 300 blocks × 2352 bytes
        let write_image = |dir: &Path| {
            let raw: Vec<u8> = (0..300u64 * 2352).map(|i| ((i * 37) % 256) as u8).collect();
            std::fs::write(dir.join("data.bin"), raw).unwrap();
        };
        let test_opts = |dir: &Path| {
            let mut opts = Options::default();
            opts.encoder_name = "flac".into();
            opts.only_dae = true; // WAV output; no encoder binary required
            opts.from_image = Some(Some(dir.join("data.bin")));
            opts.workdir = dir.to_path_buf();
            opts
        };
        // every WAV under `dir` (recursive), contents sorted for comparison
        let wav_bytes = |dir: &Path| -> Vec<Vec<u8>> {
            let mut wavs = Vec::new();
            let mut stack = vec![dir.to_path_buf()];
            while let Some(d) = stack.pop() {
                if let Ok(rd) = std::fs::read_dir(&d) {
                    for e in rd.filter_map(|e| e.ok()) {
                        let p = e.path();
                        if p.is_dir() {
                            stack.push(p);
                        } else if p.extension().map_or(false, |x| x == "wav") {
                            wavs.push(std::fs::read(&p).unwrap());
                        }
                    }
                }
            }
            wavs.sort();
            wavs
        };

        // A: a continuous rip (no abort)
        let dir_a = crate::fsafety::test_temp_dir("abort-parity-cont");
        write_image(&dir_a);
        {
            let opts = test_opts(&dir_a);
            let pipe = Pipeline::new(&toc, &opts, &dir_a);
            pipe.run().await.unwrap();
        }
        let cont_wavs = wav_bytes(&dir_a);
        assert_eq!(cont_wavs.len(), 2, "the continuous rip yields both tracks");

        // B: abort partway, then resume (a second run finishes the incomplete
        // tracks — file-based resume skips complete ones and re-rips aborted)
        let dir_b = crate::fsafety::test_temp_dir("abort-parity-resume");
        write_image(&dir_b);
        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let opts_b = test_opts(&dir_b);
        let pipe_b = Pipeline::new(&toc, &opts_b, &dir_b).with_control(control_rx);
        // run the rip, sending abort partway through (concurrently via join!,
        // so the pipeline keeps borrowing the local toc/opts/workdir)
        let (first, ()) = tokio::join!(pipe_b.run(), async {
            tokio::time::sleep(Duration::from_millis(5)).await;
            control_tx.send(Control::Abort).unwrap();
        },);
        let _ = first.unwrap();
        // resume: run the same pipeline again to finish the incomplete tracks
        let second = pipe_b.run().await.unwrap();
        assert!(!second.aborted, "the resume run completes cleanly");
        let resume_wavs = wav_bytes(&dir_b);

        // the aborted-and-resumed rip produces the same WAVs as the continuous one
        assert_eq!(
            cont_wavs, resume_wavs,
            "abort + resume matches a continuous rip"
        );
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    #[tokio::test]
    async fn db_records_artifacts_during_rip() {
        // minimal 2-track TOC, only_dae (WAV artifacts; no encoder binary
        // needed) — verifies the pipeline records each artifact to the
        // provenance DB keyed by disc id, with lineage + checksum
        let toc_entry = |number: u32, start: u64| TocEntry {
            number,
            track_type: TrackType::Audio,
            copy: true,
            preemphasis: false,
            channels: 2,
            media: Media::Image,
            image_name: Some("data.bin".into()),
            image_offset: start,
            start,
            length: 150,
            pregap: 0,
            mcn: None,
            isrc: None,
            cdtext: CdText::default(),
        };
        let toc = Toc {
            entries: vec![toc_entry(1, 0), toc_entry(2, 150)],
            end_pos: 300,
            cdtext: CdText::default(),
        };
        let dir = crate::fsafety::test_temp_dir("db-rip");
        // deterministic raw CDDA image: 300 blocks × 2352 bytes
        let raw: Vec<u8> = (0..300u64 * 2352).map(|i| ((i * 37) % 256) as u8).collect();
        std::fs::write(dir.join("data.bin"), &raw).unwrap();

        let mut opts = Options::default();
        opts.encoder_name = "flac".into();
        opts.only_dae = true; // WAV output; no encoder binary required
        opts.from_image = Some(Some(dir.join("data.bin")));
        opts.workdir = dir.clone();

        let db = Arc::new(Db::open(&dir.join("jack.db")).unwrap());
        let pipe = Pipeline::new(&toc, &opts, &dir).with_db(db.clone());
        pipe.run().await.unwrap();

        let disc_id = discid::from_toc(&toc).musicbrainz;
        let rows = db.artifacts_for_disc(&disc_id).unwrap();
        // one WAV artifact per track (only_dae: no encoded file)
        assert_eq!(rows.len(), 2, "one wav artifact per track");
        for row in &rows {
            assert_eq!(row.artifact, "wav");
            assert!(!row.deleted, "the wav is kept (only_dae)");
            assert_eq!(row.encoder, None, "the raw WAV has no encoder");
            assert!(row.checksum.is_some(), "the checksum is recorded");
            assert!(row.path.ends_with(".wav"), "path is a wav: {}", row.path);
            // lineage: derived from the image source, stored workdir-relative
            // (the image sits at the workdir root here, so the source is the
            // bare filename; an external source would stay absolute)
            assert_eq!(
                row.parent_path.as_deref(),
                Some("data.bin"),
                "lineage source is the image (workdir-relative)"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn live_status_shows_in_progress_states() {
        // minimal 2-track TOC; the encoder may or may not be installed, so
        // the encode end state is done *or* failed — the test asserts the
        // in-progress states are emitted in order per track:
        // dae: pending → reading → done; enc: pending → queued → encoding
        let toc_entry = |number: u32, start: u64| TocEntry {
            number,
            track_type: TrackType::Audio,
            copy: true,
            preemphasis: false,
            channels: 2,
            media: Media::Image,
            image_name: Some("data.bin".into()),
            image_offset: start,
            start,
            length: 150,
            pregap: 0,
            mcn: None,
            isrc: None,
            cdtext: CdText::default(),
        };
        let toc = Toc {
            entries: vec![toc_entry(1, 0), toc_entry(2, 150)],
            end_pos: 300,
            cdtext: CdText::default(),
        };
        let dir = crate::fsafety::test_temp_dir("live-status");
        // deterministic raw CDDA image: 300 blocks × 2352 bytes
        let raw: Vec<u8> = (0..300u64 * 2352).map(|i| ((i * 37) % 256) as u8).collect();
        std::fs::write(dir.join("data.bin"), &raw).unwrap();

        let mut opts = Options::default();
        opts.encoder_name = "flac".into();
        opts.from_image = Some(Some(dir.join("data.bin")));
        opts.workdir = dir.clone();

        let pipe = Pipeline::new(&toc, &opts, &dir);
        let mut rx = pipe.subscribe();
        let report = pipe.run().await.unwrap();
        assert_eq!(report.tracks.len(), 2);
        assert!(
            report.tracks.iter().all(|t| t.dae == DaeStatus::Done),
            "both tracks are ripped"
        );

        // drain the snapshots emitted during the run (FIFO, in send order)
        let mut snaps = Vec::new();
        while let Ok(s) = rx.try_recv() {
            snaps.push(s);
        }
        assert!(!snaps.is_empty(), "the run emits snapshots");
        for number in [1, 2] {
            let first = |pred: fn(&TrackStatus) -> bool| {
                snaps
                    .iter()
                    .position(|s| s.tracks.iter().any(|t| t.number == number && pred(t)))
            };
            let dae_queued = first(|t| t.dae == DaeStatus::Queued).expect("dae queued emitted");
            let reading =
                first(|t| t.dae == DaeStatus::Reading).expect("reading emitted while ripping");
            let dae_done = first(|t| t.dae == DaeStatus::Done).expect("dae done emitted");
            let enc_queued = first(|t| t.enc == EncStatus::Queued).expect("enc queued emitted");
            let encoding = first(|t| t.enc == EncStatus::Encoding).expect("encoding emitted");
            assert!(
                dae_queued < reading,
                "track {number}: dae queued precedes reading"
            );
            assert!(
                reading < dae_done,
                "track {number}: reading precedes dae done"
            );
            assert!(
                dae_done < enc_queued,
                "track {number}: dae done precedes enc queued"
            );
            assert!(
                enc_queued < encoding,
                "track {number}: enc queued precedes encoding"
            );
        }
        // the last snapshot is the final emit of the last-finishing track:
        // by then every track has reached its end state
        let last = snaps.last().unwrap();
        for t in &last.tracks {
            assert_eq!(
                t.dae,
                DaeStatus::Done,
                "final state: track {} dae done",
                t.number
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stage_failure_records_reason_on_track_status() {
        // a short image (fewer blocks than the TOC expects) fails the DAE
        // stage; the reason must land on the UI snapshot track so the web UI
        // can show *why* a stage failed, not just that it failed. Only the DAE
        // stage runs (only_dae), so no encoder binary is involved.
        let toc = test_toc(&[(0, 150)]); // expects 150 blocks
        let dir = crate::fsafety::test_temp_dir("stage-fail-reason");
        let raw: Vec<u8> = (0..100u64 * 2352).map(|i| ((i * 37) % 256) as u8).collect(); // only 100
        std::fs::write(dir.join("data.bin"), &raw).unwrap();

        let mut opts = Options::default();
        opts.encoder_name = "flac".into();
        opts.only_dae = true;
        opts.from_image = Some(Some(dir.join("data.bin")));
        opts.workdir = dir.clone();

        let pipe = Pipeline::new(&toc, &opts, &dir);
        let mut rx = pipe.subscribe();
        let report = pipe.run().await.unwrap();
        assert_eq!(
            report.tracks[0].dae,
            DaeStatus::Failed,
            "a short image fails the DAE stage"
        );

        let mut snaps = Vec::new();
        while let Ok(s) = rx.try_recv() {
            snaps.push(s);
        }
        let last = snaps.last().expect("the run emits snapshots");
        let t = last
            .tracks
            .iter()
            .find(|t| t.number == 1)
            .expect("track 1 present in the snapshot");
        let err = t
            .error
            .as_deref()
            .expect("the failure reason is recorded on the track");
        assert!(!err.is_empty(), "the recorded reason is non-empty");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- Slice 2: atomic publish, WAV cleanup, ownership pre-check ----

    /// An exclusively-created temp dir so destructive tests never stomp on
    /// each other or on stale state (a nonce suffix is appended on collision).
    fn temp_workdir(tag: &str) -> PathBuf {
        crate::fsafety::test_temp_dir(&format!("pipeline-{tag}"))
    }

    /// A minimal image-mode TOC: one audio track per `(start, length)` pair,
    /// numbered 1..=n.
    fn test_toc(tracks: &[(u64, u64)]) -> Toc {
        let entries: Vec<TocEntry> = tracks
            .iter()
            .enumerate()
            .map(|(i, &(start, length))| TocEntry {
                number: (i + 1) as u32,
                track_type: TrackType::Audio,
                copy: true,
                preemphasis: false,
                channels: 2,
                media: Media::Image,
                image_name: Some("data.bin".into()),
                image_offset: start,
                start,
                length,
                pregap: 0,
                mcn: None,
                isrc: None,
                cdtext: CdText::default(),
            })
            .collect();
        let end_pos = tracks
            .iter()
            .map(|&(start, length)| start + length)
            .max()
            .unwrap_or(0);
        Toc {
            entries,
            end_pos,
            cdtext: CdText::default(),
        }
    }

    /// A deterministic raw-CDDA image of `blocks` 2352-byte blocks.
    fn write_test_image(dir: &Path, blocks: u64) {
        let raw: Vec<u8> = (0..blocks * 2352).map(|i| ((i * 37) % 256) as u8).collect();
        std::fs::write(dir.join("data.bin"), raw).unwrap();
    }

    /// Image-mode, only_dae options rooted at `dir` (no encoder binary needed).
    fn test_opts(dir: &Path) -> Options {
        let mut opts = Options::default();
        opts.encoder_name = "flac".into();
        opts.only_dae = true;
        opts.from_image = Some(Some(dir.join("data.bin")));
        opts.workdir = dir.to_path_buf();
        opts
    }

    /// Every `*.wav` under `dir` (recursive), sorted.
    fn find_wavs(dir: &Path) -> Vec<PathBuf> {
        let mut wavs = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            if let Ok(rd) = std::fs::read_dir(&d) {
                for e in rd.filter_map(|e| e.ok()) {
                    let p = e.path();
                    if p.is_dir() {
                        stack.push(p);
                    } else if p.extension().map_or(false, |x| x == "wav") {
                        wavs.push(p);
                    }
                }
            }
        }
        wavs.sort();
        wavs
    }

    #[test]
    fn publish_encoded_publishes_valid_temp() {
        // happy path: a valid temp encoded file is atomically published to the
        // final path; the temp file is consumed by the rename.
        let dir = temp_workdir("publish-ok");
        let temp = crate::fsafety::temp_path(&dir, "track_01.flac");
        let flac = valid_flac();
        std::fs::write(&temp, &flac).unwrap();
        let final_out = dir.join("track_01.flac");
        publish_encoded(&temp, &final_out, "flac", 150, 1, FsFailure::None).unwrap();
        assert!(final_out.is_file(), "published to the final path");
        assert_eq!(
            std::fs::read(&final_out).unwrap(),
            flac,
            "the valid FLAC is published byte-for-byte"
        );
        assert!(!temp.exists(), "temp file consumed by the rename");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn publish_encoded_diskfull_leaves_final_untouched() {
        // disk-full injected at publish: the final path keeps its prior valid
        // content (the sentinel is not clobbered) and the temp is cleaned up.
        let dir = temp_workdir("publish-diskfull");
        let final_out = dir.join("track_01.flac");
        let sentinel = valid_flac();
        std::fs::write(&final_out, &sentinel).unwrap();
        let temp = crate::fsafety::temp_path(&dir, "track_01.flac");
        std::fs::write(&temp, valid_flac()).unwrap();
        let err = publish_encoded(&temp, &final_out, "flac", 150, 1, FsFailure::EncodePublish)
            .unwrap_err();
        assert!(
            matches!(err, PipelineError::Io { .. }),
            "disk-full surfaces as an Io error"
        );
        assert_eq!(
            std::fs::read(&final_out).unwrap(),
            sentinel,
            "the sentinel is untouched (publish did not happen)"
        );
        assert!(!temp.exists(), "temp cleaned up after the injected failure");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn publish_encoded_invalid_temp_does_not_replace_valid() {
        // #6: a failed / partial encode (no format magic) cannot replace a
        // valid FLAC at the final path; the invalid temp is removed and the
        // valid final file is left untouched. The failure surfaces as a
        // validation error (the new format-aware gate), not a generic encoder
        // failure.
        let dir = temp_workdir("publish-invalid");
        let final_out = dir.join("track_01.flac");
        let valid = valid_flac();
        std::fs::write(&final_out, &valid).unwrap();
        let temp = crate::fsafety::temp_path(&dir, "track_01.flac");
        std::fs::write(&temp, b"junk-no-magic").unwrap();
        let err = publish_encoded(&temp, &final_out, "flac", 150, 1, FsFailure::None).unwrap_err();
        assert!(
            matches!(err, PipelineError::ValidationFailed { track: 1, .. }),
            "invalid output surfaces as a validation failure"
        );
        assert_eq!(
            std::fs::read(&final_out).unwrap(),
            valid,
            "the valid FLAC is not replaced"
        );
        assert!(!temp.exists(), "the invalid temp is removed");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cleanup_wav_removes_on_success() {
        // after a successful encode the WAV is removed (keep_wavs unset).
        let dir = temp_workdir("cleanup-ok");
        let wav = dir.join("track_01.wav");
        std::fs::write(&wav, b"RIFF\x00\x00\x00\x00WAVE").unwrap();
        // the encoded artifact must validate (structure + length) before the
        // source WAV is deleted
        let encoded = dir.join("track_01.flac");
        std::fs::write(&encoded, valid_flac()).unwrap();
        let opts = Options::default();
        cleanup_wav(
            &dir,
            &wav,
            &encoded,
            "flac",
            1,
            &opts,
            &None,
            "disc-X",
            1,
            FsFailure::None,
        )
        .await
        .unwrap();
        assert!(!wav.exists(), "WAV removed after cleanup");
        assert!(encoded.exists(), "the encoded artifact is kept");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cleanup_wav_diskfull_leaves_wav() {
        // disk-full injected during cleanup: the WAV is left in place and the
        // error is surfaced (never swallowed).
        let dir = temp_workdir("cleanup-diskfull");
        let wav = dir.join("track_01.wav");
        std::fs::write(&wav, b"RIFF\x00\x00\x00\x00WAVE").unwrap();
        let encoded = dir.join("track_01.flac");
        std::fs::write(&encoded, valid_flac()).unwrap();
        let opts = Options::default();
        let err = cleanup_wav(
            &dir,
            &wav,
            &encoded,
            "flac",
            1,
            &opts,
            &None,
            "disc-X",
            1,
            FsFailure::WavCleanup,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, PipelineError::Io { .. }),
            "the cleanup failure is surfaced"
        );
        assert!(wav.exists(), "WAV left in place after the injected failure");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cleanup_wav_keep_wavs_skips() {
        // keep_wavs set: the WAV is kept (no removal, no error).
        let dir = temp_workdir("cleanup-keep");
        let wav = dir.join("track_01.wav");
        std::fs::write(&wav, b"RIFF\x00\x00\x00\x00WAVE").unwrap();
        let encoded = dir.join("track_01.flac");
        std::fs::write(&encoded, valid_flac()).unwrap();
        let mut opts = Options::default();
        opts.keep_wavs = true;
        cleanup_wav(
            &dir,
            &wav,
            &encoded,
            "flac",
            1,
            &opts,
            &None,
            "disc-X",
            1,
            FsFailure::None,
        )
        .await
        .unwrap();
        assert!(wav.exists(), "WAV kept when keep_wavs is set");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cleanup_wav_invalid_encoded_keeps_wav() {
        // validation gate: when the encoded artifact fails to validate (no
        // format magic), the source WAV — the only known-good copy — is kept
        // and the failure is surfaced, never silently discarded.
        let dir = temp_workdir("cleanup-invalid-encoded");
        let wav = dir.join("track_01.wav");
        std::fs::write(&wav, b"RIFF\x00\x00\x00\x00WAVE").unwrap();
        // an invalid encoded artifact (no format magic)
        let encoded = dir.join("track_01.flac");
        std::fs::write(&encoded, b"junk-no-magic").unwrap();
        let opts = Options::default();
        let err = cleanup_wav(
            &dir,
            &wav,
            &encoded,
            "flac",
            150,
            &opts,
            &None,
            "disc-X",
            1,
            FsFailure::None,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, PipelineError::ValidationFailed { track: 1, .. }),
            "the invalid encoded artifact surfaces as a validation failure"
        );
        assert!(
            wav.exists(),
            "the source WAV is kept (the only known-good copy)"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn destination_is_owned_is_per_disc() {
        // #2: ownership is tracked per disc id. Disc A owns the path it
        // recorded; disc B (a different disc with the same artist/album) does
        // not — so B's finalize would not silently replace A's file.
        let dir = temp_workdir("owned-per-disc");
        let db = Arc::new(Db::open(&dir.join("jack.db")).unwrap());
        db.record_artifact(&crate::db::ArtifactRecord {
            disc_id: "disc-A".into(),
            track_number: 1,
            artifact: "flac".into(),
            path: "Shared - Album - 01 - Song.flac".into(),
            checksum: None,
            encoder: None,
            settings: None,
            selected: None,
            parent_path: None,
        })
        .unwrap();
        let db_opt = Some(db);
        assert!(
            destination_is_owned(&db_opt, "disc-A", "Shared - Album - 01 - Song.flac").await,
            "disc A owns the path it recorded"
        );
        assert!(
            !destination_is_owned(&db_opt, "disc-B", "Shared - Album - 01 - Song.flac").await,
            "disc B does not own disc A's path"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn destination_is_owned_no_db_fail_closed() {
        // without a DB, ownership cannot be verified, so the destination is
        // treated as *unowned* (fail closed, per the assignment: missing
        // provenance must not authorize a destructive operation) — the
        // caller refuses the replacement and preserves the existing entry.
        assert!(!destination_is_owned(&None, "disc-A", "anything.flac").await);
    }

    #[tokio::test]
    async fn finalize_fail_closed_without_db() {
        // with no provenance DB at all, an occupied templated destination
        // cannot be ownership-verified → finalize refuses
        // (DestinationNotOwned), leaving the working artifact and the
        // existing file byte-identical (nothing half-renamed).
        let dir = temp_workdir("finalize-nodb");
        let opts = Options::default();
        let item = TodoItem::new(1);
        let working = item.encoded_path(&dir, ".flac");
        std::fs::write(&working, b"fLaC-WORKING").unwrap();
        let meta = TrackMeta {
            artist: "Artist".into(),
            album: "Album".into(),
            title: "Song".into(),
            ..Default::default()
        };
        let mut rules = opts.naming_rules();
        if opts.artifacts_with_tracks {
            rules.dir_template = String::new();
        }
        let rel = naming::track_rel_path(&rules, &meta, 1, "flac");
        let dst = dir.join(&rel);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&dst, b"UNRELATED-FILE").unwrap();
        let spec = encoder_spec("flac").unwrap();
        let progress = dir.join("jack.progress");
        let err = finalize_track(
            &item, &spec, &opts, &dir, &meta, 1, None, &progress, &None, "disc-X",
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, PipelineError::DestinationNotOwned { track: 1, .. }),
            "fail closed without a DB: {err:?}"
        );
        // nothing moved: both keep their content
        assert_eq!(std::fs::read(&working).unwrap(), b"fLaC-WORKING");
        assert_eq!(std::fs::read(&dst).unwrap(), b"UNRELATED-FILE");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn finalize_replaces_owned_hardlink_survives() {
        // an owned destination (recorded in the DB for this disc) is
        // atomically replaced; a hard-link companion keeps the old inode
        // and content — replacement never destroys data another name still
        // points at.
        let dir = temp_workdir("finalize-hardlink");
        let db = Arc::new(Db::open(&dir.join("jack.db")).unwrap());
        let mut opts = Options::default();
        // the library root: the ownership pre-check looks artifacts up by
        // their library-root-relative path, so set it to the test dir (as the
        // production pipeline does) and record the artifact accordingly
        opts.workdir = dir.clone();
        opts.set_tag = false; // focus on placement, not tagging
        let item = TodoItem::new(1);
        let working = item.encoded_path(&dir, ".flac");
        std::fs::write(&working, b"fLaC-NEW").unwrap();
        let meta = TrackMeta {
            artist: "Artist".into(),
            album: "Album".into(),
            title: "Song".into(),
            ..Default::default()
        };
        let mut rules = opts.naming_rules();
        if opts.artifacts_with_tracks {
            rules.dir_template = String::new();
        }
        let rel = naming::track_rel_path(&rules, &meta, 1, "flac");
        let dst = dir.join(&rel);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        // a pre-existing owned artifact + a hard-link companion
        std::fs::write(&dst, b"fLaC-OLD").unwrap();
        let companion = dir.join("companion.flac");
        std::fs::hard_link(&dst, &companion).unwrap();
        db.record_artifact(&crate::db::ArtifactRecord {
            disc_id: "disc-X".into(),
            track_number: 1,
            artifact: "flac".into(),
            path: rel.clone(),
            checksum: None,
            encoder: None,
            settings: None,
            selected: None,
            parent_path: None,
        })
        .unwrap();
        let spec = encoder_spec("flac").unwrap();
        let progress = dir.join("jack.progress");
        let out_rel = finalize_track(
            &item,
            &spec,
            &opts,
            &dir,
            &meta,
            1,
            None,
            &progress,
            &Some(db),
            "disc-X",
        )
        .await
        .unwrap();
        assert_eq!(out_rel, PathBuf::from(&rel));
        // the destination was replaced with the new artifact ...
        assert_eq!(std::fs::read(&dst).unwrap(), b"fLaC-NEW");
        // ... the hard-link companion survived with the old content ...
        assert_eq!(std::fs::read(&companion).unwrap(), b"fLaC-OLD");
        // ... and the working name was consumed (no orphan).
        assert!(!working.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn finalize_refuses_symlink_destination() {
        // a symlink at the templated destination cannot be ownership-verified
        // → finalize refuses (DestinationNotRegular); the link and its target
        // are left intact, and the working artifact is untouched.
        let dir = temp_workdir("finalize-symlink-dst");
        let db = Arc::new(Db::open(&dir.join("jack.db")).unwrap());
        let opts = Options::default();
        let item = TodoItem::new(1);
        let working = item.encoded_path(&dir, ".flac");
        std::fs::write(&working, b"fLaC-WORKING").unwrap();
        let meta = TrackMeta {
            artist: "Artist".into(),
            album: "Album".into(),
            title: "Song".into(),
            ..Default::default()
        };
        let mut rules = opts.naming_rules();
        if opts.artifacts_with_tracks {
            rules.dir_template = String::new();
        }
        let rel = naming::track_rel_path(&rules, &meta, 1, "flac");
        let dst = dir.join(&rel);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let real = dir.join("real.flac");
        std::fs::write(&real, b"REAL-TARGET").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, &dst).unwrap();
        let spec = encoder_spec("flac").unwrap();
        let progress = dir.join("jack.progress");
        let err = finalize_track(
            &item,
            &spec,
            &opts,
            &dir,
            &meta,
            1,
            None,
            &progress,
            &Some(db),
            "disc-X",
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, PipelineError::DestinationNotRegular { track: 1, .. }),
            "{err:?}"
        );
        // the symlink and its target are intact; the working artifact too
        #[cfg(unix)]
        {
            let m = std::fs::symlink_metadata(&dst).unwrap();
            assert!(m.file_type().is_symlink());
        }
        assert_eq!(std::fs::read(&real).unwrap(), b"REAL-TARGET");
        assert_eq!(std::fs::read(&working).unwrap(), b"fLaC-WORKING");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn finalize_rejects_unowned_destination() {
        // the finalize ownership pre-check: an existing destination that is
        // *not* a jack artifact of this disc is a hard error (no silent
        // replace), and the check happens before any move — the working
        // artifact and the unrelated file are both left untouched.
        let dir = temp_workdir("finalize-unowned");
        let db = Arc::new(Db::open(&dir.join("jack.db")).unwrap());
        let opts = Options::default();
        // the working artifact (what the encode produced)
        let item = TodoItem::new(1);
        let working = item.encoded_path(&dir, ".flac");
        std::fs::write(&working, b"fLaC-WORKING").unwrap();
        // an unrelated file at the templated destination (not recorded in the
        // DB for this disc)
        let meta = TrackMeta {
            artist: "Artist".into(),
            album: "Album".into(),
            title: "Song".into(),
            ..Default::default()
        };
        // replicate finalize's rule resolution (artifacts_with_tracks default)
        let mut rules = opts.naming_rules();
        if opts.artifacts_with_tracks {
            rules.dir_template = String::new();
        }
        let rel = naming::track_rel_path(&rules, &meta, 1, "flac");
        let dst = dir.join(&rel);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&dst, b"UNRELATED-FILE").unwrap();
        // finalize with a DB that has no artifact at `rel` for this disc
        let spec = encoder_spec("flac").unwrap();
        let progress = dir.join("jack.progress");
        let err = finalize_track(
            &item,
            &spec,
            &opts,
            &dir,
            &meta,
            1,
            None,
            &progress,
            &Some(db),
            "disc-X",
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, PipelineError::DestinationNotOwned { track: 1, .. }),
            "an unowned destination is a hard error"
        );
        // nothing moved: both the working artifact and the unrelated file keep
        // their content
        assert_eq!(std::fs::read(&working).unwrap(), b"fLaC-WORKING");
        assert_eq!(std::fs::read(&dst).unwrap(), b"UNRELATED-FILE");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn two_discs_same_artist_album_coexist() {
        // #2: two different discs with identical artist and album names do not
        // overwrite each other. Both finalize into the same (flat) workdir, but
        // their distinct track titles give distinct paths, so all four WAVs
        // coexist.
        let dir = temp_workdir("two-discs");
        let db = Arc::new(Db::open(&dir.join("jack.db")).unwrap());
        write_test_image(&dir, 1000);
        let release = |titles: &[&str]| crate::metadata::Release {
            artist: "Shared".into(),
            album: "Album".into(),
            tracks: titles
                .iter()
                .enumerate()
                .map(|(i, t)| crate::metadata::TrackInfo {
                    number: (i + 1) as u32,
                    title: t.to_string(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        // disc A: 2 tracks "Alpha"/"Beta"
        let toc_a = test_toc(&[(0, 150), (150, 150)]);
        let opts_a = test_opts(&dir);
        Pipeline::new(&toc_a, &opts_a, &dir)
            .with_release(release(&["Alpha", "Beta"]))
            .with_db(db.clone())
            .run()
            .await
            .unwrap();
        // disc B: 2 tracks "Gamma"/"Delta" (a different disc id, same
        // artist/album)
        let toc_b = test_toc(&[(0, 200), (200, 200)]);
        let opts_b = test_opts(&dir);
        Pipeline::new(&toc_b, &opts_b, &dir)
            .with_release(release(&["Gamma", "Delta"]))
            .with_db(db.clone())
            .run()
            .await
            .unwrap();
        // all four WAVs coexist (2 per disc), nothing overwritten
        let wavs = find_wavs(&dir);
        assert_eq!(wavs.len(), 4, "both discs' WAVs coexist");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn retry_preserves_completed_tracks() {
        // #10: a retry after failure preserves successfully completed tracks.
        // Run the rip (both tracks complete), then simulate a failure that
        // left one track incomplete (delete its WAV) while marking the other
        // completed-but-modified; re-running re-rips only the incomplete track
        // and leaves the completed one (the modification) untouched.
        let dir = temp_workdir("retry");
        let toc = test_toc(&[(0, 150), (150, 150)]);
        write_test_image(&dir, 1000);
        let opts = test_opts(&dir);
        let release = || crate::metadata::Release {
            artist: "Artist".into(),
            album: "Album".into(),
            tracks: vec![
                crate::metadata::TrackInfo {
                    number: 1,
                    title: "First".into(),
                    ..Default::default()
                },
                crate::metadata::TrackInfo {
                    number: 2,
                    title: "Second".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let db = Arc::new(Db::open(&dir.join("jack.db")).unwrap());
        Pipeline::new(&toc, &opts, &dir)
            .with_release(release())
            .with_db(db.clone())
            .run()
            .await
            .unwrap();
        // both tracks complete
        let wavs = find_wavs(&dir);
        assert_eq!(wavs.len(), 2, "both tracks ripped");
        // mark the completed track modified (append a sentinel; still a valid
        // size) and the other incomplete (delete it)
        let preserved = wavs[0].clone();
        let mut bytes = std::fs::read(&preserved).unwrap();
        bytes.extend_from_slice(b"SENTINEL-PRESERVED");
        std::fs::write(&preserved, bytes).unwrap();
        std::fs::remove_file(&wavs[1]).unwrap();
        // retry: the incomplete track is re-ripped; the modified completed
        // track is preserved (not re-ripped)
        Pipeline::new(&toc, &opts, &dir)
            .with_release(release())
            .with_db(db.clone())
            .run()
            .await
            .unwrap();
        // the modified track keeps its sentinel (proving it was not re-ripped)
        let after = std::fs::read(&preserved).unwrap();
        assert!(
            after.ends_with(b"SENTINEL-PRESERVED"),
            "the completed track is preserved across the retry"
        );
        // both tracks are present again (the deleted one was re-ripped)
        assert_eq!(find_wavs(&dir).len(), 2, "both tracks present after retry");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn resume_gate_rejects_invalid_leftover() {
        // the resume gate uses audio::validate: a leftover that does not
        // validate as audio of the expected length (here a truncated WAV —
        // valid RIFF magic but a data chunk cut short) is re-ripped rather
        // than silently kept as "complete".
        let dir = temp_workdir("resume-gate");
        let toc = test_toc(&[(0, 150)]); // one track, 150 blocks
        write_test_image(&dir, 1000);
        let opts = test_opts(&dir);
        // place a truncated leftover at the working name: a full WAV cut to
        // 60 bytes (header + a sliver of the data chunk)
        let item = TodoItem::new(1);
        let wav = item.wav_path(&dir);
        let full = wav_from_pcm(&vec![0x2C; 150 * 2352]);
        std::fs::write(&wav, &full[..60]).unwrap();
        // run: the invalid leftover is rejected and the track is re-ripped
        Pipeline::new(&toc, &opts, &dir).run().await.unwrap();
        // exactly one WAV, now a valid 150-block rip (not the truncated one)
        let wavs = find_wavs(&dir);
        assert_eq!(wavs.len(), 1, "one track ripped");
        crate::audio::validate(&wavs[0], "wav", 150)
            .expect("the re-ripped WAV validates at the expected length");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn should_finalize_gates_on_stage_success() {
        // invariant: never finalize a failed or aborted processing stage. A
        // track finalizes only when its DAE succeeded and its ENC stage either
        // succeeded or was skipped (only_dae).
        assert!(should_finalize(DaeStatus::Done, EncStatus::Done, false));
        // only_dae skips the ENC stage: a done DAE is enough
        assert!(should_finalize(DaeStatus::Done, EncStatus::Pending, true));
        // a failed DAE is not finalized (even if the encode "succeeded")
        assert!(!should_finalize(DaeStatus::Failed, EncStatus::Done, false));
        // a failed ENC is not finalized (DAE done)
        assert!(!should_finalize(DaeStatus::Done, EncStatus::Failed, false));
        // an aborted stage is not finalized
        assert!(!should_finalize(
            DaeStatus::Aborted,
            EncStatus::Aborted,
            false
        ));
        assert!(!should_finalize(DaeStatus::Done, EncStatus::Aborted, false));
        // a still-pending DAE is not finalized
        assert!(!should_finalize(
            DaeStatus::Pending,
            EncStatus::Pending,
            false
        ));
    }

    #[tokio::test]
    async fn do_dae_publishes_temp_to_working_name() {
        // cancellation safety (checklist #8): the DAE stage extracts into a
        // unique temp WAV and publishes it atomically to the working name, so
        // a stale/abandoned read (spawn_blocking is non-cancellable) never
        // races a restart's write to the working name.
        let dir = temp_workdir("dae-publish");
        write_test_image(&dir, 500);
        let item = TodoItem::new(1);
        let entry = sample_entry();
        let image = dir.join("data.bin");
        do_dae(
            &item,
            &entry,
            Some(image.as_path()),
            &Options::default(),
            &dir,
            &Arc::new(Mutex::new(ProgressMap::new())),
            &Arc::new(Mutex::new(Vec::<(u64, &'static str)>::new())),
            &Arc::new(AtomicBool::new(false)),
        )
        .await
        .unwrap();
        // the working-name WAV is produced (published from the temp)
        let wav = item.wav_path(&dir);
        assert!(
            wav.is_file(),
            "the DAE published the WAV to the working name"
        );
        let data = std::fs::read(&wav).unwrap();
        assert_eq!(&data[0..4], b"RIFF", "the published WAV is valid");
        // no orphan temp files remain (the temp was renamed, not left behind)
        let orphans: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with('.') && n.contains(".part"))
            .collect();
        assert!(orphans.is_empty(), "no orphan temp WAV files: {orphans:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn staging_temp_shape_matches_temp_path() {
        // the GC predicate recognises exactly the `temp_path` shape
        // (`.<name>.<nonce>.part[-<attempt>]`) and nothing else
        assert!(is_staging_temp(".track_01.abc123.part"));
        assert!(is_staging_temp(".track_01.abc123.part-3"));
        assert!(is_staging_temp(".track_01.abc123.part-16"));
        // a nested (templated) temp name is recognised too
        assert!(is_staging_temp(".01 - Song.abc123.part"));
        // a real artifact is not a temp …
        assert!(!is_staging_temp("track_01.flac"));
        assert!(!is_staging_temp("01 - Song.wav"));
        // … nor is an unrelated dotfile (too few segments, or wrong tail)
        assert!(!is_staging_temp(".hidden.notes"));
        assert!(!is_staging_temp(".part"));
        assert!(!is_staging_temp(".a.b"));
        assert!(!is_staging_temp(".track_01.abc123.wav"));
        assert!(!is_staging_temp(".track_01.abc123.part-x"));
    }

    #[tokio::test]
    async fn staging_gc_reclaims_leftover_temps_only() {
        // a crashed run's staging temps are reclaimed at the start of the
        // next run, while unrelated dotfiles and published artifacts survive
        let dir = temp_workdir("staging-gc");
        // leftovers from a "crashed" run (the temp_path shape)
        std::fs::write(dir.join(".track_01.abc123.part"), b"leftover-daE").unwrap();
        std::fs::write(dir.join(".track_02.def456.part-3"), b"leftover-enc").unwrap();
        // unrelated entries that must survive the GC
        std::fs::write(dir.join(".hidden.notes"), b"keep").unwrap();
        std::fs::create_dir(dir.join(".track_03.xyz789.part")).unwrap();
        write_test_image(&dir, 300);
        let toc_entry = |number: u32, start: u64| TocEntry {
            number,
            track_type: TrackType::Audio,
            copy: true,
            preemphasis: false,
            channels: 2,
            media: Media::Image,
            image_name: Some("data.bin".into()),
            image_offset: start,
            start,
            length: 150,
            pregap: 0,
            mcn: None,
            isrc: None,
            cdtext: CdText::default(),
        };
        let toc = Toc {
            entries: vec![toc_entry(1, 0), toc_entry(2, 150)],
            end_pos: 300,
            cdtext: CdText::default(),
        };
        let opts = test_opts(&dir);
        let pipe = Pipeline::new(&toc, &opts, &dir);
        let report = pipe.run().await.expect("the run completes");
        assert_eq!(report.tracks.len(), 2, "both tracks processed");
        // the leftover temps were reclaimed …
        assert!(
            !dir.join(".track_01.abc123.part").exists(),
            "leftover temp reclaimed"
        );
        assert!(
            !dir.join(".track_02.def456.part-3").exists(),
            "leftover temp reclaimed"
        );
        // … while unrelated entries survive …
        assert!(dir.join(".hidden.notes").exists(), "unrelated dotfile kept");
        assert!(
            dir.join(".track_03.xyz789.part").is_dir(),
            "a directory at a temp-shaped name is kept (GC only removes files)"
        );
        // … and the run published its artifacts (2 WAVs, one per track)
        assert_eq!(find_wavs(&dir).len(), 2, "one WAV per track published");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
