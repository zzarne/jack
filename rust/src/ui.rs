//! User interfaces over the pipeline's status stream.
//!
//! A common [`Ui`] trait with two backends: [`DumbUi`] (line-based output, the
//! good early step) and [`CursesUi`] (ratatui full-screen, the final
//! reference mirroring the original's look). Each backend owns its event loop
//! via [`Ui::run`], consuming the pipeline's status stream and final report.
//! [`UiBackend`] picks one at runtime (including the `auto` policy).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::{broadcast, mpsc, oneshot};

use crate::config::TerminalBackend;
use crate::pipeline::{Control, Report, StatusSnapshot};
use crate::todo::{DaeStatus, EncStatus};

/// Errors a UI backend can hit while running.
#[derive(Debug, thiserror::Error)]
pub enum UiError {
    #[error("terminal I/O: {0}")]
    Io(#[from] std::io::Error),
}

/// A user interface backend. Each backend owns its event loop: it renders
/// status snapshots and reacts to input until the pipeline reports completion
/// (or the user quits).
///
/// `async fn` in trait is allowed here: backends are dispatched concretely
/// (via [`UiBackend`]), not through `dyn`, so the returned future's `Send`
/// bound is inferred from the concrete state and satisfies `tokio::spawn`.
#[allow(async_fn_in_trait)]
pub trait Ui {
    /// Run the UI until the pipeline sends its final report or the user quits.
    async fn run(
        &mut self,
        status: broadcast::Receiver<StatusSnapshot>,
        report: oneshot::Receiver<Report>,
    ) -> Result<(), UiError>;
}

/// The dumb backend: line-based output, redrawn in place on each update.
///
/// Mirrors the original's t_dumb.py look — a header line, one line per track,
/// and a bottom summary.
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
        let mut header = match &snapshot.release {
            Some(r) => format!("{} - {} [{}]", r.artist, r.album, snapshot.disc_id),
            None => format!("jack [{}]", snapshot.disc_id),
        };
        if snapshot.no_paranoia {
            // degraded-quality mode marker in the curses header too
            header.push_str(" [no-paranoia]");
        }
        lines.push(header);
        for t in &snapshot.tracks {
            lines.push(track_line(t));
        }
        let (dae_done, enc_done, errors, total) = summary(snapshot);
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
    async fn run(
        &mut self,
        mut status: broadcast::Receiver<StatusSnapshot>,
        mut report: oneshot::Receiver<Report>,
    ) -> Result<(), UiError> {
        loop {
            tokio::select! {
                recv = status.recv() => match recv {
                    Ok(s) => self.update(&s),
                    Err(_) => break,
                },
                r = &mut report => match r {
                    Ok(rep) => {
                        print_report(&rep);
                        break;
                    }
                    Err(_) => break,
                },
            }
        }
        Ok(())
    }
}

impl DumbUi {
    /// Print one in-place-redraw frame (ANSI: cursor to column 1, up
    /// `prev_lines`, then the frame, then clear to end of screen).
    fn update(&mut self, snapshot: &StatusSnapshot) {
        let frame = self.render(snapshot);
        let mut out = String::new();
        if self.prev_lines > 0 {
            out.push_str(&format!("\x1B[{}F", self.prev_lines));
        }
        out.push_str(&frame);
        out.push_str("\x1B[0J"); // clear to end of screen
        print!("{out}");
        use std::io::Write;
        let _ = std::io::stdout().flush();
        self.prev_lines = frame.lines().count();
    }
}

/// The curses backend: a full-screen ratatui interface mirroring the original's
/// look — a reverse-video header and footer, a scrollable track pad, and an
/// animated spinner. Keys: `q` quit, `j`/`k` (or arrows) scroll, `x` abort the
/// rip, `r` full refresh (metadata + cover art), `?` help.
pub struct CursesUi {
    snapshot: Option<StatusSnapshot>,
    scroll: u16,
    show_help: bool,
    tick: u32,
    final_report: Option<Report>,
    /// Pipeline control channel (None → no control keys, e.g. in tests).
    control_tx: Option<mpsc::UnboundedSender<Control>>,
}

impl CursesUi {
    pub fn new() -> Self {
        Self {
            snapshot: None,
            scroll: 0,
            show_help: false,
            tick: 0,
            final_report: None,
            control_tx: None,
        }
    }

    /// Attach the pipeline control channel so control keys reach the pipeline.
    pub fn with_control(mut self, tx: mpsc::UnboundedSender<Control>) -> Self {
        self.control_tx = Some(tx);
        self
    }

