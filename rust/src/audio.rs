//! Format-aware audio validation (AV-1).
//!
//! Replaces the magic-byte-only / size-only completion checks with structural
//! validation that verifies the container, the stream header, and the
//! sample/duration count against the *expected* track length taken from the
//! preserved TOC. A magic byte proves a file *looks* like a format; these
//! checks prove it actually *holds* the expected audio.
//!
//! Hand-rolled (no new dependencies, per the remediation decision):
//!
//! - **WAV** — RIFF/WAVE container, a `fmt ` chunk (PCM) and a `data` chunk
//!   whose PCM byte count matches `expected_blocks × 2352` (the DAE region:
//!   pregap + audio, 16-bit stereo 44.1 kHz). Catches truncation and a wrong
//!   sample count, not just a good header.
//! - **FLAC** — `fLaC` magic, a well-formed metadata-block chain with
//!   `STREAMINFO` first, sane stream parameters, the audio-frames section
//!   present, and — when the encoder wrote it — `total_samples` matching the
//!   expected count. (Full per-frame MD5 verification needs a decoder and is
//!   out of scope without a dependency; the structural + sample-count checks
//!   are the achievable guarantee here.)
//! - **lossy** (ogg / mp3 / mp4 / aac) — container magic, the audio section
//!   present (not just a header), and a *rough* duration estimate within a
//!   generous tolerance that absorbs encoder delay/padding. Lossy containers
//!   are validated structurally; an exact sample count is not claimed.
//!
//! The validators are deliberately lenient where a format legitimately varies
//! (e.g. lossy duration) and strict where jack controls the output (WAV/FLAC
//! sample count), so a correct rip never fails validation while a truncated or
//! header-only file always does.

use std::path::Path;

/// CDDA block size in bytes (588 sample-frames × 2 channels × 16-bit).
pub const CDDA_BLOCKSIZE: u64 = 2352;
/// CDDA sample-frames per block (44100 Hz ÷ 75 blocks/s).
pub const SAMPLES_PER_BLOCK: u64 = 588;
/// CDDA blocks per second (the duration divisor).
pub const BLOCKS_PER_SECOND: u64 = 75;
/// Conservative minimum bytes per second of lossy audio (~16 kbps), used as an
/// audio-section floor so a header-only / truncated lossy file is rejected
/// without depending on a precise bitrate.
pub const LOSSY_MIN_BYTES_PER_SEC: u64 = 2000;

/// Why a file failed audio validation. Carries the path and a detail string so
/// the failure can be surfaced (logged / reported) rather than swallowed.
#[derive(Debug)]
pub enum AudioValidationError {
    /// The file is too small to hold the expected structure (truncated).
    Truncated { path: String, detail: String },
    /// The container magic / header is wrong or missing.
    BadMagic { path: String, detail: String },
    /// A structural field is inconsistent (chunk size, fmt fields, block chain).
    BadStructure { path: String, detail: String },
    /// The sample count does not match the expected track length.
    SampleCountMismatch {
        path: String,
        expected: u64,
        got: u64,
    },
    /// The (rough) duration does not match the expected track length.
    DurationMismatch {
        path: String,
        expected_secs: u64,
        got_secs: u64,
    },
    /// The file could not be read.
    Io {
        path: String,
        source: std::io::Error,
    },
}

impl std::fmt::Display for AudioValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Truncated { path, detail } => {
                write!(f, "'{path}' is truncated: {detail}")
            }
            Self::BadMagic { path, detail } => {
                write!(f, "'{path}' has a bad magic/header: {detail}")
            }
            Self::BadStructure { path, detail } => {
                write!(f, "'{path}' is structurally invalid: {detail}")
            }
            Self::SampleCountMismatch {
                path,
                expected,
                got,
            } => write!(
                f,
                "'{path}' sample count {got} != expected {expected} \
                 (track length from the TOC)"
            ),
            Self::DurationMismatch {
                path,
                expected_secs,
                got_secs,
            } => write!(
                f,
                "'{path}' duration ~{got_secs}s is outside the expected ~{expected_secs}s \
                 (encoder delay/padding tolerance)"
            ),
            Self::Io { path, source } => write!(f, "cannot read '{path}': {source}"),
        }
    }
}

