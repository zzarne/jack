//! TOC model and cdrdao TOC file parser.
//!
//! The cdrdao format (what `--from-tocfile` reads) looks like:
//!
//! ```text
//! CD_DA
//!
//! CATALOG "0000000000000"
//!
//! // Track 1
//! TRACK AUDIO
//! COPY
//! NO PRE_EMPHASIS
//! TWO_CHANNEL_AUDIO
//! FILE "data.bin" 0 07:15:01
//!
//! // Track 2
//! TRACK AUDIO
//! COPY
//! NO PRE_EMPHASIS
//! TWO_CHANNEL_AUDIO
//! FILE "data.bin" 07:15:01 05:42:38
//! START 00:00:11
//! ```
//!
//! Note: this is cdrdao syntax, *not* cuesheet.
//!
//! # Layout model
//!
//! A `START mm:ss:ff` statement marks a pregap of P blocks: the track's
//! audio begins P blocks after its sequential position and its audio
//! length is the declared length minus P. The pregap region belongs to
//! the track and precedes its audio. For track 1 the pregap region simply
//! starts at disc offset 0. A track 1 without `START` but with `SILENCE`
//! uses the silence total as its pregap (jack 1.3 compatibility, kept).
//!
//! Invariant per track *i*: `start_i = end_of_track_(i-1) + pregap_i` and
//! `pregap_i + length_i = declared_i` (the region the track occupies).
//!
//! The original's "virtual track 0" trick is folded into this model: it
//! exists only to hold track 1's pregap, which here is just track 1's own
//! `pregap` field. The declared image-offset token of `FILE` lines is
//! informational; image positions are tracked sequentially and restart
//! at 0 whenever a new image file begins.

use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::cdtime::CDTime;
use crate::config::TocEffort;

/// Audio vs. data ("other") track. Only audio tracks are ripped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackType {
    Audio,
    Other,
}

/// Where a track's audio comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Media {
    Image,
    Cd,
}

// ---------------------------------------------------------------------------
// CD-TEXT model (READ TOC/PMA/ATIP format 5; cdrdao's CD_TEXT toc statements).
// ---------------------------------------------------------------------------

/// A CD-TEXT pack type, with the toc-file keyword it renders as. The binary
/// kinds (Genre, TocInfo1/2, SizeInfo) carry raw bytes; the rest carry text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CdTextKind {
    Title,
    Performer,
    Songwriter,
    Composer,
    Arranger,
    Message,
    DiscId,
    Genre,
    TocInfo1,
    TocInfo2,
    UpcEanIsrc,
    SizeInfo,
}

impl CdTextKind {
    /// Map an MMC CD-TEXT pack type byte (0x80..=0x8f) to a kind; the
    /// reserved/closed types (0x8a..=0x8d) are skipped.
    fn from_pack_type(b: u8) -> Option<Self> {
        Some(match b {
            0x80 => CdTextKind::Title,
            0x81 => CdTextKind::Performer,
            0x82 => CdTextKind::Songwriter,
            0x83 => CdTextKind::Composer,
            0x84 => CdTextKind::Arranger,
            0x85 => CdTextKind::Message,
            0x86 => CdTextKind::DiscId,
            0x87 => CdTextKind::Genre,
            0x88 => CdTextKind::TocInfo1,
            0x89 => CdTextKind::TocInfo2,
            0x8e => CdTextKind::UpcEanIsrc,
            0x8f => CdTextKind::SizeInfo,
            _ => return None,
        })
    }

    /// Whether this kind carries raw binary bytes (vs text).
    fn is_binary(self) -> bool {
        matches!(
            self,
            CdTextKind::Genre | CdTextKind::TocInfo1 | CdTextKind::TocInfo2 | CdTextKind::SizeInfo
        )
    }

    /// The toc-file keyword. `UpcEanIsrc` renders as `ISRC` on a track and
    /// `UPC_EAN` at album level (cdrdao's `packType2String(isTrack, ..)`).
    fn keyword(self, is_track: bool) -> &'static str {
        match self {
            CdTextKind::Title => "TITLE",
            CdTextKind::Performer => "PERFORMER",
            CdTextKind::Songwriter => "SONGWRITER",
            CdTextKind::Composer => "COMPOSER",
            CdTextKind::Arranger => "ARRANGER",
            CdTextKind::Message => "MESSAGE",
            CdTextKind::DiscId => "DISC_ID",
            CdTextKind::Genre => "GENRE",
            CdTextKind::TocInfo1 => "TOC_INFO1",
            CdTextKind::TocInfo2 => "TOC_INFO2",
            CdTextKind::UpcEanIsrc => {
                if is_track {
                    "ISRC"
                } else {
                    "UPC_EAN"
                }
            }
            CdTextKind::SizeInfo => "SIZE_INFO",
        }
    }
}

/// A CD-TEXT item's value: a text string (SBCC packs) or raw bytes (binary
/// packs, rendered as a `{ n, n, .. }` list).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CdTextValue {
    Text(String),
    Binary(Vec<u8>),
}

/// One CD-TEXT item: a pack-type keyword and its value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CdTextItem {
    pub kind: CdTextKind,
    pub value: CdTextValue,
}

/// One language block (0..=7): the items sharing a CD-TEXT language block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CdTextBlock {
    pub language: u8,
    pub items: Vec<CdTextItem>,
}

/// A CD-TEXT container — album-level (on [`Toc`]) or per-track (on
/// [`TocEntry`]). `language_map` maps a block number to its language code and
/// is only meaningful at album level (cdrdao emits it just for the global
/// block). Empty when the disc carries no CD-TEXT.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CdText {
    pub language_map: Vec<(u8, u8)>,
    pub blocks: Vec<CdTextBlock>,
}

impl CdText {
    pub fn is_empty(&self) -> bool {
        self.language_map.is_empty() && self.blocks.is_empty()
    }
}

/// Emit a CD-TEXT container as cdrdao toc lines: `CD_TEXT { .. }` with an
/// optional album-level `LANGUAGE_MAP`. `is_track` selects the per-track
/// keyword form (UPC_EAN → ISRC) and suppresses the language map, exactly as
/// cdrdao's `CdTextContainer::print(isTrack, ..)` does.
fn emit_cdtext(ct: &CdText, is_track: bool) -> String {
    let mut out = String::new();
    out.push_str("CD_TEXT {\n");
    if !is_track && !ct.language_map.is_empty() {
        out.push_str("  LANGUAGE_MAP {\n");
        for (idx, code) in &ct.language_map {
            out.push_str(&format!("    {idx}: {code}\n"));
        }
        out.push_str("  }\n");
    }
    for block in &ct.blocks {
        out.push_str(&format!("  LANGUAGE {} {{\n", block.language));
        for item in &block.items {
            out.push_str("    ");
            out.push_str(&emit_cdtext_item(item, is_track));
            out.push_str("\n");
        }
        out.push_str("  }\n");
    }
    out.push_str("}\n");
    out
}

/// Emit one CD-TEXT item: `KEY "text"` (escaping `"` and `\`) for text kinds,
/// `KEY { n, n, .. }` (decimal byte list) for binary kinds.
fn emit_cdtext_item(item: &CdTextItem, is_track: bool) -> String {
    let key = item.kind.keyword(is_track);
    match &item.value {
        CdTextValue::Text(t) => {
            let mut esc = String::with_capacity(t.len() + 2);
            for c in t.chars() {
                match c {
                    '"' => esc.push_str("\\\""),
                    '\\' => esc.push_str("\\\\"),
                    _ => esc.push(c),
                }
            }
            format!("{key} \"{esc}\"")
        }
        CdTextValue::Binary(bytes) => {
            let nums: Vec<String> = bytes.iter().map(|b| b.to_string()).collect();
            format!("{key} {{ {} }}", nums.join(", "))
        }
    }
}

/// One TOC entry (track).
///
/// `start` and `length` are in CDDA blocks and already account for the
/// track's pregap (see module docs). `image_offset` is the offset of the
/// track's audio within its `image_name` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TocEntry {
    pub number: u32,
    pub track_type: TrackType,
    /// Whether the track may be copied (cdrdao `COPY` / `NO COPY`).
    pub copy: bool,
    pub preemphasis: bool,
    /// 1, 2 or 4 channels; 0 for data tracks (not applicable).
    pub channels: u8,
    pub media: Media,
    /// Image file this track is read from; relative names resolve
    /// against the TOC file's directory.
    pub image_name: Option<PathBuf>,
    /// Block offset of the track's audio within `image_name`.
    pub image_offset: u64,
    /// Block offset of the track's audio start within the disc.
    pub start: u64,
    /// Audio length in blocks (excluding pregap).
    pub length: u64,
    /// Pregap in blocks (region before `start`, attributed to this track).
    pub pregap: u64,
    /// Media catalog number (MCN), from the `CATALOG` statement.
    pub mcn: Option<String>,
    pub isrc: Option<String>,
    /// Per-track CD-TEXT (TITLE/PERFORMER/…); empty when the track carries none.
    pub cdtext: CdText,
}

impl TocEntry {
    /// Whether this track gets ripped (audio only).
    pub fn is_ripped(&self) -> bool {
        self.track_type == TrackType::Audio
    }

    /// First block of the track's region (pregap included).
    pub fn region_start(&self) -> u64 {
        self.start - self.pregap
    }

    /// Total blocks the track occupies (pregap + audio).
    pub fn region_length(&self) -> u64 {
        self.pregap + self.length
    }
}

/// A parsed TOC: the real tracks (cdrdao's virtual track 0 is folded into
/// the pregap handling and not part of `entries`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toc {
    pub entries: Vec<TocEntry>,
    /// Total blocks covered by all track regions (incl. pregaps).
    pub end_pos: u64,
    /// Album-level CD-TEXT (TITLE/PERFORMER/GENRE/… for the disc); empty when
    /// the disc carries none.
    pub cdtext: CdText,
}

impl Toc {
    /// The single image file all tracks live in, if they share one.
    pub fn image_file(&self) -> Option<&Path> {
        let mut iter = self.entries.iter().map(|e| e.image_name.as_deref());
        let Some(Some(first)) = iter.next() else {
            return None;
        };
        if iter.all(|n| n == Some(first)) {
            Some(first)
        } else {
            None
        }
    }

    /// The ripped (audio) tracks.
    pub fn audio_tracks(&self) -> impl Iterator<Item = &TocEntry> {
        self.entries.iter().filter(|e| e.is_ripped())
    }

    /// Render as a cdrdao-style TOC (round-trips with [`parse_cdrdao_toc`]).
    ///
    /// Mirrors what `cdrdao read-toc` writes: a disc-type header (`CD_DA` for
    /// audio-only, `CD_ROM` when a data track is present), an optional
    /// `CATALOG` (MCN), a provenance comment, and one block per track carrying
    /// the control-nibble flags, a `SILENCE` pre-gap, the `FILE` audio
    /// reference and a `START` marker. The `FILE` name uses the disc's shared
    /// image (when all tracks live in one image) so re-reading infers image
    /// mode; otherwise a per-track `track_N.wav` name is used.
    pub fn to_cdrdao(&self) -> String {
        let mut out = String::new();
        // Disc type: a data track makes it CD_ROM, audio-only stays CD_DA
        // (cdrdao's tocType rule; CD_ROM_XA is not modelled).
        let disc_type = if self
            .entries
            .iter()
            .any(|e| e.track_type == TrackType::Other)
        {
            "CD_ROM"
        } else {
            "CD_DA"
        };
        out.push_str(disc_type);
        out.push_str("\n\n");
        if let Some(mcn) = self.entries.first().and_then(|e| e.mcn.as_deref()) {
            out.push_str(&format!("CATALOG \"{mcn}\"\n\n"));
        }
        let ids = crate::discid::from_toc(self);
        out.push_str(&format!("// MusicBrainz-DiscID={}\n\n", ids.musicbrainz));
        // Album-level CD-TEXT (cdrdao prints the global block here, before the
        // tracks); omitted when the disc carries none.
        if !self.cdtext.is_empty() {
            out.push_str(&emit_cdtext(&self.cdtext, false));
            out.push_str("\n");
        }
        let shared_image = self
            .image_file()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned());
        for e in &self.entries {
            out.push_str(&format!("// Track {}\n", e.number));
            out.push_str(match e.track_type {
                TrackType::Audio => "TRACK AUDIO\n",
                TrackType::Other => "TRACK MODE1\n",
            });
            out.push_str(if e.copy { "COPY\n" } else { "NO COPY\n" });
            // Pre-emphasis / channel / ISRC are audio-track concepts.
            if e.track_type == TrackType::Audio {
                out.push_str(if e.preemphasis {
                    "PRE_EMPHASIS\n"
                } else {
                    "NO PRE_EMPHASIS\n"
                });
                out.push_str(match e.channels {
                    4 => "FOUR_CHANNEL_AUDIO\n",
                    _ => "TWO_CHANNEL_AUDIO\n",
                });
                if let Some(isrc) = &e.isrc {
                    out.push_str(&format!("ISRC \"{isrc}\"\n"));
                }
                // Per-track CD-TEXT (cdrdao prints the track's block after the
                // control flags, before the layout statements).
                if !e.cdtext.is_empty() {
                    out.push_str(&emit_cdtext(&e.cdtext, true));
                }
            }
            // Pre-gap as zero data, then the audio reference, then the START
            // marker (cdrdao read-toc layout); SILENCE/START appear only when
            // the track actually has a pre-gap. FILE carries the audio length
            // (the pregap is the separate SILENCE).
            if e.pregap > 0 {
                out.push_str(&format!("SILENCE {}\n", CDTime::from_blocks(e.pregap)));
            }
            let file_name = shared_image
                .clone()
                .unwrap_or_else(|| format!("track_{}.wav", e.number));
            out.push_str(&format!(
                "FILE \"{}\" 0 {}\n",
                file_name,
                CDTime::from_blocks(e.length)
            ));
            if e.pregap > 0 {
                out.push_str(&format!("START {}\n", CDTime::from_blocks(e.pregap)));
            }
            out.push_str("\n");
        }
        out
    }
}