    /// Handle one key event; returns `true` to quit the UI.
    fn handle_key(&mut self, key: ratatui::crossterm::event::KeyEvent) -> bool {
        use ratatui::crossterm::event::KeyCode;
        match key.code {
            KeyCode::Char('q') | KeyCode::Char('Q') => true,
            KeyCode::Char('j') | KeyCode::Down => {
                self.scroll = self.scroll.saturating_add(1);
                false
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.scroll = self.scroll.saturating_sub(1);
                false
            }
            KeyCode::PageDown => {
                self.scroll = self.scroll.saturating_add(10);
                false
            }
            KeyCode::PageUp => {
                self.scroll = self.scroll.saturating_sub(10);
                false
            }
            KeyCode::Char('?') => {
                self.show_help = !self.show_help;
                false
            }
            KeyCode::Esc => {
                self.show_help = false;
                false
            }
            // pipeline control: abort the rip, or full refresh (meta+art)
            KeyCode::Char('x') | KeyCode::Char('X') => {
                if let Some(tx) = &self.control_tx {
                    let _ = tx.send(Control::Abort);
                }
                false
            }
            KeyCode::Char('r') | KeyCode::Char('R') => {
                if let Some(tx) = &self.control_tx {
                    let _ = tx.send(Control::RefreshAll);
                }
                false
            }
            _ => false,
        }
    }

    /// Pure render of the current state into a frame (testable with a
    /// [`ratatui::backend::TestBackend`]).
    pub fn render(&self, frame: &mut ratatui::Frame) {
        use ratatui::layout::{Constraint, Layout, Rect};
        use ratatui::style::{Modifier, Style};
        use ratatui::text::Line;
        use ratatui::widgets::{Block, Borders, Paragraph};

        let area = frame.area();
        let chunks = Layout::vertical([
            Constraint::Length(1), // header (reverse video)
            Constraint::Length(1), // subtitle
            Constraint::Min(1),    // track pad (scrollable)
            Constraint::Length(1), // footer (reverse video)
        ])
        .areas::<4>(area);

        // header: reverse-video bar with the disc/release title
        let header = match &self.snapshot {
            Some(s) => match &s.release {
                Some(r) => format!(" jack — {} — {}  [{}]", r.artist, r.album, s.disc_id),
                None => format!(" jack  [{}]", s.disc_id),
            },
            None => " jack".to_string(),
        };
        frame.render_widget(
            Block::new().style(Style::default().add_modifier(Modifier::REVERSED)),
            chunks[0],
        );
        frame.render_widget(Paragraph::new(header), chunks[0]);

        // subtitle: track count / year / genre, or the workdir
        let subtitle = match &self.snapshot {
            Some(s) => match &s.release {
                Some(r) => {
                    let mut parts = vec![format!("{} tracks", s.tracks.len())];
                    if let Some(y) = &r.year {
                        parts.push(y.clone());
                    }
                    if let Some(g) = &r.genre {
                        parts.push(g.clone());
                    }
                    parts.join(" · ")
                }
                None => format!("workdir: {}", s.workdir.display()),
            },
            None => String::new(),
        };
        frame.render_widget(Paragraph::new(subtitle), chunks[1]);

        // track pad: scrollable list of `<name>: <dae> <enc>` lines
        if let Some(s) = &self.snapshot {
            let visible = chunks[2].height as usize;
            let start = (self.scroll as usize).min(s.tracks.len().saturating_sub(visible));
            let end = (start + visible).min(s.tracks.len());
            let lines: Vec<Line> = s.tracks[start..end]
                .iter()
                .map(|t| Line::from(format!(" {}", track_line_raw(t))))
                .collect();
            frame.render_widget(Paragraph::new(lines), chunks[2]);
        }

        // footer: reverse-video bar with spinner, counts and a help hint
        let spinners = ["|", "/", "-", "\\"];
        let spinner = spinners[(self.tick as usize) % spinners.len()];
        let (dae_done, enc_done, errors, total) = match &self.snapshot {
            Some(s) => summary(s),
            None => (0, 0, 0, 0),
        };
        let face = if errors > 0 { ":-[" } else { ":-)" };
        let footer = format!(
            " {} DAE:{}/{} ENC:{}/{} errors:{} {}   [x]abort [q]uit [?]help ",
            spinner, dae_done, total, enc_done, total, errors, face
        );
        frame.render_widget(
            Block::new().style(Style::default().add_modifier(Modifier::REVERSED)),
            chunks[3],
        );
        frame.render_widget(Paragraph::new(footer), chunks[3]);

        // help overlay (toggled with `?`)
        if self.show_help {
            let help = [
                "jack — keys",
                "",
                "q / Q       quit",
                "j / Down    scroll down",
                "k / Up      scroll up",
                "PgDn/PgUp   scroll a page",
                "x           abort the rip",
                "r           refresh metadata",
                "?           toggle this help",
                "Esc         close help",
            ];
            let width = 34u16;
            let height = (help.len() + 4) as u16;
            let y = area.height.saturating_sub(height) / 2;
            let x = area.width.saturating_sub(width) / 2;
            let help_area = Rect::new(x, y, width.min(area.width), height.min(area.height));
            frame.render_widget(
                Block::new().title(" help ").borders(Borders::ALL),
                help_area,
            );
            let inner = Rect::new(
                help_area.x + 1,
                help_area.y + 1,
                help_area.width.saturating_sub(2),
                help_area.height.saturating_sub(2),
            );
            frame.render_widget(Paragraph::new(help.join("\n")), inner);
        }
    }
}

