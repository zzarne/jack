//! File naming from metadata.
//!
//! A naming template (rc key `rename_fmt`, default `%a - %l - %n - %t`) is
//! applied to each track's metadata to produce the file stem; Various Artists
//! compilations use `rename_fmt_va` (default `%l - %n - %a - %t`). The stem is
//! sanitized with a configurable character/pattern substitution table
//! (`unusable_chars` paired with `replacement_chars`); an entry of the form
//! `/regex/` is treated as a regular expression. Mirrors the original's
//! `metadata.py` template substitution, but with a typed transform instead of
//! its `exec()`-based `char_filter`.

use regex::Regex;

use crate::pipeline::TrackMeta;

/// The naming configuration: templates, the Various-Artists switch, and the
/// character/pattern substitution table. Bundled so the naming functions stay
/// decoupled from the global [`crate::config::Options`].
#[derive(Clone, Debug, PartialEq)]
pub struct NamingRules {
    /// Directory template (`/` separates levels); empty keeps files flat.
    pub dir_template: String,
    /// String appended to the directory name for the year (the original's
    /// `append_year`). `%Y` in any template expands to this when a year is
    /// known (empty otherwise); if it is set and a template does not already
    /// use `%Y`, it is auto-appended to the last directory level. Default
    /// empty → `%Y` renders nothing unless a year format is given here.
    pub append_year: String,
    /// Naming template for regular albums.
    pub rename_fmt: String,
    /// Naming template for Various Artists compilations.
    pub rename_fmt_va: String,
    /// Force Various-Artists naming regardless of the album artist.
    pub various: bool,
    /// Characters/patterns unusable in file names; `/regex/` entries are
    /// regexes. Paired positionally with `replacement`.
    pub unusable: Vec<String>,
    /// Replacements for `unusable` (stretched with the last entry if shorter).
    pub replacement: Vec<String>,
}

impl Default for NamingRules {
    /// The port's sensible defaults: `%a/%l` directories, `%a - %l - %n - %t`
    /// (regular) / `%l - %n - %a - %t` (VA) file templates, and the nine
    /// filesystem-unsafe characters each replaced by `-`, plus trimming.
    fn default() -> Self {
        Self {
            dir_template: "%a/%l".into(),
            append_year: String::new(),
            rename_fmt: "%a - %l - %n - %t".into(),
            rename_fmt_va: "%l - %n - %a - %t".into(),
            various: false,
            // the backslash is in rc-escaped form (`\\`); `sanitize` runs each
            // entry through `unescape` before matching, so this matches a
            // literal `\` in a stem
            unusable: ["/", "\\\\", ":", "*", "?", "\"", "<", ">", "|"]
                .map(String::from)
                .to_vec(),
            replacement: ["-"].map(String::from).to_vec(),
        }
    }
}

impl NamingRules {
    /// The file-naming template to use for a track: `rename_fmt_va` when the
    /// album is Various Artists (forced via `various` or detected from the
    /// album artist), else `rename_fmt`. The directory template is shared.
    pub fn file_template(&self, meta: &TrackMeta) -> &str {
        if self.various || is_various_artist(&meta.artist) {
            &self.rename_fmt_va
        } else {
            &self.rename_fmt
        }
    }
}

/// Whether an album artist denotes a Various Artists compilation. The port's
/// metadata model has no per-track artist, so auto-detection keys off the
/// album artist (the common MusicBrainz VA signal).
pub fn is_various_artist(artist: &str) -> bool {
    artist.trim().eq_ignore_ascii_case("Various Artists")
}

