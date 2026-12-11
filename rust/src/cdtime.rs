//! CDDA time conversion: `mm:ss:ff` <-> blocks.
//!
//! A CDDA block (frame) is 1/75th of a second; a track's length in blocks
//! equals its sector count in the disc image. Replaces the original's
//! `cdtime.py`, whose setattr-driven state machine is replaced here by a
//! plain value type.

use thiserror::Error;

/// CDDA blocks per second (44100 Hz / 588 samples per sector = 75).
pub const CDDA_BLOCKS_PER_SECOND: u64 = 75;

/// Time as minutes:seconds:frames.
///
/// Components are normalised through blocks, so e.g. `00:00:75` equals
/// `00:01:00` (mirroring the original's blocks round-trip).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CDTime {
    pub mm: u32,
    pub ss: u32,
    pub ff: u32,
}

#[derive(Debug, Error)]
pub enum CdTimeError {
    #[error("empty time string")]
    Empty,
    #[error("invalid time '{0}': expected mm:ss:ff")]
    BadFormat(String),
    #[error("invalid time '{0}': '{1}' is not a number")]
    NotNumeric(String, String),
}

impl CDTime {
    pub const ZERO: Self = Self {
        mm: 0,
        ss: 0,
        ff: 0,
    };

    /// Parse `mm:ss:ff`. Out-of-range components are normalised via
    /// [`CDTime::from_blocks`].
    pub fn parse(s: &str) -> Result<Self, CdTimeError> {
        let s = s.trim();
        if s.is_empty() {
            return Err(CdTimeError::Empty);
        }
        let mut parts = s.split(':');
        let (Some(mm), Some(ss), Some(ff)) = (parts.next(), parts.next(), parts.next()) else {
            return Err(CdTimeError::BadFormat(s.to_string()));
        };
        if parts.next().is_some() {
            return Err(CdTimeError::BadFormat(s.to_string()));
        }
        let num = |p: &str| {
            p.trim()
                .parse::<u64>()
                .map_err(|_| CdTimeError::NotNumeric(s.to_string(), p.trim().to_string()))
        };
        let (mm, ss, ff) = (num(mm)?, num(ss)?, num(ff)?);
        Ok(Self::from_blocks(
            mm * 60 * CDDA_BLOCKS_PER_SECOND + ss * CDDA_BLOCKS_PER_SECOND + ff,
        ))
    }

    /// Total blocks (= sectors in the image).
    pub fn blocks(&self) -> u64 {
        u64::from(self.mm) * 60 * CDDA_BLOCKS_PER_SECOND
            + u64::from(self.ss) * CDDA_BLOCKS_PER_SECOND
            + u64::from(self.ff)
    }

    /// Build from a block count (normalises components).
    pub fn from_blocks(blocks: u64) -> Self {
        Self {
            mm: (blocks / (60 * CDDA_BLOCKS_PER_SECOND)) as u32,
            ss: ((blocks % (60 * CDDA_BLOCKS_PER_SECOND)) / CDDA_BLOCKS_PER_SECOND) as u32,
            ff: (blocks % CDDA_BLOCKS_PER_SECOND) as u32,
        }
    }

    /// Zero-padded `mm:ss:ff` — the cdrdao TOC time format.
    pub fn to_cdrdao_string(&self) -> String {
        format!("{:02}:{:02}:{:02}", self.mm, self.ss, self.ff)
    }

    /// Zero-padded `mm:ss.ff` — the compact track-length display (the web UI's
    /// per-track length, e.g. `07:15.12`). Frames are hundredths-of-a-track in
    /// the CDDA sense (0–74), not hundredths of a second.
    pub fn to_display_string(&self) -> String {
        format!("{:02}:{:02}.{:02}", self.mm, self.ss, self.ff)
    }
}

impl std::fmt::Display for CDTime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.to_cdrdao_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_mmf() {
        let t = CDTime::parse("07:15:01").unwrap();
        assert_eq!((t.mm, t.ss, t.ff), (7, 15, 1));
        assert_eq!(t.blocks(), 7 * 4500 + 15 * 75 + 1);
    }

    #[test]
    fn parse_normalises_oversized_components() {
        // 75 frames == 1 second
        let t = CDTime::parse("01:00:75").unwrap();
        assert_eq!((t.mm, t.ss, t.ff), (1, 1, 0));
    }

    #[test]
    fn from_blocks_roundtrip() {
        for blocks in [0u64, 1, 74, 75, 4499, 4500, 123_456] {
            let t = CDTime::from_blocks(blocks);
            assert_eq!(t.blocks(), blocks);
        }
    }

    #[test]
    fn parse_rejects_garbage() {
        assert!(matches!(CDTime::parse(""), Err(CdTimeError::Empty)));
        assert!(matches!(
            CDTime::parse("12:34"),
            Err(CdTimeError::BadFormat(_))
        ));
        assert!(matches!(
            CDTime::parse("12:34:56:78"),
            Err(CdTimeError::BadFormat(_))
        ));
        assert!(matches!(
            CDTime::parse("ab:cd:ef"),
            Err(CdTimeError::NotNumeric(_, _))
        ));
    }

    #[test]
    fn display_is_padded() {
        assert_eq!(CDTime::from_blocks(3661).to_string(), "00:48:61");
        assert_eq!(CDTime::ZERO.to_string(), "00:00:00");
    }

    #[test]
    fn display_string_uses_dot_before_frames() {
        // 32637 blocks = 7m15s12f → "07:15.12"
        assert_eq!(CDTime::from_blocks(32637).to_display_string(), "07:15.12");
        assert_eq!(CDTime::ZERO.to_display_string(), "00:00.00");
        // 74 frames == 0s 74f, normalised
        assert_eq!(CDTime::from_blocks(74).to_display_string(), "00:00.74");
    }
}
