//! Configuration: options, rc files, XDG paths.
//!
//! Precedence (as in the original): defaults < global rc < user rc < CLI.
//!
//! - **Options** are concrete typed fields; the CLI surface ([`Cli`]) uses
//!   `Option<T>` so that "not given" can be distinguished from "given with
//!   the default value" during the merge.
//! - **rc files** keep the original's simple `key: value` format with the
//!   original's internal (underscore) key names, so old rc files can be
//!   imported. Lists are whitespace/comma separated; Python-literal style
//!   (`[a, b]`, as the original wrote them) is also accepted on read.
//! - **XDG**: the user rc lives at `$XDG_CONFIG_HOME/jack/jack4rc`
//!   (default `~/.config/jack/jack4rc`); the global rc stays `/etc/jackrc`.
//!   On first run (no user rc yet) the first existing legacy file
//!   (`~/.jack4rc`, `~/.jack3rc`, `~/.jackrc`) is imported and written to
//!   the XDG location; legacy files are ignored afterwards.

use std::path::{Path, PathBuf};

use clap::{Parser, ValueEnum};
use thiserror::Error;

use crate::naming::NamingRules;

/// rc file version the port writes and expects (original: 31).
pub const RC_VERSION: u32 = 31;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("cannot access '{path}': {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
}

/// Metadata server choice.
#[derive(Clone, Debug, PartialEq, Eq, Default, ValueEnum, serde::Serialize, serde::Deserialize)]
pub enum MetadataServer {
    #[default]
    Musicbrainz,
    Gnudb,
    Freedb,
}

impl std::str::FromStr for MetadataServer {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "musicbrainz" => Ok(Self::Musicbrainz),
            "gnudb" => Ok(Self::Gnudb),
            "freedb" => Ok(Self::Freedb),
            other => Err(format!(
                "unknown metadata server '{other}' (musicbrainz, gnudb, freedb)"
            )),
        }
    }
}

/// Terminal backend choice.
#[derive(Clone, Debug, PartialEq, Eq, Default, ValueEnum)]
pub enum TerminalBackend {
    #[default]
    Auto,
    Curses,
    Dumb,
}

impl std::str::FromStr for TerminalBackend {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "curses" => Ok(Self::Curses),
            "dumb" => Ok(Self::Dumb),
            other => Err(format!(
                "unknown terminal backend '{other}' (auto, curses, dumb)"
            )),
        }
    }
}

/// Ripper backend choice: in-process library vs external program. The port
/// offers both ways and defaults to the library (in-process) backend.
#[derive(Clone, Debug, PartialEq, Eq, Default, ValueEnum)]
pub enum RipperMode {
    /// In-process extraction (library): image sources use the pure-Rust
    /// reader; device sources read the disc directly. No external binary.
    #[default]
    Lib,
    /// Shell out to the external ripper program (e.g. cdparanoia).
    Binary,
}

impl std::str::FromStr for RipperMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "lib" => Ok(Self::Lib),
            "binary" => Ok(Self::Binary),
            other => Err(format!("unknown ripper mode '{other}' (lib, binary)")),
        }
    }
}

/// Paranoia error correction while reading: full correction (the default —
/// accurate rips on scratched discs) vs disabled (no correction at all,
/// roughly 3x faster; meant for testing, since scratched discs then rip
/// imperfectly). Applies to the lib backend (paranoia modeset) and to the
/// binary ripper (cdparanoia `-Z`).
#[derive(Clone, Debug, PartialEq, Eq, Default, ValueEnum)]
pub enum ParanoiaMode {
    /// Full paranoia correction (read + verify + fixup).
    #[default]
    Full,
    /// No correction: the fast testing mode.
    Disable,
}

impl std::str::FromStr for ParanoiaMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "full" => Ok(Self::Full),
            "disable" | "none" => Ok(Self::Disable),
            other => Err(format!("unknown paranoia mode '{other}' (full, disable)")),
        }
    }
}

/// TOC generation effort: how much metadata to read from the drive when
/// querying a real device. Levels are **cumulative** — each includes the ones
/// below it (`Toc` ⊂ `CatalogIsrc` ⊂ `CdText` ⊂ `Pregaps`) — so the variant
/// order doubles as the effort ranking (compare with `>=`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Default, ValueEnum)]
pub enum TocEffort {
    /// MMC READ TOC only: track starts + control-nibble flags.
    Toc,
    /// + CATALOG (MCN) and per-track ISRC (Q-subchannel scan + READ SUB-CHANNEL).
    #[default]
    CatalogIsrc,
    /// + CD-TEXT (READ TOC format 5: TITLE/PERFORMER/GENRE/…).
    CdText,
    /// + inter-track pregaps (backward Q-subchannel INDEX-00 scan).
    Pregaps,
}

impl TocEffort {
    /// Canonical CLI/rc spelling of this level.
    pub fn as_str(&self) -> &'static str {
        match self {
            TocEffort::Toc => "toc",
            TocEffort::CatalogIsrc => "catalog-isrc",
            TocEffort::CdText => "cd-text",
            TocEffort::Pregaps => "pregaps",
        }
    }
}

impl std::str::FromStr for TocEffort {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        // accept kebab- or snake-case, case-insensitively
        match s.to_ascii_lowercase().replace(['-', '_'], "").as_str() {
            "toc" => Ok(Self::Toc),
            "catalogisrc" => Ok(Self::CatalogIsrc),
            "cdtext" => Ok(Self::CdText),
            "pregaps" | "pregap" => Ok(Self::Pregaps),
            other => Err(format!(
                "unknown TOC effort '{other}' (toc, catalog-isrc, cd-text, pregaps)"
            )),
        }
    }
}

/// Raw CLI surface. All option fields are `Option<T>`: `None` means "not
/// given on the command line", so rc files and defaults can fill them.
#[derive(Parser, Clone, Debug)]
#[command(
    name = "jack-rs",
    bin_name = "jack-rs",
    about = "Extract audio from a CD and encode it using 3rd-party software"
)]
pub struct Cli {
    // -- ripping & encoding --
    /// Which program to use for extracting the audio data [default: cdparanoia]
    #[arg(long)]
    pub ripper: Option<String>,

    /// Which device to use for ripping [default: /dev/cdrom]
    #[arg(long)]
    pub device: Option<String>,

    /// Ripper backend: lib (in-process, default) or binary (external program)
    #[arg(long, value_enum)]
    pub ripper_mode: Option<RipperMode>,

    /// Paranoia correction: full (default) or disable (fast testing mode —
    /// imperfect rips on scratched discs)
    #[arg(long, value_enum)]
    pub paranoia: Option<ParanoiaMode>,

    /// TOC generation effort — how much metadata to read from the drive in
    /// device mode (cumulative: toc < catalog-isrc < cd-text < pregaps)
    /// [default: catalog-isrc]
    #[arg(long, value_enum)]
    pub toc_effort: Option<TocEffort>,

    /// Which encoder to use [default: oggenc]
    #[arg(short = 'E', long)]
    pub encoder_name: Option<String>,

    /// Generate variable bitrate files; --vbr=false for constant [default: true]
    #[arg(short = 'v', long, num_args = 0..=1, default_missing_value = "true")]
    pub vbr: Option<bool>,

    /// VBR encoding quality, -1 lowest to 10 highest [default: 6]
    #[arg(long, value_parser = clap::value_parser!(i32).range(-1..=10))]
    pub quality: Option<i32>,

    /// Target bitrate in kbit/s for CBR [default: 160]
    #[arg(short = 'b', long)]
    pub bitrate: Option<u32>,

    /// How many files to encode in parallel [default: 1]
    #[arg(short = 'e', long)]
    pub encoders: Option<u32>,

    /// How many tracks to rip in parallel [default: 1]
    #[arg(long)]
    pub rippers: Option<u32>,

    /// How many WAVs to read in advance [default: 99]
    #[arg(short = 'a', long)]
    pub read_ahead: Option<u32>,

    /// Nice level of the encoders [default: 12]
    #[arg(short = 'n', long)]
    pub nice: Option<i32>,

    /// Only start new encoders if load is below this [default: 10.0]
    #[arg(long)]
    pub max_load: Option<f64>,

    /// Do not delete WAVs after encoding them [default: false]
    #[arg(short = 'k', long, num_args = 0..=1, default_missing_value = "true")]
    pub keep_wavs: Option<bool>,