#[derive(Debug, Error)]
pub enum TocError {
    #[error("cannot read TOC file '{path}': {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("malformed TOC line '{line}': {reason}")]
    Malformed { line: String, reason: String },
    #[error("TOC file contains no tracks")]
    NoTracks,
    #[error("cannot read TOC from device '{device}': {reason}")]
    Device { device: String, reason: String },
}

/// Parse `cdparanoia -d <device> -Q` output into a [`Toc`] (device mode).
///
/// cdparanoia's quick-query TOC table lists, per audio track: number,
/// length (blocks), begin (blocks), copy, pre-emphasis and channel count
/// (the `[MM:SS.cc]` time annotations are ignored). Device mode has no
/// image file, so entries carry [`Media::Cd`], no pregap (cdparanoia
/// handles the disc layout when ripping each track) and no image offset.
pub fn parse_cdparanoia_toc(output: &str) -> Result<Toc, TocError> {
    let mut entries = Vec::new();
    for line in output.lines() {
        // drop the [MM:SS.cc] time annotations; keep number/length/begin/flags
        let tokens: Vec<&str> = line
            .split_whitespace()
            .filter(|t| !t.starts_with('['))
            .collect();
        // a track line starts with "N." (e.g. "1."); anything else is skipped
        let Some(num) = tokens.first().and_then(|t| t.strip_suffix('.')) else {
            continue;
        };
        let Ok(number) = num.parse::<u32>() else {
            continue;
        };
        if tokens.len() < 3 {
            return Err(TocError::Malformed {
                line: line.to_string(),
                reason: "track line missing length/begin".to_string(),
            });
        }
        let length = tokens[1].parse::<u64>().map_err(|_| TocError::Malformed {
            line: line.to_string(),
            reason: format!("bad length '{}'", tokens[1]),
        })?;
        let start = tokens[2].parse::<u64>().map_err(|_| TocError::Malformed {
            line: line.to_string(),
            reason: format!("bad begin '{}'", tokens[2]),
        })?;
        let copy = tokens
            .get(3)
            .map(|c| !c.eq_ignore_ascii_case("NO"))
            .unwrap_or(true);
        let preemphasis = tokens
            .get(4)
            .map(|p| p.eq_ignore_ascii_case("yes"))
            .unwrap_or(false);
        let channels = tokens
            .get(5)
            .and_then(|c| c.parse::<u8>().ok())
            .unwrap_or(2);
        entries.push(TocEntry {
            number,
            track_type: TrackType::Audio,
            copy,
            preemphasis,
            channels,
            media: Media::Cd,
            image_name: None,
            image_offset: 0,
            start,
            length,
            pregap: 0,
            mcn: None,
            isrc: None,
            cdtext: CdText::default(),
        });
    }
    if entries.is_empty() {
        return Err(TocError::NoTracks);
    }
    let end_pos = entries.iter().map(|e| e.region_length()).sum();
    Ok(Toc {
        entries,
        end_pos,
        cdtext: CdText::default(),
    })
}

/// Read the TOC from a CD device. A real drive is queried in-process via
/// SG_IO (MMC READ TOC), with cdparanoia (`cdparanoia -d <device> -Q`) as an
/// optional fallback for drives that reject SCSI passthrough; a regular-file
/// "drive" (headless / sandbox setups) carries no embedded TOC, so a default
/// single-track layout is inferred from the file. `effort` controls how much
/// extra metadata is read from the drive (cumulative levels). The device-mode
/// counterpart of [`parse_cdrdao_toc`]: used when no `--from-tocfile` is given.
pub fn read_device_toc(device: &str, effort: TocEffort) -> Result<Toc, TocError> {
    // A regular-file "drive" can't be queried; infer the TOC from the file.
    if let Ok(meta) = std::fs::metadata(device) {
        if meta.is_file() {
            return read_file_device_toc(device);
        }
    }
    // Real drive: base MMC READ TOC in-process, with the cdparanoia fallback.
    let mut toc = match read_device_toc_sgio(device) {
        Ok(toc) => toc,
        Err(sgio) => match read_device_toc_cdparanoia(device) {
            Ok(toc) => toc,
            Err(_) => return Err(sgio),
        },
    };
    // Best-effort extras gated by effort; a failure warns and keeps the base.
    for w in read_device_extras(device, &mut toc, effort) {
        eprintln!(" *warning* {w}");
    }
    Ok(toc)
}

/// Layer extra metadata reads on top of the base TOC, gated by `effort`
/// (cumulative: each level includes the ones below). Every read is
/// best-effort — a failure is collected as a warning string and the base TOC
/// is kept, never a hard error. The device is opened once and shared by the
/// level readers.
fn read_device_extras(device: &str, toc: &mut Toc, effort: TocEffort) -> Vec<String> {
    let mut warnings = Vec::new();
    let f = match open_device(device) {
        Ok(f) => f,
        Err(e) => {
            warnings.push(format!("cannot open device for extra TOC reads: {e}"));
            return warnings;
        }
    };
    // catalog-isrc: CATALOG (MCN) + per-track ISRC  — filled in below.
    if effort >= TocEffort::CatalogIsrc {
        read_catalog_isrc(&f, device, toc, &mut warnings);
    }
    // cd-text: CD-TEXT (TITLE/PERFORMER/GENRE/…)  — filled in below.
    if effort >= TocEffort::CdText {
        read_cdtext(&f, device, toc, &mut warnings);
    }
    // pregaps: inter-track pre-gap via a backward Q-subchannel scan.
    if effort >= TocEffort::Pregaps {
        read_pregaps(&f, device, toc, &mut warnings);
    }
    warnings
}

/// `catalog-isrc` level: read the disc's Media Catalog Number (CATALOG/UPC)
/// and per-track ISRC codes, populating `TocEntry.mcn`/`.isrc`.
///
/// The MCN comes from a bounded Q-subchannel scan (READ CD 0xBE/PQ) near the
/// disc start (cdrdao's `readCatalogScan`); each track's ISRC from one READ
/// SUB-CHANNEL (0x42, page 3) — cdrdao's `readIsrc`. Both are cheap (no audio
/// decode, no CD-TEXT read). Best-effort: a failing read pushes to `warnings`
/// and leaves the base TOC intact; a disc that simply lacks an MCN/ISRC is not
/// an error.
fn read_catalog_isrc(f: &std::fs::File, device: &str, toc: &mut Toc, warnings: &mut Vec<String>) {
    // CATALOG (MCN): disc-level, stored on every entry (the parser round-trips
    // a single CATALOG statement onto all tracks).
    match read_mcn(f, device) {
        Ok(Some(mcn)) => {
            for e in toc.entries.iter_mut() {
                e.mcn = Some(mcn.clone());
            }
        }
        Ok(None) => {} // no real MCN on this disc; not an error
        Err(e) => warnings.push(format!("CATALOG (MCN) scan: {e}")),
    }
    // ISRC: per audio track (data tracks carry none).
    for e in toc.entries.iter_mut() {
        if e.track_type != TrackType::Audio {
            continue;
        }
        match read_isrc(f, device, e.number) {
            Ok(Some(isrc)) => e.isrc = Some(isrc),
            Ok(None) => {} // track carries no ISRC; not an error
            Err(err) => warnings.push(format!("ISRC for track {}: {err}", e.number)),
        }
    }
}

/// Decode a 13-digit Media Catalog Number (MCN/UPC) from a QMODE2 PQ block.
/// The digits are packed two-per-byte as nibbles in `block[1..8]` (cdrdao's
/// `SubChannel::decodeCatalogNumber`): high then low nibble of each byte, the
/// 13th digit in the high nibble of `block[7]` (the last nibble is padding).
/// Returns `None` if the block is not a catalog frame (mode nibble != 2) or a
/// nibble is not a decimal digit.
fn decode_q_catalog(block: &[u8; 16]) -> Option<String> {
    if block[0] & 0x0f != 2 {
        return None; // not a QMODE2 (catalog) frame
    }
    let mut digits = String::with_capacity(13);
    for &b in &block[1..8] {
        digits.push(char::from(b'0' + ((b >> 4) & 0x0f)));
        if digits.len() < 13 {
            digits.push(char::from(b'0' + (b & 0x0f)));
        }
    }
    digits.truncate(13); // 7 bytes = 14 nibbles; only 13 are catalog digits
    if digits.chars().all(|c| c.is_ascii_digit()) {
        Some(digits)
    } else {
        None
    }
}

/// Decode the ISRC from a READ SUB-CHANNEL (page 3) response: when byte 8
/// flags an ISRC (`data[8] & 0x80`), bytes 9..21 hold the 12-character code
/// (cdrdao's `GenericMMC::readIsrc`). Returns `None` if no ISRC is flagged or
/// the code is not 12 printable ASCII characters.
fn decode_isrc(data: &[u8]) -> Option<String> {
    if data.len() < 21 || data[8] & 0x80 == 0 {
        return None;
    }
    let isrc: String = data[9..21].iter().map(|&b| b as char).collect();
    if isrc.len() == 12 && isrc.chars().all(|c| c.is_ascii_graphic()) {
        Some(isrc)
    } else {
        None
    }
}

/// Build a 12-byte MMC READ CD (0xBE) CDB: read `len` sectors starting at
/// logical block `lba`, with PQ subchannel data (byte 10 = 0x02). Mirrors
/// cdrdao's `GenericMMC::readSubChannels` (SUBCHAN_NONE → PQ).
fn read_cd_cdb(lba: u64, len: u32) -> [u8; 12] {
    let mut cdb = [0u8; 12];
    cdb[0] = 0xbe; // READ CD
    cdb[2] = (lba >> 24) as u8;
    cdb[3] = (lba >> 16) as u8;
    cdb[4] = (lba >> 8) as u8;
    cdb[5] = lba as u8;
    cdb[6] = (len >> 16) as u8;
    cdb[7] = (len >> 8) as u8;
    cdb[8] = len as u8;
    cdb[9] = 0xf8; // ECC/CD-DA selection + sync pattern (cdrdao's default)
    cdb[10] = 0x02; // PQ subchannel data
    cdb
}

/// Read the disc's Media Catalog Number (MCN/UPC) via a bounded Q-subchannel
/// scan near the disc start (cdrdao's `readCatalogScan`): READ CD (0xBE) in PQ
/// mode from LBA 0, up to `MCN_SCAN_LIMIT` sectors in chunks, decoding the
/// first valid non-zero QMODE2 catalog frame. Best effort: `Ok(None)` if no
/// real catalog is found (a disc may legitimately lack one).
fn read_mcn(f: &std::fs::File, device: &str) -> Result<Option<String>, TocError> {
    const MCN_SCAN_LIMIT: u32 = 5000; // cdrdao's MAX_MCN_SCAN_LENGTH
    const PQ_BLOCK: usize = 2352 + 16; // audio + PQ subchannel bytes / sector
    // ~64 KiB transfer per command (SG_IO-safe; cdrdao's Linux cap on
    // subchannel scans) — 64 KiB / 2368 B ≈ 27 sectors.
    const CHUNK: u32 = (64 * 1024 / PQ_BLOCK) as u32;
    let mut scanned = 0u32;
    while scanned < MCN_SCAN_LIMIT {
        let n = CHUNK.min(MCN_SCAN_LIMIT - scanned);
        let cdb = read_cd_cdb(scanned as u64, n);
        let data = sgio(
            f,
            device,
            &cdb,
            (n as usize) * PQ_BLOCK,
            "READ CD (MCN scan)",
        )?;
        for i in 0..n as usize {
            let off = i * PQ_BLOCK + 2352; // skip the audio, point at the PQ block
            let mut block = [0u8; 16];
            block.copy_from_slice(&data[off..off + 16]);
            if let Some(mcn) = decode_q_catalog(&block) {
                // skip an all-zero placeholder (no real MCN)
                if !mcn.trim_start_matches('0').is_empty() {
                    return Ok(Some(mcn));
                }
            }
        }
        scanned += n;
    }
    Ok(None)
}