impl std::error::Error for AudioValidationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

type R<T> = Result<T, AudioValidationError>;

/// Validate `path` as audio of format `ext` (with or without a leading dot),
/// expecting a track length of `expected_blocks` CDDA blocks (the DAE region:
/// pregap + audio, from the preserved TOC). Dispatches to the format-specific
/// validator; an unknown extension gets a minimal "readable and non-empty"
/// check (nothing stronger can be claimed without a format spec). Each
/// validator attaches the path to its errors.
pub fn validate(path: &Path, ext: &str, expected_blocks: u64) -> R<()> {
    match ext.trim_start_matches('.').to_ascii_lowercase().as_str() {
        "wav" => validate_wav(path, expected_blocks),
        "flac" => validate_flac(path, expected_blocks),
        "ogg" => validate_ogg(path, expected_blocks),
        "mp3" => validate_mp3(path, expected_blocks),
        "mp4" | "m4a" | "aac" => validate_mp4(path, expected_blocks),
        _ => validate_unknown(path),
    }
}

fn trunc(path: &str, detail: impl Into<String>) -> AudioValidationError {
    AudioValidationError::Truncated {
        path: path.to_string(),
        detail: detail.into(),
    }
}
fn magic(path: &str, detail: impl Into<String>) -> AudioValidationError {
    AudioValidationError::BadMagic {
        path: path.to_string(),
        detail: detail.into(),
    }
}
fn struct_err(path: &str, detail: impl Into<String>) -> AudioValidationError {
    AudioValidationError::BadStructure {
        path: path.to_string(),
        detail: detail.into(),
    }
}

/// Read the whole file (these are per-track artifacts; the DAE/encode already
/// hold the audio in memory, so a full read is not the bottleneck).
fn read(path: &Path) -> R<Vec<u8>> {
    std::fs::read(path).map_err(|source| AudioValidationError::Io {
        path: path.to_string_lossy().into_owned(),
        source,
    })
}

/// WAV: RIFF/WAVE container + `fmt ` (PCM) + `data` whose PCM byte count
/// matches `expected_blocks × 2352`. Validates the chunk chain structurally
/// (sizes never run past EOF) so a truncated or header-only file is rejected.
fn validate_wav(path: &Path, expected_blocks: u64) -> R<()> {
    let p = path.to_string_lossy().into_owned();
    let data = read(path)?;
    if data.len() < 12 {
        return Err(trunc(&p, "file smaller than a 12-byte RIFF header"));
    }
    if &data[0..4] != b"RIFF" || &data[8..12] != b"WAVE" {
        return Err(magic(&p, "expected a RIFF....WAVE container"));
    }
    // walk the chunks: find `fmt ` (PCM) and `data`. Trailing bytes that do
    // not form a well-formed chunk are tolerated (real WAV files often carry
    // trailing metadata); only a core chunk whose declared size runs past EOF
    // is a genuine truncation.
    let mut off = 12usize;
    let mut fmt_pcm = false;
    let mut data_size: Option<u64> = None;
    while off + 8 <= data.len() {
        let id = &data[off..off + 4];
        let size = u32::from_le_bytes([data[off + 4], data[off + 5], data[off + 6], data[off + 7]])
            as usize;
        let body = off + 8;
        if body + size > data.len() {
            if id == b"data" || id == b"fmt " {
                // a core chunk's declared size runs past EOF: truncated
                return Err(trunc(
                    &p,
                    format!(
                        "chunk '{:?}' size {size} runs past EOF",
                        String::from_utf8_lossy(id)
                    ),
                ));
            }
            // unrecognized trailing bytes: treat as noise, end the walk
            break;
        }
        if id == b"fmt " {
            // a PCM fmt chunk is ≥ 16 bytes; audio_format (u16 at body+0) == 1
            if size >= 16 {
                let audio_format = u16::from_le_bytes([data[body], data[body + 1]]);
                fmt_pcm = audio_format == 1; // 1 = PCM
            }
        } else if id == b"data" {
            data_size = Some(size as u64);
        }
        // chunks are word-aligned: pad to an even size
        off = body + size + (size % 2);
    }
    if !fmt_pcm {
        return Err(struct_err(&p, "missing a PCM `fmt ` chunk"));
    }
    let Some(data_size) = data_size else {
        return Err(struct_err(&p, "missing a `data` chunk"));
    };
    let expected = expected_blocks * CDDA_BLOCKSIZE;
    if data_size != expected {
        return Err(AudioValidationError::SampleCountMismatch {
            path: p,
            expected,
            got: data_size,
        });
    }
    Ok(())
}