    /// Only produce WAVs (implies keep-wavs) [default: false]
    #[arg(short = 'O', long, num_args = 0..=1, default_missing_value = "true")]
    pub only_dae: Option<bool>,

    /// On-the-fly encoding (experimental) [default: false]
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub otf: Option<bool>,

    /// Create a subdirectory for the files [default: true]
    #[arg(short = 'D', long, num_args = 0..=1, default_missing_value = "true")]
    pub create_dirs: Option<bool>,

    /// Put per-disc artifacts (progress, toc, metadata, album art) alongside
    /// the tracks in the album dir, as the original does [default: true]
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub artifacts_with_tracks: Option<bool>,

    // -- naming & tagging --
    /// Naming template for track files; placeholders %a artist, %l album,
    /// %n track number, %t title, %y year, %Y smart year (see append_year),
    /// %g genre [default: %a - %l - %n - %t]
    #[arg(long)]
    pub rename_fmt: Option<String>,

    /// Directory template for subdirectories (same placeholders as the naming
    /// template, `/` separates levels); empty keeps files flat in the workdir
    /// [default: %a/%l]
    #[arg(long)]
    pub dir_template: Option<String>,

    /// String appended to the directory name for the year; %Y in a template
    /// expands to this when a year is known (and if set without %Y it is
    /// auto-appended to the last directory level) [default: ""]
    #[arg(long)]
    pub append_year: Option<String>,

    /// Naming template for Various Artists compilations
    /// [default: %l - %n - %a - %t]
    #[arg(long)]
    pub rename_fmt_va: Option<String>,

    /// Assume the CD has various artists (name files with rename_fmt_va)
    /// [default: false]
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub various: Option<bool>,

    /// Characters/patterns unusable in file names; an entry of the form
    /// /regex/ is treated as a regular expression. Paired positionally with
    /// replacement_chars
    #[arg(long)]
    pub unusable_chars: Option<Vec<String>>,

    /// Replacements for unusable_chars, positionally paired; a shorter list is
    /// stretched with its last entry
    #[arg(long)]
    pub replacement_chars: Option<Vec<String>>,

    /// Write metadata tags to encoded files [default: true]
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub set_tag: Option<bool>,

    /// Fetch cover art (Cover Art Archive, then iTunes) [default: true]
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub fetch_albumart: Option<bool>,

    /// Embed cover art into encoded files [default: true]
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub embed_albumart: Option<bool>,

    /// Discogs personal access token (enables the Discogs cover-art fallback;
    /// Discogs requires authentication). Empty disables it [default: ""]
    #[arg(long)]
    pub discogs_token: Option<String>,

    // -- workdir & tracks --
    /// Where to create directories and put the files [default: .]
    #[arg(short = 'w', long)]
    pub workdir: Option<PathBuf>,

    /// Scan this many directory levels deep when searching [default: 2]
    #[arg(long)]
    pub scan_dirs: Option<u32>,

    /// Directories to search for existing workdirs [default: .]
    #[arg(long, num_args = 1..)]
    pub search: Option<Vec<String>>,

    /// Which tracks to process, e.g. "1, 3, 5-9, 12-"
    #[arg(short = 't', long)]
    pub tracks: Option<String>,

    /// Read another toc file which may point to an image file
    #[arg(short = 'f', long)]
    pub from_tocfile: Option<PathBuf>,

    /// Read audio from an image file; optional explicit image path.
    /// Without a path, the image is taken from the toc's FILE statements.
    #[arg(short = 'F', long, num_args = 0..=1, default_missing_value = "")]
    pub from_image: Option<String>,

    // -- metadata --
    /// Which metadata server to use [default: musicbrainz]
    #[arg(long, value_enum)]
    pub server: Option<MetadataServer>,

    /// Never ask questions; only use metadata from a single exact match [default: false]
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub non_interactive: Option<bool>,

    /// Forget cached metadata for the initial query: re-query the server
    /// instead of using the cache. Governs only the first query of the
    /// process; not written to the rc file by `--save`. [default: false]
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub refresh_metadata: Option<bool>,

    // -- user interfaces --
    /// Which terminal backend to use [default: auto]
    #[arg(long, value_enum)]
    pub terminal: Option<TerminalBackend>,

    /// Serve the web UI at [ip:]port, e.g. localhost:2424
    #[arg(long)]
    pub serve: Option<String>,

    /// With --serve, start the first rip immediately instead of booting idle:
    /// read the drive's TOC and begin ripping without waiting for a Start.
    /// Transient (serve-mode behavior): not written to the rc by `--save`
    /// [default: false]
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub start_now: Option<bool>,

    /// Serve mode: when a disc closes in the drive's tray (and at startup
    /// with a disc seated), run the `+` flow automatically — add a tab for
    /// the disc (dedup: an already-open tab is just selected).
    /// [default: false]
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub auto_read: Option<bool>,

    // -- misc --
    /// Print the full version / build-info banner and exit
    #[arg(short = 'V', long)]
    pub version: bool,

    /// Suppress the startup build banner and the informational announcements
    /// (workdir/output/cache/db) for clean scripted output [default: false].
    /// Transient: not written to the rc by `--save`.
    #[arg(short = 'q', long)]
    pub quiet: bool,

    /// Show debug information [default: false]
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub debug: Option<bool>,

    /// Don't ask, just do (skip confirmations) [default: false]
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub force: Option<bool>,

    /// Overwrite existing files [default: false]
    #[arg(short = 'o', long, num_args = 0..=1, default_missing_value = "true")]
    pub overwrite: Option<bool>,

    // -- config verbs --
    /// Set a config option: --set VAR VAL (repeatable)
    #[arg(long, value_names = ["VAR", "VAL"], number_of_values = 2)]
    pub set: Vec<String>,

    /// Show the value of a config option (repeatable, then exit)
    #[arg(long)]
    pub get: Vec<String>,

    /// Save the current options to the user rc file and exit
    #[arg(long)]
    pub save: bool,
}

/// One `key: value` line of an rc file; `value: None` means a bare key
/// (bool option set to true).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RcEntry {
    pub key: String,
    pub value: Option<String>,
}

impl RcEntry {
    pub fn new(key: impl Into<String>, value: Option<String>) -> Self {
        Self {
            key: key.into(),
            value,
        }
    }
}

/// A parsed rc file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RcFile {
    /// Version from the `#jackrc-version: N` comment, if present.
    pub version: Option<u32>,
    pub entries: Vec<RcEntry>,
    pub warnings: Vec<String>,
}

/// Parse rc-file text (original `option: value  # comment` format).
pub fn parse_rc(text: &str) -> RcFile {
    let mut file = RcFile::default();
    let mut first = true;
    for (lineno, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('#') {
            let comment = line[1..].trim();
            if first {
                if let Some(rest) = comment.strip_prefix("jackrc-version:") {
                    match rest.trim().parse::<u32>() {
                        Ok(v) => file.version = Some(v),
                        Err(_) => file.warnings.push(format!(
                            "line {}: jackrc-version is not a number",
                            lineno + 1
                        )),
                    }
                }
            }
            continue;
        }
        first = false;
        let (key, value) = match line.split_once(':') {
            Some((k, v)) => (k.trim(), Some(v.trim())),
            None => (line, None),
        };
        if key.is_empty() {
            file.warnings
                .push(format!("line {}: empty option name", lineno + 1));
            continue;
        }
        // strip an inline comment (quote-aware) and surrounding quotes
        let value = value.map(strip_comment).map(unquote);
        file.entries.push(RcEntry::new(key.to_string(), value));
    }
    if let Some(v) = file.version {
        if v != RC_VERSION {
            file.warnings.push(format!(
                "rc file is of unknown version {v} (expected {RC_VERSION})"
            ));
        }
    }
    file
}

/// Strip a trailing `# comment` from a value, respecting single and double
/// quotes — so a `#` inside a quoted entry (e.g. a regex character class like
/// `'/#[0-9]+/'` in `unusable_chars`) survives verbatim instead of being
/// mistaken for a comment.
fn strip_comment(value: &str) -> String {
    let mut in_dquote = false;
    let mut in_squote = false;
    let mut chars = value.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            // a quote toggles its own state only when the other is not open,
            // so mixed/adjacent quotes (`"it's"`, `'#a"b#'`) nest correctly
            '"' if !in_squote => in_dquote = !in_dquote,
            '\'' if !in_dquote => in_squote = !in_squote,
            '#' if !in_dquote && !in_squote => return value[..i].trim().to_string(),
            _ => {}
        }
    }
    value.trim().to_string()
}

