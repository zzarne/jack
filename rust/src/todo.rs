//! Todo generation: which tracks to process and their pipeline state.
//!
//! Mirrors the original's `gen_todo`/`filter_tracks` (prepare.py): the todo
//! list holds one item per audio track, optionally filtered by a `--tracks`
//! spec. The port uses typed status enums instead of the original's display
//! strings (which it keeps only for rendering), per DECISIONS.md.

use std::path::{Path, PathBuf};

use crate::toc::Toc;

/// Bytes per CDDA sector (588 samples × 2 channels × 16 bit).
pub const CDDA_BLOCKSIZE: u64 = 2352;

/// Errors from todo generation.
#[derive(Debug, thiserror::Error)]
pub enum TodoError {
    #[error("invalid track specification '{spec}': {reason}")]
    InvalidSpec { spec: String, reason: String },
}

/// Parse a track spec ("1, 3, 5-9, 12-") into unique, ascending track
/// numbers within `1..=last_track`.
///
/// - a single number selects one track (`3`)
/// - `a-b` is an inclusive range
/// - `a-` runs from `a` through the last track
///
/// Whitespace around parts is ignored, empty parts are tolerated, and
/// duplicates collapse.
pub fn parse_track_spec(spec: &str, last_track: u32) -> Result<Vec<u32>, TodoError> {
    if last_track == 0 {
        return Err(TodoError::InvalidSpec {
            spec: spec.to_string(),
            reason: "disc has no tracks".to_string(),
        });
    }
    let mut tracks: Vec<u32> = Vec::new();
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (start, end) = match part.split_once('-') {
            Some((a, b)) => {
                let a = parse_track_num(spec, a)?;
                let b = if b.trim().is_empty() {
                    last_track
                } else {
                    parse_track_num(spec, b)?
                };
                if a > b {
                    return Err(TodoError::InvalidSpec {
                        spec: spec.to_string(),
                        reason: format!("range '{part}' ends before it starts"),
                    });
                }
                (a, b)
            }
            None => {
                let n = parse_track_num(spec, part)?;
                (n, n)
            }
        };
        if end > last_track {
            return Err(TodoError::InvalidSpec {
                spec: spec.to_string(),
                reason: format!("track {end} exceeds the disc's last track {last_track}"),
            });
        }
        for n in start..=end {
            if !tracks.contains(&n) {
                tracks.push(n);
            }
        }
    }
    if tracks.is_empty() {
        return Err(TodoError::InvalidSpec {
            spec: spec.to_string(),
            reason: "no tracks selected".to_string(),
        });
    }
    tracks.sort_unstable();
    Ok(tracks)
}

fn parse_track_num(spec: &str, s: &str) -> Result<u32, TodoError> {
    let s = s.trim();
    match s.parse::<u32>() {
        Ok(0) | Err(_) => Err(TodoError::InvalidSpec {
            spec: spec.to_string(),
            reason: format!("'{s}' is not a valid track number (tracks start at 1)"),
        }),
        Ok(n) => Ok(n),
    }
}

/// DAE (digital audio extraction / ripping) state of a track.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaeStatus {
    #[default]
    Pending,
    /// Track is queued for a ripper slot — waiting to start reading (the
    /// `rippers` setting bounds how many tracks read the device concurrently).
    Queued,
    Reading,
    Done,
    Failed,
    /// The rip was aborted mid-read (the partial WAV is kept; a later run
    /// re-rips the track because the partial file fails the size check).
    Aborted,
}

/// Encoding state of a track.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EncStatus {
    #[default]
    Pending,
    /// WAV is ready and queued for an encoder slot.
    Queued,
    Encoding,
    Done,
    Failed,
    /// The encode was aborted (the partial output is removed; a later run
    /// re-encodes the track from its WAV).
    Aborted,
}

/// One track's todo entry: its number, file-name stem, and pipeline state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TodoItem {
    pub number: u32,
    /// File-name stem before metadata renaming (default template `track_%02d`).
    pub name: String,
    pub dae: DaeStatus,
    pub enc: EncStatus,
}

impl TodoItem {
    /// A fresh todo item with the default name template (`track_%02d`).
    pub fn new(number: u32) -> Self {
        Self {
            number,
            name: format!("track_{number:02}"),
            dae: DaeStatus::Pending,
            enc: EncStatus::Pending,
        }
    }

    /// Path of the track's WAV file under `dir`.
    pub fn wav_path(&self, dir: &Path) -> PathBuf {
        dir.join(format!("{}.wav", self.name))
    }