/// Read one track's ISRC via MMC READ SUB-CHANNEL (0x42), page 3 (cdrdao's
/// `GenericMMC::readIsrc`): the track number goes in byte 6, allocation length
/// 24 in byte 8. Best effort: `Ok(None)` if the track carries no real ISRC —
/// an all-zero code is the drive's "none" placeholder (as for the MCN), so it
/// is filtered rather than emitted.
fn read_isrc(f: &std::fs::File, device: &str, track: u32) -> Result<Option<String>, TocError> {
    let mut cdb = [0u8; 12];
    cdb[0] = 0x42; // READ SUB-CHANNEL
    cdb[2] = 1 << 6; // relate to the track number in byte 6
    cdb[3] = 0x03; // page 3 = ISRC
    cdb[6] = track as u8;
    cdb[8] = 24; // allocation length
    let data = sgio(f, device, &cdb, 24, "READ SUB-CHANNEL (ISRC)")?;
    Ok(decode_isrc(&data).filter(|isrc| !isrc.trim_start_matches('0').is_empty()))
}

/// `cd-text` level: read the disc's CD-TEXT (album- and per-track TITLE /
/// PERFORMER / SONGWRITER / COMPOSER / ARRANGER / GENRE / MESSAGE) via the MMC
/// READ TOC/PMA/ATIP format-5 command, populating [`Toc::cdtext`] and each
/// [`TocEntry::cdtext`].
///
/// Best-effort: a drive without CD-TEXT (or a failing read) pushes to
/// `warnings` and leaves the base TOC intact. *(Untested against a real
/// CD-TEXT disc — the test disc carries none; validated by synthetic packs.)*
fn read_cdtext(f: &std::fs::File, device: &str, toc: &mut Toc, warnings: &mut Vec<String>) {
    match read_cdtext_packs(f, device) {
        Ok(Some(packs)) => {
            let (album, per_track) = decode_cdtext_packs(&packs);
            toc.cdtext = album;
            for (track, ct) in per_track {
                if let Some(e) = toc.entries.iter_mut().find(|e| e.number == track) {
                    e.cdtext = ct;
                }
            }
        }
        Ok(None) => {} // no CD-TEXT on this disc; not an error
        Err(e) => warnings.push(format!("CD-TEXT read: {e}")),
    }
}

/// One decoded 18-byte CD-TEXT pack (the sequence and CRC bytes are dropped;
/// continuation packs are grouped by kind/block/track, as cdrdao does).
struct CdTextPackRaw {
    pack_type: u8,
    track: u8,
    block: u8, // (blockCharacter >> 4) & 0x07 — the language block 0..=7
    data: [u8; 12],
}

/// A CD-TEXT item being assembled from one or more consecutive packs.
struct RawItem {
    kind: CdTextKind,
    block: u8,
    track: u8,
    data: Vec<u8>,
}

/// Build a 12-byte MMC READ TOC/PMA/ATIP CDB for CD-TEXT (format 5) with the
/// given allocation length (bytes 7-8, big-endian).
fn read_toc_cdtext_cdb(alloc_len: usize) -> [u8; 12] {
    let mut cdb = [0u8; 12];
    cdb[0] = 0x43; // READ TOC/PMA/ATIP
    cdb[2] = 0x05; // format 5 = CD-TEXT
    cdb[7] = (alloc_len >> 8) as u8;
    cdb[8] = (alloc_len & 0xff) as u8;
    cdb
}

/// Read the disc's CD-TEXT via READ TOC/PMA/ATIP format 5, in cdrdao's
/// `readCdTextPacks` two-phase form: first a 4-byte header request to learn the
/// total length, then the full read. The payload is a 4-byte header followed by
/// 18-byte packs. `Ok(None)` when the disc carries no CD-TEXT.
fn read_cdtext_packs(
    f: &std::fs::File,
    device: &str,
) -> Result<Option<Vec<CdTextPackRaw>>, TocError> {
    // Phase 1: a 4-byte request whose first two bytes give the total length.
    let req = sgio(
        f,
        device,
        &read_toc_cdtext_cdb(4),
        4,
        "READ TOC (CD-TEXT length)",
    )?;
    let len = (((req[0] as usize) << 8) | (req[1] as usize)) + 2;
    if len <= 4 {
        return Ok(None); // no CD-TEXT data
    }
    // Phase 2: the full CD-TEXT read.
    let data = sgio(
        f,
        device,
        &read_toc_cdtext_cdb(len),
        len,
        "READ TOC (CD-TEXT)",
    )?;
    let n = len.saturating_sub(4) / 18; // 4-byte header, then 18-byte packs
    let mut packs = Vec::with_capacity(n);
    for i in 0..n {
        let off = 4 + i * 18;
        if off + 18 > data.len() {
            break;
        }
        packs.push(CdTextPackRaw {
            pack_type: data[off],
            track: data[off + 1],
            block: (data[off + 3] >> 4) & 0x07,
            data: data[off + 4..off + 16].try_into().unwrap(),
        });
    }
    Ok(Some(packs))
}

/// Assemble CD-TEXT packs into an album [`CdText`] and a per-track list,
/// following cdrdao's `processPacks`: packs run in sections of equal (pack
/// kind, language block); within a text section each NUL-terminated string
/// completes an item assigned to consecutive track numbers (zero padding
/// between strings is skipped and a string may span packs), while a binary
/// section accumulates raw 12-byte chunks until it ends.
fn decode_cdtext_packs(packs: &[CdTextPackRaw]) -> (CdText, Vec<(u32, CdText)>) {
    // 1. walk the packs section by section, completing items
    let mut items: Vec<RawItem> = Vec::new();
    let mut sec: Option<(CdTextKind, u8, u8)> = None; // (kind, block, first track)
    let mut text_buf: Vec<u8> = Vec::new(); // in-progress string (text sections)
    let mut bin_buf: Vec<u8> = Vec::new(); // accumulated bytes (binary sections)
    let mut next_track: u8 = 0; // track for the next string to complete
    for p in packs {
        let kind = match CdTextKind::from_pack_type(p.pack_type) {
            Some(k) => k,
            None => continue, // reserved/closed pack types are skipped
        };
        // a new section starts when the kind or language block changes
        if sec.map_or(true, |(k, b, _)| k != kind || b != p.block) {
            if let Some((k, b, ft)) = sec {
                flush_section(k, b, ft, next_track, &text_buf, &bin_buf, &mut items);
            }
            sec = Some((kind, p.block, p.track));
            text_buf.clear();
            bin_buf.clear();
            next_track = p.track;
        }
        if kind.is_binary() {
            bin_buf.extend_from_slice(&p.data);
        } else {
            // text: characters accumulate; a NUL terminates the string and
            // completes an item, then zero padding is skipped
            for &b in &p.data {
                if b == 0 {
                    if !text_buf.is_empty() {
                        items.push(RawItem {
                            kind,
                            block: p.block,
                            track: next_track,
                            data: std::mem::take(&mut text_buf),
                        });
                        next_track = next_track.wrapping_add(1);
                    }
                    // a NUL with an empty buffer is inter-string padding: skip
                } else {
                    text_buf.push(b);
                }
            }
        }
    }
    if let Some((k, b, ft)) = sec {
        flush_section(k, b, ft, next_track, &text_buf, &bin_buf, &mut items);
    }

    // 2. language map from the album SIZE_INFO item (data[28..36] = block->code)
    let mut language_map = Vec::new();
    if let Some(si) = items.iter().find(|it| it.kind == CdTextKind::SizeInfo) {
        if si.data.len() >= 36 {
            for i in 0..8u8 {
                let code = si.data[28 + i as usize];
                if code > 0 {
                    language_map.push((i, code));
                }
            }
        }
    }

    // 3. split album (track 0) from per-track, building a CdText for each
    let mut album_items: Vec<RawItem> = Vec::new();
    let mut track_items: std::collections::BTreeMap<u32, Vec<RawItem>> =
        std::collections::BTreeMap::new();
    for it in items {
        if it.track == 0 {
            album_items.push(it);
        } else {
            track_items.entry(it.track as u32).or_default().push(it);
        }
    }
    let mut album = build_cdtext(album_items);
    album.language_map = language_map;
    let per_track: Vec<(u32, CdText)> = track_items
        .into_iter()
        .map(|(t, its)| (t, build_cdtext(its)))
        .collect();
    (album, per_track)
}

/// Complete an in-progress CD-TEXT section into an item: binary kinds
/// accumulate raw bytes (Genre drops trailing zero padding, as cdrdao does),
/// text kinds flush an unterminated string best effort.
fn flush_section(
    kind: CdTextKind,
    block: u8,
    first_track: u8,
    next_track: u8,
    text_buf: &[u8],
    bin_buf: &[u8],
    items: &mut Vec<RawItem>,
) {
    if kind.is_binary() {
        if !bin_buf.is_empty() {
            let mut data = bin_buf.to_vec();
            if kind == CdTextKind::Genre {
                while data.last() == Some(&0) {
                    data.pop();
                }
            }
            items.push(RawItem {
                kind,
                block,
                track: first_track,
                data,
            });
        }
    } else if !text_buf.is_empty() {
        items.push(RawItem {
            kind,
            block,
            track: next_track,
            data: text_buf.to_vec(),
        });
    }
}

/// Build a [`CdText`] from raw items: group them into language blocks (by
/// `block`), converting each item's bytes to a text or binary value.
fn build_cdtext(items: Vec<RawItem>) -> CdText {
    let mut blocks: Vec<CdTextBlock> = Vec::new();
    for it in items {
        let value = if it.kind.is_binary() {
            CdTextValue::Binary(it.data)
        } else {
            CdTextValue::Text(decode_latin1(&strip_nul(&it.data)))
        };
        let item = CdTextItem {
            kind: it.kind,
            value,
        };
        match blocks.iter_mut().find(|b| b.language == it.block) {
            Some(b) => b.items.push(item),
            None => blocks.push(CdTextBlock {
                language: it.block,
                items: vec![item],
            }),
        }
    }
    blocks.sort_by_key(|b| b.language);
    CdText {
        language_map: Vec::new(),
        blocks,
    }
}

/// Cut a CD-TEXT text pack's bytes at the first NUL (the text is NUL-padded).
fn strip_nul(data: &[u8]) -> Vec<u8> {
    let end = data.iter().position(|&b| b == 0).unwrap_or(data.len());
    data[..end].to_vec()
}

/// Decode ISO-8859-1 (Latin-1) bytes to a UTF-8 [`String`] — CD-TEXT's default
/// encoding. Latin-1 maps byte-for-byte onto the first 256 Unicode code points.
fn decode_latin1(data: &[u8]) -> String {
    data.iter().map(|&b| char::from(b)).collect()
}

/// `pregaps` level: detect each track's inter-track pre-gap (the INDEX-00
/// silence region before its audio start) via a backward Q-subchannel scan,
/// populating `TocEntry.pregap` and re-tiling the track regions.
///
/// For each track (in order) a backward READ CD (0xBE/PQ) scan from the
/// track's audio start finds where the run of QMODE1DATA frames flagging the
/// track with index 0 (the pre-gap marker) ends; the frame below it is the
/// pre-gap's first block. The scan is unbounded down to the previous track's
/// region start (track 1: the program-area start, rebased block 0). Detected
/// pre-gaps re-tile the regions: the previous track's audio length shrinks by
/// the pre-gap (`length_{i-1} -= pregap_i`), keeping the regions contiguous.
/// Best-effort: a failing read warns and leaves the TOC intact; a disc
/// without index-0 markers keeps the base model's pre-gaps.
fn read_pregaps(f: &std::fs::File, device: &str, toc: &mut Toc, warnings: &mut Vec<String>) {
    // SG_IO passthrough is safest with small transfers; cdrdao caps its Linux
    // subchannel scans at 64 KiB per command. The READ CD PQ block is
    // 2352 + 16 = 2368 bytes, so ~27 sectors fit — keep chunks at or below.
    const CHUNK: u32 = 27;
    // The scan works in the TOC's rebased block coordinates (block 0 = the
    // program-area start), which is what READ CD's PQ subchannel reports.
    // current tiling: the previous track's region start (rebased blocks)
    let mut prev_region_start: u64 = 0;
    for idx in 0..toc.entries.len() {
        let start = toc.entries[idx].start; // rebased audio start
        // scan backward from the audio start down to the previous track's
        // region start (track 1: the program-area start, rebased block 0)
        let hi = start;
        let lo = prev_region_start;
        let pregap_start =
            match scan_pregap_start(f, device, hi, lo, toc.entries[idx].number, CHUNK) {
                Ok(p) => Some(p),
                Err(e) => {
                    warnings.push(format!(
                        "pregap scan for track {}: {e}",
                        toc.entries[idx].number
                    ));
                    None
                }
            };
        if let Some(p) = pregap_start {
            let pregap = start.saturating_sub(p);
            if pregap > 0 {
                apply_pregap(toc, idx, pregap);
            }
        }
        // the next track's scan is bounded by this track's region start
        prev_region_start = start.saturating_sub(toc.entries[idx].pregap);
    }
    // re-tiling moves pre-gaps between regions without changing coverage, so
    // end_pos is unchanged — recompute anyway to keep the invariant explicit
    toc.end_pos = toc.entries.iter().map(|e| e.region_length()).sum();
}