/// Remove one layer of matching surrounding quotes.
fn unquote(value: String) -> String {
    let v = value.trim();
    if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
        v[1..v.len() - 1].to_string()
    } else {
        v.to_string()
    }
}

/// Parse a list value into items. Accepts Python-literal style: an optional
/// `[...]` wrapper, comma/whitespace-separated bare items, and quoted items
/// (`'...'` / `"..."`, optionally preceded by a literal prefix such as `u`,
/// `r`, `b`, `f`) whose contents are kept verbatim — including spaces,
/// commas, and empty entries (an empty entry is meaningful, e.g. a
/// replacement that deletes a character). Backslash escapes inside quotes
/// are preserved for the consumer to interpret (see `naming::unescape`).
pub fn parse_list(value: &str) -> Vec<String> {
    let v = value.trim();
    let v = v
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(v);
    let mut items: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut started = false; // item has content (a quoted empty counts)
    let mut quote: Option<char> = None;
    let mut chars = v.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            // inside a quoted section: keep contents verbatim; a backslash
            // escapes the next char (both kept, for later interpretation)
            Some(q) => {
                if c == '\\' {
                    cur.push('\\');
                    if let Some(n) = chars.next() {
                        cur.push(n);
                    }
                } else if c == q {
                    quote = None;
                } else {
                    cur.push(c);
                }
            }
            // bare: accumulate until a separator; a quote char opens a quoted
            // section (an optional literal prefix may precede it)
            None => match c {
                '\'' | '"' => {
                    quote = Some(c);
                    started = true;
                }
                'u' | 'r' | 'b' | 'f' if !started => {
                    // possible Python literal prefix (u'\xb4', r"/\."): the
                    // prefix is dropped when a quote follows
                    let mut prefix = String::new();
                    prefix.push(c);
                    while prefix.len() < 3
                        && matches!(chars.peek(), Some('u') | Some('r') | Some('b') | Some('f'))
                    {
                        prefix.push(chars.next().unwrap());
                    }
                    if matches!(chars.peek(), Some('\'') | Some('"')) {
                        started = true; // the quote that follows opens the section
                    } else {
                        cur.push_str(&prefix);
                        started = true;
                    }
                }
                ',' | ' ' | '\t' | '\n' | '\r' => {
                    if started {
                        items.push(std::mem::take(&mut cur));
                        started = false;
                    }
                }
                _ => {
                    cur.push(c);
                    started = true;
                }
            },
        }
    }
    if started {
        items.push(cur);
    }
    items
}

/// Format a list of strings as a Python-literal rc value (`['a', 'b']`), so
/// [`parse_list`] reads it back unchanged (entries may contain spaces, commas,
/// backslash escapes, or quotes). Each entry is quoted with `'...'`, unless it
/// contains a single quote and no double quote — then `"..."` is used so the
/// entry needs no escaping; the chosen delimiter inside the entry is escaped
/// with a backslash.
fn format_list(items: &[String]) -> String {
    let quoted: Vec<String> = items
        .iter()
        .map(|item| {
            let delim = if item.contains('\'') && !item.contains('"') {
                '"'
            } else {
                '\''
            };
            let mut q = String::new();
            q.push(delim);
            for ch in item.chars() {
                if ch == delim {
                    q.push('\\');
                }
                q.push(ch);
            }
            q.push(delim);
            q
        })
        .collect();
    format!("[{}]", quoted.join(", "))
}

/// Require a value for an option that needs one.
fn need_value<'a>(key: &str, value: Option<&'a str>) -> Result<&'a str, String> {
    value.ok_or_else(|| format!("option '{key}' needs a value"))
}

/// Parse a boolean rc value; a missing value means true (bare key).
fn need_bool(key: &str, value: Option<&str>) -> Result<bool, String> {
    match value.map(|s| s.to_ascii_lowercase()).as_deref() {
        None | Some("true") | Some("yes") | Some("1") | Some("on") => Ok(true),
        Some("false") | Some("no") | Some("0") | Some("off") => Ok(false),
        Some(other) => Err(format!(
            "invalid value '{other}' for option '{key}' (expected a boolean)"
        )),
    }
}

/// Resolved settings: every option has a concrete value.
#[derive(Clone, Debug, PartialEq)]
pub struct Options {
    // ripping & encoding
    pub ripper: String,
    pub device: String,
    /// Ripper backend: lib (in-process) or binary (external program).
    pub ripper_mode: RipperMode,
    /// Paranoia correction level (full = default; disable = fast testing).
    pub paranoia: ParanoiaMode,
    /// TOC generation effort (cumulative): how much metadata to read from the
    /// drive in device mode (toc < catalog-isrc < cd-text < pregaps).
    pub toc_effort: TocEffort,
    pub encoder_name: String,
    /// Encoder targets to produce (the web targets checklist); multi-encode:
    /// each listed encoder is run. Empty = the single `encoder_name`.
    pub targets: Vec<String>,
    pub vbr: bool,
    pub quality: i32,
    pub bitrate: u32,
    pub encoders: u32,
    pub rippers: u32,
    pub read_ahead: u32,
    pub nice: i32,
    pub max_load: f64,
    pub keep_wavs: bool,
    pub only_dae: bool,
    pub otf: bool,
    pub create_dirs: bool,
    /// Put per-disc artifacts (progress, toc, metadata, album art) alongside
    /// the tracks in the album dir (the original's layout); `false` keeps the
    /// artifacts at the workdir root with metadata/art cached only.
    pub artifacts_with_tracks: bool,
    // naming & tagging
    /// Naming template for track files (placeholders %a/%l/%n/%t/%y/%g).
    pub rename_fmt: String,
    /// Directory template for subdirectories (`/` separates levels); empty
    /// keeps files flat in the workdir.
    pub dir_template: String,
    /// String appended to the directory name for the year; `%Y` in any
    /// template expands to this when a year is known (empty otherwise), and
    /// if set it is auto-appended to the last directory level when a template
    /// does not already use `%Y`. Empty by default.
    pub append_year: String,
    /// Naming template for Various Artists compilations.
    pub rename_fmt_va: String,
    /// Force Various-Artists naming regardless of the album artist.
    pub various: bool,
    /// Characters/patterns unusable in file names (`/regex/` entries are
    /// regexes); paired positionally with `replacement_chars`.
    pub unusable_chars: Vec<String>,
    /// Replacements for `unusable_chars` (stretched with the last entry if
    /// shorter).
    pub replacement_chars: Vec<String>,
    pub set_tag: bool,
    pub fetch_albumart: bool,
    pub embed_albumart: bool,
    /// Discogs personal access token for the Discogs cover-art fallback
    /// (empty disables it; Discogs requires authentication).
    pub discogs_token: String,
    // workdir & tracks
    pub workdir: PathBuf,
    pub scan_dirs: u32,
    pub search: Vec<String>,
    pub tracks: Option<String>,
    pub from_tocfile: Option<PathBuf>,
    /// `None` = rip from device, `Some(None)` = read from image (inferred),
    /// `Some(Some(path))` = read from the given image.
    pub from_image: Option<Option<PathBuf>>,
    // metadata
    pub server: MetadataServer,
    pub non_interactive: bool,
    /// Startup-only: bypass the metadata cache for the initial query (force a
    /// fresh server query). Not persisted to rc by `--save`; it governs only
    /// the first query of the process.
    pub refresh_metadata: bool,
    // user interfaces
    pub terminal: TerminalBackend,
    pub serve: Option<String>,
    /// Serve-mode behavior: with `--serve`, start the first rip immediately
    /// (read the drive's TOC and begin) instead of booting idle. Transient —
    /// not persisted to rc by `--save`.
    pub start_now: bool,
    /// Serve-mode behavior: a disc closing in the tray (and a boot with a
    /// disc seated) runs the `+` flow automatically (add a tab, dedup by
    /// disc id). Persisted to rc.
    pub auto_read: bool,
    // misc
    pub debug: bool,
    pub force: bool,
    pub overwrite: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            ripper: "cdparanoia".to_string(),
            device: "/dev/cdrom".to_string(),
            ripper_mode: RipperMode::Lib,
            paranoia: ParanoiaMode::Full,
            toc_effort: TocEffort::CatalogIsrc,
            encoder_name: "oggenc".to_string(),
            targets: vec![],
            vbr: true,
            quality: 6,
            bitrate: 160,
            encoders: 1,
            rippers: 1,
            read_ahead: 99,
            nice: 12,
            max_load: 10.0,
            keep_wavs: false,
            only_dae: false,
            otf: false,
            create_dirs: true,
            artifacts_with_tracks: true,
            rename_fmt: "%a - %l - %n - %t".to_string(),
            dir_template: "%a/%l".to_string(),
            append_year: String::new(),
            rename_fmt_va: "%l - %n - %a - %t".to_string(),
            various: false,
            // preserve the port's current sanitization as the default: the 9
            // filesystem-unsafe chars each become "-", plus trim. The
            // backslash is stored in rc-escaped form (`\\`) so it survives a
            // format_list → parse_list round-trip (a lone `\` would eat the
            // closing quote).
            unusable_chars: ["/", "\\\\", ":", "*", "?", "\"", "<", ">", "|"]
                .map(String::from)
                .to_vec(),
            replacement_chars: ["-"].map(String::from).to_vec(),
            set_tag: true,
            fetch_albumart: true,
            embed_albumart: true,
            discogs_token: String::new(),
            workdir: ".".into(),
            scan_dirs: 2,
            search: vec![".".to_string()],
            tracks: None,
            from_tocfile: None,
            from_image: None,
            server: MetadataServer::default(),
            non_interactive: false,
            refresh_metadata: false,
            terminal: TerminalBackend::default(),
            serve: None,
            start_now: false,
            auto_read: false,
            debug: false,
            force: false,
            overwrite: false,
        }
    }
}