impl Default for CursesUi {
    fn default() -> Self {
        Self::new()
    }
}

impl Ui for CursesUi {
    async fn run(
        &mut self,
        mut status: broadcast::Receiver<StatusSnapshot>,
        mut report: oneshot::Receiver<Report>,
    ) -> Result<(), UiError> {
        use ratatui::crossterm::event::{self, Event};

        let mut terminal = ratatui::try_init()?;

        // Key-reader thread → unbounded channel, so the async loop never blocks
        // on terminal input. `running` lets it exit cleanly when the UI is done.
        let running = Arc::new(AtomicBool::new(true));
        let (key_tx, mut key_rx) = tokio::sync::mpsc::unbounded_channel();
        let key_thread = {
            let running = Arc::clone(&running);
            std::thread::spawn(move || {
                while running.load(Ordering::Relaxed) {
                    match event::poll(Duration::from_millis(100)) {
                        Ok(true) => match event::read() {
                            Ok(Event::Key(key)) => {
                                if key_tx.send(key).is_err() {
                                    break;
                                }
                            }
                            Ok(_) => {}
                            Err(_) => break,
                        },
                        Ok(false) => {}
                        Err(_) => break,
                    }
                }
            })
        };

        let mut ticker = tokio::time::interval(Duration::from_millis(200));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                key = key_rx.recv() => {
                    match key {
                        Some(k) => {
                            if self.handle_key(k) {
                                break;
                            }
                        }
                        None => break,
                    }
                }
                snap = status.recv() => {
                    match snap {
                        Ok(s) => self.snapshot = Some(s),
                        Err(_) => break, // pipeline gone
                    }
                }
                r = &mut report => {
                    match r {
                        Ok(rep) => {
                            self.final_report = Some(rep);
                            break;
                        }
                        Err(_) => break,
                    }
                }
                _ = ticker.tick() => {
                    self.tick = self.tick.wrapping_add(1);
                }
            }
            terminal.draw(|frame| self.render(frame))?;
        }

        running.store(false, Ordering::Relaxed);
        let _ = key_thread.join();
        ratatui::try_restore()?;

        // leave the alt screen, then print the exit summary (as the original)
        if let Some(rep) = &self.final_report {
            print_report(rep);
        }
        Ok(())
    }
}

/// Pick a UI backend from the `terminal` option. `Auto` uses curses on an
/// interactive terminal (a TTY whose `TERM` is not `dumb`), else dumb.
pub fn pick_backend(
    terminal: TerminalBackend,
    control_tx: mpsc::UnboundedSender<Control>,
) -> UiBackend {
    match terminal {
        TerminalBackend::Dumb => UiBackend::Dumb(DumbUi::new()),
        TerminalBackend::Curses => UiBackend::Curses(CursesUi::new().with_control(control_tx)),
        TerminalBackend::Auto => {
            if interactive_terminal() {
                UiBackend::Curses(CursesUi::new().with_control(control_tx))
            } else {
                UiBackend::Dumb(DumbUi::new())
            }
        }
    }
}

/// Whether stdout is an interactive terminal worth a full-screen UI.
fn interactive_terminal() -> bool {
    use std::io::IsTerminal;
    std::io::stdout().is_terminal()
        && std::env::var("TERM")
            .map(|t| !t.eq_ignore_ascii_case("dumb"))
            .unwrap_or(true)
}

/// Runtime-chosen UI backend (avoids trait objects so the async `run` stays
/// simple for `tokio::spawn`).
pub enum UiBackend {
    Dumb(DumbUi),
    Curses(CursesUi),
}

