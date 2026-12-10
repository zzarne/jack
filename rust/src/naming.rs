//! File naming from metadata.
//!
//! A naming template (rc key `rename_fmt`, default `%a - %l - %n - %t`) is
//! applied to each track's metadata to produce the file stem; the result is
//! sanitized for the filesystem. Mirrors the original's `metadata.py`
//! template substitution, but with a typed transform instead of its
//! `exec()`-based `char_filter`.

use crate::pipeline::TrackMeta;

/// Apply a naming template to a track's metadata, returning the file stem
/// (without extension).
///
/// Placeholders:
/// - `%a` artist
/// - `%l` album
/// - `%n` track number (two-digit zero-padded, the original's `%02d` default)
/// - `%t` track title
/// - `%y` year
/// - `%g` genre
/// - `%%` a literal percent
///
/// An unknown `%x` token is passed through unchanged (as in the original).
pub fn track_stem(template: &str, meta: &TrackMeta, number: u32) -> String {
    let mut out = String::with_capacity(template.len() + meta.artist.len());
    let mut chars = template.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('a') => out.push_str(&meta.artist),
            Some('l') => out.push_str(&meta.album),
            Some('n') => out.push_str(&format!("{number:02}")),
            Some('t') => out.push_str(&meta.title),
            Some('y') => out.push_str(&meta.year),
            Some('g') => out.push_str(&meta.genre),
            Some('%') => out.push('%'),
            // unknown token: pass through unchanged
            Some(other) => {
                out.push('%');
                out.push(other);
            }
            None => out.push('%'),
        }
    }
    out
}

/// Sanitize a file stem: replace characters that are unusable in filenames
/// with `-`, then trim surrounding whitespace.
pub fn sanitize(stem: &str) -> String {
    stem.chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '-',
            c => c,
        })
        .collect::<String>()
        .trim()
        .to_string()
}

/// The full naming pipeline: apply the template, then sanitize. If the result
/// has no alphanumeric characters (e.g. no metadata and a metadata-only
/// template, leaving just separators), fall back to the pre-metadata working
/// name `track_%02d`.
pub fn file_stem(template: &str, meta: &TrackMeta, number: u32) -> String {
    let stem = sanitize(&track_stem(template, meta, number));
    if stem.chars().all(|c| !c.is_alphanumeric()) {
        format!("track_{number:02}")
    } else {
        stem
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta() -> TrackMeta {
        TrackMeta {
            artist: "Front 242".into(),
            album: "Headhunter 2000".into(),
            title: "Headhunter 2000 (Empirion mix)".into(),
            genre: "Electro".into(),
            year: "1999".into(),
        }
    }

    #[test]
    fn default_template() {
        let stem = track_stem("%a - %l - %n - %t", &meta(), 1);
        assert_eq!(stem, "Front 242 - Headhunter 2000 - 01 - Headhunter 2000 (Empirion mix)");
    }

    #[test]
    fn track_number_zero_padded() {
        let m = TrackMeta::default();
        assert!(track_stem("%n", &m, 1).contains("01"));
        assert!(track_stem("%n", &m, 12).contains("12"));
    }

    #[test]
    fn all_placeholders() {
        let stem = track_stem("%y %g %a %l %n %t", &meta(), 3);
        assert_eq!(stem, "1999 Electro Front 242 Headhunter 2000 03 Headhunter 2000 (Empirion mix)");
    }

    #[test]
    fn escaped_percent() {
        assert_eq!(track_stem("100%% %a", &meta(), 1), "100% Front 242");
    }

    #[test]
    fn unknown_token_passthrough() {
        assert_eq!(track_stem("%q %a", &meta(), 1), "%q Front 242");
    }

    #[test]
    fn sanitize_replaces_unusable() {
        assert_eq!(sanitize("a/b\\c:d*e?f\"g<h>i|j"), "a-b-c-d-e-f-g-h-i-j");
    }

    #[test]
    fn sanitize_trims() {
        assert_eq!(sanitize("  spaced  "), "spaced");
    }

    #[test]
    fn file_stem_applies_template_then_sanitize() {
        let m = TrackMeta {
            artist: "AC/DC".into(),
            album: "Rock: Best".into(),
            title: "Song?".into(),
            genre: String::new(),
            year: String::new(),
        };
        // "/" and ":" become "-", "?" becomes "-", trimmed
        assert_eq!(file_stem("%a - %l - %n - %t", &m, 2), "AC-DC - Rock- Best - 02 - Song-");
    }

    #[test]
    fn file_stem_empty_falls_back() {
        // a metadata-only template with no metadata yields an empty stem →
        // fall back to track_%02d
        let m = TrackMeta::default();
        assert_eq!(file_stem("%a - %t", &m, 4), "track_04");
    }
}