/// Apply a detected pre-gap to track `idx`: set its pregap and shrink the
/// previous track's audio length by the same amount, re-tiling the regions so
/// they stay contiguous (the pre-gap is moved out of the previous track's
/// audio into this track's region head).
fn apply_pregap(toc: &mut Toc, idx: usize, pregap: u64) {
    toc.entries[idx].pregap = pregap;
    if idx > 0 {
        toc.entries[idx - 1].length = toc.entries[idx - 1].length.saturating_sub(pregap);
    }
}

/// Scan backward (rebased blocks) from `hi` (exclusive) down to `lo`
/// (inclusive) for the start of the pre-gap: the run of QMODE1DATA frames
/// flagging `track` with index 0 ends at the first frame below the audio
/// start that does *not*, so the pre-gap begins one block above it. Reads
/// `chunk` sectors per READ CD (0xBE/PQ) command, processing each chunk's Q
/// blocks from its end toward its start. Returns the pre-gap start (the first
/// block of the index-0 run; `hi` if the range holds no pre-gap, i.e. a
/// zero-length one). All coordinates are the TOC's rebased blocks.
fn scan_pregap_start(
    f: &std::fs::File,
    device: &str,
    hi: u64,
    lo: u64,
    track: u32,
    chunk: u32,
) -> Result<u64, TocError> {
    const PQ_BLOCK: usize = 2352 + 16; // audio + PQ subchannel bytes / sector
    let mut cur_hi = hi;
    while cur_hi > lo {
        let n = chunk.min((cur_hi - lo) as u32);
        let chunk_lo = cur_hi - u64::from(n);
        let cdb = read_cd_cdb(chunk_lo, n);
        let data = sgio(
            f,
            device,
            &cdb,
            (n as usize) * PQ_BLOCK,
            "READ CD (pregap scan)",
        )?;
        // process the chunk's sectors from the end toward its start
        for pos in (chunk_lo..cur_hi).rev() {
            let i = (pos - chunk_lo) as usize;
            let off = i * PQ_BLOCK + 2352; // skip the audio, point at the PQ block
            let mut block = [0u8; 16];
            block.copy_from_slice(&data[off..off + 16]);
            if std::env::var("JACK_PREGAP_DEBUG").is_ok() {
                eprintln!(
                    "PREGAP pos={pos} mode={} track={} index={}",
                    block[0] & 0x0f,
                    bcd2int(block[1]),
                    bcd2int(block[2])
                );
            }
            // only MODE1DATA (mode 1) frames carry track/index; the Q channel
            // interleaves catalog (mode 2), ISRC (mode 3) and TOC (mode 5)
            // frames, which must not break the index-0 pre-gap run
            if block[0] & 0x0f != 1 {
                continue;
            }
            if !is_qmode1data_pregap(&block, track) {
                // MODE1DATA but not this track's index-0: the pre-gap run
                // ends here, so the pre-gap starts one block above
                return Ok(pos + 1);
            }
            // MODE1DATA, track==i, index==0: the pre-gap run continues
        }
        cur_hi = chunk_lo;
    }
    // the whole range is pre-gap: it starts at the lower bound
    Ok(lo)
}

/// Whether a 16-byte PQ block is a QMODE1DATA frame flagging `track` with
/// index 0 (the pre-gap marker): mode nibble 1, track number and index BCD
/// in bytes 1 and 2 (cdrdao's `PQSubChannel16` layout).
fn is_qmode1data_pregap(block: &[u8; 16], track: u32) -> bool {
    block[0] & 0x0f == 1 && bcd2int(block[1]) as u32 == track && bcd2int(block[2]) == 0
}

/// Decode a BCD byte (two decimal digits per nibble) to its value, as
/// cdrdao's `SubChannel::bcd2int`: high nibble = tens, low = ones. A nibble
/// above 9 is not BCD; the byte is then returned as-is (matching cdrdao).
fn bcd2int(d: u8) -> u8 {
    let lo = d & 0x0f;
    let hi = d >> 4;
    if lo <= 9 && hi <= 9 { hi * 10 + lo } else { d }
}

/// Infer a TOC for a regular-file device. A raw CDDA file carries no
/// embedded TOC. When a cdrdao sidecar (same base name, `.toc`) sits next
/// to the file it carries the real track layout, so we prefer it; otherwise
/// a single audio track spanning the whole file is assumed - the simplest
/// layout that still yields a stable, file-derived disc id (so a different
/// file reads as a different disc).
fn read_file_device_toc(device: &str) -> Result<Toc, TocError> {
    let path = Path::new(device);
    // Prefer a cdrdao sidecar (same base name, .toc) when present: it
    // carries the real track layout.
    let sidecar = path.with_extension("toc");
    if sidecar.is_file() {
        if let Ok(toc) = parse_cdrdao_toc(&sidecar) {
            return Ok(toc);
        }
    }
    // Otherwise infer a default single-track layout from the file size.
    let meta = std::fs::metadata(path).map_err(|e| TocError::Io {
        path: path.to_path_buf(),
        source: e,
    })?;
    let sectors = meta.len() / crate::todo::CDDA_BLOCKSIZE;
    if sectors == 0 {
        return Err(TocError::Device {
            device: device.to_string(),
            reason: "device file is too small to hold a CDDA track".to_string(),
        });
    }
    let entry = TocEntry {
        number: 1,
        track_type: TrackType::Audio,
        copy: true,
        preemphasis: false,
        channels: 2,
        media: Media::Cd,
        image_name: None,
        image_offset: 0,
        start: 0,
        length: sectors,
        pregap: 0,
        mcn: None,
        isrc: None,
        cdtext: CdText::default(),
    };
    Ok(Toc {
        entries: vec![entry],
        end_pos: sectors,
        cdtext: CdText::default(),
    })
}