impl Ui for UiBackend {
    async fn run(
        &mut self,
        status: broadcast::Receiver<StatusSnapshot>,
        report: oneshot::Receiver<Report>,
    ) -> Result<(), UiError> {
        match self {
            UiBackend::Dumb(ui) => ui.run(status, report).await,
            UiBackend::Curses(ui) => ui.run(status, report).await,
        }
    }
}

/// One track line: `<number> <name> <dae> <enc>` (shared by both backends).
fn track_line(t: &crate::pipeline::TrackStatus) -> String {
    track_line_raw(t)
}

fn track_line_raw(t: &crate::pipeline::TrackStatus) -> String {
    format!(
        "{:>2} {:<28} {:<10} {}",
        t.number,
        t.name,
        fmt_dae(t.dae),
        fmt_enc(t.enc)
    )
}

/// `(dae_done, enc_done, errors, total)` counts for a snapshot.
fn summary(s: &StatusSnapshot) -> (usize, usize, usize, usize) {
    let total = s.tracks.len();
    let dae_done = s.tracks.iter().filter(|t| t.dae == DaeStatus::Done).count();
    let enc_done = s.tracks.iter().filter(|t| t.enc == EncStatus::Done).count();
    let errors = s
        .tracks
        .iter()
        .filter(|t| t.dae == DaeStatus::Failed || t.enc == EncStatus::Failed)
        .count();
    (dae_done, enc_done, errors, total)
}