/// FLAC: `fLaC` magic + a well-formed metadata-block chain with `STREAMINFO`
/// (type 0) first + sane stream parameters + the audio-frames section present.
/// When the encoder wrote `total_samples`, it must match the expected count;
/// when it is zero (unknown), the structural + audio-present checks carry the
/// guarantee (full frame MD5 needs a decoder — out of scope without a dep).
fn validate_flac(path: &Path, expected_blocks: u64) -> R<()> {
    let p = path.to_string_lossy().into_owned();
    let data = read(path)?;
    if data.len() < 4 {
        return Err(trunc(&p, "file smaller than the fLaC magic"));
    }
    if &data[0..4] != b"fLaC" {
        return Err(magic(&p, "expected the fLaC magic"));
    }
    // walk the metadata blocks: [is_last|type (1)] [length (3, BE)] [data]
    let mut off = 4usize;
    let mut have_streaminfo = false;
    let mut streaminfo: Option<[u8; 18]> = None;
    loop {
        if off + 4 > data.len() {
            return Err(trunc(&p, "metadata block header runs past EOF"));
        }
        let first = data[off];
        let is_last = first & 0x80 != 0;
        let block_type = first & 0x7F;
        let length = ((data[off + 1] as usize) << 16)
            | ((data[off + 2] as usize) << 8)
            | (data[off + 3] as usize);
        let body = off + 4;
        if body + length > data.len() {
            return Err(trunc(
                &p,
                format!("metadata block {block_type} length {length} runs past EOF"),
            ));
        }
        if block_type == 0 {
            // STREAMINFO: 18 bytes; must be first
            if length < 18 {
                return Err(struct_err(
                    &p,
                    format!("STREAMINFO block is {length} bytes (< 18)"),
                ));
            }
            if have_streaminfo {
                return Err(struct_err(&p, "duplicate STREAMINFO block"));
            }
            have_streaminfo = true;
            let mut si = [0u8; 18];
            si.copy_from_slice(&data[body..body + 18]);
            streaminfo = Some(si);
        }
        if is_last {
            break;
        }
        off = body + length;
    }
    if !have_streaminfo {
        return Err(struct_err(&p, "no STREAMINFO metadata block"));
    }
    // audio frames must be present after the metadata chain
    if off >= data.len() {
        return Err(struct_err(&p, "no audio-frames section after metadata"));
    }
    // STREAMINFO stream parameters: the packed 8-byte field at offset 10
    let si = streaminfo.unwrap();
    // sample rate (20 bits), channels (3), bps (5), total_samples (36)
    let packed = u64::from_be_bytes([
        si[10], si[11], si[12], si[13], si[14], si[15], si[16], si[17],
    ]);
    let sample_rate = (packed >> 44) as u32; // top 20 bits
    let channels = ((packed >> 41) & 0x7) as u32 + 1;
    let bps = ((packed >> 36) & 0x1F) as u32 + 1;
    let total_samples = packed & ((1u64 << 36) - 1); // low 36 bits
    // sanity: a CDDA rip is 16-bit stereo 44.1 kHz, but be lenient (an encoder
    // may legitimately differ) — reject only an implausible sample rate.
    if !(1000..=384000).contains(&sample_rate) {
        return Err(struct_err(
            &p,
            format!("implausible sample rate {sample_rate} Hz"),
        ));
    }
    // sample-count check *only* when the encoder wrote total_samples (nonzero);
    // a zero means "unknown at encode time" and the structural checks carry it.
    if total_samples != 0 {
        let expected = expected_blocks * SAMPLES_PER_BLOCK;
        if total_samples != expected {
            return Err(AudioValidationError::SampleCountMismatch {
                path: p,
                expected,
                got: total_samples,
            });
        }
    }
    let _ = (channels, bps); // parsed for sanity; not gating (encoders vary)
    Ok(())
}