    /// Path of the track's encoded file (with the encoder's extension) under `dir`.
    pub fn encoded_path(&self, dir: &Path, ext: &str) -> PathBuf {
        let ext = ext.trim_start_matches('.');
        dir.join(format!("{}.{}", self.name, ext))
    }
}

/// Build the todo list: one item per audio (ripped) track, filtered by an
/// optional `--tracks` spec. Data tracks are skipped (as in the original).
pub fn build_todo(toc: &Toc, spec: Option<&str>) -> Result<Vec<TodoItem>, TodoError> {
    let audio: Vec<u32> = toc
        .entries
        .iter()
        .filter(|t| t.is_ripped())
        .map(|t| t.number)
        .collect();
    let last = audio.last().copied().unwrap_or(0);
    let selected: Vec<u32> = match spec {
        Some(s) => {
            let parsed = parse_track_spec(s, last)?;
            parsed.into_iter().filter(|n| audio.contains(n)).collect()
        }
        None => audio,
    };
    if selected.is_empty() {
        return Err(TodoError::InvalidSpec {
            spec: spec.unwrap_or_default().to_string(),
            reason: "no audio tracks selected".to_string(),
        });
    }
    Ok(selected.into_iter().map(TodoItem::new).collect())
}

/// Serialize a set of track numbers to a `--tracks` spec (comma-joined,
/// sorted, deduped) — the inverse of [`parse_track_spec`]. Toggling a track's
/// selection rewrites the spec from the current set; an empty selection yields
/// `""` (which [`build_todo`] reads as "no tracks").
pub fn tracks_to_spec(numbers: &[u32]) -> String {
    let mut sorted: Vec<u32> = numbers.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    sorted
        .iter()
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// Expected PCM size (bytes) of a track's WAV: region (pregap + audio) × block size.
pub fn expected_wav_bytes(pregap: u64, length: u64) -> u64 {
    (pregap + length) * CDDA_BLOCKSIZE
}

/// Resume check: the WAV exists and holds at least the expected PCM data
/// (plus a 44-byte header).
pub fn is_wav_complete(path: &Path, pregap: u64, length: u64) -> bool {
    path.metadata()
        .map(|m| m.len() >= 44 + expected_wav_bytes(pregap, length))
        .unwrap_or(false)
}

/// Resume/validation check: an encoded file exists and looks like a valid
/// encoded audio file for `ext` — non-empty and carrying the format's magic
/// header, so a one-byte or header-less file is rejected. Unknown formats fall
/// back to a non-empty (and at least 4-byte) check.
pub fn is_encoded_complete(path: &Path, ext: &str) -> bool {
    let Ok(meta) = path.metadata() else {
        return false;
    };
    // no encoded-audio format is a single digit; require a plausible header
    if meta.len() < 4 {
        return false;
    }
    let head = read_head(path, 12).unwrap_or_default();
    match ext.trim_start_matches('.').to_ascii_lowercase().as_str() {
        "flac" => head.starts_with(b"fLaC"),
        "ogg" => head.starts_with(b"OggS"),
        "mp3" => {
            head.starts_with(b"ID3")
                || (head.len() >= 2 && head[0] == 0xFF && (head[1] & 0xE0) == 0xE0)
        }
        "mp4" | "m4a" | "aac" => head.len() >= 8 && &head[4..8] == b"ftyp",
        // unknown format: non-empty (and >= 4 bytes) is enough
        _ => meta.len() > 0,
    }
}

/// Read up to the first `n` bytes of a file (for magic-header checks).
fn read_head(path: &Path, n: usize) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let mut buf = vec![0u8; n];
    let mut filled = 0;
    while filled < n {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(k) => filled += k,
            Err(_) => return None,
        }
    }
    buf.truncate(filled);
    Some(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::toc::{CdText, Media, Toc, TocEntry, TrackType};

    fn sample_toc() -> Toc {
        let mut entries = Vec::new();
        for (num, pregap, length) in [(1, 0, 3000), (2, 11, 2000), (3, 5, 2500)] {
            entries.push(TocEntry {
                number: num,
                track_type: TrackType::Audio,
                copy: true,
                preemphasis: false,
                channels: 2,
                media: Media::Image,
                image_name: Some("data.bin".into()),
                image_offset: 0,
                start: 0,
                length,
                pregap,
                mcn: None,
                isrc: None,
                cdtext: CdText::default(),
            });
        }
        entries.push(TocEntry {
            number: 4,
            track_type: TrackType::Other,
            copy: true,
            preemphasis: false,
            channels: 0,
            media: Media::Image,
            image_name: Some("data.bin".into()),
            image_offset: 0,
            start: 0,
            length: 1000,
            pregap: 0,
            mcn: None,
            isrc: None,
            cdtext: CdText::default(),
        });
        Toc {
            entries,
            end_pos: 0,
            cdtext: CdText::default(),
        }
    }

    #[test]
    fn parse_spec_ranges() {
        assert_eq!(
            parse_track_spec("1, 3, 5-7, 9-", 10).unwrap(),
            vec![1, 3, 5, 6, 7, 9, 10]
        );
        assert_eq!(parse_track_spec("2-4", 10).unwrap(), vec![2, 3, 4]);
        assert_eq!(parse_track_spec("7-", 7).unwrap(), vec![7]);
        assert_eq!(parse_track_spec(" 3 ", 5).unwrap(), vec![3]);
        assert_eq!(parse_track_spec("1,1,2", 5).unwrap(), vec![1, 2]);
    }

    #[test]
    fn parse_spec_errors() {
        assert!(parse_track_spec("", 5).is_err());
        assert!(parse_track_spec("abc", 5).is_err());
        assert!(parse_track_spec("0", 5).is_err());
        assert!(parse_track_spec("3-1", 5).is_err());
        assert!(parse_track_spec("1-20", 4).is_err());
        assert!(parse_track_spec("12-", 4).is_err());
    }

    #[test]
    fn build_todo_filters_and_names() {
        let toc = sample_toc();
        let todo = build_todo(&toc, None).unwrap();
        // data track (4) excluded
        assert_eq!(todo.len(), 3);
        assert_eq!(todo[0].name, "track_01");
        assert_eq!(todo[2].name, "track_03");
        assert_eq!(
            todo[0].wav_path(Path::new("/w")).to_str().unwrap(),
            "/w/track_01.wav"
        );
        assert_eq!(
            todo[0]
                .encoded_path(Path::new("/w"), "flac")
                .to_str()
                .unwrap(),
            "/w/track_01.flac"
        );

        let todo = build_todo(&toc, Some("1, 3")).unwrap();
        assert_eq!(todo.len(), 2);
        assert_eq!(todo[0].number, 1);
        assert_eq!(todo[1].number, 3);
    }

    #[test]
    fn tracks_to_spec_serializes_sorted() {
        // sorted, deduped, comma-joined
        assert_eq!(tracks_to_spec(&[3, 1, 2]), "1,2,3");
        assert_eq!(tracks_to_spec(&[5, 5, 2]), "2,5");
        assert_eq!(tracks_to_spec(&[]), "");
        // round-trip: a serialized spec parses back to the same set
        let spec = tracks_to_spec(&[1, 3, 4]);
        assert_eq!(parse_track_spec(&spec, 6).unwrap(), vec![1, 3, 4]);
    }

    #[test]
    fn wav_size_and_completion() {
        assert_eq!(expected_wav_bytes(11, 2000), (11 + 2000) * 2352);
        let dir = std::env::temp_dir().join("jackrs-todo-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let wav = dir.join("track_01.wav");
        assert!(!is_wav_complete(&wav, 0, 100));
        std::fs::write(&wav, vec![0u8; (44 + 100 * 2352) as usize]).unwrap();
        assert!(is_wav_complete(&wav, 0, 100));
        // encoded completeness is format-aware: a missing or header-less file
        // is incomplete, a file carrying the FLAC magic is complete
        let flac = dir.join("track_01.flac");
        assert!(!is_encoded_complete(&flac, "flac")); // missing
        std::fs::write(&flac, b"x").unwrap();
        assert!(!is_encoded_complete(&flac, "flac")); // one byte: no magic (#7)
        std::fs::write(&flac, b"fLaC....").unwrap();
        assert!(is_encoded_complete(&flac, "flac")); // valid FLAC header
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn encoded_complete_checks_format_magic() {
        // checklist #7 family: each format is validated by its magic header,
        // and a header-less file is rejected regardless of format
        let dir = std::env::temp_dir().join("jackrs-todo-magic");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("t");
        // ogg
        std::fs::write(&p, b"OggS........").unwrap();
        assert!(is_encoded_complete(&p, "ogg"));
        // mp3 with an ID3 tag
        std::fs::write(&p, b"ID3....").unwrap();
        assert!(is_encoded_complete(&p, "mp3"));
        // mp4 / m4a / aac: "ftyp" at bytes 4..8
        std::fs::write(&p, b"....ftyp....").unwrap();
        assert!(is_encoded_complete(&p, "mp4"));
        // a header-less file is rejected for every known format
        std::fs::write(&p, b"junkjunk....").unwrap();
        for ext in ["flac", "ogg", "mp3", "mp4"] {
            assert!(!is_encoded_complete(&p, ext), "{ext}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
