//! Disc ID computation — MusicBrainz and freedb.
//!
//! Algorithms from libdiscid (the reference jack uses via the `discid`
//! Python package; see its `src/disc.c` and `src/base64.c`):
//!
//! - **MusicBrainz**: SHA-1 over the ASCII string
//!   `"%02X"<first> + "%02X"<last> + 100 × "%08X"<offset>`, then base64
//!   with the alphabet `A–Z a–z 0–9 . _` and `'-'` padding (28 chars).
//! - **freedb**: `"%08x"` of `((n % 255) << 24 | t << 8 | last)`, where
//!   `n` = sum of digit sums of the track offsets in seconds and
//!   `t` = lead-out seconds − first track offset seconds.
//!
//! Offsets follow jack's `metadata_id` convention (metadata.py): each
//! track's offset is its audio start (0-based block position) plus the
//! CDDA `MSF_OFFSET` of 150 sectors; `offsets[0]` holds the lead-out
//! (end of the last track + MSF_OFFSET).

use sha1::Digest as _;

use crate::toc::Toc;

/// CDDA lead-in offset in sectors between the physical disc start and
/// the first track (jack constants.py `MSF_OFFSET`).
pub const MSF_OFFSET: u32 = 150;

/// CDDA blocks per second, repeated here to keep the freedb formula
/// readable (same value as [`crate::cdtime::CDDA_BLOCKS_PER_SECOND`]).
const BLOCKS_PER_SECOND: u32 = 75;

/// The two disc IDs jack computes for a TOC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscIds {
    /// MusicBrainz disc ID (28 chars).
    pub musicbrainz: String,
    /// freedb/gnudb disc ID (8 lowercase hex chars).
    pub freedb: String,
}

/// Compute the disc IDs for a TOC.
///
/// Uses jack's convention: every track (audio and data) contributes
/// `start + MSF_OFFSET`; the lead-out is `last.start + last.length +
/// MSF_OFFSET`. Track numbers are used as-is (a disc not starting at
/// track 1 keeps its real numbers, unlike jack which hardcodes 1).
pub fn from_toc(toc: &Toc) -> DiscIds {
    let first_entry = toc
        .entries
        .first()
        .expect("TOC has no tracks (see TocError::NoTracks)");
    let last_entry = toc
        .entries
        .last()
        .expect("TOC has no tracks (see TocError::NoTracks)");
    let first = first_entry.number;
    let last = last_entry.number;

    let mut offsets = [0u32; 100];
    for e in &toc.entries {
        if e.number < 100 {
            offsets[e.number as usize] = (e.start + u64::from(MSF_OFFSET)) as u32;
        }
    }
    offsets[0] = (last_entry.start + last_entry.length + u64::from(MSF_OFFSET)) as u32;

    compute(first, last, &offsets)
}

/// libdiscid-style computation from the internal offset array:
/// `offsets[0]` = lead-out, `offsets[i]` = track `i` start, all sector
/// addresses including the +150 MSF shift; unused slots are 0.
pub fn compute(first: u32, last: u32, offsets: &[u32; 100]) -> DiscIds {
    // MusicBrainz: SHA-1 over the hex-formatted TOC, custom base64.
    let mut input = String::with_capacity(4 + 800);
    input.push_str(&format!("{first:02X}{last:02X}"));
    for o in offsets {
        input.push_str(&format!("{o:08X}"));
    }
    let digest = {
        let mut hasher = sha1::Sha1::new();
        hasher.update(input.as_bytes());
        hasher.finalize()
    };
    let musicbrainz = base64_custom(&digest);

    // freedb: digit sums of track offsets in seconds.
    let mut n = 0u64;
    for i in 1..=last.min(99) {
        n += digit_sum(u64::from(offsets[i as usize]) / u64::from(BLOCKS_PER_SECOND));
    }
    // t = lead-out seconds - first track offset seconds (wrapping like
    // C int arithmetic; only invalid discs would go negative).
    let t = offsets[0]
        .checked_div(BLOCKS_PER_SECOND)
        .unwrap_or(0)
        .wrapping_sub(offsets[1].checked_div(BLOCKS_PER_SECOND).unwrap_or(0));
    let value = ((n % 255) << 24) | ((t as u64) << 8) | (last as u64);
    let freedb = format!("{value:08x}");

    DiscIds {
        musicbrainz,
        freedb,
    }
}