/// Query a real CD drive with cdparanoia (`cdparanoia -d <device> -Q`)
/// and parse its TOC.
fn read_device_toc_cdparanoia(device: &str) -> Result<Toc, TocError> {
    let output = std::process::Command::new("cdparanoia")
        .args(["-d", device, "-Q"])
        .output()
        .map_err(|e| TocError::Device {
            device: device.to_string(),
            reason: format!("cannot run cdparanoia: {e}"),
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(TocError::Device {
            device: device.to_string(),
            reason: format!(
                "cdparanoia -Q exited with {}: {}",
                output.status,
                stderr.trim()
            ),
        });
    }
    // cdparanoia writes the -Q query results (the TOC) to stderr; parse both
    // streams defensively in case a version uses stdout.
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push('\n');
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    parse_cdparanoia_toc(&text)
}

// ---------------------------------------------------------------------------
// In-process TOC read via SG_IO (SCSI/MMC passthrough) — no external binary.
// ---------------------------------------------------------------------------

/// Linux SG_IO ioctl number (from <scsi/sg.h>).
const SG_IO: libc::c_ulong = 0x2285;
/// SG_IO transfer direction: read data from the device.
const SG_DXFER_FROM_DEV: libc::c_int = -3;

/// `struct sg_io_hdr` as the kernel defines it (<scsi/sg.h>), `repr(C)`.
#[repr(C)]
struct SgIoHdr {
    interface_id: libc::c_int,
    dxfer_direction: libc::c_int,
    cmd_len: libc::c_uchar,
    mx_sb_len: libc::c_uchar,
    iovec_count: libc::c_ushort,
    dxfer_len: libc::c_uint,
    dxferp: *mut libc::c_void,
    cmdp: *mut libc::c_uchar,
    sbp: *mut libc::c_uchar,
    timeout: libc::c_uint,
    flags: libc::c_uint,
    pack_id: libc::c_int,
    usr_ptr: *mut libc::c_void,
    status: libc::c_uchar,
    masked_status: libc::c_uchar,
    msg_status: libc::c_uchar,
    sb_len_wr: libc::c_uchar,
    host_status: libc::c_ushort,
    driver_status: libc::c_ushort,
    resid: libc::c_int,
    duration: libc::c_uint,
    info: libc::c_uint,
}

/// Open a CD device for reading (SG_IO passthrough needs read access).
fn open_device(device: &str) -> Result<std::fs::File, TocError> {
    std::fs::File::options()
        .read(true)
        .open(device)
        .map_err(|e| TocError::Device {
            device: device.to_string(),
            reason: format!("cannot open device: {e}"),
        })
}

/// Issue one SCSI/MMC command via SG_IO passthrough and read back `data_len`
/// bytes. `cdb` is the command descriptor block (12 or 16 bytes); `desc` names
/// the command for error messages. Returns the data buffer read from the
/// device. The enrichment callers are best-effort (they map errors to
/// warnings); the base-read caller propagates them.
fn sgio(
    f: &std::fs::File,
    device: &str,
    cdb: &[u8],
    data_len: usize,
    desc: &str,
) -> Result<Vec<u8>, TocError> {
    use std::os::unix::io::AsRawFd;
    let mut data = vec![0u8; data_len];
    let mut sense = [0u8; 64];
    let mut hdr = SgIoHdr {
        interface_id: b'S' as libc::c_int,
        dxfer_direction: SG_DXFER_FROM_DEV,
        cmd_len: cdb.len() as libc::c_uchar,
        mx_sb_len: 64,
        iovec_count: 0,
        dxfer_len: data_len as libc::c_uint,
        dxferp: data.as_mut_ptr() as *mut libc::c_void,
        cmdp: cdb.as_ptr() as *mut libc::c_uchar,
        sbp: sense.as_mut_ptr(),
        timeout: 30_000,
        flags: 0,
        pack_id: 0,
        usr_ptr: std::ptr::null_mut(),
        status: 0,
        masked_status: 0,
        msg_status: 0,
        sb_len_wr: 0,
        host_status: 0,
        driver_status: 0,
        resid: 0,
        duration: 0,
        info: 0,
    };
    let ret = unsafe { libc::ioctl(f.as_raw_fd(), SG_IO, &mut hdr as *mut SgIoHdr) };
    if ret < 0 {
        let e = std::io::Error::last_os_error();
        return Err(TocError::Device {
            device: device.to_string(),
            reason: format!("SG_IO passthrough failed ({desc}): {e}"),
        });
    }
    if hdr.status != 0 || hdr.host_status != 0 || hdr.driver_status != 0 {
        let sense_hex: String = sense[..(hdr.sb_len_wr as usize).min(16)]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        return Err(TocError::Device {
            device: device.to_string(),
            reason: format!(
                "{desc} rejected: scsi={} host={} driver={} sense=[{}]",
                hdr.status, hdr.host_status, hdr.driver_status, sense_hex
            ),
        });
    }
    Ok(data)
}

/// Read the TOC from a real CD drive in-process via SG_IO: issue the MMC
/// READ TOC command (opcode 0x43, full TOC, MSF/time address format) and
/// parse the descriptor response. No external binary; cdparanoia stays an
/// optional fallback for drives that reject SCSI passthrough.
fn read_device_toc_sgio(device: &str) -> Result<Toc, TocError> {
    let f = open_device(device)?;
    // MMC READ TOC CDB (12 bytes): full TOC. Byte 1 bit 1 is the TIME/MSF
    // flag (0 = LBA address format, 1 = MSF/time format); byte 2 low nibble
    // is the TOC format (0 = full TOC). The allocation length (bytes 7-8,
    // big-endian) bounds the descriptor data.
    const ALLOC_LEN: u16 = 512; // ~60 tracks + lead-out fits comfortably
    let cdb: [u8; 12] = [
        0x43, // READ TOC
        0x02, // TIME/MSF flag set -> MSF (time) address format
        0x00, // format = full TOC
        0x00, // reserved
        0x00, // reserved
        0x00, // reserved
        0x00, // starting track/session (0 = first track)
        (ALLOC_LEN >> 8) as u8,
        (ALLOC_LEN & 0xff) as u8,
        0x00, // control
        0x00, // (extended CDB padding)
        0x00, // (extended CDB padding)
    ];
    let data = sgio(&f, device, &cdb, ALLOC_LEN as usize, "READ TOC")?;
    if std::env::var_os("JACK_TOC_DEBUG").is_some() {
        let len = u16::from_be_bytes([data[0], data[1]]) as usize;
        let total = (2 + len).min(data.len());
        let hex: String = data[..total]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .join(" ");
        eprintln!("mmc_toc_raw (data_len={len}): {hex}");
    }
    parse_mmc_toc(&data)
}

/// Parse an MMC READ TOC response (MSF/time address format) into a [`Toc`].
///
/// Response layout (MMC): bytes 0-1 TOC data length, byte 2 first track,
/// byte 3 last track, then 8-byte track descriptors —
/// `[reserved, ADR|control, track number, reserved, 0, M, S, F]`. A track
/// number of `0xAA` marks the lead-out descriptor. With the TIME/MSF flag set
/// in the CDB, each track's start address is a minute/second/frame tuple in
/// **binary** (not BCD): one MSF frame is exactly one CDDA block (2352-byte
/// sector, 1/75 s), so `M*4500 + S*75 + F` yields the block position
/// directly — no logical-block-size conversion needed.
///
/// The drive reports absolute positions (track 1 sits after the lead-in), so
/// we rebase from the CD-standard lead-in (block 150 = MSF 00:02:00) rather
/// than the raw track-1 address, matching the model's relative convention (see
/// [`crate::discid`], which adds the 150-sector lead-in back). Track 1's pregap
/// is the gap between that lead-in and its reported audio start; later tracks
/// run to the next track's start (or the lead-out) with no pregap (device
/// mode, like the cdparanoia parser).
fn parse_mmc_toc(data: &[u8]) -> Result<Toc, TocError> {
    // (number, start, control nibble) per track descriptor
    let mut tracks: Vec<(u32, u64, u8)> = Vec::new();
    let mut lead_out: Option<u64> = None;
    let mut i = 4; // skip the 4-byte header (length, first track, last track)
    while i + 8 <= data.len() {
        let number = data[i + 2] as u32;
        // byte i+1 packs ADR (high nibble) | control (low nibble); the control
        // nibble carries the track flags (mapped below, as cdrdao does). MSF
        // start address: bytes i+5, i+6, i+7 are minute/second/frame (binary);
        // byte i+4 is reserved. Guard against out-of-range values.
        let ctl = data[i + 1] & 0x0f;
        let m = u64::from(data[i + 5]);
        let s = u64::from(data[i + 6]);
        let f = u64::from(data[i + 7]);
        let start = m * 4500 + s * 75 + f;
        i += 8;
        if number == 0xAA {
            lead_out = Some(start);
            break;
        }
        if number == 0 {
            continue; // unused/padding descriptor
        }
        tracks.push((number, start, ctl));
    }
    if tracks.is_empty() {
        return Err(TocError::NoTracks);
    }
    // Rebase from the CD-standard lead-in (block 150 = MSF 00:02:00), NOT the
    // drive's raw track-1 address: the drive reports track 1's AUDIO start,
    // which sits after the lead-in pregap. cdparanoia models this the same way
    // (interface/toc.c): the pre-gap of the first track starts at LBA 0 and the
    // track's audio at its reported start sector. So track 1's pregap is the
    // gap between the lead-in and its audio start; later tracks carry no pregap
    // in device mode. A drive that anchors track 1 at MSF 00:00:00 (before the
    // 150-block lead-in) falls back to that address as the origin.
    let origin = u64::from(crate::discid::MSF_OFFSET).min(tracks[0].1);
    let lead_out = lead_out.unwrap_or_else(|| tracks.last().map(|(_, s, _)| s + 1).unwrap_or(0));
    let mut entries = Vec::with_capacity(tracks.len());
    for (idx, &(number, start, ctl)) in tracks.iter().enumerate() {
        let start = start.saturating_sub(origin);
        let pregap = if idx == 0 { start } else { 0 };
        let next = tracks
            .get(idx + 1)
            .map_or(lead_out, |&(_, s, _)| s)
            .saturating_sub(origin);
        // Control nibble, mapped as cdrdao does: bit0 pre-emphasis, bit1 copy
        // permitted, bit2 data track (set) vs audio (clear), bit3 4-channel.
        let is_audio = ctl & 0x04 == 0;
        entries.push(TocEntry {
            number,
            track_type: if is_audio {
                TrackType::Audio
            } else {
                TrackType::Other
            },
            copy: ctl & 0x02 != 0,
            preemphasis: is_audio && ctl & 0x01 != 0,
            channels: if is_audio {
                if ctl & 0x08 != 0 { 4 } else { 2 }
            } else {
                0
            },
            media: Media::Cd,
            image_name: None,
            image_offset: 0,
            start,
            length: next.saturating_sub(start),
            pregap,
            mcn: None,
            isrc: None,
            cdtext: CdText::default(),
        });
    }
    Ok(Toc {
        entries,
        end_pos: lead_out.saturating_sub(origin),
        cdtext: CdText::default(),
    })
}

/// Parse a cdrdao-style TOC file.
pub fn parse_cdrdao_toc(path: &Path) -> Result<Toc, TocError> {
    let content = std::fs::read_to_string(path).map_err(|source| TocError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_default();

    let mut parser = CdrdaoParser::new(dir);
    for line in content.lines() {
        parser.feed(line)?;
    }
    parser.finish()
}

/// Mutable state of the line-based cdrdao parser.
struct CdrdaoParser {
    dir: PathBuf,
    num: u32,
    mcn: Option<String>,
    end_pos: u64,
    image_pos: u64,
    entries: Vec<TocEntry>,
    cur: Option<CurrentTrack>,
    /// Album-level CD-TEXT (the global `CD_TEXT { .. }` block).
    cdtext: CdText,
    /// In-progress CD-TEXT block being buffered across lines (None when no
    /// `CD_TEXT { .. }` is open).
    cdtext_buf: Option<CdTextBuf>,
}

/// A track being accumulated from TOC lines.
struct CurrentTrack {
    number: u32,
    track_type: TrackType,
    copy: bool,
    preemphasis: bool,
    channels: u8,
    isrc: Option<String>,
    /// Per-track CD-TEXT (a `CD_TEXT { .. }` block inside the track).
    cdtext: CdText,
    /// Accumulated declared length (FILE + SILENCE blocks).
    declared: u64,
    /// Pregap from START (last statement wins).
    pregap: u64,
    has_start: bool,
    /// Accumulated SILENCE blocks (track-1 pregap fallback).
    silence: u64,
    image_name: Option<PathBuf>,
}

/// An in-progress `CD_TEXT { .. }` block: the lines buffered so far and the
/// brace depth still open. `target_is_track` routes the finished block to the
/// current track (true) or the album level (false).
struct CdTextBuf {
    target_is_track: bool,
    depth: i32,
    lines: Vec<String>,
}

impl CdrdaoParser {
    fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            num: 0,
            mcn: None,
            end_pos: 0,
            image_pos: 0,
            entries: Vec::new(),
            cur: None,
            cdtext: CdText::default(),
            cdtext_buf: None,
        }
    }

    fn feed(&mut self, raw: &str) -> Result<(), TocError> {
        let line = raw.trim();
        // CD-TEXT: buffer a `CD_TEXT { .. }` block across lines until its
        // braces balance, then fold it into the album or the current track.
        if self.cdtext_buf.is_some()
            || line == "CD_TEXT"
            || strip_keyword(line, "CD_TEXT").is_some()
        {
            self.feed_cdtext(line);
            return Ok(());
        }
        if line.is_empty() || line.starts_with("//") {
            return Ok(());
        }
        // cdrdao disc-type headers
        if matches!(line, "CD_DA" | "CD_ROM" | "CD_ROM_XA") {
            return Ok(());
        }
        if let Some(rest) = strip_keyword(line, "CATALOG") {
            self.mcn = Some(unquote(rest).to_string());
            return Ok(());
        }
        if let Some(rest) = strip_keyword(line, "TRACK") {
            self.close_current();
            let track_type = if rest.trim() == "AUDIO" {
                TrackType::Audio
            } else {
                TrackType::Other
            };
            self.num += 1;
            self.cur = Some(CurrentTrack {
                number: self.num,
                track_type,
                copy: true,
                preemphasis: false,
                channels: if track_type == TrackType::Audio { 2 } else { 0 },
                isrc: None,
                cdtext: CdText::default(),
                declared: 0,
                pregap: 0,
                has_start: false,
                silence: 0,
                image_name: None,
            });
            return Ok(());
        }

        let cur = self.cur.as_mut().ok_or_else(|| TocError::Malformed {
            line: line.to_string(),
            reason: "statement outside of a TRACK".to_string(),
        })?;

        if line == "COPY" {
            cur.copy = true;
        } else if line == "NO COPY" {
            cur.copy = false;
        } else if line == "PRE_EMPHASIS" {
            cur.preemphasis = true;
        } else if line == "NO PRE_EMPHASIS" {
            cur.preemphasis = false;
        } else if line == "TWO_CHANNEL_AUDIO" {
            cur.channels = 2;
        } else if line == "FOUR_CHANNEL_AUDIO" {
            cur.channels = 4;
        } else if let Some(rest) = strip_keyword(line, "ISRC") {
            cur.isrc = Some(unquote(rest).to_string());
        } else if let Some(rest) = strip_keyword(line, "FILE") {
            // FILE "name" <image-offset> <length>
            let (name, offsets) = split_quoted(rest)?;
            let toks: Vec<&str> = offsets.split_whitespace().collect();
            let length_tok = match toks.len() {
                0 => {
                    return Err(TocError::Malformed {
                        line: line.to_string(),
                        reason: "missing length".to_string(),
                    });
                }
                1 => toks[0],
                _ => toks[1],
            };
            let blocks = parse_time(length_tok, line)?.blocks();
            let new_image = Some(self.dir.join(name));
            // sequential image position restarts for each new image file
            let prev_image = self.entries.last().and_then(|e| e.image_name.clone());
            if prev_image != new_image {
                self.image_pos = 0;
            }
            cur.declared += blocks;
            cur.image_name = new_image;
        } else if let Some(rest) = strip_keyword(line, "START") {
            if let Some(tok) = rest.split_whitespace().next() {
                let t = parse_time(tok, line)?;
                cur.pregap = t.blocks();
                cur.has_start = true;
            }
        } else if let Some(rest) = strip_keyword(line, "SILENCE") {
            if let Some(tok) = rest.split_whitespace().next() {
                let blocks = parse_time(tok, line)?.blocks();
                cur.declared += blocks;
                cur.silence += blocks;
            }
        }
        // unknown statements are ignored, as in the original
        Ok(())
    }

    /// Finalise the current track and fold it into the TOC.
    fn close_current(&mut self) {
        let Some(t) = self.cur.take() else {
            return;
        };
        // Track 1 without START: the SILENCE total becomes its pregap.
        let pregap = if t.number == 1 && !t.has_start {
            t.silence
        } else {
            t.pregap
        };
        let channels = match t.track_type {
            TrackType::Audio if !matches!(t.channels, 1 | 2 | 4) => 2,
            _ => t.channels,
        };
        let audio_length = t.declared.saturating_sub(pregap);
        let start = self.end_pos + pregap;
        let image_offset = if t.image_name.is_some() {
            let offset = self.image_pos;
            self.image_pos += t.declared;
            offset
        } else {
            0
        };
        self.entries.push(TocEntry {
            number: t.number,
            track_type: t.track_type,
            copy: t.copy,
            preemphasis: t.preemphasis,
            channels,
            media: Media::Image,
            image_name: t.image_name,
            image_offset,
            start,
            length: audio_length,
            pregap,
            mcn: self.mcn.clone(),
            isrc: t.isrc,
            cdtext: t.cdtext,
        });
        self.end_pos += t.declared;
    }

    fn finish(mut self) -> Result<Toc, TocError> {
        self.close_current();
        if self.entries.is_empty() {
            return Err(TocError::NoTracks);
        }
        Ok(Toc {
            entries: self.entries,
            end_pos: self.end_pos,
            cdtext: self.cdtext,
        })
    }

    /// Buffer one line of a `CD_TEXT { .. }` block (started by [`Self::feed`]);
    /// when the braces balance, parse the block and fold it into the album or
    /// the current track.
    fn feed_cdtext(&mut self, line: &str) {
        if line.is_empty() || line.starts_with("//") {
            // blank/comment lines inside the block carry no structure
            return;
        }
        let buf = self.cdtext_buf.get_or_insert_with(|| CdTextBuf {
            target_is_track: self.cur.is_some(),
            depth: 0,
            lines: Vec::new(),
        });
        buf.lines.push(line.to_string());
        buf.depth += net_braces(line);
        if buf.depth <= 0 {
            // balanced: the CD_TEXT block is complete
            let buf = self.cdtext_buf.take().unwrap();
            let ct = parse_cdtext_lines(&buf.lines);
            if buf.target_is_track {
                if let Some(cur) = self.cur.as_mut() {
                    cur.cdtext = ct;
                }
            } else {
                self.cdtext = ct;
            }
        }
    }
}

/// Net brace balance of a line, ignoring braces inside double-quoted strings
/// (so a title containing `{`/`}` does not throw off CD-TEXT block tracking).
fn net_braces(line: &str) -> i32 {
    let mut depth = 0;
    let mut in_quote = false;
    let mut escaped = false;
    for c in line.chars() {
        if in_quote {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_quote = false;
            }
        } else if c == '"' {
            in_quote = true;
        } else if c == '{' {
            depth += 1;
        } else if c == '}' {
            depth -= 1;
        }
    }
    depth
}