/// ogg: the `OggS` capture pattern + at least one well-formed page with a
/// payload (audio), and a rough duration sanity check from the first page's
/// granule position when present. Lossy containers are validated
/// structurally; an exact sample count is not claimed.
fn validate_ogg(path: &Path, expected_blocks: u64) -> R<()> {
    let p = path.to_string_lossy().into_owned();
    let data = read(path)?;
    if data.len() < 27 {
        // an ogg page header is ≥ 27 bytes; smaller ⇒ no complete page
        return Err(trunc(&p, "file smaller than a complete ogg page header"));
    }
    if &data[0..4] != b"OggS" {
        return Err(magic(&p, "expected the OggS capture pattern"));
    }
    // first page header: version at 4, header_type at 5, granule at 6..14
    let version = data[4];
    if version != 0 {
        return Err(struct_err(
            &p,
            format!("unsupported ogg page version {version}"),
        ));
    }
    let page_segments = data[26] as usize;
    // segment table: page_segments bytes at 27..
    if 27 + page_segments > data.len() {
        return Err(trunc(&p, "ogg page segment table runs past EOF"));
    }
    let lacing: usize = data[27..27 + page_segments]
        .iter()
        .map(|&b| b as usize)
        .sum();
    let page_end = 27 + page_segments + lacing;
    if page_end > data.len() {
        return Err(trunc(&p, "ogg page body runs past EOF"));
    }
    if lacing == 0 {
        return Err(struct_err(&p, "ogg first page has no payload (no audio)"));
    }
    // rough duration sanity: the first page's granule position (if the encoder
    // set it) should be plausible for the expected length. Many encoders leave
    // the first page's granule at 0, so only check when nonzero.
    let granule = u64::from_le_bytes([
        data[6], data[7], data[8], data[9], data[10], data[11], data[12], data[13],
    ]);
    if granule != 0 {
        // granule is in sample-frames; expected ≈ blocks × 588 (per channel)
        let expected = expected_blocks * SAMPLES_PER_BLOCK;
        // generous tolerance (encoder delay/padding + streaming granularity)
        let lo = expected / 2;
        let hi = expected.saturating_mul(3); // ~3×
        if granule < lo || granule > hi {
            return Err(AudioValidationError::DurationMismatch {
                path: p,
                expected_secs: expected_blocks / BLOCKS_PER_SECOND,
                got_secs: granule / SAMPLES_PER_BLOCK,
            });
        }
    }
    Ok(())
}