impl Options {
    /// Merge layers in precedence order: defaults (already in `self`),
    /// then global rc, then user rc, then CLI (including `--set` pairs).
    /// Bad values produce warnings instead of hard errors.
    pub fn from_parts(
        cli: &Cli,
        global_rc: &[RcEntry],
        user_rc: &[RcEntry],
    ) -> (Self, Vec<String>) {
        let mut opts = Self::default();
        let mut warnings = Vec::new();
        for entry in global_rc.iter().chain(user_rc) {
            if let Err(w) = opts.apply_rc(entry) {
                warnings.push(w);
            }
        }
        opts.apply_cli(cli, &mut warnings);
        (opts, warnings)
    }

    /// Build the naming configuration ([`NamingRules`]) from the naming
    /// options, so the pipeline can name files without reaching into every
    /// field. The directory template is shared; the file template is chosen
    /// per track (VA vs regular) by [`NamingRules::file_template`].
    pub fn naming_rules(&self) -> NamingRules {
        NamingRules {
            dir_template: self.dir_template.clone(),
            append_year: self.append_year.clone(),
            rename_fmt: self.rename_fmt.clone(),
            rename_fmt_va: self.rename_fmt_va.clone(),
            various: self.various,
            unusable: self.unusable_chars.clone(),
            replacement: self.replacement_chars.clone(),
        }
    }