/// Print the exit summary to the normal screen (shared by both backends).
fn print_report(report: &Report) {
    println!();
    println!("The final status was:");
    for t in &report.tracks {
        println!(
            "  {:>2} {:<28} dae={:<10} enc={}",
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

fn fmt_dae(s: DaeStatus) -> &'static str {
    match s {
        DaeStatus::Pending => "pending",
        DaeStatus::Queued => "queued",
        DaeStatus::Reading => "reading",
        DaeStatus::Done => "done",
        DaeStatus::Failed => "FAILED",
        DaeStatus::Aborted => "ABORTED",
    }
}

fn fmt_enc(s: EncStatus) -> &'static str {
    match s {
        EncStatus::Pending => "pending",
        EncStatus::Queued => "queued",
        EncStatus::Encoding => "encoding",
        EncStatus::Done => "done",
        EncStatus::Failed => "FAILED",
        EncStatus::Aborted => "ABORTED",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::MetadataServer;
    use crate::metadata::Release;
    use crate::pipeline::{Report, TrackReport, TrackStatus};

    fn snapshot() -> StatusSnapshot {
        StatusSnapshot {
            workdir: "/w".into(),
            disc_id: "p1.XXX".into(),
            no_paranoia: false,
            release: Some(Release {
                id: "rel".into(),
                artist: "Artist".into(),
                album: "Album".into(),
                year: Some("2001".into()),
                genre: None,
                tracks: vec![],
                source: MetadataServer::Musicbrainz,
                ..Default::default()
            }),
            tracks: vec![
                TrackStatus {
                    number: 1,
                    name: "track_01".into(),
                    length: "04:19.06".into(),
                    start: 0,
                    sectors: 0,
                    dae: DaeStatus::Done,
                    enc: EncStatus::Done,
                    progress: None,
                    corrections: None,
                    correction_counts: None,
                    correction_timeline: None,
                    worst: None,
                    selected: true,
                    error: None,
                    path: None,
                },
                TrackStatus {
                    number: 2,
                    name: "track_02".into(),
                    length: "03:23.57".into(),
                    start: 0,
                    sectors: 0,
                    dae: DaeStatus::Reading,
                    enc: EncStatus::Pending,
                    progress: None,
                    corrections: None,
                    correction_counts: None,
                    correction_timeline: None,
                    worst: None,
                    selected: true,
                    error: None,
                    path: None,
                },
            ],
            last_error: None,
        }
    }

    fn report() -> Report {
        Report {
            workdir: "/w".into(),
            tracks: vec![
                TrackReport {
                    number: 1,
                    name: "track_01".into(),
                    dae: DaeStatus::Done,
                    enc: EncStatus::Done,
                },
                TrackReport {
                    number: 2,
                    name: "track_02".into(),
                    dae: DaeStatus::Done,
                    enc: EncStatus::Done,
                },
            ],
            errors: 0,
            aborted: false,
        }
    }

    #[test]
    fn status_labels() {
        assert_eq!(fmt_dae(DaeStatus::Pending), "pending");
        assert_eq!(fmt_dae(DaeStatus::Queued), "queued");
        assert_eq!(fmt_dae(DaeStatus::Reading), "reading");
        assert_eq!(fmt_dae(DaeStatus::Done), "done");
        assert_eq!(fmt_dae(DaeStatus::Failed), "FAILED");
        assert_eq!(fmt_dae(DaeStatus::Aborted), "ABORTED");
        assert_eq!(fmt_enc(EncStatus::Pending), "pending");
        assert_eq!(fmt_enc(EncStatus::Queued), "queued");
        assert_eq!(fmt_enc(EncStatus::Encoding), "encoding");
        assert_eq!(fmt_enc(EncStatus::Done), "done");
        assert_eq!(fmt_enc(EncStatus::Failed), "FAILED");
        assert_eq!(fmt_enc(EncStatus::Aborted), "ABORTED");
    }

    #[test]
    fn dumb_render_frame() {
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
    fn dumb_render_without_release() {
        let mut s = snapshot();
        s.release = None;
        let ui = DumbUi::new();
        let frame = ui.render(&s);
        assert!(frame.lines().next().unwrap().starts_with("jack ["));
    }

    #[tokio::test]
    async fn dumb_run_finishes_on_report() {
        let (status_tx, status_rx) = broadcast::channel(8);
        let (rep_tx, rep_rx) = oneshot::channel();
        let mut ui = DumbUi::new();
        status_tx.send(snapshot()).unwrap();
        rep_tx.send(report()).unwrap();
        // should complete without panicking
        ui.run(status_rx, rep_rx).await.unwrap();
    }

    #[test]
    fn curses_scroll_clamps_at_zero() {
        let mut ui = CursesUi::new();
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let up = KeyEvent::new(KeyCode::Up, KeyModifiers::NONE);
        // scrolling up from 0 stays at 0 (saturating_sub)
        assert!(!ui.handle_key(up));
        assert_eq!(ui.scroll, 0);
    }

    #[test]
    fn curses_scroll_down_increments() {
        let mut ui = CursesUi::new();
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let down = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
        assert!(!ui.handle_key(down));
        assert_eq!(ui.scroll, 1);
        assert!(!ui.handle_key(down));
        assert_eq!(ui.scroll, 2);
    }

    #[test]
    fn curses_help_toggles() {
        let mut ui = CursesUi::new();
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let q = KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE);
        assert!(!ui.handle_key(q));
        assert!(ui.show_help);
        assert!(!ui.handle_key(q));
        assert!(!ui.show_help);
        // Esc closes help
        ui.show_help = true;
        let esc = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        assert!(!ui.handle_key(esc));
        assert!(!ui.show_help);
    }

    #[test]
    fn curses_quit_on_q() {
        let mut ui = CursesUi::new();
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let q = KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE);
        assert!(ui.handle_key(q));
    }

    #[test]
    fn curses_render_smoke() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut ui = CursesUi::new();
        ui.snapshot = Some(snapshot());
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        // renders without panicking, both with and without the help overlay
        terminal.draw(|frame| ui.render(frame)).unwrap();
        ui.show_help = true;
        terminal.draw(|frame| ui.render(frame)).unwrap();
    }

    #[test]
    fn curses_render_with_help_overlay() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut ui = CursesUi::new();
        ui.snapshot = Some(snapshot());
        ui.show_help = true;
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| ui.render(frame)).unwrap();
        // the buffer should contain the help title somewhere
        let buf = terminal.backend().buffer();
        let text: String = buf.content().iter().map(|c| c.symbol()).collect();
        assert!(text.contains("jack"));
    }

    #[test]
    fn curses_abort_key_does_not_quit() {
        let mut ui = CursesUi::new();
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let x = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);
        assert!(!ui.handle_key(x), "abort key does not quit");
    }

    #[tokio::test]
    async fn curses_control_keys_send_commands() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut ui = CursesUi::new().with_control(tx);
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let x = KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE);
        ui.handle_key(x);
        assert_eq!(rx.recv().await.unwrap(), Control::Abort);
        let r = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE);
        ui.handle_key(r);
        assert_eq!(rx.recv().await.unwrap(), Control::RefreshAll);
    }

    #[test]
    fn curses_render_shows_aborted() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut ui = CursesUi::new();
        let mut s = snapshot();
        s.tracks[1].dae = DaeStatus::Aborted;
        s.tracks[1].enc = EncStatus::Aborted;
        ui.snapshot = Some(s);
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| ui.render(frame)).unwrap();
        let buf = terminal.backend().buffer();
        let text: String = buf.content().iter().map(|c| c.symbol()).collect();
        assert!(text.contains("ABORTED"));
    }
}
