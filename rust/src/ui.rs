//! User interfaces over the pipeline's status stream.
//!
//! A common [`Ui`] trait; the dumb (line-based) backend is the good early
//! step, with curses (ratatui) and web (axum + SSE) to follow in later slices.

use crate::pipeline::{Report, StatusSnapshot};
use crate::todo::{DaeStatus, EncStatus};

/// A user interface backend: renders live status snapshots and the final report.
pub trait Ui {
    /// Render a status snapshot (called on each pipeline update).
    fn update(&mut self, snapshot: &StatusSnapshot);
    /// Render the final report (called once at the end).
    fn finish(&mut self, report: &Report);
}

/// The dumb backend: line-based output, redrawn in place on each update.
///
/// Mirrors the original's t_dumb.py look — a header line, one line per track
/// (`<name>: <dae> <enc>`), and a bottom summary. Reverse video and the
/// spinner are curses refinements, left out of this first dumb pass.
pub struct DumbUi {
    /// Lines printed by the previous frame (for in-place redraw).
    prev_lines: usize,
}

impl DumbUi {
    pub fn new() -> Self {
        Self { prev_lines: 0 }
    }

    /// Render a frame as a string (pure, for testing): a header line, one line
    /// per track, and a bottom summary.
    pub fn render(&self, snapshot: &StatusSnapshot) -> String {
        let mut lines = Vec::new();
        let header = match &snapshot.release {
            Some(r) => format!("{} - {} [{}]", r.artist, r.album, snapshot.disc_id),
            None => format!("jack [{}]", snapshot.disc_id),
        };
        lines.push(header);
        for t in &snapshot.tracks {
            lines.push(format!(
                "  {:>2} {:<24} {:<8} {}",
                t.number,
                t.name,
                fmt_dae(t.dae),
                fmt_enc(t.enc)
            ));
        }
        let total = snapshot.tracks.len();
        let dae_done = snapshot
            .tracks
            .iter()
            .filter(|t| t.dae == DaeStatus::Done)
            .count();
        let enc_done = snapshot
            .tracks
            .iter()
            .filter(|t| t.enc == EncStatus::Done)
            .count();
        let errors = snapshot
            .tracks
            .iter()
            .filter(|t| t.dae == DaeStatus::Failed || t.enc == EncStatus::Failed)
            .count();
        lines.push(format!(
            "DAE: {dae_done}/{total}  ENC: {enc_done}/{total}  errors: {errors}"
        ));
        lines.join("\n")
    }
}

impl Default for DumbUi {
    fn default() -> Self {
        Self::new()
    }
}

impl Ui for DumbUi {
    fn update(&mut self, snapshot: &StatusSnapshot) {
        let frame = self.render(snapshot);
        let mut out = String::new();
        if self.prev_lines > 0 {
            // cursor to column 1, up prev_lines lines (in-place redraw)
            out.push_str(&format!("\x1B[{}F", self.prev_lines));
        }
        out.push_str(&frame);
        out.push_str("\x1B[0J"); // clear to end of screen
        print!("{out}");
        use std::io::Write;
        let _ = std::io::stdout().flush();
        self.prev_lines = frame.lines().count();
    }

    fn finish(&mut self, report: &Report) {
        println!();
        println!("The final status was:");
        for t in &report.tracks {
            println!(
                "  {:>2} {:<24} dae={:<8} enc={}",
                t.number,
                t.name,
                fmt_dae(t.dae),
                fmt_enc(t.enc)
            );
        }
        println!(
            "All done. {} track(s), {} error(s)",
            report.tracks.len(),
            report.errors
        );
    }
}

fn fmt_dae(s: DaeStatus) -> &'static str {
    match s {
        DaeStatus::Pending => "pending",
        DaeStatus::Reading => "reading",
        DaeStatus::Done => "done",
        DaeStatus::Failed => "FAILED",
    }
}

fn fmt_enc(s: EncStatus) -> &'static str {
    match s {
        EncStatus::Pending => "pending",
        EncStatus::Queued => "queued",
        EncStatus::Encoding => "encoding",
        EncStatus::Done => "done",
        EncStatus::Failed => "FAILED",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::MetadataServer;
    use crate::metadata::Release;
    use crate::pipeline::TrackStatus;

    fn snapshot() -> StatusSnapshot {
        StatusSnapshot {
            workdir: "/w".into(),
            disc_id: "p1.XXX".into(),
            release: Some(Release {
                id: "rel".into(),
                artist: "Artist".into(),
                album: "Album".into(),
                year: Some("2001".into()),
                genre: None,
                tracks: vec![],
                source: MetadataServer::Musicbrainz,
            }),
            tracks: vec![
                TrackStatus {
                    number: 1,
                    name: "track_01".into(),
                    dae: DaeStatus::Done,
                    enc: EncStatus::Done,
                },
                TrackStatus {
                    number: 2,
                    name: "track_02".into(),
                    dae: DaeStatus::Reading,
                    enc: EncStatus::Pending,
                },
            ],
        }
    }

    #[test]
    fn render_frame() {
        let ui = DumbUi::new();
        let frame = ui.render(&snapshot());
        let lines: Vec<&str> = frame.lines().collect();
        assert_eq!(lines[0], "Artist - Album [p1.XXX]");
        assert!(lines[1].contains("track_01"));
        assert!(lines[1].contains("done"));
        assert!(lines[2].contains("track_02"));
        assert!(lines[2].contains("reading"));
        assert!(lines[3].contains("DAE: 1/2"));
        assert!(lines[3].contains("ENC: 1/2"));
        assert!(lines[3].contains("errors: 0"));
    }

    #[test]
    fn render_without_release() {
        let mut s = snapshot();
        s.release = None;
        let ui = DumbUi::new();
        let frame = ui.render(&s);
        assert!(frame.lines().next().unwrap().starts_with("jack ["));
    }
}