/// Parse the buffered lines of a `CD_TEXT { .. }` block into a [`CdText`]:
/// an optional `LANGUAGE_MAP`, then `LANGUAGE n { .. }` blocks of items.
fn parse_cdtext_lines(lines: &[String]) -> CdText {
    let mut ct = CdText::default();
    let mut in_lang_map = false;
    let mut cur_block: Option<CdTextBlock> = None;
    for line in lines {
        let line = line.trim();
        if line.is_empty() || line.starts_with("//") {
            continue;
        }
        // the outer `CD_TEXT {` opener carries no content
        if line == "CD_TEXT" || strip_keyword(line, "CD_TEXT").is_some() {
            continue;
        }
        if in_lang_map {
            if line.starts_with('}') {
                in_lang_map = false;
            } else if let Some((idx, code)) = parse_lang_map_entry(line) {
                ct.language_map.push((idx, code));
            }
            continue;
        }
        if strip_keyword(line, "LANGUAGE_MAP").is_some() {
            in_lang_map = true;
            continue;
        }
        if let Some(rest) = strip_keyword(line, "LANGUAGE") {
            if let Some(b) = cur_block.take() {
                ct.blocks.push(b);
            }
            let lang = rest
                .split_whitespace()
                .next()
                .map(|t| t.trim_end_matches('{'))
                .and_then(|t| t.parse::<u8>().ok())
                .unwrap_or(0);
            cur_block = Some(CdTextBlock {
                language: lang,
                items: Vec::new(),
            });
            continue;
        }
        if line.starts_with('}') {
            // closes the current LANGUAGE block (the outer CD_TEXT `}` is a
            // no-op once every block is closed)
            if let Some(b) = cur_block.take() {
                ct.blocks.push(b);
            }
            continue;
        }
        if let Some(item) = parse_cdtext_item(line) {
            if let Some(b) = cur_block.as_mut() {
                b.items.push(item);
            }
        }
    }
    if let Some(b) = cur_block {
        ct.blocks.push(b);
    }
    ct
}

/// Parse a `LANGUAGE_MAP` entry line (`<block>: <code>`) into `(block, code)`.
fn parse_lang_map_entry(line: &str) -> Option<(u8, u8)> {
    let (idx, code) = line.split_once(':')?;
    let idx = idx.trim().parse::<u8>().ok()?;
    let code = code.trim();
    // cdrdao accepts an integer code or the `EN` keyword for English
    let code = if code.eq_ignore_ascii_case("EN") {
        9
    } else {
        code.parse::<u8>().ok()?
    };
    Some((idx, code))
}

/// Parse one CD-TEXT item line: `KEY "text"` (string) or `KEY { n, n, .. }`
/// (binary byte list). Returns `None` for an unrecognised keyword.
fn parse_cdtext_item(line: &str) -> Option<CdTextItem> {
    let (key, rest) = line.split_once(char::is_whitespace)?;
    let kind = match key {
        "TITLE" => CdTextKind::Title,
        "PERFORMER" => CdTextKind::Performer,
        "SONGWRITER" => CdTextKind::Songwriter,
        "COMPOSER" => CdTextKind::Composer,
        "ARRANGER" => CdTextKind::Arranger,
        "MESSAGE" => CdTextKind::Message,
        "DISC_ID" => CdTextKind::DiscId,
        "GENRE" => CdTextKind::Genre,
        "TOC_INFO1" => CdTextKind::TocInfo1,
        "TOC_INFO2" => CdTextKind::TocInfo2,
        "ISRC" | "UPC_EAN" => CdTextKind::UpcEanIsrc,
        "SIZE_INFO" => CdTextKind::SizeInfo,
        _ => return None,
    };
    let rest = rest.trim();
    if rest.len() >= 2 && rest.starts_with('"') && rest.ends_with('"') {
        let inner = &rest[1..rest.len() - 1];
        Some(CdTextItem {
            kind,
            value: CdTextValue::Text(unescape_cdtext(inner)),
        })
    } else if rest.starts_with('{') {
        let inner = rest.trim_start_matches('{').trim_end_matches('}');
        let bytes = inner
            .split(',')
            .filter_map(|s| s.trim().parse::<u8>().ok())
            .collect();
        Some(CdTextItem {
            kind,
            value: CdTextValue::Binary(bytes),
        })
    } else {
        None
    }
}

/// Reverse cdrdao's item escapes: `\"` → `"`, `\\` → `\` (other characters,
/// including octal `\NNN`, pass through — best effort).
fn unescape_cdtext(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Strip a leading keyword from a TOC line; `Some(rest)` if it matches
/// (with a word boundary after the keyword).
fn strip_keyword<'a>(line: &'a str, keyword: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(keyword)?;
    if let Some(first) = rest.chars().next() {
        if first.is_alphanumeric() || first == '_' {
            return None; // part of a longer word, e.g. "FILEX"
        }
    }
    let rest = rest.trim_start();
    if rest.is_empty() {
        return None;
    }
    Some(rest)
}

/// Extract a quoted (or bare) value from the remainder of a statement.
fn unquote(rest: &str) -> &str {
    let rest = rest.trim();
    if rest.len() >= 2 && rest.starts_with('"') && rest.ends_with('"') {
        &rest[1..rest.len() - 1]
    } else {
        rest
    }
}

/// Split `FILE "name" offsets...` into name and offset string.
fn split_quoted(rest: &str) -> Result<(&str, &str), TocError> {
    let rest = rest.trim();
    if let Some(after_quote) = rest.strip_prefix('"') {
        if let Some((name, offsets)) = after_quote.split_once('"') {
            return Ok((name, offsets.trim()));
        }
    }
    // bare name without quotes: first whitespace-separated token
    let mut parts = rest.splitn(2, char::is_whitespace);
    let name = parts.next().unwrap_or("");
    let offsets = parts.next().unwrap_or("").trim();
    if name.is_empty() {
        return Err(TocError::Malformed {
            line: rest.to_string(),
            reason: "missing file name".to_string(),
        });
    }
    Ok((name, offsets))
}