    /// Apply one rc entry (bare key = bool true). Returns `Err(warning)`
    /// for unknown keys or bad values; the caller decides how to react.
    pub fn apply_rc(&mut self, entry: &RcEntry) -> Result<(), String> {
        let key = entry.key.as_str();
        let value = entry.value.as_deref();

        match key {
            "ripper" => self.ripper = need_value(key, value)?.to_string(),
            "device" => {
                let d = need_value(key, value)?;
                validate_device(d).map_err(|e| format!("option '{key}': {e}"))?;
                self.device = d.to_string();
            }
            "ripper_mode" => {
                self.ripper_mode = need_value(key, value)?
                    .parse()
                    .map_err(|e| format!("option '{key}': {e}"))?
            }
            "paranoia" => {
                self.paranoia = need_value(key, value)?
                    .parse()
                    .map_err(|e| format!("option '{key}': {e}"))?
            }
            "toc_effort" => {
                self.toc_effort = need_value(key, value)?
                    .parse()
                    .map_err(|e| format!("option '{key}': {e}"))?
            }
            // `encoder` is the original's key for the encoder name
            "encoder_name" | "encoder" => self.encoder_name = need_value(key, value)?.to_string(),
            "targets" => {
                self.targets = need_value(key, value)?
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
            "vbr" => self.vbr = need_bool(key, value)?,
            // `vbr_quality` is the original's key for the VBR quality; the
            // original allowed a float (e.g. 6.5), so parse a number and
            // round to the port's integer scale
            "quality" | "vbr_quality" => {
                let q = need_value(key, value)?
                    .parse::<f64>()
                    .map_err(|_| format!("option '{key}' needs a number (-1..=10)"))?
                    .round() as i32;
                if !(-1..=10).contains(&q) {
                    return Err(format!("quality {q} out of range (-1..=10)"));
                }
                self.quality = q;
            }
            "bitrate" => {
                self.bitrate = need_value(key, value)?
                    .parse()
                    .map_err(|_| format!("option '{key}' needs an integer (kbit/s)"))?
            }
            "encoders" => {
                self.encoders = need_value(key, value)?
                    .parse()
                    .map_err(|_| format!("option '{key}' needs an integer"))?
            }
            "rippers" => {
                self.rippers = need_value(key, value)?
                    .parse()
                    .map_err(|_| format!("option '{key}' needs an integer"))?
            }
            "read_ahead" => {
                self.read_ahead = need_value(key, value)?
                    .parse()
                    .map_err(|_| format!("option '{key}' needs an integer"))?
            }
            "nice" => {
                self.nice = need_value(key, value)?
                    .parse()
                    .map_err(|_| format!("option '{key}' needs an integer"))?
            }
            "max_load" => {
                self.max_load = need_value(key, value)?
                    .parse()
                    .map_err(|_| format!("option '{key}' needs a number"))?
            }
            "keep_wavs" => self.keep_wavs = need_bool(key, value)?,
            "only_dae" => self.only_dae = need_bool(key, value)?,
            "otf" => self.otf = need_bool(key, value)?,
            "create_dirs" => self.create_dirs = need_bool(key, value)?,
            "artifacts_with_tracks" => self.artifacts_with_tracks = need_bool(key, value)?,
            "rename_fmt" => self.rename_fmt = need_value(key, value)?.to_string(),
            "dir_template" => self.dir_template = need_value(key, value)?.to_string(),
            "append_year" => self.append_year = need_value(key, value)?.to_string(),
            "rename_fmt_va" => self.rename_fmt_va = need_value(key, value)?.to_string(),
            "various" => self.various = need_bool(key, value)?,
            "unusable_chars" => self.unusable_chars = parse_list(need_value(key, value)?),
            "replacement_chars" => self.replacement_chars = parse_list(need_value(key, value)?),
            "set_tag" => self.set_tag = need_bool(key, value)?,
            "fetch_albumart" => self.fetch_albumart = need_bool(key, value)?,
            "embed_albumart" => self.embed_albumart = need_bool(key, value)?,
            // `discogs_albumart_token` is the original's key for the token
            "discogs_token" | "discogs_albumart_token" => {
                self.discogs_token = need_value(key, value)?.to_string()
            }
            "workdir" => self.workdir = PathBuf::from(need_value(key, value)?),
            "scan_dirs" => {
                self.scan_dirs = need_value(key, value)?
                    .parse()
                    .map_err(|_| format!("option '{key}' needs an integer"))?
            }
            "search" => self.search = parse_list(need_value(key, value)?),
            "tracks" => self.tracks = Some(need_value(key, value)?.to_string()),
            "from_tocfile" => self.from_tocfile = Some(PathBuf::from(need_value(key, value)?)),
            "from_image" => {
                self.from_image = Some(match value {
                    None | Some("true") | Some("") => None,
                    Some(p) => Some(PathBuf::from(p)),
                })
            }
            "server" => {
                self.server = need_value(key, value)?
                    .parse()
                    .map_err(|e| format!("option '{key}': {e}"))?
            }
            "non_interactive" => self.non_interactive = need_bool(key, value)?,
            "refresh_metadata" => self.refresh_metadata = need_bool(key, value)?,
            "terminal" => {
                self.terminal = need_value(key, value)?
                    .parse()
                    .map_err(|e| format!("option '{key}': {e}"))?
            }
            "serve" => self.serve = Some(need_value(key, value)?.to_string()),
            "start_now" => self.start_now = need_bool(key, value)?,
            "auto_read" => self.auto_read = need_bool(key, value)?,
            "debug" => self.debug = need_bool(key, value)?,
            "force" => self.force = need_bool(key, value)?,
            "overwrite" => self.overwrite = need_bool(key, value)?,
            other => {
                return Err(format!("unknown config option '{other}'"));
            }
        }
        Ok(())
    }

    /// Apply the CLI surface on top (only fields that were given).
    fn apply_cli(&mut self, cli: &Cli, warnings: &mut Vec<String>) {
        if let Some(v) = &cli.ripper {
            self.ripper.clone_from(v);
        }
        if let Some(v) = &cli.device {
            self.device.clone_from(v);
        }
        if let Some(v) = &cli.ripper_mode {
            self.ripper_mode = v.clone();
        }
        if let Some(v) = &cli.paranoia {
            self.paranoia = v.clone();
        }
        if let Some(v) = &cli.toc_effort {
            self.toc_effort = v.clone();
        }
        if let Some(v) = &cli.encoder_name {
            self.encoder_name.clone_from(v);
        }
        if let Some(v) = cli.vbr {
            self.vbr = v;
        }
        if let Some(v) = cli.quality {
            self.quality = v;
        }
        if let Some(v) = cli.bitrate {
            self.bitrate = v;
        }
        if let Some(v) = cli.encoders {
            self.encoders = v;
        }
        if let Some(v) = cli.rippers {
            self.rippers = v;
        }
        if let Some(v) = cli.read_ahead {
            self.read_ahead = v;
        }
        if let Some(v) = cli.nice {
            self.nice = v;
        }
        if let Some(v) = cli.max_load {
            self.max_load = v;
        }
        if let Some(v) = cli.keep_wavs {
            self.keep_wavs = v;
        }
        if let Some(v) = cli.only_dae {
            self.only_dae = v;
        }
        if let Some(v) = cli.otf {
            self.otf = v;
        }
        if let Some(v) = cli.create_dirs {
            self.create_dirs = v;
        }
        if let Some(v) = cli.artifacts_with_tracks {
            self.artifacts_with_tracks = v;
        }
        if let Some(v) = &cli.rename_fmt {
            self.rename_fmt = v.clone();
        }
        if let Some(v) = &cli.dir_template {
            self.dir_template = v.clone();
        }
        if let Some(v) = &cli.append_year {
            self.append_year = v.clone();
        }
        if let Some(v) = &cli.rename_fmt_va {
            self.rename_fmt_va = v.clone();
        }
        if let Some(v) = cli.various {
            self.various = v;
        }
        if let Some(v) = &cli.unusable_chars {
            self.unusable_chars = v.clone();
        }
        if let Some(v) = &cli.replacement_chars {
            self.replacement_chars = v.clone();
        }
        if let Some(v) = cli.set_tag {
            self.set_tag = v;
        }
        if let Some(v) = cli.fetch_albumart {
            self.fetch_albumart = v;
        }
        if let Some(v) = cli.embed_albumart {
            self.embed_albumart = v;
        }
        if let Some(v) = &cli.discogs_token {
            self.discogs_token = v.clone();
        }
        if let Some(v) = &cli.workdir {
            self.workdir.clone_from(v);
        }
        if let Some(v) = cli.scan_dirs {
            self.scan_dirs = v;
        }
        if let Some(v) = &cli.search {
            self.search.clone_from(v);
        }
        if cli.tracks.is_some() {
            self.tracks = cli.tracks.clone();
        }
        if cli.from_tocfile.is_some() {
            self.from_tocfile = cli.from_tocfile.clone();
        }
        if let Some(v) = &cli.from_image {
            self.from_image = Some(if v.is_empty() {
                None
            } else {
                Some(PathBuf::from(v))
            });
        }
        if let Some(v) = &cli.server {
            self.server = v.clone();
        }
        if let Some(v) = cli.non_interactive {
            self.non_interactive = v;
        }
        if let Some(v) = cli.refresh_metadata {
            self.refresh_metadata = v;
        }
        if let Some(v) = &cli.terminal {
            self.terminal = v.clone();
        }
        if cli.serve.is_some() {
            self.serve = cli.serve.clone();
        }
        if let Some(v) = cli.start_now {
            self.start_now = v;
        }
        if let Some(v) = cli.auto_read {
            self.auto_read = v;
        }
        if let Some(v) = cli.debug {
            self.debug = v;
        }
        if let Some(v) = cli.force {
            self.force = v;
        }
        if let Some(v) = cli.overwrite {
            self.overwrite = v;
        }
        // --set pairs apply last (they are explicit user intent)
        for pair in cli.set.chunks(2) {
            match pair {
                [key, value] => {
                    if let Err(w) = self.apply_rc(&RcEntry::new(
                        (*key).to_string(),
                        Some((*value).to_string()),
                    )) {
                        warnings.push(format!("--set {key} {value}: {w}"));
                    }
                }
                _ => warnings.push("--set expects VAR VAL pairs".to_string()),
            }
        }
    }

    /// All options as rc entries (for `--save`); options whose value is
    /// "unset" (`None`) are omitted.
    pub fn rc_entries(&self) -> Vec<RcEntry> {
        let mut entries = Vec::new();
        let mut add = |key: &str, value: String| entries.push(RcEntry::new(key, Some(value)));
        add("ripper", self.ripper.clone());
        add("device", self.device.clone());
        add(
            "ripper_mode",
            format!("{:?}", self.ripper_mode).to_lowercase(),
        );
        add("paranoia", format!("{:?}", self.paranoia).to_lowercase());
        add("toc_effort", self.toc_effort.as_str().to_string());
        add("encoder_name", self.encoder_name.clone());
        add("targets", self.targets.join(","));
        add("vbr", self.vbr.to_string());
        add("quality", self.quality.to_string());
        add("bitrate", self.bitrate.to_string());
        add("encoders", self.encoders.to_string());
        add("rippers", self.rippers.to_string());
        add("read_ahead", self.read_ahead.to_string());
        add("nice", self.nice.to_string());
        add("max_load", self.max_load.to_string());
        add("keep_wavs", self.keep_wavs.to_string());
        add("only_dae", self.only_dae.to_string());
        add("otf", self.otf.to_string());
        add("create_dirs", self.create_dirs.to_string());
        add(
            "artifacts_with_tracks",
            self.artifacts_with_tracks.to_string(),
        );
        add("rename_fmt", self.rename_fmt.clone());
        add("dir_template", self.dir_template.clone());
        add("append_year", self.append_year.clone());
        add("rename_fmt_va", self.rename_fmt_va.clone());
        add("various", self.various.to_string());
        add("unusable_chars", format_list(&self.unusable_chars));
        add("replacement_chars", format_list(&self.replacement_chars));
        add("set_tag", self.set_tag.to_string());
        add("fetch_albumart", self.fetch_albumart.to_string());
        add("embed_albumart", self.embed_albumart.to_string());
        add("discogs_token", self.discogs_token.clone());
        add("workdir", self.workdir.display().to_string());
        add("scan_dirs", self.scan_dirs.to_string());
        add("search", self.search.join(" "));
        if let Some(v) = self.tracks.clone() {
            add("tracks", v);
        }
        if let Some(p) = self.from_tocfile.as_ref() {
            add("from_tocfile", p.display().to_string());
        }
        if let Some(img) = self.from_image.as_ref() {
            add(
                "from_image",
                img.as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "true".to_string()),
            );
        }
        add("server", format!("{:?}", self.server).to_lowercase());
        add("non_interactive", self.non_interactive.to_string());
        add("terminal", format!("{:?}", self.terminal).to_lowercase());
        add("auto_read", self.auto_read.to_string());
        if let Some(v) = self.serve.clone() {
            add("serve", v);
        }
        add("debug", self.debug.to_string());
        add("force", self.force.to_string());
        add("overwrite", self.overwrite.to_string());
        entries
    }

    /// Render as rc-file text (with version comment).
    pub fn to_rc_text(&self) -> String {
        let mut out = format!("#jackrc-version:{RC_VERSION}\n");
        for entry in self.rc_entries() {
            match &entry.value {
                Some(v) => out.push_str(&format!("{}: {}\n", entry.key, v)),
                None => out.push_str(&format!("{}\n", entry.key)),
            }
        }
        out
    }