/// Apply a naming template to a track's metadata, returning the file stem
/// (without extension).
///
/// Placeholders:
/// - `%a` artist
/// - `%l` album
/// - `%n` track number (two-digit zero-padded, the original's `%02d` default)
/// - `%t` track title
/// - `%y` year (direct)
/// - `%Y` smart year — expands to the `append_year` template when a year is
///   known (empty otherwise); the inserted template is itself processed for
///   placeholders, so `append_year` may use `%y`, `%a`, etc.
/// - `%g` genre
/// - `%%` a literal percent
///
/// An unknown `%x` token is passed through unchanged (as in the original).
pub fn track_stem(template: &str, meta: &TrackMeta, number: u32, append_year: &str) -> String {
    // %Y is the original's "smart year": it stands for the append_year
    // template, expanded when a year is known (empty otherwise). The inserted
    // template is processed for placeholders in the pass below.
    let year_template = if meta.year.is_empty() {
        String::new()
    } else {
        append_year.to_string()
    };
    let template = template.replace("%Y", &year_template);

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
            // %y is the direct year token (%Y is pre-expanded above)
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

/// Interpret backslash escapes in a config string: `\\`→`\`, `\r`→CR,
/// `\n`→LF, `\t`→TAB, `\xNN`→the character, `\"`→`"`, `\'`→`'`. An unknown
/// escape keeps the backslash and the character (so `\1` survives as a
/// backreference placeholder for [`backrefs_to_dollar`]).
pub fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('\\') => out.push('\\'),
            Some('r') => out.push('\r'),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('x') => {
                let mut hex = String::new();
                while hex.len() < 2 && matches!(chars.peek(), Some(h) if h.is_ascii_hexdigit()) {
                    hex.push(chars.next().unwrap());
                }
                match u32::from_str_radix(&hex, 16) {
                    Ok(cp) => out.push(char::from_u32(cp).unwrap_or('x')),
                    Err(_) => out.push('x'), // `\x` with no hex digits
                }
            }
            Some('"') => out.push('"'),
            Some('\'') => out.push('\''),
            // unknown escape: keep the backslash and the character
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'), // trailing backslash
        }
    }
    out
}

/// Sanitize a file stem with the configured substitution table: each
/// `unusable` entry (after [`unescape`]) is replaced by its paired
/// `replacement` (after `unescape`; a shorter list is stretched with its last
/// entry). An unusable entry of the form `/regex/` is a regex substitution
/// (Python-style `\1` backreferences are converted to the regex crate's
/// `$1`); an invalid regex is skipped. The result is trimmed.
pub fn sanitize(stem: &str, rules: &NamingRules) -> String {
    let mut out = stem.to_string();
    for (i, u) in rules.unusable.iter().enumerate() {
        let rep = rules
            .replacement
            .get(i)
            .or_else(|| rules.replacement.last())
            .map(|s| s.as_str())
            .unwrap_or("");
        let u = unescape(u);
        let r = unescape(rep);
        if is_regex_entry(&u) {
            if let Ok(re) = Regex::new(regex_body(&u)) {
                out = re
                    .replace_all(&out, backrefs_to_dollar(&r).as_str())
                    .into_owned();
            }
        } else if !u.is_empty() {
            out = out.replace(&u, &r);
        }
    }
    out.trim().to_string()
}

/// Whether a (unescaped) unusable entry is a `/regex/` pattern.
fn is_regex_entry(s: &str) -> bool {
    s.len() > 2 && s.starts_with('/') && s.ends_with('/')
}

/// Strip the surrounding `/` delimiters from a regex entry.
fn regex_body(s: &str) -> &str {
    &s[1..s.len() - 1]
}