/// Parse a time token: `mm:ss:ff`, or a bare block count.
fn parse_time(token: &str, line: &str) -> Result<CDTime, TocError> {
    if let Ok(t) = CDTime::parse(token) {
        return Ok(t);
    }
    if let Ok(blocks) = token.parse::<u64>() {
        return Ok(CDTime::from_blocks(blocks));
    }
    Err(TocError::Malformed {
        line: line.to_string(),
        reason: format!("'{token}' is not mm:ss:ff or a block count"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_dir(name: &str, f: impl FnOnce(&Path)) {
        let dir = crate::fsafety::test_temp_dir(&format!("toc-{name}"));
        f(&dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_two_tracks_with_pregap() {
        with_dir("two-tracks", |dir| {
            let path = dir.join("data.toc");
            std::fs::write(
                &path,
                r#"CD_DA

CATALOG "1234567890123"

// Track 1
TRACK AUDIO
COPY
NO PRE_EMPHASIS
TWO_CHANNEL_AUDIO
FILE "data.bin" 0 07:15:01

// Track 2
TRACK AUDIO
COPY
NO PRE_EMPHASIS
TWO_CHANNEL_AUDIO
FILE "data.bin" 07:15:01 05:42:38
START 00:00:11
"#,
            )
            .unwrap();
            let toc = parse_cdrdao_toc(&path).unwrap();
            assert_eq!(toc.entries.len(), 2);

            let t1 = &toc.entries[0];
            assert_eq!(t1.number, 1);
            assert_eq!(t1.track_type, TrackType::Audio);
            assert!(t1.is_ripped());
            assert!(t1.copy);
            assert!(!t1.preemphasis);
            assert_eq!(t1.channels, 2);
            assert_eq!(t1.media, Media::Image);
            assert_eq!(t1.image_name, Some(dir.join("data.bin")));
            assert_eq!(t1.image_offset, 0);
            assert_eq!(t1.start, 0);
            assert_eq!(t1.length, 7 * 4500 + 15 * 75 + 1); // 32626
            assert_eq!(t1.pregap, 0);
            assert_eq!(t1.mcn.as_deref(), Some("1234567890123"));
            assert_eq!(t1.isrc, None);

            let t2 = &toc.entries[1];
            assert_eq!(t2.number, 2);
            // START 11: audio begins 11 blocks after the sequential
            // position, length shrinks by 11.
            assert_eq!(t2.start, 32626 + 11);
            assert_eq!(t2.length, 5 * 4500 + 42 * 75 + 38 - 11); // 25688 - 11
            assert_eq!(t2.pregap, 11);
            assert_eq!(t2.image_offset, 32626);

            assert_eq!(toc.end_pos, 32626 + 25688);
            assert_eq!(toc.image_file(), Some(dir.join("data.bin").as_path()));
            assert_eq!(toc.audio_tracks().count(), 2);
        });
    }

    #[test]
    fn track1_silence_without_start_becomes_pregap() {
        with_dir("silence-pregap", |dir| {
            let path = dir.join("t.toc");
            std::fs::write(
                &path,
                r#"CD_DA

TRACK AUDIO
FILE "img.bin" 0 05:00:00
SILENCE 00:00:75
"#,
            )
            .unwrap();
            let toc = parse_cdrdao_toc(&path).unwrap();
            assert_eq!(toc.entries.len(), 1);
            let t = &toc.entries[0];
            // SILENCE 75 blocks (= 1 second): declared 22500+75,
            // pregap 75, audio 22500
            assert_eq!(t.pregap, 75);
            assert_eq!(t.start, 75);
            assert_eq!(t.length, 22500);
            assert_eq!(toc.end_pos, 22575);
        });
    }

    #[test]
    fn data_track_is_not_ripped() {
        with_dir("data-track", |dir| {
            let path = dir.join("t.toc");
            std::fs::write(
                &path,
                r#"CD_DA

TRACK MODE1
FILE "data.bin" 0 10:00:00
"#,
            )
            .unwrap();
            let toc = parse_cdrdao_toc(&path).unwrap();
            let t = &toc.entries[0];
            assert_eq!(t.track_type, TrackType::Other);
            assert!(!t.is_ripped());
            assert_eq!(t.channels, 0);
            // 10 minutes = 10 * 60 * 75 blocks
            assert_eq!(t.length, 45000);
        });
    }

    #[test]
    fn multi_file_image_has_no_single_image_file() {
        with_dir("multi-file", |dir| {
            let path = dir.join("t.toc");
            std::fs::write(
                &path,
                r#"CD_DA

TRACK AUDIO
FILE "disc1.bin" 0 05:00:00

TRACK AUDIO
FILE "disc2.bin" 0 05:00:00
"#,
            )
            .unwrap();
            let toc = parse_cdrdao_toc(&path).unwrap();
            assert_eq!(toc.image_file(), None);
            assert_eq!(toc.entries[0].image_offset, 0);
            // second track starts a fresh image file at offset 0
            assert_eq!(toc.entries[1].image_offset, 0);
            assert_eq!(toc.entries[1].image_name, Some(dir.join("disc2.bin")));
        });
    }

    #[test]
    fn malformed_lines_are_rejected() {
        with_dir("malformed", |dir| {
            let path = dir.join("bad.toc");
            std::fs::write(
                &path,
                r#"CD_DA

TRACK AUDIO
FILE "img.bin" 0 not-a-time
"#,
            )
            .unwrap();
            assert!(matches!(
                parse_cdrdao_toc(&path),
                Err(TocError::Malformed { .. })
            ));

            let path = dir.join("empty.toc");
            std::fs::write(&path, "CD_DA\n\nCATALOG \"123\"\n").unwrap();
            assert!(matches!(parse_cdrdao_toc(&path), Err(TocError::NoTracks)));
        });
    }

    #[test]
    fn statement_outside_track_is_rejected() {
        with_dir("outside-track", |dir| {
            let path = dir.join("t.toc");
            std::fs::write(&path, "CD_DA\n\nFILE \"img.bin\" 0 05:00:00\n").unwrap();
            assert!(matches!(
                parse_cdrdao_toc(&path),
                Err(TocError::Malformed { .. })
            ));
        });
    }

    #[test]
    fn region_invariant_holds() {
        with_dir("region-invariant", |dir| {
            let path = dir.join("t.toc");
            std::fs::write(
                &path,
                r#"CD_DA

TRACK AUDIO
FILE "img.bin" 0 03:00:00
START 00:00:30

TRACK AUDIO
FILE "img.bin" 0 03:00:00
"#,
            )
            .unwrap();
            let toc = parse_cdrdao_toc(&path).unwrap();
            let mut expected_pos = 0u64;
            for t in &toc.entries {
                assert_eq!(t.region_start(), expected_pos);
                assert_eq!(t.start + t.length, expected_pos + t.region_length());
                expected_pos += t.region_length();
            }
            assert_eq!(toc.end_pos, expected_pos);
        });
    }

    #[test]
    fn parse_cdparanoia_device_toc() {
        // real `cdparanoia -d /dev/cdrom -Q` output (Front 242 – Headhunter 2000)
        let output = r#"cdparanoia III release 10.2 (September 11, 2008)

Table of contents (audio tracks only):
track        length               begin        copy pre ch
============================================================
  1.    32637 [07:15.12]        0 [00:00.00]    OK   no  2
  2.    25682 [05:42.32]    32637 [07:15.12]    OK   no  2
  3.    22588 [05:01.13]    58319 [12:57.44]    OK   no  2
  4.    23038 [05:07.13]    80907 [17:58.57]    OK   no  2
TOTAL  103945 [23:05.70]    (audio only)
"#;
        let toc = parse_cdparanoia_toc(output).unwrap();
        assert_eq!(toc.entries.len(), 4);
        assert_eq!(toc.entries[0].number, 1);
        assert_eq!(toc.entries[0].start, 0);
        assert_eq!(toc.entries[0].length, 32637);
        assert_eq!(toc.entries[0].media, Media::Cd);
        assert_eq!(toc.entries[0].pregap, 0);
        assert_eq!(toc.entries[0].channels, 2);
        assert_eq!(toc.entries[1].start, 32637);
        assert_eq!(toc.entries[1].length, 25682);
        assert_eq!(toc.entries[3].start, 80907);
        assert_eq!(toc.entries[3].length, 23038);
        assert_eq!(toc.end_pos, 103945);
        // disc ids compute from the device toc (well-formed)
        let ids = crate::discid::from_toc(&toc);
        assert!(ids.musicbrainz.starts_with("p1."));
        assert!(!ids.freedb.is_empty());
    }

    #[test]
    fn parse_cdparanoia_no_tracks() {
        // a "cannot open device" style message yields no tracks
        assert!(matches!(
            parse_cdparanoia_toc("cdparanoia: cannot open device /dev/sr0"),
            Err(TocError::NoTracks)
        ));
    }

    #[test]
    fn read_device_toc_infers_layout_for_regular_file() {
        with_dir("file-device", |dir| {
            // a 300-sector raw-CDDA file device (cdparanoia can't open a
            // regular file, so read_device_toc infers the layout)
            let device = dir.join("disc.bin");
            let sectors = 300u64;
            std::fs::write(&device, vec![0u8; (sectors * 2352) as usize]).unwrap();

            let toc = read_device_toc(device.to_str().unwrap(), TocEffort::default()).unwrap();
            assert_eq!(
                toc.entries.len(),
                1,
                "regular-file device gets a single-track TOC"
            );
            let t = &toc.entries[0];
            assert_eq!(t.number, 1);
            assert_eq!(t.track_type, TrackType::Audio);
            assert_eq!(
                t.length, sectors,
                "track length = file size in CDDA sectors"
            );
            assert_eq!(t.media, Media::Cd);
            assert_eq!(t.image_name, None, "device mode has no image file");
            assert_eq!(t.pregap, 0);
            assert_eq!(toc.end_pos, sectors);
            // the inferred toc is well-formed enough to compute disc ids
            let ids = crate::discid::from_toc(&toc);
            assert_eq!(ids.musicbrainz.len(), 28);
            assert!(!ids.freedb.is_empty());

            // a different file size reads as a different disc (distinct id),
            // so the + button creates a new tab instead of deduping
            let other = dir.join("disc2.bin");
            std::fs::write(&other, vec![0u8; (400 * 2352) as usize]).unwrap();
            let other_toc = read_device_toc(other.to_str().unwrap(), TocEffort::default()).unwrap();
            let other_ids = crate::discid::from_toc(&other_toc);
            assert_ne!(
                ids.musicbrainz, other_ids.musicbrainz,
                "a different file reads as a different disc"
            );
        });
    }

    #[test]
    fn read_device_toc_prefers_sidecar_toc() {
        with_dir("file-device-sidecar", |dir| {
            // a raw-CDDA file device with a cdrdao sidecar carrying the real
            // track layout (the sidecar wins over the single-track guess)
            let device = dir.join("disc.bin");
            std::fs::write(&device, vec![0u8; (300 * 2352) as usize]).unwrap();
            std::fs::write(
                dir.join("disc.toc"),
                r#"CD_DA

TRACK AUDIO
FILE "disc.bin" 0 02:30:00

TRACK AUDIO
FILE "disc.bin" 02:30:00 02:30:00
"#,
            )
            .unwrap();

            let toc = read_device_toc(device.to_str().unwrap(), TocEffort::default()).unwrap();
            assert_eq!(
                toc.entries.len(),
                2,
                "the sidecar's track layout is preferred"
            );
            assert_eq!(toc.entries[0].number, 1);
            assert_eq!(toc.entries[1].number, 2);
            // 02:30:00 = 2*4500 + 30*75 blocks per track
            assert_eq!(toc.entries[0].length, 2 * 4500 + 30 * 75);
        });
    }

    #[test]
    fn parse_mmc_toc_three_tracks_with_leadout() {
        // synthetic MMC READ TOC response in MSF/time format: a 4-byte header
        // (data length, first track, last track) then 8-byte descriptors
        // [reserved, ADR|control, number, reserved, 0, M, S, F] with binary
        // minute/second/frame; a number of 0xAA marks the lead-out. Track 1
        // sits at MSF 00:02:32 — a 32-block pregap after the CD-standard
        // 150-block lead-in (MSF 00:02:00); the parser rebases from the lead-in.
        let mut data = vec![0x00, 0x20, 0x01, 0x03];
        // t1 @ MSF 00:02:32 = 182 (150 lead-in + 32 pregap); control 0x2 = copy
        data.extend_from_slice(&[0x00, 0x12, 0x01, 0x00, 0x00, 0x00, 0x02, 0x20]);
        // t2 @ MSF 02:02:00 = 9150; control 0x3 = copy + pre-emphasis
        data.extend_from_slice(&[0x00, 0x13, 0x02, 0x00, 0x00, 0x02, 0x02, 0x00]);
        // t3 @ MSF 05:02:00 = 22650; control 0x9 = pre-emphasis + 4-channel
        data.extend_from_slice(&[0x00, 0x19, 0x03, 0x00, 0x00, 0x05, 0x02, 0x00]);
        // lead-out @ MSF 07:02:00 = 31650
        data.extend_from_slice(&[0x00, 0x10, 0xAA, 0x00, 0x00, 0x07, 0x02, 0x00]);

        let toc = parse_mmc_toc(&data).unwrap();
        assert_eq!(toc.entries.len(), 3);
        let numbers: Vec<u32> = toc.entries.iter().map(|e| e.number).collect();
        assert_eq!(numbers, vec![1, 2, 3]);
        // rebased from the lead-in (block 150): track 1's audio starts at block
        // 32 (after its 32-block pregap); later tracks start at raw MSF - 150.
        let starts: Vec<u64> = toc.entries.iter().map(|e| e.start).collect();
        assert_eq!(starts, vec![32, 9000, 22500]);
        // each track's audio runs to the next (or the lead-out)
        let lengths: Vec<u64> = toc.entries.iter().map(|e| e.length).collect();
        assert_eq!(lengths, vec![8968, 13500, 9000]);
        // track 1 carries the lead-in pregap; later tracks have none (device mode)
        let pregaps: Vec<u64> = toc.entries.iter().map(|e| e.pregap).collect();
        assert_eq!(pregaps, vec![32, 0, 0]);
        // flags come from each descriptor's control nibble (byte i+1)
        let flags: Vec<(TrackType, bool, bool, u8)> = toc
            .entries
            .iter()
            .map(|e| (e.track_type, e.copy, e.preemphasis, e.channels))
            .collect();
        assert_eq!(
            flags,
            vec![
                (TrackType::Audio, true, false, 2), // t1: copy, no pre-em, 2ch
                (TrackType::Audio, true, true, 2),  // t2: copy + pre-em, 2ch
                (TrackType::Audio, false, true, 4), // t3: pre-em, 4ch, no copy
            ]
        );
        // device-mode media (no image file), like the cdparanoia parser
        for e in &toc.entries {
            assert_eq!(e.media, Media::Cd);
        }
        // end_pos is the (rebased) lead-out: MSF 07:02:00 = 31650 - 150
        assert_eq!(toc.end_pos, 31500);
    }

    #[test]
    fn parse_mmc_toc_disc_id_regression() {
        // Real MMC READ TOC response (MSF format) from a 3-track audio disc:
        // track 1 at MSF 00:02:32 (32-block pregap after the 150-block lead-in),
        // track 2 at 03:56:22, track 3 at 09:11:10, lead-out at 16:48:10. The
        // computed disc ids must match this disc's ground-truth values.
        let data = [
            0x00u8, 0x22, 0x01, 0x03, // header: data len 34, tracks 1..3
            0x00, 0x10, 0x01, 0x00, 0x00, 0x00, 0x02, 0x20, // t1 @ 00:02:32
            0x00, 0x10, 0x02, 0x00, 0x00, 0x03, 0x38, 0x16, // t2 @ 03:56:22
            0x00, 0x10, 0x03, 0x00, 0x00, 0x09, 0x0b, 0x0a, // t3 @ 09:11:10
            0x00, 0x10, 0xAA, 0x00, 0x00, 0x10, 0x30, 0x0a, // lead-out @ 16:48:10
        ];
        let toc = parse_mmc_toc(&data).unwrap();
        assert_eq!(toc.entries.len(), 3);
        // Track 1 carries a 32-block pregap (lead-in 150 + pregap 32 = audio
        // at block 182); its audio runs 03:53:65 to the next track.
        assert_eq!(toc.entries[0].pregap, 32);
        assert_eq!(toc.entries[0].start, 32);
        assert_eq!(toc.entries[0].length, 17540);
        // Disc ids match the ground-truth values for this disc.
        let ids = crate::discid::from_toc(&toc);
        assert_eq!(ids.musicbrainz, "ioaGJ9VSnzBZjKgccBHZf_MC1no-");
        assert_eq!(ids.freedb, "1803ee03");
    }

    #[test]
    fn parse_mmc_toc_no_tracks_errors() {
        // header + a single padding descriptor (track number 0) => no tracks
        let mut data = vec![0x00, 0x08, 0x00, 0x00];
        data.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
        let err = parse_mmc_toc(&data).unwrap_err();
        assert!(matches!(err, TocError::NoTracks));
    }

    #[test]
    fn parse_mmc_toc_data_track_flag() {
        // control bit2 (0x04) set => data track (MODE1); bit clear => audio.
        let mut data = vec![0x00, 0x18, 0x01, 0x02]; // header: 2 tracks
        // t1 data @ MSF 00:02:00 = 150; control 0x6 = data + copy
        data.extend_from_slice(&[0x00, 0x16, 0x01, 0x00, 0x00, 0x00, 0x02, 0x00]);
        // t2 audio @ MSF 05:02:00 = 22650; control 0x2 = copy, audio, 2ch
        data.extend_from_slice(&[0x00, 0x12, 0x02, 0x00, 0x00, 0x05, 0x02, 0x00]);
        // lead-out @ MSF 10:02:00 = 45150
        data.extend_from_slice(&[0x00, 0x10, 0xAA, 0x00, 0x00, 0x10, 0x02, 0x00]);
        let toc = parse_mmc_toc(&data).unwrap();
        assert_eq!(toc.entries.len(), 2);
        // t1: data track -> Other, copy permitted, no audio channels
        assert_eq!(toc.entries[0].track_type, TrackType::Other);
        assert!(toc.entries[0].copy);
        assert_eq!(toc.entries[0].channels, 0);
        // t2: audio track -> Audio, 2ch, copy
        assert_eq!(toc.entries[1].track_type, TrackType::Audio);
        assert!(toc.entries[1].copy);
        assert_eq!(toc.entries[1].channels, 2);
    }

    #[test]
    fn to_cdrdao_matches_read_toc_layout() {
        // A small audio disc: track 1 with a 32-block lead-in pregap, track 2
        // without. to_cdrdao must emit the cdrdao read-toc layout: disc-type
        // header, a MusicBrainz provenance comment, per-track flags, then
        // SILENCE + audio-only FILE + START (pregap only where present).
        let entry = |number, start, length, pregap| TocEntry {
            number,
            track_type: TrackType::Audio,
            copy: false,
            preemphasis: false,
            channels: 2,
            media: Media::Cd,
            image_name: None,
            image_offset: 0,
            start,
            length,
            pregap,
            mcn: None,
            isrc: None,
            cdtext: CdText::default(),
        };
        let toc = Toc {
            entries: vec![entry(1, 32, 17540, 32), entry(2, 17572, 23613, 0)],
            end_pos: 41185,
            cdtext: CdText::default(),
        };
        let s = toc.to_cdrdao();
        // header + provenance comment
        assert!(s.starts_with("CD_DA\n\n// MusicBrainz-DiscID="));
        // track 1: flags + SILENCE pregap + audio-only FILE + START
        assert!(s.contains(
            "NO COPY\nNO PRE_EMPHASIS\nTWO_CHANNEL_AUDIO\nSILENCE 00:00:32\n\
             FILE \"track_1.wav\" 0 03:53:65\nSTART 00:00:32\n"
        ));
        // track 2: no pregap => no SILENCE/START, FILE carries the audio
        assert!(s.contains(
            "NO COPY\nNO PRE_EMPHASIS\nTWO_CHANNEL_AUDIO\nFILE \"track_2.wav\" 0 05:14:63\n"
        ));
        // round-trip: parsing the output recovers the same track structure
        with_dir("to-cdrdao-layout", |dir| {
            let path = dir.join("jack.toc");
            std::fs::write(&path, &s).unwrap();
            let back = parse_cdrdao_toc(&path).unwrap();
            assert_eq!(back.entries.len(), 2);
            assert_eq!(back.entries[0].pregap, 32);
            assert_eq!(back.entries[0].start, 32);
            assert_eq!(back.entries[0].length, 17540);
            assert_eq!(back.entries[1].pregap, 0);
            assert_eq!(back.entries[1].start, 17572);
            assert_eq!(back.entries[1].length, 23613);
            assert_eq!(back.end_pos, 41185);
        });
    }

    #[test]
    fn decode_cdtext_packs_builds_album_and_track_text() {
        // Synthetic CD-TEXT packs: an album TITLE spanning two packs (the
        // string is only NUL-terminated at the end), an album GENRE (binary,
        // trailing zero padding dropped), an album SIZE_INFO triple carrying
        // the language map, and a per-track TITLE in the same text section.
        let pack = |pack_type: u8, track: u8, block: u8, text: &[u8]| CdTextPackRaw {
            pack_type,
            track,
            block,
            data: {
                let mut d = [0u8; 12];
                d[..text.len().min(12)].copy_from_slice(&text[..text.len().min(12)]);
                d
            },
        };
        let packs = vec![
            // album TITLE, first pack: 12 chars, no terminator (spans packs)
            pack(0x80, 0, 0, b"Rhythm of Ti"),
            // ... continuation: the NUL completes "Rhythm of Time" for track 0
            pack(0x80, 0, 0, b"me"),
            pack(0x87, 0, 0, &[1, 15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]), // album GENRE (binary)
            pack(0x8f, 0, 0, &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),  // SIZE_INFO 1/3
            pack(0x8f, 0, 0, &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),  // SIZE_INFO 2/3
            // SIZE_INFO 3/3: language codes live at overall bytes 28..36, i.e.
            // this pack's data[4..12]; block 0 -> English (9).
            pack(0x8f, 0, 0, &[0, 0, 0, 0, 9, 0, 0, 0, 0, 0, 0, 0]),
            pack(0x80, 1, 0, b"Anti-G mix"), // per-track TITLE (same section)
        ];
        let (album, per_track) = decode_cdtext_packs(&packs);
        // language map from the SIZE_INFO item
        assert_eq!(album.language_map, vec![(0, 9)]);
        // one language block with TITLE (spanning), GENRE and SIZE_INFO
        assert_eq!(album.blocks.len(), 1);
        assert_eq!(album.blocks[0].language, 0);
        let title = album.blocks[0]
            .items
            .iter()
            .find(|i| i.kind == CdTextKind::Title)
            .expect("album TITLE");
        assert_eq!(title.value, CdTextValue::Text("Rhythm of Time".into()));
        let genre = album.blocks[0]
            .items
            .iter()
            .find(|i| i.kind == CdTextKind::Genre)
            .expect("album GENRE");
        // genre codes only: trailing zero padding is dropped
        assert_eq!(genre.value, CdTextValue::Binary(vec![1, 15]));
        let size_info = album.blocks[0]
            .items
            .iter()
            .find(|i| i.kind == CdTextKind::SizeInfo)
            .expect("album SIZE_INFO");
        match &size_info.value {
            CdTextValue::Binary(b) => assert_eq!(b.len(), 36),
            _ => panic!("SIZE_INFO must be binary"),
        }
        // per-track: only track 1 carries text
        assert_eq!(per_track.len(), 1);
        assert_eq!(per_track[0].0, 1);
        assert_eq!(
            per_track[0].1.blocks[0].items[0].value,
            CdTextValue::Text("Anti-G mix".into())
        );
    }

    #[test]
    fn to_cdrdao_emits_cdtext_and_round_trips() {
        // Album CD-TEXT with a language map + title; track 1 CD-TEXT with a
        // quoted title and a binary genre. to_cdrdao must emit the album block
        // before the tracks and the track block inside the track (after the
        // flags, before SILENCE), and parse_cdrdao_toc must recover both.
        let entry = |number, start, length, pregap, cdtext| TocEntry {
            number,
            track_type: TrackType::Audio,
            copy: false,
            preemphasis: false,
            channels: 2,
            media: Media::Cd,
            image_name: None,
            image_offset: 0,
            start,
            length,
            pregap,
            mcn: None,
            isrc: None,
            cdtext,
        };
        let album_text = CdText {
            language_map: vec![(0, 9)],
            blocks: vec![CdTextBlock {
                language: 0,
                items: vec![CdTextItem {
                    kind: CdTextKind::Title,
                    value: CdTextValue::Text("Rhythm of Time".into()),
                }],
            }],
        };
        let track_text = CdText {
            language_map: Vec::new(),
            blocks: vec![CdTextBlock {
                language: 0,
                items: vec![
                    CdTextItem {
                        kind: CdTextKind::Title,
                        value: CdTextValue::Text("The \"Anti-G\" mix".into()),
                    },
                    CdTextItem {
                        kind: CdTextKind::Genre,
                        value: CdTextValue::Binary(vec![1, 15]),
                    },
                ],
            }],
        };
        let toc = Toc {
            entries: vec![
                entry(1, 32, 17540, 32, track_text),
                entry(2, 17572, 23613, 0, CdText::default()),
            ],
            end_pos: 41185,
            cdtext: album_text,
        };
        let s = toc.to_cdrdao();
        // album block: CD_TEXT with LANGUAGE_MAP, before the tracks
        assert!(s.contains(
            "CD_TEXT {\n  LANGUAGE_MAP {\n    0: 9\n  }\n  LANGUAGE 0 {\n    TITLE \"Rhythm of Time\"\n  }\n}\n"
        ));
        // track block: inside track 1, after the flags, before SILENCE; the
        // quoted title is escaped, the binary genre a decimal byte list
        assert!(s.contains(
            "TWO_CHANNEL_AUDIO\nCD_TEXT {\n  LANGUAGE 0 {\n    TITLE \"The \\\"Anti-G\\\" mix\"\n    GENRE { 1, 15 }\n  }\n}\nSILENCE 00:00:32\n"
        ));
        // round-trip: parsing the output recovers the CD-TEXT structure
        with_dir("to-cdrdao-cdtext", |dir| {
            let path = dir.join("jack.toc");
            std::fs::write(&path, &s).unwrap();
            let back = parse_cdrdao_toc(&path).unwrap();
            assert_eq!(back.cdtext.language_map, vec![(0, 9)]);
            assert_eq!(
                back.cdtext.blocks[0].items[0].value,
                CdTextValue::Text("Rhythm of Time".into())
            );
            assert_eq!(
                back.entries[0].cdtext.blocks[0].items[0].value,
                CdTextValue::Text("The \"Anti-G\" mix".into())
            );
            assert_eq!(
                back.entries[0].cdtext.blocks[0].items[1].value,
                CdTextValue::Binary(vec![1, 15])
            );
            // track 2 carries no CD-TEXT
            assert_eq!(back.entries[1].cdtext, CdText::default());
        });
    }

    #[test]
    fn bcd2int_decodes_bcd_bytes() {
        // cdrdao's SubChannel::bcd2int: high nibble = tens, low = ones
        assert_eq!(bcd2int(0x00), 0);
        assert_eq!(bcd2int(0x01), 1);
        assert_eq!(bcd2int(0x12), 12);
        assert_eq!(bcd2int(0x99), 99);
        // a nibble above 9 is not BCD: the byte is returned as-is
        assert_eq!(bcd2int(0xFF), 0xFF);
        assert_eq!(bcd2int(0xA0), 0xA0); // high nibble A (> 9)
        assert_eq!(bcd2int(0x0A), 0x0A); // low nibble A (> 9)
    }

    #[test]
    fn is_qmode1data_pregap_flags_track_and_index() {
        // QMODE1DATA (mode nibble 1), track 2 (BCD 0x02), index 0 (BCD 0x00)
        let block = [0x01, 0x02, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert!(is_qmode1data_pregap(&block, 2));
        // wrong track number
        assert!(!is_qmode1data_pregap(&block, 3));
        // index 1, not the index-0 pre-gap marker
        let idx1 = [0x01, 0x02, 0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert!(!is_qmode1data_pregap(&idx1, 2));
        // mode 2 (catalog), not MODE1DATA
        let mode2 = [0x02, 0x02, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        assert!(!is_qmode1data_pregap(&mode2, 2));
    }

    #[test]
    fn apply_pregap_retiles_regions() {
        // two tracks tiling contiguously: track 1 (pregap 0, length 1000),
        // track 2 (pregap 0, length 2000). Applying a 162-block pre-gap to
        // track 2 sets its pregap and shrinks track 1's audio by the same
        // amount, keeping the regions contiguous and coverage unchanged.
        let entry = |number, start, length, pregap| TocEntry {
            number,
            track_type: TrackType::Audio,
            copy: false,
            preemphasis: false,
            channels: 2,
            media: Media::Cd,
            image_name: None,
            image_offset: 0,
            start,
            length,
            pregap,
            mcn: None,
            isrc: None,
            cdtext: CdText::default(),
        };
        let mut toc = Toc {
            entries: vec![entry(1, 0, 1000, 0), entry(2, 1000, 2000, 0)],
            end_pos: 3000,
            cdtext: CdText::default(),
        };
        apply_pregap(&mut toc, 1, 162);
        // track 2 gets the pre-gap; track 1's audio shrinks by the same amount
        assert_eq!(toc.entries[1].pregap, 162);
        assert_eq!(toc.entries[0].length, 838); // 1000 - 162
        // regions stay contiguous: track 1 [0, 838), track 2 [838, 3000)
        assert_eq!(toc.entries[0].region_start(), 0);
        assert_eq!(toc.entries[1].region_start(), 838); // start 1000 - pregap 162
        assert_eq!(toc.entries[0].region_length(), 838);
        assert_eq!(toc.entries[1].region_length(), 2162); // 162 + 2000
        // coverage is unchanged by re-tiling (the pre-gap moves regions)
        let end_pos: u64 = toc.entries.iter().map(|e| e.region_length()).sum();
        assert_eq!(end_pos, 3000);
    }

    #[test]
    fn decode_q_catalog_extracts_13_digits() {
        // QMODE2 block carrying the catalog "0075021012345": digits packed two
        // per byte as nibbles in block[1..8] (high then low), 13th in block[7]
        // high nibble.
        let block = [
            0x02, // mode nibble = 2 (QMODE2)
            0x00, // 0,0
            0x75, // 7,5
            0x02, // 0,2
            0x10, // 1,0
            0x12, // 1,2
            0x34, // 3,4
            0x50, // 5,(pad)
            0, 0, 0, 0, 0, 0, 0, 0,
        ];
        assert_eq!(decode_q_catalog(&block).as_deref(), Some("0075021012345"));
    }

    #[test]
    fn decode_q_catalog_rejects_non_catalog_and_bad_digits() {
        // mode nibble != 2 (e.g. QMODE1DATA) is not a catalog frame
        let mut block = [
            0x02, 0x00, 0x75, 0x02, 0x10, 0x12, 0x34, 0x50, 0, 0, 0, 0, 0, 0, 0, 0,
        ];
        block[0] = 0x01; // QMODE1DATA
        assert_eq!(decode_q_catalog(&block), None);
        // a nibble above 9 is not a decimal digit -> reject
        let mut block = [
            0x02, 0x00, 0x75, 0x02, 0x10, 0x12, 0x34, 0x50, 0, 0, 0, 0, 0, 0, 0, 0,
        ];
        block[2] = 0xFF; // high nibble 15 -> not a digit
        assert_eq!(decode_q_catalog(&block), None);
    }

    #[test]
    fn decode_isrc_extracts_12_chars() {
        // READ SUB-CHANNEL (page 3) response: byte 8 flags the ISRC, bytes
        // 9..21 carry the 12-character code.
        let mut data = vec![0u8; 24];
        data[8] = 0x80; // ISRC present
        data[9..21].copy_from_slice(b"GBADD0511401");
        assert_eq!(decode_isrc(&data).as_deref(), Some("GBADD0511401"));
    }

    #[test]
    fn decode_isrc_rejects_missing_or_bad() {
        // no ISRC flag -> None
        let mut data = vec![0u8; 24];
        data[9..21].copy_from_slice(b"GBADD0511401");
        assert_eq!(decode_isrc(&data), None);
        // flag set but a non-printable byte in the code -> None
        let mut data = vec![0u8; 24];
        data[8] = 0x80;
        data[9..21].copy_from_slice(b"GABADD051140"); // 13 chars worth, but only 12 slots
        data[20] = 0x01; // non-printable
        assert_eq!(decode_isrc(&data), None);
    }

    #[test]
    fn read_cd_cdb_builds_pq_read_cd() {
        // READ CD (0xBE) at LBA 182, 300 sectors, PQ subchannel (byte 10 = 0x02)
        let cdb = read_cd_cdb(182, 300);
        assert_eq!(cdb[0], 0xbe);
        assert_eq!(
            ((cdb[2] as u32) << 24)
                | ((cdb[3] as u32) << 16)
                | ((cdb[4] as u32) << 8)
                | cdb[5] as u32,
            182
        );
        assert_eq!(
            ((cdb[6] as u32) << 16) | ((cdb[7] as u32) << 8) | cdb[8] as u32,
            300
        );
        assert_eq!(cdb[9], 0xf8);
        assert_eq!(cdb[10], 0x02);
    }
}
