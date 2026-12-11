//! Append-only progress log (`jack.progress`).
//!
//! Mirrors the original (functions.py:progress, config.py `progr_sep`): one
//! `track<sep>what<sep>data[<sep>data2]` line per event, with the original's
//! `/|\` separator, re-parsed on start to resume (prepare.py:read_progress).
//! The port keeps the file format compatible but types the fields instead of
//! using strings as data.

use std::path::Path;

use thiserror::Error;

/// Field separator used in the progress file (original default `/|\`).
pub const SEP: &str = "/|\\";

#[derive(Debug, Error)]
pub enum ProgressError {
    #[error("cannot access '{path}': {source}")]
    Io {
        path: std::path::PathBuf,
        source: std::io::Error,
    },
}

/// Which track (or the whole disc) an event belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrackKey {
    Track(u32),
    All,
}

impl TrackKey {
    /// The file's first field: `%02i` for a track, `all` for the disc.
    pub fn to_field(&self) -> String {
        match self {
            TrackKey::Track(n) => format!("{n:02}"),
            TrackKey::All => "all".to_string(),
        }
    }

    pub fn parse(field: &str) -> Result<Self, String> {
        if field == "all" {
            Ok(TrackKey::All)
        } else {
            field
                .parse::<u32>()
                .map(TrackKey::Track)
                .map_err(|_| format!("'{field}' is not a track number or 'all'"))
        }
    }
}

/// Event kind (the original's `what` values).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum What {
    DaE,     // "dae"
    Enc,     // "enc"
    Ren,     // "ren"
    Patch,   // "patch"
    Off,     // "off"
    Mkdir,   // "mkdir"
    Rawtoc,  // "rawtoc"
    Undo,    // "undo"
    AllDone, // "all done"
    Error,   // "error"
}

impl What {
    pub fn as_str(self) -> &'static str {
        match self {
            What::DaE => "dae",
            What::Enc => "enc",
            What::Ren => "ren",
            What::Patch => "patch",
            What::Off => "off",
            What::Mkdir => "mkdir",
            What::Rawtoc => "rawtoc",
            What::Undo => "undo",
            What::AllDone => "all done",
            What::Error => "error",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "dae" => What::DaE,
            "enc" => What::Enc,
            "ren" => What::Ren,
            "patch" => What::Patch,
            "off" => What::Off,
            "mkdir" => What::Mkdir,
            "rawtoc" => What::Rawtoc,
            "undo" => What::Undo,
            "all done" => What::AllDone,
            "error" => What::Error,
            _ => return None,
        })
    }
}

/// One progress-log line, typed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProgressEvent {
    pub track: TrackKey,
    pub what: What,
    pub data: String,
    pub data2: Option<String>,
}

impl ProgressEvent {
    pub fn new(track: TrackKey, what: What, data: impl Into<String>) -> Self {
        Self {
            track,
            what,
            data: data.into(),
            data2: None,
        }
    }

    /// Render as a progress-file line (without trailing newline).
    pub fn line(&self) -> String {
        let mut s = format!(
            "{}{SEP}{}{SEP}{}",
            self.track.to_field(),
            self.what.as_str(),
            self.data
        );
        if let Some(d2) = &self.data2 {
            s.push_str(SEP);
            s.push_str(d2);
        }
        s
    }

    /// Parse a progress-file line. `data2` is optional; a 4th field absorbs
    /// any further separators (mirroring the original's `split(sep, 3)`).
    pub fn parse(line: &str) -> Result<Self, String> {
        let mut parts = line.splitn(4, SEP);
        let track_field = parts.next().ok_or("empty line")?;
        let what_field = parts.next().ok_or("missing 'what' field")?;
        let data = parts.next().ok_or("missing 'data' field")?.to_string();
        let data2 = parts.next().map(|s| s.to_string());
        let track = TrackKey::parse(track_field)?;
        let what =
            What::parse(what_field).ok_or_else(|| format!("unknown event kind '{what_field}'"))?;
        Ok(Self {
            track,
            what,
            data,
            data2,
        })
    }
}