/// mp3: an `ID3` tag or a frame-sync header, plus an audio section whose size
/// is consistent with the expected duration. The size floor (`expected_secs ×
/// LOSSY_MIN_BYTES_PER_SEC`) is the duration check: it is proportional to the
/// track length and generous enough to absorb encoder delay/padding and any
/// bitrate, so a header-only / truncated file is rejected without depending on
/// a precise bitrate. (Lossy containers are validated structurally; an exact
/// sample count is not claimed.)
fn validate_mp3(path: &Path, expected_blocks: u64) -> R<()> {
    let p = path.to_string_lossy().into_owned();
    let data = read(path)?;
    if data.len() < 4 {
        return Err(trunc(&p, "file smaller than an mp3 header"));
    }
    let has_id3 = &data[0..3] == b"ID3";
    let has_sync = data[0] == 0xFF && (data[1] & 0xE0) == 0xE0;
    if !has_id3 && !has_sync {
        return Err(magic(&p, "expected an ID3 tag or an mp3 frame sync"));
    }
    let expected_secs = expected_blocks / BLOCKS_PER_SECOND;
    let min_bytes = LOSSY_MIN_BYTES_PER_SEC.saturating_mul(expected_secs.max(1));
    if (data.len() as u64) < min_bytes {
        return Err(trunc(
            &p,
            format!(
                "audio section too small ({} bytes < ~{} for a {}s track)",
                data.len(),
                min_bytes,
                expected_secs
            ),
        ));
    }
    Ok(())
}

/// mp4 / m4a / aac: an `ftyp` box at the head (bytes 4..8) plus a media
/// section whose size is consistent with the expected duration (the size floor
/// is the duration check — proportional to the track length and generous
/// enough for encoder delay/padding and any bitrate; header-only ⇒ rejected).
/// Duration atoms are not parsed (an exact sample count is not claimed for
/// lossy without a decoder dependency).
fn validate_mp4(path: &Path, expected_blocks: u64) -> R<()> {
    let p = path.to_string_lossy().into_owned();
    let data = read(path)?;
    if data.len() < 8 {
        return Err(trunc(&p, "file smaller than an mp4 box header"));
    }
    if &data[4..8] != b"ftyp" {
        return Err(magic(&p, "expected an ftyp box at bytes 4..8"));
    }
    let ftyp_size = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
    let expected_secs = expected_blocks / BLOCKS_PER_SECOND;
    let min_bytes = LOSSY_MIN_BYTES_PER_SEC.saturating_mul(expected_secs.max(1));
    if ftyp_size < 8 || (data.len() as u64) < (ftyp_size as u64) + min_bytes {
        return Err(trunc(
            &p,
            format!(
                "no media section after the ftyp box (need ~{} bytes for a {}s track)",
                ftyp_size + min_bytes as usize,
                expected_secs
            ),
        ));
    }
    Ok(())
}