    /// Value of one option as a string (for `--get`).
    pub fn get(&self, key: &str) -> Option<String> {
        self.rc_entries()
            .into_iter()
            .find(|e| e.key == key)
            .and_then(|e| e.value)
    }
}

/// Locations of the rc files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RcPaths {
    /// Global rc (original location, kept).
    pub global: PathBuf,
    /// User rc (XDG).
    pub user: PathBuf,
    /// Legacy user rc candidates, in import preference order.
    pub legacy: Vec<PathBuf>,
}

/// Compute rc locations from a home dir and optional XDG_CONFIG_HOME.
pub fn rc_paths(home: &Path, xdg_config_home: Option<&Path>) -> RcPaths {
    let config = xdg_config_home
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"));
    RcPaths {
        global: "/etc/jackrc".into(),
        user: config.join("jack").join("jack4rc"),
        legacy: vec![
            home.join(".jack4rc"),
            home.join(".jack3rc"),
            home.join(".jackrc"),
        ],
    }
}

/// Compute rc locations from the environment (HOME, XDG_CONFIG_HOME).
pub fn rc_paths_from_env() -> RcPaths {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    rc_paths(&home, xdg.as_deref())
}

/// Read the rc layers: global rc (if present), then user rc (if present),
/// else the first existing legacy file (which is migrated to the XDG
/// location so subsequent runs use it and ignore the legacy file).
pub fn load_rc_layers(paths: &RcPaths) -> (Vec<RcEntry>, Vec<RcEntry>, Vec<String>) {
    let mut global = Vec::new();
    let mut user = Vec::new();
    let mut warnings = Vec::new();

    if let Ok(text) = std::fs::read_to_string(&paths.global) {
        let file = parse_rc(&text);
        warnings.extend(
            file.warnings
                .into_iter()
                .map(|w| format!("{}: {w}", paths.global.display())),
        );
        global = file.entries;
    }

    if paths.user.exists() {
        if let Ok(text) = std::fs::read_to_string(&paths.user) {
            let file = parse_rc(&text);
            warnings.extend(
                file.warnings
                    .into_iter()
                    .map(|w| format!("{}: {w}", paths.user.display())),
            );
            user = file.entries;
        }
    } else if let Some(legacy_path) = paths.legacy.iter().find(|p| p.exists()) {
        if let Ok(text) = std::fs::read_to_string(legacy_path) {
            let file = parse_rc(&text);
            warnings.extend(
                file.warnings
                    .into_iter()
                    .map(|w| format!("{}: {w}", legacy_path.display())),
            );
            user = file.entries;
            // migrate: write the XDG rc so legacy files are ignored later
            if let Err(e) = write_rc(&paths.user, &user) {
                warnings.push(format!("migration to {}: {e}", paths.user.display()));
            }
        }
    }

    (global, user, warnings)
}

/// Write rc entries to a file (creating parent dirs), with version line.
pub fn write_rc(path: &Path, entries: &[RcEntry]) -> Result<(), ConfigError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| ConfigError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let mut text = format!("#jackrc-version:{RC_VERSION}\n");
    for entry in entries {
        match &entry.value {
            Some(v) => text.push_str(&format!("{}: {}\n", entry.key, v)),
            None => text.push_str(&format!("{}\n", entry.key)),
        }
    }
    // The rc can hold credentials (e.g. discogs_token): write it owner-only
    // (0600) so other local users cannot read the secret. `mode` applies on
    // creation; `set_permissions` then enforces 0600 regardless of umask or a
    // pre-existing looser mode.
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    file.write_all(text.as_bytes())
        .map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(|source| {
        ConfigError::Io {
            path: path.to_path_buf(),
            source,
        }
    })?;
    Ok(())
}

