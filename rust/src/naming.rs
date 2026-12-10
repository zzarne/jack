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
/// - `%y` / `%Y` year (both accepted; the original used `%Y` in dir
///   templates and `%y` elsewhere)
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
            // %y and %Y both mean year (the original used %Y in dir
            // templates and %y in others; accept both)
            Some('y') | Some('Y') => out.push_str(&meta.year),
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

/// Apply a directory template to a track's metadata, returning the relative
/// directory path components. The template is split on `/` into directory
/// levels; each level is rendered with the same placeholders as
/// [`track_stem`] and sanitized (so a `/` *inside* a metadata value becomes
/// `-`, not a level break); empty levels are dropped (so a missing artist or
/// album simply collapses the path). An empty template (or all-empty
/// metadata) yields no components → files stay flat in the workdir.
pub fn dir_parts(template: &str, meta: &TrackMeta, number: u32) -> Vec<String> {
    template
        .split('/')
        .map(|level| sanitize(&track_stem(level, meta, number)))
        .filter(|part| !part.is_empty())
        .collect()
}

/// The final relative path (from the workdir) for a track's file:
/// `<dir parts>/<stem>.<ext>`. `ext` has no leading dot. This is the single
/// place where the directory template and the naming template combine, so
/// the pipeline (rename + resume) and any UI stay consistent.
pub fn track_rel_path(
    dir_template: &str,
    rename_fmt: &str,
    meta: &TrackMeta,
    number: u32,
    ext: &str,
) -> String {
    let parts = dir_parts(dir_template, meta, number);
    let stem = file_stem(rename_fmt, meta, number);
    let mut path = String::new();
    if !parts.is_empty() {
        path.push_str(&parts.join("/"));
        path.push('/');
    }
    path.push_str(&stem);
    path.push('.');
    path.push_str(ext);
    path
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
    fn upper_year_alias() {
        // %Y is the original's year token in dir templates; same as %y
        assert_eq!(track_stem("%a -%Y %l", &meta(), 1), "Front 242 -1999 Headhunter 2000");
        assert_eq!(track_stem("%Y", &meta(), 1), track_stem("%y", &meta(), 1));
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

    #[test]
    fn dir_parts_default_template() {
        let parts = dir_parts("%a/%l", &meta(), 1);
        assert_eq!(parts, vec!["Front 242".to_string(), "Headhunter 2000".to_string()]);
    }

    #[test]
    fn dir_parts_empty_template_is_flat() {
        assert!(dir_parts("", &meta(), 1).is_empty());
    }

    #[test]
    fn dir_parts_drops_empty_components() {
        // no metadata → all components empty → flat
        let m = TrackMeta::default();
        assert!(dir_parts("%a/%l", &m, 1).is_empty());
        // partial metadata: empty artist collapses, album kept
        let m2 = TrackMeta {
            artist: String::new(),
            album: "Greatest Hits".into(),
            ..meta()
        };
        assert_eq!(dir_parts("%a/%l", &m2, 1), vec!["Greatest Hits".to_string()]);
    }

    #[test]
    fn dir_parts_sanitizes_each_component() {
        let m = TrackMeta {
            artist: "AC/DC".into(), // "/" inside a component becomes "-"
            album: "Rock: Best".into(),
            ..meta()
        };
        assert_eq!(dir_parts("%a/%l", &m, 1), vec!["AC-DC".to_string(), "Rock- Best".to_string()]);
    }

    #[test]
    fn dir_parts_multi_level() {
        // a deeper template (e.g. year/artist/album) works too
        let parts = dir_parts("%y/%a/%l", &meta(), 1);
        assert_eq!(
            parts,
            vec!["1999".to_string(), "Front 242".to_string(), "Headhunter 2000".to_string()]
        );
    }

    #[test]
    fn track_rel_path_combines_dir_and_stem() {
        let rel = track_rel_path("%a/%l", "%a - %l - %n - %t", &meta(), 1, "flac");
        assert_eq!(
            rel,
            "Front 242/Headhunter 2000/Front 242 - Headhunter 2000 - 01 - Headhunter 2000 (Empirion mix).flac"
        );
    }

    #[test]
    fn track_rel_path_flat_when_no_dir() {
        let rel = track_rel_path("", "%n - %t", &meta(), 3, "wav");
        assert_eq!(rel, "03 - Headhunter 2000 (Empirion mix).wav");
    }

    #[test]
    fn track_rel_path_fallback_stem() {
        // no metadata + a metadata-only template → dir parts collapse and the
        // stem falls back to track_NN
        let m = TrackMeta::default();
        let rel = track_rel_path("%a/%l", "%a - %t", &m, 2, "flac");
        assert_eq!(rel, "track_02.flac");
    }
}