/// Sum of decimal digits (libdiscid's freedb helper).
fn digit_sum(mut n: u64) -> u64 {
    let mut sum = 0;
    while n > 0 {
        sum += n % 10;
        n /= 10;
    }
    sum
}

/// Base64 with libdiscid's alphabet (`+`→`.`, `/`→`_`) and `'-'` padding.
fn base64_custom(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789._";
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        let n = ((b0 as u32) << 16) | ((b1 as u32) << 8) | b2 as u32;
        out.push(ALPHABET[((n >> 18) & 0x3f) as usize] as char);
        out.push(ALPHABET[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[((n >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('-');
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(n & 0x3f) as usize] as char);
        } else {
            out.push('-');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::toc;
    use std::path::Path;

    fn parse(sample: &str, dir: &Path) -> toc::Toc {
        let path = dir.join("t.toc");
        std::fs::write(&path, sample).unwrap();
        toc::parse_cdrdao_toc(&path).unwrap()
    }

    /// The four-track sample mirrors ~/workspace/rip/data.toc (the
    /// testbed disc); the expected IDs were verified against
    /// libdiscid via the Python `discid` package and match the disc ID
    /// in jack's testbed workdir name.
    const RIP_SAMPLE: &str = r#"CD_DA

CATALOG "0000000000000"

TRACK AUDIO
COPY
NO PRE_EMPHASIS
TWO_CHANNEL_AUDIO
FILE "data.bin" 0 07:15:01

TRACK AUDIO
COPY
NO PRE_EMPHASIS
TWO_CHANNEL_AUDIO
FILE "data.bin" 07:15:01 05:42:38
START 00:00:11

TRACK AUDIO
COPY
NO PRE_EMPHASIS
TWO_CHANNEL_AUDIO
FILE "data.bin" 12:57:39 05:01:03
START 00:00:05

TRACK AUDIO
COPY
NO PRE_EMPHASIS
TWO_CHANNEL_AUDIO
FILE "data.bin" 17:58:42 05:07:28
START 00:00:15
"#;

    #[test]
    fn testbed_disc_vectors() {
        let dir = std::env::temp_dir().join("jackrs-discid-test-1");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let t = parse(RIP_SAMPLE, &dir);
        let ids = from_toc(&t);
        assert_eq!(ids.musicbrainz, "p1.FR9JSVzAUta7tApFEMqdaRc4-");
        assert_eq!(ids.freedb, "30056904");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn single_track_disc() {
        let dir = std::env::temp_dir().join("jackrs-discid-test-2");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let t = parse(
            r#"CD_DA

TRACK AUDIO
FILE "img.bin" 0 05:00:00
"#,
            &dir,
        );
        let ids = from_toc(&t);
        // 1 track: first = last = 1; offsets[1] = 150, lead-out =
        // 22500 + 150 = 22650.
        // n = digit_sum(150/75 = 2) = 2; t = 22650/75 - 150/75 = 300;
        // value = (2 << 24) | (300 << 8) | 1 = 0x02012C01
        assert_eq!(ids.musicbrainz.len(), 28);
        assert_eq!(ids.freedb, "02012c01");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn base64_shape_and_padding() {
        assert_eq!(base64_custom(&[0x00]), "AA--");
        assert_eq!(base64_custom(&[0x00, 0x00]), "AAA-");
        assert_eq!(base64_custom(&[0x00, 0x00, 0x00]), "AAAA");
        for len in 0..40usize {
            let data: Vec<u8> = (0..len).map(|i| i as u8).collect();
            let enc = base64_custom(&data);
            assert_eq!(enc.len(), len.div_ceil(3) * 4);
            // padding only at the very end, at most two chars
            let trailing = enc.chars().rev().take_while(|&c| c == '-').count();
            assert!(trailing <= 2);
            assert!(!enc[..enc.len() - trailing].contains('-'));
        }
    }

    #[test]
    fn base64_alphabet() {
        // libdiscid alphabet: '+' -> '.', '/' -> '_'
        let enc = base64_custom(&[0xfb, 0xff, 0xef]); // exercises high 6-bit values
        assert!(
            enc.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
        );
    }
}