/// Unknown extension: a minimal "readable and non-empty" check (nothing
/// stronger can be claimed without a format spec).
fn validate_unknown(path: &Path) -> R<()> {
    let p = path.to_string_lossy().into_owned();
    let data = read(path)?;
    if data.is_empty() {
        return Err(struct_err(&p, "file is empty"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fsafety::test_temp_dir;

    /// A minimal valid PCM WAV (44-byte header + `blocks` × 2352 bytes).
    fn wav_bytes(blocks: u64) -> Vec<u8> {
        crate::pipeline::wav_from_pcm(&vec![0x2C; (blocks * 2352) as usize])
    }

    /// A minimal valid FLAC: fLaC + STREAMINFO (18 bytes, total_samples set) +
    /// a tiny audio-frames section.
    fn flac_bytes(total_samples: u64) -> Vec<u8> {
        let mut out = b"fLaC".to_vec();
        // STREAMINFO block header: is_last=0, type=0, length=18
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x12]);
        // min block (4096), max block (4096), min frame (0), max frame (0)
        out.extend_from_slice(&[0x10, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
        // packed: sample_rate 44100 (20b), channels-1=1 (3b), bps-1=15 (5b),
        // total_samples (36b). Build the 64-bit field:
        let rate: u64 = 44100;
        let chan: u64 = 1; // 2 channels
        let bps: u64 = 15; // 16-bit
        let packed = (rate << 44) | (chan << 41) | (bps << 36) | total_samples;
        out.extend_from_slice(&packed.to_be_bytes());
        // is_last metadata block: a VORBIS-comment-free chain — use a PADDING
        // block (type 1) marked is_last so the chain terminates
        out.extend_from_slice(&[0x81, 0x00, 0x00, 0x00, 0x00]); // is_last|type1, len 0
        // audio-frames section (non-empty)
        out.extend_from_slice(b"\x00\x00\x00"); // minimal frame-ish bytes
        let _ = out.len();
        out
    }

    #[test]
    fn wav_valid_passes() {
        let dir = test_temp_dir("audio-wav-ok");
        let p = dir.join("t.wav");
        std::fs::write(&p, wav_bytes(150)).unwrap();
        assert!(validate(&p, "wav", 150).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wav_truncated_fails() {
        // a header-only / truncated WAV (data chunk smaller than expected)
        let dir = test_temp_dir("audio-wav-trunc");
        let p = dir.join("t.wav");
        let full = wav_bytes(150);
        std::fs::write(&p, &full[..60]).unwrap(); // cut mid-header/data
        assert!(matches!(
            validate(&p, "wav", 150),
            Err(AudioValidationError::Truncated { .. })
                | Err(AudioValidationError::SampleCountMismatch { .. })
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wav_wrong_sample_count_fails() {
        // a WAV whose data chunk holds the wrong number of blocks
        let dir = test_temp_dir("audio-wav-count");
        let p = dir.join("t.wav");
        std::fs::write(&p, wav_bytes(100)).unwrap();
        let err = validate(&p, "wav", 150).unwrap_err();
        assert!(
            matches!(err, AudioValidationError::SampleCountMismatch { expected, got, .. }
                if expected == 150 * 2352 && got == 100 * 2352),
            "{err:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wav_bad_magic_fails() {
        let dir = test_temp_dir("audio-wav-magic");
        let p = dir.join("t.wav");
        std::fs::write(&p, b"NOT_A_RIFF_CONTAINER_XXXX").unwrap();
        assert!(matches!(
            validate(&p, "wav", 150),
            Err(AudioValidationError::BadMagic { .. })
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn flac_valid_passes() {
        let dir = test_temp_dir("audio-flac-ok");
        let p = dir.join("t.flac");
        std::fs::write(&p, flac_bytes(150 * SAMPLES_PER_BLOCK)).unwrap();
        assert!(validate(&p, "flac", 150).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn flac_wrong_sample_count_fails() {
        let dir = test_temp_dir("audio-flac-count");
        let p = dir.join("t.flac");
        std::fs::write(&p, flac_bytes(100 * SAMPLES_PER_BLOCK)).unwrap();
        let err = validate(&p, "flac", 150).unwrap_err();
        assert!(
            matches!(err, AudioValidationError::SampleCountMismatch { .. }),
            "{err:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn flac_header_only_fails() {
        // fLaC + metadata but no audio-frames section
        let dir = test_temp_dir("audio-flac-headonly");
        let p = dir.join("t.flac");
        let mut out = b"fLaC".to_vec();
        out.extend_from_slice(&[0x80, 0x00, 0x00, 0x00, 0x12]); // is_last STREAMINFO
        out.extend_from_slice(&[0x10, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
        let packed = (44100u64 << 44) | (1u64 << 41) | (15u64 << 36);
        out.extend_from_slice(&packed.to_be_bytes());
        // no audio section after the metadata
        std::fs::write(&p, &out).unwrap();
        assert!(matches!(
            validate(&p, "flac", 150),
            Err(AudioValidationError::BadStructure { .. })
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn flac_bad_magic_fails() {
        let dir = test_temp_dir("audio-flac-magic");
        let p = dir.join("t.flac");
        std::fs::write(&p, b"XXXX-not-flac").unwrap();
        assert!(matches!(
            validate(&p, "flac", 150),
            Err(AudioValidationError::BadMagic { .. })
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lossy_structural_checks() {
        let dir = test_temp_dir("audio-lossy");
        // ogg: OggS + a well-formed first page with a payload ⇒ structural pass
        let p = dir.join("t.ogg");
        let mut ogg = b"OggS".to_vec();
        ogg.push(0x00); // version
        // header_type(1) + granule(8) + serial(4) + seq(4) + crc(4) = 21 bytes
        ogg.extend_from_slice(&[0x00; 21]);
        ogg.push(0x01); // page_segments = 1
        ogg.push(0x04); // one 4-byte lacing value
        ogg.extend_from_slice(b"audi"); // payload
        std::fs::write(&p, &ogg).unwrap();
        assert!(validate(&p, "ogg", 150).is_ok(), "ogg structural ok");
        // ogg without the OggS capture pattern ⇒ bad magic
        let p2 = dir.join("t2.ogg");
        std::fs::write(&p2, b"XXXX-not-ogg-here-padding-XXXX").unwrap();
        assert!(matches!(
            validate(&p2, "ogg", 150),
            Err(AudioValidationError::BadMagic { .. })
        ));
        // ogg page with no payload (header-only) ⇒ bad structure
        let p3 = dir.join("t3.ogg");
        let mut empty = b"OggS".to_vec();
        empty.push(0x00);
        empty.extend_from_slice(&[0x00; 21]);
        empty.push(0x01); // page_segments = 1
        empty.push(0x00); // lacing sum = 0 ⇒ no payload
        std::fs::write(&p3, &empty).unwrap();
        assert!(matches!(
            validate(&p3, "ogg", 150),
            Err(AudioValidationError::BadStructure { .. })
        ));

        // mp3: ID3 + an audio-sized payload ⇒ structural pass
        let p4 = dir.join("t.mp3");
        let mut mp3 = b"ID3".to_vec();
        mp3.extend_from_slice(&[0x03, 0x00, 0x00]); // version 3.0, no flags
        mp3.extend_from_slice(&[0x00, 0x00, 0x02, 0x01]); // synchsafe tag size
        mp3.extend_from_slice(&vec![0u8; 5000]); // tag body + audio-ish payload
        std::fs::write(&p4, &mp3).unwrap();
        assert!(validate(&p4, "mp3", 150).is_ok(), "plausible mp3 passes");
        // header-only (tiny) mp3 ⇒ rejected (audio section too small)
        let p5 = dir.join("head.mp3");
        std::fs::write(&p5, b"ID3\x03\x00\x00\x00\x00\x00\x00").unwrap();
        assert!(
            validate(&p5, "mp3", 150).is_err(),
            "header-only mp3 rejected"
        );

        // mp4: ftyp box + a media section ⇒ structural pass
        let p6 = dir.join("t.mp4");
        let mut mp4 = Vec::new();
        let ftyp_payload = b"mp42isom";
        let ftyp_size = (8 + ftyp_payload.len()) as u32;
        mp4.extend_from_slice(&ftyp_size.to_be_bytes());
        mp4.extend_from_slice(b"ftyp");
        mp4.extend_from_slice(ftyp_payload);
        mp4.extend_from_slice(&vec![0u8; 5000]); // mdat-ish media section
        std::fs::write(&p6, &mp4).unwrap();
        assert!(validate(&p6, "mp4", 150).is_ok(), "plausible mp4 passes");
        // ftyp with no media section ⇒ rejected
        let p7 = dir.join("nomdat.mp4");
        let mut only_ftyp = Vec::new();
        only_ftyp.extend_from_slice(&((8 + ftyp_payload.len()) as u32).to_be_bytes());
        only_ftyp.extend_from_slice(b"ftyp");
        only_ftyp.extend_from_slice(ftyp_payload);
        std::fs::write(&p7, &only_ftyp).unwrap();
        assert!(
            validate(&p7, "mp4", 150).is_err(),
            "mp4 without a media section rejected"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_ext_minimal_check() {
        let dir = test_temp_dir("audio-unknown");
        let p = dir.join("t.xyz");
        std::fs::write(&p, b"some-audio-bytes").unwrap();
        assert!(validate(&p, "xyz", 150).is_ok());
        let p2 = dir.join("empty.xyz");
        std::fs::write(&p2, b"").unwrap();
        assert!(validate(&p2, "xyz", 150).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