/// Convert Python-style `\1`..`\9` backreferences to the regex crate's `$1`.
fn backrefs_to_dollar(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && matches!(chars.peek(), Some(d) if d.is_ascii_digit()) {
            out.push('$');
            while matches!(chars.peek(), Some(d) if d.is_ascii_digit()) {
                out.push(chars.next().unwrap());
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// The full naming pipeline: apply the template, then sanitize. If the result
/// has no alphanumeric characters (e.g. no metadata and a metadata-only
/// template, leaving just separators), fall back to the pre-metadata working
/// name `track_%02d`.
pub fn file_stem(template: &str, meta: &TrackMeta, number: u32, rules: &NamingRules) -> String {
    let stem = sanitize(
        &track_stem(template, meta, number, &rules.append_year),
        rules,
    );
    // Structural safety net: a safe single file-name component (folds
    // separators/control chars, handles "." / ".." traversal, bounded length).
    // The fallback preserves the working-name convention.
    let safe = crate::fsafety::safe_component(&stem, &format!("track_{number:02}"));
    if safe.chars().all(|c| !c.is_alphanumeric()) {
        format!("track_{number:02}")
    } else {
        safe
    }
}

/// Apply a directory template to a track's metadata, returning the relative
/// directory path components. The template is split on `/` into directory
/// levels; each level is rendered with the same placeholders as
/// [`track_stem`] and sanitized (so a `/` *inside* a metadata value becomes
/// `-`, not a level break); empty levels are dropped (so a missing artist or
/// album simply collapses the path). An empty template (or all-empty
/// metadata) yields no components → files stay flat in the workdir.
///
/// Smart year (the original's `append_year`): if `append_year` is set, a year
/// is known, and the template does not already place the year via `%Y`, the
/// (expanded) `append_year` is appended to the last directory level — so a
/// year format can be added without editing every template.
pub fn dir_parts(
    template: &str,
    meta: &TrackMeta,
    number: u32,
    rules: &NamingRules,
) -> Vec<String> {
    let mut parts: Vec<String> = template
        .split('/')
        .map(|level| sanitize(&track_stem(level, meta, number, &rules.append_year), rules))
        .filter(|part| !part.is_empty())
        .collect();
    // auto-append the year when the template does not use %Y itself
    if !rules.append_year.is_empty() && !meta.year.is_empty() && !template.contains("%Y") {
        let year_dir = sanitize(
            &track_stem(&rules.append_year, meta, number, &rules.append_year),
            rules,
        );
        if !year_dir.is_empty() {
            match parts.last_mut() {
                Some(last) => last.push_str(&year_dir),
                None => parts.push(year_dir),
            }
        }
    }
    // Structural safety net: each component must be a safe single path
    // element (no separators, no "." / ".." traversal, bounded length), so
    // metadata cannot steer the album directory outside the workdir.
    parts
        .iter_mut()
        .for_each(|p| *p = crate::fsafety::safe_component(p, "album"));
    parts
}

/// The final relative path (from the workdir) for a track's file:
/// `<dir parts>/<stem>.<ext>`. `ext` has no leading dot. The file template is
/// chosen by [`NamingRules::file_template`] (VA vs regular); the directory
/// template is shared. This is the single place where the directory template
/// and the naming template combine, so the pipeline (rename + resume) and any
/// UI stay consistent.
pub fn track_rel_path(rules: &NamingRules, meta: &TrackMeta, number: u32, ext: &str) -> String {
    let template = rules.file_template(meta);
    let parts = dir_parts(&rules.dir_template, meta, number, rules);
    let stem = file_stem(template, meta, number, rules);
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

/// Detect name collisions: two tracks rendering to the same destination path
/// would silently overwrite one another, so the caller should surface an error.
/// Returns the first colliding pair — the two track numbers plus the shared
/// relative path — or `None` when every track maps to a distinct path. The
/// extension is the encoded file's (the WAV shares the same directory + stem,
/// so a stem collision is detected regardless of extension).
pub fn find_name_collision(
    rules: &NamingRules,
    tracks: &[(u32, TrackMeta)],
    ext: &str,
) -> Option<(u32, u32, String)> {
    let mut seen: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    for &(number, ref meta) in tracks {
        let rel = track_rel_path(rules, meta, number, ext);
        if let Some(prev) = seen.insert(rel.clone(), number) {
            return Some((prev, number, rel));
        }
    }
    None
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
            ..Default::default()
        }
    }

    #[test]
    fn default_template() {
        let stem = track_stem("%a - %l - %n - %t", &meta(), 1, "");
        assert_eq!(
            stem,
            "Front 242 - Headhunter 2000 - 01 - Headhunter 2000 (Empirion mix)"
        );
    }

    #[test]
    fn track_number_zero_padded() {
        let m = TrackMeta::default();
        assert!(track_stem("%n", &m, 1, "").contains("01"));
        assert!(track_stem("%n", &m, 12, "").contains("12"));
    }

    #[test]
    fn all_placeholders() {
        let stem = track_stem("%y %g %a %l %n %t", &meta(), 3, "");
        assert_eq!(
            stem,
            "1999 Electro Front 242 Headhunter 2000 03 Headhunter 2000 (Empirion mix)"
        );
    }

    #[test]
    fn smart_year_default_append_empty() {
        // %Y is the original's "smart year": it expands to the append_year
        // template when a year is known. With the default empty append_year,
        // %Y renders nothing (matches the original's default dir naming).
        assert_eq!(
            track_stem("%a -%Y %l", &meta(), 1, ""),
            "Front 242 - Headhunter 2000"
        );
        // %y is still the direct year token
        assert_eq!(
            track_stem("%a -%y %l", &meta(), 1, ""),
            "Front 242 -1999 Headhunter 2000"
        );
    }

    #[test]
    fn smart_year_uses_append_template() {
        // %Y expands to the append_year template, which is itself processed
        // for placeholders
        assert_eq!(
            track_stem("%a -%Y %l", &meta(), 1, "(%y)"),
            "Front 242 -(1999) Headhunter 2000"
        );
        // with no year known, %Y renders empty regardless of append_year
        let m = TrackMeta {
            year: String::new(),
            ..meta()
        };
        assert_eq!(
            track_stem("%a -%Y %l", &m, 1, "(%y)"),
            "Front 242 - Headhunter 2000"
        );
    }

    #[test]
    fn escaped_percent() {
        assert_eq!(track_stem("100%% %a", &meta(), 1, ""), "100% Front 242");
    }

    #[test]
    fn unknown_token_passthrough() {
        assert_eq!(track_stem("%q %a", &meta(), 1, ""), "%q Front 242");
    }

    #[test]
    fn va_template_selected_by_flag() {
        // forced VA naming uses rename_fmt_va
        let rules = NamingRules {
            various: true,
            ..NamingRules::default()
        };
        assert_eq!(rules.file_template(&meta()), "%l - %n - %a - %t");
    }

    #[test]
    fn va_detected_from_album_artist() {
        // album artist "Various Artists" → VA template, even without the flag
        let m = TrackMeta {
            artist: "Various Artists".into(),
            ..meta()
        };
        let rules = NamingRules::default();
        assert_eq!(rules.file_template(&m), "%l - %n - %a - %t");
        // case-insensitive + trimmed
        let m2 = TrackMeta {
            artist: "  various artists ".into(),
            ..meta()
        };
        assert!(is_various_artist(&m2.artist));
        assert_eq!(rules.file_template(&m2), "%l - %n - %a - %t");
    }

    #[test]
    fn non_va_uses_rename_fmt() {
        let rules = NamingRules::default();
        assert_eq!(rules.file_template(&meta()), "%a - %l - %n - %t");
        assert!(!is_various_artist("Front 242"));
    }

    #[test]
    fn sanitize_replaces_unusable() {
        // default rules: the 9 unsafe chars each become "-"
        assert_eq!(
            sanitize("a/b\\c:d*e?f\"g<h>i|j", &NamingRules::default()),
            "a-b-c-d-e-f-g-h-i-j"
        );
    }

    #[test]
    fn sanitize_trims() {
        assert_eq!(sanitize("  spaced  ", &NamingRules::default()), "spaced");
    }

    #[test]
    fn sanitize_literal_replacement() {
        // spaces → underscores (the original's example 1)
        let rules = NamingRules {
            unusable: [" ".into()].to_vec(),
            replacement: ["_".into()].to_vec(),
            ..NamingRules::default()
        };
        assert_eq!(sanitize("my song title", &rules), "my_song_title");
    }

    #[test]
    fn sanitize_empty_replacement_deletes() {
        // an empty replacement deletes the character
        let rules = NamingRules {
            unusable: ["x".into()].to_vec(),
            replacement: ["".into()].to_vec(),
            ..NamingRules::default()
        };
        assert_eq!(sanitize("a x b", &rules), "a  b");
    }

    #[test]
    fn sanitize_stretches_short_replacement_list() {
        // a single replacement is stretched with its last entry for all
        let rules = NamingRules {
            unusable: ["a".into(), "b".into(), "c".into()].to_vec(),
            replacement: ["-".into()].to_vec(),
            ..NamingRules::default()
        };
        assert_eq!(sanitize("abc", &rules), "---");
    }

    #[test]
    fn sanitize_regex_entry() {
        // /regex/ entries are regex substitutions: runs of whitespace → one "-"
        let rules = NamingRules {
            unusable: ["/\\s+/".into()].to_vec(),
            replacement: ["-".into()].to_vec(),
            ..NamingRules::default()
        };
        assert_eq!(sanitize("a   b  c", &rules), "a-b-c");
    }

    #[test]
    fn sanitize_regex_backreference() {
        // Python-style \1 backreferences convert to the regex crate's $1
        let rules = NamingRules {
            unusable: ["/(\\w+)\\s+(\\w+)/".into()].to_vec(),
            replacement: ["\\2 \\1".into()].to_vec(),
            ..NamingRules::default()
        };
        assert_eq!(sanitize("John Smith", &rules), "Smith John");
    }

    #[test]
    fn sanitize_x_escape_in_unusable() {
        // \x20 (a space) as an unusable entry deletes spaces
        let rules = NamingRules {
            unusable: ["\\x20".into()].to_vec(),
            replacement: ["".into()].to_vec(),
            ..NamingRules::default()
        };
        assert_eq!(sanitize("a b c", &rules), "abc");
    }

    #[test]
    fn unescape_sequences() {
        assert_eq!(unescape("\\\\"), "\\");
        assert_eq!(unescape("\\r"), "\r");
        assert_eq!(unescape("\\n"), "\n");
        assert_eq!(unescape("\\t"), "\t");
        assert_eq!(unescape("\\xNN"), "xNN"); // no hex digits → literal x
        assert_eq!(unescape("\\x41"), "A");
        assert_eq!(unescape("\\\""), "\"");
        assert_eq!(unescape("\\'"), "'");
        assert_eq!(unescape("\\q"), "\\q"); // unknown escape kept
    }

    #[test]
    fn file_stem_applies_template_then_sanitize() {
        let m = TrackMeta {
            artist: "AC/DC".into(),
            album: "Rock: Best".into(),
            title: "Song?".into(),
            genre: String::new(),
            year: String::new(),
            ..Default::default()
        };
        // "/" and ":" become "-", "?" becomes "-", and the trailing dash a
        // replaced character leaves is trimmed by the structural safety net
        assert_eq!(
            file_stem("%a - %l - %n - %t", &m, 2, &NamingRules::default()),
            "AC-DC - Rock- Best - 02 - Song"
        );
    }

    #[test]
    fn file_stem_empty_falls_back() {
        // a metadata-only template with no metadata yields an empty stem →
        // fall back to track_%02d
        let m = TrackMeta::default();
        assert_eq!(
            file_stem("%a - %t", &m, 4, &NamingRules::default()),
            "track_04"
        );
    }

    #[test]
    fn dir_parts_default_template() {
        let parts = dir_parts("%a/%l", &meta(), 1, &NamingRules::default());
        assert_eq!(
            parts,
            vec!["Front 242".to_string(), "Headhunter 2000".to_string()]
        );
    }

    #[test]
    fn dir_parts_empty_template_is_flat() {
        assert!(dir_parts("", &meta(), 1, &NamingRules::default()).is_empty());
    }

    #[test]
    fn dir_parts_drops_empty_components() {
        // no metadata → all components empty → flat
        let m = TrackMeta::default();
        assert!(dir_parts("%a/%l", &m, 1, &NamingRules::default()).is_empty());
        // partial metadata: empty artist collapses, album kept
        let m2 = TrackMeta {
            artist: String::new(),
            album: "Greatest Hits".into(),
            ..meta()
        };
        assert_eq!(
            dir_parts("%a/%l", &m2, 1, &NamingRules::default()),
            vec!["Greatest Hits".to_string()]
        );
    }

    #[test]
    fn dir_parts_sanitizes_each_component() {
        let m = TrackMeta {
            artist: "AC/DC".into(), // "/" inside a component becomes "-"
            album: "Rock: Best".into(),
            ..meta()
        };
        assert_eq!(
            dir_parts("%a/%l", &m, 1, &NamingRules::default()),
            vec!["AC-DC".to_string(), "Rock- Best".to_string()]
        );
    }

    #[test]
    fn dir_parts_multi_level() {
        // a deeper template (e.g. year/artist/album) works too
        let parts = dir_parts("%y/%a/%l", &meta(), 1, &NamingRules::default());
        assert_eq!(
            parts,
            vec![
                "1999".to_string(),
                "Front 242".to_string(),
                "Headhunter 2000".to_string()
            ]
        );
    }

    #[test]
    fn dir_parts_auto_appends_year_when_template_lacks_pct_y() {
        // append_year set + a year known + template without %Y → the
        // (expanded) append_year is appended to the last directory level
        let rules = NamingRules {
            dir_template: "%a/%l".into(),
            append_year: "(%y)".into(),
            ..NamingRules::default()
        };
        let parts = dir_parts(&rules.dir_template, &meta(), 1, &rules);
        assert_eq!(
            parts,
            vec!["Front 242".to_string(), "Headhunter 2000(1999)".to_string()]
        );
    }

    #[test]
    fn dir_parts_no_auto_append_when_template_uses_pct_y() {
        // template already places the year via %Y → no auto-append
        let rules = NamingRules {
            dir_template: "%a/%Y %l".into(),
            append_year: "(%y)".into(),
            ..NamingRules::default()
        };
        let parts = dir_parts(&rules.dir_template, &meta(), 1, &rules);
        // %Y → "(1999)" inline in the album level; nothing appended (trimmed)
        assert_eq!(
            parts,
            vec![
                "Front 242".to_string(),
                "(1999) Headhunter 2000".to_string()
            ]
        );
    }

    #[test]
    fn dir_parts_no_auto_append_when_append_year_empty() {
        // default empty append_year → no auto-append (year only via %Y/%y)
        let parts = dir_parts("%a/%l", &meta(), 1, &NamingRules::default());
        assert_eq!(
            parts,
            vec!["Front 242".to_string(), "Headhunter 2000".to_string()]
        );
    }

    #[test]
    fn track_rel_path_combines_dir_and_stem() {
        let rel = track_rel_path(&NamingRules::default(), &meta(), 1, "flac");
        assert_eq!(
            rel,
            "Front 242/Headhunter 2000/Front 242 - Headhunter 2000 - 01 - Headhunter 2000 (Empirion mix).flac"
        );
    }

    #[test]
    fn track_rel_path_uses_va_template() {
        let rules = NamingRules {
            various: true,
            ..NamingRules::default()
        };
        let rel = track_rel_path(&rules, &meta(), 2, "flac");
        // VA template: %l - %n - %a - %t
        assert_eq!(
            rel,
            "Front 242/Headhunter 2000/Headhunter 2000 - 02 - Front 242 - Headhunter 2000 (Empirion mix).flac"
        );
    }

    #[test]
    fn track_rel_path_flat_when_no_dir() {
        let rules = NamingRules {
            dir_template: String::new(),
            rename_fmt: "%n - %t".into(),
            ..NamingRules::default()
        };
        let rel = track_rel_path(&rules, &meta(), 3, "wav");
        assert_eq!(rel, "03 - Headhunter 2000 (Empirion mix).wav");
    }

    #[test]
    fn track_rel_path_fallback_stem() {
        // no metadata + a metadata-only template → dir parts collapse and the
        // stem falls back to track_NN
        let m = TrackMeta::default();
        let rules = NamingRules {
            rename_fmt: "%a - %t".into(),
            ..NamingRules::default()
        };
        let rel = track_rel_path(&rules, &m, 2, "flac");
        assert_eq!(rel, "track_02.flac");
    }

    #[test]
    fn dir_parts_traversal_metadata_stays_inside() {
        // Metadata containing ".." or path separators must not escape the
        // workdir: every component is normalised into a safe single path
        // element (no traversal levels, no separators, no empties).
        let m = TrackMeta {
            artist: "Artist..Name".into(), // internal dots are fine
            album: "../Album".into(),      // a leading ".." must not leak
            ..Default::default()
        };
        let parts = dir_parts("%a/%l", &m, 1, &NamingRules::default());
        assert!(parts
            .iter()
            .all(|p| p != ".." && p != "." && !p.contains('/') && !p.is_empty()));
        // the leading ".." and the folded separator normalise to clean names
        assert_eq!(
            parts,
            vec!["Artist..Name".to_string(), "Album".to_string()]
        );
    }

    #[test]
    fn find_name_collision_detects_duplicate_paths() {
        // a title-only template makes identical titles collide
        let rules = NamingRules {
            rename_fmt: "%t".into(),
            dir_template: String::new(),
            ..NamingRules::default()
        };
        let same = || TrackMeta {
            title: "Same Title".into(),
            ..Default::default()
        };
        let tracks = vec![(1, same()), (2, same())];
        assert_eq!(
            find_name_collision(&rules, &tracks, "flac"),
            Some((1, 2, "Same Title.flac".to_string()))
        );
    }

    #[test]
    fn find_name_collision_none_when_distinct() {
        // distinct track numbers + titles map to distinct paths
        let rules = NamingRules::default();
        let tracks = vec![
            (
                1,
                TrackMeta {
                    title: "Song A".into(),
                    ..Default::default()
                },
            ),
            (
                2,
                TrackMeta {
                    title: "Song B".into(),
                    ..Default::default()
                },
            ),
        ];
        assert!(find_name_collision(&rules, &tracks, "flac").is_none());
    }
}