/// Append an event to the progress file (creating it if needed).
pub fn append(path: &Path, event: &ProgressEvent) -> Result<(), ProgressError> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|source| ProgressError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    writeln!(file, "{}", event.line()).map_err(|source| ProgressError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// A re-read progress log: the parsed events plus warnings for malformed
/// lines (which are skipped, not fatal — resume should be robust).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProgressLog {
    pub events: Vec<ProgressEvent>,
    pub warnings: Vec<String>,
}

/// Read back all events from the progress file. A missing file yields an
/// empty log (first run).
pub fn read(path: &Path) -> Result<ProgressLog, ProgressError> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(ProgressLog::default()),
        Err(source) => {
            return Err(ProgressError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    let mut log = ProgressLog::default();
    for (i, raw) in text.lines().enumerate() {
        let line = raw.trim_end();
        if line.is_empty() {
            continue;
        }
        match ProgressEvent::parse(line) {
            Ok(ev) => log.events.push(ev),
            Err(reason) => log.warnings.push(format!("line {}: {reason}", i + 1)),
        }
    }
    Ok(log)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_roundtrip() {
        let cases = vec![
            ProgressEvent::new(TrackKey::Track(1), What::DaE, "reading"),
            ProgressEvent::new(TrackKey::Track(12), What::Enc, "done"),
            ProgressEvent::new(TrackKey::All, What::Mkdir, "jack-xyz"),
            ProgressEvent {
                track: TrackKey::Track(3),
                what: What::Ren,
                data: "old-- >new".to_string(),
                data2: Some("extra".to_string()),
            },
        ];
        for ev in &cases {
            let line = ev.line();
            let parsed = ProgressEvent::parse(&line).expect(&line);
            assert_eq!(&parsed, ev, "line: {line}");
        }
    }

    #[test]
    fn parse_data2_absorbs_separators() {
        let line = format!("01{SEP}dae{SEP}data{SEP}with{SEP}seps");
        let ev = ProgressEvent::parse(&line).unwrap();
        assert_eq!(ev.track, TrackKey::Track(1));
        assert_eq!(ev.what, What::DaE);
        assert_eq!(ev.data, "data");
        assert_eq!(
            ev.data2.as_deref(),
            Some("with{SEP}seps".replace("{SEP}", SEP).as_str())
        );
    }

    #[test]
    fn parse_rejects_malformed() {
        assert!(ProgressEvent::parse("garbage").is_err());
        assert!(ProgressEvent::parse(&format!("xx{SEP}dae{SEP}d")).is_err()); // bad track
        assert!(ProgressEvent::parse(&format!("01{SEP}bogus{SEP}d")).is_err()); // bad what
        assert!(ProgressEvent::parse(&format!("01{SEP}dae")).is_err()); // missing data
    }

    #[test]
    fn append_and_read() {
        let dir = std::env::temp_dir().join("jackrs-progress-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("jack.progress");
        append(
            &path,
            &ProgressEvent::new(TrackKey::All, What::Mkdir, "jack-x"),
        )
        .unwrap();
        append(
            &path,
            &ProgressEvent::new(TrackKey::Track(1), What::DaE, "reading"),
        )
        .unwrap();
        append(
            &path,
            &ProgressEvent::new(TrackKey::Track(1), What::DaE, "done"),
        )
        .unwrap();
        append(
            &path,
            &ProgressEvent::new(TrackKey::All, What::AllDone, "all done"),
        )
        .unwrap();

        let log = read(&path).unwrap();
        assert!(log.warnings.is_empty());
        assert_eq!(log.events.len(), 4);
        assert_eq!(log.events[0].what, What::Mkdir);
        assert_eq!(log.events[3].what, What::AllDone);
        assert_eq!(log.events[3].track, TrackKey::All);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_missing_file_is_empty() {
        let path = std::env::temp_dir().join("jackrs-progress-missing/jack.progress");
        let log = read(&path).unwrap();
        assert!(log.events.is_empty());
        assert!(log.warnings.is_empty());
    }

    #[test]
    fn malformed_line_is_warning_not_error() {
        let dir = std::env::temp_dir().join("jackrs-progress-warn");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("jack.progress");
        std::fs::write(&path, "01/|\\dae/|\\reading\nthis is broken\n").unwrap();
        let log = read(&path).unwrap();
        assert_eq!(log.events.len(), 1);
        assert_eq!(log.warnings.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