/// Validate a (possibly web-supplied) `device` specifier before it reaches
/// argv / the drive. Defense against argument injection: a value beginning
/// with `-` would be misread as a flag by the external ripper/encoder, so the
/// device must be a plausible path/identifier — letters, digits, and the
/// separators `/ _ - .` (an empty value means "use the default" and is
/// allowed). Returns a human-readable rejection reason.
pub fn validate_device(device: &str) -> Result<(), String> {
    let d = device.trim();
    if d.is_empty() {
        return Ok(()); // empty ⇒ use the default device
    }
    if d.starts_with('-') {
        return Err("device must not start with '-'".to_string());
    }
    if !d
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | '.'))
    {
        return Err("device may contain only letters, digits, and / _ - .".to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_home(name: &str) -> PathBuf {
        crate::fsafety::test_temp_dir(&format!("config-{name}"))
    }

    #[test]
    fn parse_rc_full_format() {
        let file = parse_rc(
            r#"#jackrc-version:31
# a comment
encoder_name: flac  # inline comment
vbr
terminal: "curses"
search: [music, rock]
quality: 7
"#,
        );
        assert_eq!(file.version, Some(31));
        assert!(file.warnings.is_empty());
        assert_eq!(
            file.entries,
            vec![
                RcEntry::new("encoder_name", Some("flac".to_string())),
                RcEntry::new("vbr", None),
                RcEntry::new("terminal", Some("curses".to_string())),
                RcEntry::new("search", Some("[music, rock]".to_string())),
                RcEntry::new("quality", Some("7".to_string())),
            ]
        );
    }

    #[test]
    fn parse_rc_hash_inside_quotes_is_not_a_comment() {
        // a `#` inside quotes (e.g. a regex character class in unusable_chars)
        // is part of the value; only an unquoted `#` strips the rest as a
        // comment
        let file = parse_rc("unusable_chars: ['#', '/#/']  # trailing\n");
        assert!(file.warnings.is_empty());
        assert_eq!(
            file.entries,
            vec![RcEntry::new(
                "unusable_chars",
                Some("['#', '/#/']".to_string())
            )]
        );
    }

    #[test]
    fn parse_rc_warns_on_bad_version() {
        let file = parse_rc("#jackrc-version:99\nforce\n");
        assert_eq!(file.version, Some(99));
        assert!(!file.warnings.is_empty());
    }

    #[test]
    fn apply_rc_covers_types() {
        let mut opts = Options::default();
        let cases = vec![
            RcEntry::new("debug", None), // bare bool -> true
            RcEntry::new("vbr", Some("false".into())),
            RcEntry::new("encoder_name", Some("flac".into())),
            RcEntry::new("quality", Some("-1".into())),
            RcEntry::new("max_load", Some("2.5".into())),
            RcEntry::new("server", Some("gnudb".into())),
            RcEntry::new("terminal", Some("DUMB".into())), // case-insensitive
            RcEntry::new("search", Some("a b,c".into())),
            RcEntry::new("rename_fmt", Some("%l - %n - %t".into())),
            RcEntry::new("dir_template", Some("%a/%l/%n".into())),
            RcEntry::new("discogs_token", Some("mytoken".into())),
            RcEntry::new("set_tag", Some("false".into())),
        ];
        for entry in &cases {
            assert!(
                opts.apply_rc(entry).is_ok(),
                "apply_rc failed for {:?}",
                entry.key
            );
        }
        assert!(opts.debug);
        assert!(!opts.vbr);
        assert_eq!(opts.encoder_name, "flac");
        assert_eq!(opts.quality, -1);
        assert_eq!(opts.max_load, 2.5);
        assert_eq!(opts.server, MetadataServer::Gnudb);
        assert_eq!(opts.terminal, TerminalBackend::Dumb);
        assert_eq!(
            opts.search,
            vec!["a".to_string(), "b".to_string(), "c".to_string()]
        );
        assert_eq!(opts.rename_fmt, "%l - %n - %t");
        assert_eq!(opts.dir_template, "%a/%l/%n");
        assert_eq!(opts.discogs_token, "mytoken");
        assert!(!opts.set_tag);
    }

    #[test]
    fn apply_rc_accepts_original_key_aliases() {
        // the original ~/.jack4rc uses these key names; map them to the
        // port's options so an existing rc imports cleanly
        let mut opts = Options::default();
        assert!(
            opts.apply_rc(&RcEntry::new("encoder", Some("flac".into())))
                .is_ok()
        );
        assert_eq!(opts.encoder_name, "flac");
        // the original allowed a float quality; 6.5 rounds to 7
        assert!(
            opts.apply_rc(&RcEntry::new("vbr_quality", Some("6.5".into())))
                .is_ok()
        );
        assert_eq!(opts.quality, 7);
        assert!(
            opts.apply_rc(&RcEntry::new("discogs_albumart_token", Some("tok".into())))
                .is_ok()
        );
        assert_eq!(opts.discogs_token, "tok");
    }

    #[test]
    fn ripper_mode_default_and_from_str() {
        // lib (in-process) is the default; both ways offered
        assert_eq!(Options::default().ripper_mode, RipperMode::Lib);
        assert_eq!("lib".parse::<RipperMode>().unwrap(), RipperMode::Lib);
        assert_eq!("BINARY".parse::<RipperMode>().unwrap(), RipperMode::Binary);
        assert!("bogus".parse::<RipperMode>().is_err());
    }

    #[test]
    fn paranoia_default_and_round_trip() {
        assert_eq!(Options::default().paranoia, ParanoiaMode::Full);
        assert_eq!(format!("{:?}", ParanoiaMode::Full).to_lowercase(), "full");
        assert_eq!(
            "disable".parse::<ParanoiaMode>().unwrap(),
            ParanoiaMode::Disable
        );
        assert_eq!(
            "none".parse::<ParanoiaMode>().unwrap(),
            ParanoiaMode::Disable
        );
        let mut opts = Options::default();
        opts.apply_rc(&RcEntry::new("paranoia", Some("disable".into())))
            .unwrap();
        assert_eq!(opts.paranoia, ParanoiaMode::Disable);
        assert_eq!(opts.get("paranoia").as_deref(), Some("disable"));
        opts.apply_rc(&RcEntry::new("paranoia", Some("bogus".into())))
            .unwrap_err();
    }

    #[test]
    fn apply_rc_ripper_mode() {
        let mut opts = Options::default();
        assert_eq!(opts.ripper_mode, RipperMode::Lib);
        assert!(
            opts.apply_rc(&RcEntry::new("ripper_mode", Some("binary".into())))
                .is_ok()
        );
        assert_eq!(opts.ripper_mode, RipperMode::Binary);
        assert!(
            opts.apply_rc(&RcEntry::new("ripper_mode", Some("bogus".into())))
                .is_err()
        );
    }

    #[test]
    fn toc_effort_default_and_roundtrip() {
        // catalog-isrc is the default; every level round-trips through as_str
        assert_eq!(Options::default().toc_effort, TocEffort::CatalogIsrc);
        for level in [
            TocEffort::Toc,
            TocEffort::CatalogIsrc,
            TocEffort::CdText,
            TocEffort::Pregaps,
        ] {
            assert_eq!(level.as_str().parse::<TocEffort>().unwrap(), level);
        }
        // kebab- or snake-case, case-insensitive
        assert_eq!("CD-TEXT".parse::<TocEffort>().unwrap(), TocEffort::CdText);
        assert_eq!(
            "catalog_isrc".parse::<TocEffort>().unwrap(),
            TocEffort::CatalogIsrc
        );
        assert!("bogus".parse::<TocEffort>().is_err());
    }

    #[test]
    fn toc_effort_is_cumulative() {
        // the variant order is the effort ranking: each level includes the lower
        assert!(TocEffort::Toc < TocEffort::CatalogIsrc);
        assert!(TocEffort::CatalogIsrc < TocEffort::CdText);
        assert!(TocEffort::CdText < TocEffort::Pregaps);
        assert!(TocEffort::Pregaps >= TocEffort::CdText);
    }

    #[test]
    fn apply_rc_toc_effort() {
        let mut opts = Options::default();
        assert_eq!(opts.toc_effort, TocEffort::CatalogIsrc);
        assert!(
            opts.apply_rc(&RcEntry::new("toc_effort", Some("pregaps".into())))
                .is_ok()
        );
        assert_eq!(opts.toc_effort, TocEffort::Pregaps);
        assert!(
            opts.apply_rc(&RcEntry::new("toc_effort", Some("bogus".into())))
                .is_err()
        );
    }

    #[test]
    fn apply_rc_rejects_bad_values() {
        let mut opts = Options::default();
        assert!(opts.apply_rc(&RcEntry::new("bogus_key", None)).is_err());
        assert!(
            opts.apply_rc(&RcEntry::new("vbr", Some("maybe".into())))
                .is_err()
        );
        assert!(
            opts.apply_rc(&RcEntry::new("quality", Some("42".into())))
                .is_err()
        ); // out of range
        assert!(
            opts.apply_rc(&RcEntry::new("bitrate", Some("abc".into())))
                .is_err()
        );
        assert!(opts.apply_rc(&RcEntry::new("encoder_name", None)).is_err()); // needs value
        // defaults untouched after failures
        assert!(opts.vbr);
        assert_eq!(opts.encoder_name, "oggenc");
    }

    #[test]
    fn precedence_cli_over_rc_over_defaults() {
        let cli = Cli::parse_from([
            "jack",
            "--encoder-name",
            "lame",
            "--quality",
            "9",
            "--set",
            "terminal",
            "dumb",
        ]);
        let global = vec![RcEntry::new("encoder_name", Some("flac".into()))];
        let user = vec![
            RcEntry::new("encoder_name", Some("fdkaac".into())),
            RcEntry::new("bitrate", Some("320".into())),
        ];
        let (opts, warnings) = Options::from_parts(&cli, &global, &user);
        assert!(warnings.is_empty());
        // CLI wins over rc
        assert_eq!(opts.encoder_name, "lame");
        assert_eq!(opts.quality, 9);
        // rc wins over default
        assert_eq!(opts.bitrate, 320);
        // --set applied
        assert_eq!(opts.terminal, TerminalBackend::Dumb);
        // untouched option keeps its default
        assert_eq!(opts.encoders, 1);
    }

    #[test]
    fn from_image_cli_shapes() {
        let cli = Cli::parse_from(["jack-rs", "-F"]);
        let (opts, _) = Options::from_parts(&cli, &[], &[]);
        assert_eq!(opts.from_image, Some(None)); // image mode, inferred

        let cli = Cli::parse_from(["jack-rs", "-F", "/some/img.bin"]);
        let (opts, _) = Options::from_parts(&cli, &[], &[]);
        assert_eq!(opts.from_image, Some(Some("/some/img.bin".into())));

        let cli = Cli::parse_from(["jack-rs"]);
        let (opts, _) = Options::from_parts(&cli, &[], &[]);
        assert_eq!(opts.from_image, None); // device mode
    }

    #[test]
    fn save_roundtrip() {
        let mut opts = Options::default();
        opts.encoder_name = "flac".into();
        opts.tracks = Some("1, 3-".into());
        opts.from_image = Some(Some("/img/data.bin".into()));
        let text = opts.to_rc_text();
        let file = parse_rc(&text);
        assert!(file.warnings.is_empty());
        let mut reloaded = Options::default();
        for entry in &file.entries {
            assert!(
                reloaded.apply_rc(entry).is_ok(),
                "failed on {:?}",
                entry.key
            );
        }
        assert_eq!(reloaded, opts);
    }

    #[test]
    fn get_option_value() {
        let opts = Options::default();
        assert_eq!(opts.get("encoder_name").as_deref(), Some("oggenc"));
        // targets round-trip through the rc entries
        let mut o2 = opts.clone();
        o2.apply_rc(&RcEntry::new("targets", Some("flac,lame".into())))
            .unwrap();
        assert_eq!(o2.targets, vec!["flac".to_string(), "lame".to_string()]);
        assert_eq!(o2.get("targets").as_deref(), Some("flac,lame"));
        assert_eq!(opts.get("vbr").as_deref(), Some("true"));
        assert_eq!(opts.get("tracks"), None); // unset option omitted
        assert_eq!(opts.get("nope"), None);
    }

    #[test]
    fn auto_read_flag_and_roundtrip() {
        // default off; the flag turns it on (bare or with a value)
        let cli = Cli::parse_from(["jack-rs"]);
        let (opts, _) = Options::from_parts(&cli, &[], &[]);
        assert!(!opts.auto_read);
        for args in [
            vec!["jack-rs", "--auto-read"],
            vec!["jack-rs", "--auto-read", "true"],
        ] {
            let cli = Cli::parse_from(&args);
            let (opts, w) = Options::from_parts(&cli, &[], &[]);
            assert!(w.is_empty());
            assert!(opts.auto_read);
        }
        // rc: bare key = true, explicit false; persisted via rc_entries (`get`)
        let mut o = Options::default();
        o.apply_rc(&RcEntry::new("auto_read", None)).unwrap();
        assert!(o.auto_read);
        assert_eq!(o.get("auto_read").as_deref(), Some("true"));
        o.apply_rc(&RcEntry::new("auto_read", Some("false".into())))
            .unwrap();
        assert!(!o.auto_read);
        assert_eq!(o.get("auto_read").as_deref(), Some("false"));
    }

    #[test]
    fn refresh_metadata_flag_and_not_persisted() {
        // the --refresh-metadata flag forces a fresh initial query
        let cli = Cli::parse_from(["jack-rs", "--refresh-metadata"]);
        let (opts, warnings) = Options::from_parts(&cli, &[], &[]);
        assert!(warnings.is_empty());
        assert!(opts.refresh_metadata);
        // default is off
        let cli = Cli::parse_from(["jack-rs"]);
        let (opts, _) = Options::from_parts(&cli, &[], &[]);
        assert!(!opts.refresh_metadata);
        // not persisted: `--save` (rc_entries) omits it (a transient startup
        // flag, per "not stored")
        let opts = Options {
            refresh_metadata: true,
            ..Default::default()
        };
        assert!(
            !opts
                .rc_entries()
                .iter()
                .any(|e| e.key == "refresh_metadata"),
            "refresh_metadata should not be persisted to rc"
        );
        // but still accepted as a startup hint from rc / --set
        let mut opts = Options::default();
        assert!(
            opts.apply_rc(&RcEntry::new("refresh_metadata", Some("true".into())))
                .is_ok()
        );
        assert!(opts.refresh_metadata);
    }

    #[test]
    fn start_now_flag_and_not_persisted() {
        // --start-now begins the first rip immediately with --serve
        let cli = Cli::parse_from(["jack-rs", "--start-now"]);
        let (opts, warnings) = Options::from_parts(&cli, &[], &[]);
        assert!(warnings.is_empty());
        assert!(opts.start_now);
        // default is off (serve boots idle)
        let cli = Cli::parse_from(["jack-rs"]);
        let (opts, _) = Options::from_parts(&cli, &[], &[]);
        assert!(!opts.start_now);
        // transient: `--save` (rc_entries) omits it
        let opts = Options {
            start_now: true,
            ..Default::default()
        };
        assert!(
            !opts.rc_entries().iter().any(|e| e.key == "start_now"),
            "start_now should not be persisted to rc"
        );
        // but still accepted as a startup hint from rc / --set
        let mut opts = Options::default();
        assert!(
            opts.apply_rc(&RcEntry::new("start_now", Some("true".into())))
                .is_ok()
        );
        assert!(opts.start_now);
    }

    #[test]
    fn rc_paths_layout() {
        let home = Path::new("/home/tester");
        let paths = rc_paths(home, None);
        assert_eq!(paths.global, Path::new("/etc/jackrc"));
        assert_eq!(paths.user, Path::new("/home/tester/.config/jack/jack4rc"));
        assert_eq!(
            paths.legacy,
            vec![
                Path::new("/home/tester/.jack4rc").to_path_buf(),
                Path::new("/home/tester/.jack3rc").to_path_buf(),
                Path::new("/home/tester/.jackrc").to_path_buf(),
            ]
        );
        let paths = rc_paths(home, Some(Path::new("/xdg/cfg")));
        assert_eq!(paths.user, Path::new("/xdg/cfg/jack/jack4rc"));
    }

    #[test]
    fn legacy_import_migrates() {
        let home = temp_home("legacy-import");
        std::fs::write(
            home.join(".jackrc"),
            "#jackrc-version:31\nencoder_name: flac\nworkdir: mydir\n",
        )
        .unwrap();
        let paths = rc_paths(&home, None);
        let (global, user, warnings) = load_rc_layers(&paths);
        assert!(global.is_empty());
        assert!(warnings.is_empty());
        assert_eq!(
            user,
            vec![
                RcEntry::new("encoder_name", Some("flac".into())),
                RcEntry::new("workdir", Some("mydir".into())),
            ]
        );
        // migrated file exists at the XDG location
        assert!(paths.user.exists());
        let text = std::fs::read_to_string(&paths.user).unwrap();
        assert!(text.starts_with("#jackrc-version:31\n"));
        assert!(text.contains("encoder_name: flac"));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn user_rc_preferred_over_legacy() {
        let home = temp_home("user-preferred");
        std::fs::create_dir_all(home.join(".config/jack")).unwrap();
        std::fs::write(home.join(".config/jack/jack4rc"), "force\n").unwrap();
        std::fs::write(home.join(".jackrc"), "encoder_name: flac\n").unwrap();
        let paths = rc_paths(&home, None);
        let (_, user, _) = load_rc_layers(&paths);
        // legacy ignored because the XDG rc exists
        assert_eq!(user, vec![RcEntry::new("force", None)]);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn parse_list_variants() {
        assert_eq!(parse_list("a b c"), vec!["a", "b", "c"]);
        assert_eq!(parse_list("a, b, c"), vec!["a", "b", "c"]);
        assert_eq!(parse_list("[a, b, c]"), vec!["a", "b", "c"]);
        assert_eq!(parse_list("['a', 'b']"), vec!["a", "b"]);
        assert_eq!(parse_list("  "), Vec::<String>::new());
    }

    #[test]
    fn parse_list_quoted_keeps_spaces_and_commas() {
        // a quoted entry keeps its spaces and commas verbatim
        assert_eq!(
            parse_list("['a b', 'c,d']"),
            vec!["a b".to_string(), "c,d".to_string()]
        );
        // a quoted regex entry keeps a space inside a character class
        assert_eq!(parse_list("['/[^ ]+/']"), vec!["/[^ ]+/".to_string()]);
    }

    #[test]
    fn parse_list_empty_and_prefixed_entries() {
        // an empty quoted entry is meaningful (kept), bare empties are not
        assert_eq!(
            parse_list("['', x, '']"),
            vec!["".to_string(), "x".to_string(), "".to_string()]
        );
        // a Python literal prefix (u) is dropped; the content is kept verbatim
        assert_eq!(parse_list(r"[u'\xb4']"), vec!["\\xb4".to_string()]);
        // backslash escapes inside quotes are preserved for the consumer:
        // `'\\'` → the two-char `\\`, `'\r'` → the two-char `\r`
        assert_eq!(
            parse_list(r"['\\', '\r']"),
            vec!["\\\\".to_string(), "\\r".to_string()]
        );
    }

    #[test]
    fn format_list_roundtrips_through_parse_list() {
        // entries spanning the tricky cases: a plain char, one with a space,
        // one with a comma, an empty entry, a quote, and a backslash escape
        let items = vec![
            "/".to_string(),
            "a b".to_string(),
            "c,d".to_string(),
            "".to_string(),
            "'".to_string(),
            "\\\\".to_string(), // the rc-escaped backslash `\\`
        ];
        let text = format_list(&items);
        assert_eq!(parse_list(&text), items);
    }

    #[test]
    fn validate_device_rejects_flag_injection() {
        // a leading '-' would be misread as a flag by the external program
        assert!(validate_device("-x").is_err());
        assert!(validate_device("--foo").is_err());
        // plausible device paths / identifiers are accepted
        assert!(validate_device("/dev/sr0").is_ok());
        assert!(validate_device("/dev/cdrom").is_ok());
        assert!(validate_device("sr0").is_ok());
        assert!(validate_device("cd-record_1").is_ok());
        // empty means "use the default"
        assert!(validate_device("").is_ok());
        // invalid characters are rejected
        assert!(validate_device("/dev/sr 0").is_err()); // space
        assert!(validate_device("dev;rm").is_err()); // shell metacharacter
    }

    #[test]
    fn write_rc_is_owner_only() {
        // the rc can hold credentials, so it is written 0600 (owner-only)
        let dir = temp_home("rc-perms");
        let rc = dir.join("jack4rc");
        let entries = vec![RcEntry::new("discogs_token", Some("secret".to_string()))];
        write_rc(&rc, &entries).unwrap();
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&rc).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "rc is owner-only (0600)");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
