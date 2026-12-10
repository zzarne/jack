//! Web UI: a minimal reactive page plus a Server-Sent-Events stream.
//!
//! `--serve [ip:]port` starts an axum server that renders the same
//! [`StatusSnapshot`] stream the terminal UIs consume:
//!
//! - `GET /` serves a self-contained page (inline CSS/JS, no external assets)
//!   with the live ripping view and an editable settings form. A view toggle
//!   switches between the structured progress view and a TUI-emulation view
//!   (monospace, mirroring the curses layout); both render the same live
//!   `StatusSnapshot` and the choice persists in localStorage (view-only).
//! - `GET /events` streams JSON snapshots over SSE.
//! - `GET /api/status` returns the latest snapshot as JSON (`null` before the
//!   first one), so clients connecting mid-run or after completion still see
//!   current state without waiting for the next SSE update.
//! - `GET /cover` serves the fetched cover art (404 when none was fetched).
//! - `GET /api/settings` / `POST /api/settings` read and update the ripping
//!   settings; edits are validated with the same [`Options::apply_rc`] used by
//!   the rc files and persisted to the user rc (merging, not clobbering).
//! - `POST /api/control` with `{"action": "pause"|"resume"}` steers the running
//!   pipeline (mirrors the curses control keys) via the shared control channel.
//!
//! Bind failures surface synchronously from [`spawn`]; serve errors are logged
//! by the background task.

use std::collections::HashMap;
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, Json};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::Router;
use serde_json::{json, Map, Value};
use tokio::sync::broadcast;
use tokio_stream::{StreamExt, wrappers::BroadcastStream};

use crate::albumart::AlbumArt;
use crate::config::{Options, RcEntry};
use crate::pipeline::{Control, StatusSnapshot};

/// The editable ripping/encoding settings exposed by the web UI (rc keys).
const EDITABLE: &[&str] = &[
    "encoder_name",
    "vbr",
    "quality",
    "bitrate",
    "encoders",
    "rippers",
    "ripper_mode",
    "read_ahead",
    "nice",
    "max_load",
    "keep_wavs",
    "only_dae",
    "otf",
    "create_dirs",
    "artifacts_with_tracks",
    "rename_fmt",
    "dir_template",
    "append_year",
    "rename_fmt_va",
    "various",
    "unusable_chars",
    "replacement_chars",
    "set_tag",
    "fetch_albumart",
    "embed_albumart",
    "discogs_token",
];

/// Shared state for the web server.
pub struct WebState {
    status_tx: broadcast::Sender<StatusSnapshot>,
    /// User rc file that settings edits are persisted to.
    rc_path: PathBuf,
    /// Current options; edits are applied here and persisted to `rc_path`.
    opts: Mutex<Options>,
    /// Shared cover-art state served at `GET /cover` (`None` → 404); shared
    /// with the pipeline so a runtime art refresh updates what is served.
    art: Arc<Mutex<Option<AlbumArt>>>,
    /// Latest status snapshot, kept current by [`track_latest`] so
    /// `GET /api/status` can serve it to clients connecting at any time.
    latest: Mutex<Option<StatusSnapshot>>,
    /// Pipeline control sender so the web page can pause/resume/refresh the
    /// rip (a clone of the channel the curses UI also sends over).
    control_tx: tokio::sync::mpsc::UnboundedSender<Control>,
}

/// Parse `[ip:]port` into a [`SocketAddr`].
///
/// - `"2424"` → `0.0.0.0:2424` (all interfaces)
/// - `":2424"` → `0.0.0.0:2424`
/// - `"127.0.0.1:2424"` / `"localhost:2424"` → that address (hostnames resolve)
pub fn parse_serve_addr(spec: &str) -> anyhow::Result<SocketAddr> {
    let (host, port_str) = match spec.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() => (host, port),
        Some((_, port)) => ("0.0.0.0", port), // ":9000"
        None => ("0.0.0.0", spec),             // "9000"
    };
    let port: u16 = port_str
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid port '{port_str}' (expected [ip:]port, e.g. 2424)"))?;
    let mut addrs = format!("{host}:{port}")
        .to_socket_addrs()
        .map_err(|e| anyhow::anyhow!("cannot resolve '{host}': {e}"))?;
    addrs
        .next()
        .ok_or_else(|| anyhow::anyhow!("no addresses found for '{host}'"))
}

/// Bind `addr` and spawn the web server task. Returns the join handle; the
/// process may exit without awaiting it (the server dies with the process).
///
/// `art` (shared with the pipeline) is served at `GET /cover` for the page to
/// show; a runtime art refresh updates it in place.
pub fn spawn(
    addr: SocketAddr,
    status_tx: broadcast::Sender<StatusSnapshot>,
    rc_path: PathBuf,
    opts: Options,
    art: Arc<Mutex<Option<AlbumArt>>>,
    control_tx: tokio::sync::mpsc::UnboundedSender<Control>,
) -> std::io::Result<tokio::task::JoinHandle<()>> {
    let listener = std::net::TcpListener::bind(addr)?;
    listener.set_nonblocking(true)?;
    let listener = tokio::net::TcpListener::from_std(listener)?;
    let latest_rx = status_tx.subscribe();
    let state = Arc::new(WebState {
        status_tx,
        rc_path,
        opts: Mutex::new(opts),
        art,
        latest: Mutex::new(None),
        control_tx,
    });
    // Keep the latest snapshot available for clients connecting after the
    // pipeline has started (or already finished); the SSE stream alone only
    // delivers updates emitted after a client subscribes.
    let tracker = state.clone();
    tokio::spawn(async move {
        track_latest(latest_rx, &tracker.latest).await;
    });
    let app = Router::new()
        .route("/", get(index))
        .route("/events", get(events))
        .route("/cover", get(cover))
        .route("/api/status", get(get_status))
        .route("/api/control", post(post_control))
        .route(
            "/api/settings",
            get(get_settings).post(post_settings),
        )
        .with_state(state);
    Ok(tokio::spawn(async move {
        eprintln!("web UI: http://{addr}");
        if let Err(e) = axum::serve(listener, app).await {
            eprintln!(" *warning* web UI: {e}");
        }
    }))
}

/// The self-contained reactive page: live ripping view + settings form.
async fn index() -> Html<&'static str> {
    Html(PAGE)
}

/// Serve the fetched cover art (if any) with its MIME type; 404 when no art
/// was fetched, so the page can simply hide the `<img>` on error. Reads the
/// shared art state, so a runtime art refresh is reflected immediately.
async fn cover(State(state): State<Arc<WebState>>) -> impl axum::response::IntoResponse {
    let guard = state.art.lock().unwrap();
    match guard.as_ref() {
        Some(art) => {
            let mime = if art.mime == "image/png" {
                "image/png"
            } else {
                "image/jpeg"
            };
            (
                StatusCode::OK,
                [(axum::http::header::CONTENT_TYPE, mime)],
                art.data.clone(),
            )
        }
        None => (
            StatusCode::NOT_FOUND,
            [(axum::http::header::CONTENT_TYPE, "text/plain")],
            b"no cover art".to_vec(),
        ),
    }
}

/// SSE stream of status snapshots. Each client gets a fresh receiver so
/// connections do not compete with each other.
async fn events(
    State(state): State<std::sync::Arc<WebState>>,
) -> Sse<impl tokio_stream::Stream<Item = Result<Event, std::convert::Infallible>>> {
    let rx = state.status_tx.subscribe();
    let stream = BroadcastStream::new(rx)
        // skip snapshots dropped because the client lagged behind
        .filter_map(|item| item.ok())
        .map(|snapshot| {
            Event::default()
                .json_data(&snapshot)
                .unwrap_or_else(|_| Event::default().data("{}"))
        })
        .map(Ok);
    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// The latest status snapshot as JSON (`null` until the first snapshot is
/// emitted), so the page can render current state immediately instead of
/// waiting for the next SSE update.
async fn get_status(State(state): State<std::sync::Arc<WebState>>) -> Json<Value> {
    match state.latest.lock().unwrap().as_ref() {
        Some(snap) => Json(serde_json::to_value(snap).unwrap_or(Value::Null)),
        None => Json(Value::Null),
    }
}

/// Store each snapshot from `rx` into `latest` as it arrives, so
/// [`get_status`] can serve current state to clients connecting at any time.
async fn track_latest(
    mut rx: broadcast::Receiver<StatusSnapshot>,
    latest: &Mutex<Option<StatusSnapshot>>,
) {
    while let Ok(snap) = rx.recv().await {
        *latest.lock().unwrap() = Some(snap);
    }
}

/// Current settings as a JSON object (rc key → string value).
async fn get_settings(State(state): State<std::sync::Arc<WebState>>) -> Json<Value> {
    let opts = state.opts.lock().unwrap();
    Json(Value::Object(settings_map(&opts)))
}

/// Update settings from a JSON object (rc key → string value). Edits are
/// validated with [`Options::apply_rc`] and persisted to the user rc; an
/// invalid value rejects the whole batch (400) without changing anything.
async fn post_settings(
    State(state): State<std::sync::Arc<WebState>>,
    Json(edits): Json<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    // validate + apply to a copy; commit only if every edit is valid
    let mut new_opts = state.opts.lock().unwrap().clone();
    let mut errors = Vec::new();
    let mut applied: Vec<RcEntry> = Vec::new();
    for (key, value) in &edits {
        if !EDITABLE.contains(&key.as_str()) {
            errors.push(format!("unknown option '{key}'"));
            continue;
        }
        match new_opts.apply_rc(&RcEntry::new(key.clone(), Some(value.clone()))) {
            Ok(()) => applied.push(RcEntry::new(key.clone(), Some(value.clone()))),
            Err(e) => errors.push(e),
        }
    }
    if !errors.is_empty() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "errors": errors })),
        ));
    }
    // persist (merge into the existing rc, preserving other entries)
    if let Err(e) = persist_settings(&state.rc_path, &applied) {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "errors": [format!("rc write: {e}")] })),
        ));
    }
    // commit the new options
    let settings = Value::Object(settings_map(&new_opts));
    *state.opts.lock().unwrap() = new_opts;
    Ok(Json(json!({ "ok": true, "settings": settings })))
}

/// Pipeline control from the web page: `{"action": "pause"|"resume"|
/// "refresh_meta"|"refresh_art"}` sends the matching [`Control`] command to the
/// pipeline (mirrors the curses keys; a refresh forces a fresh query/fetch).
async fn post_control(
    State(state): State<Arc<WebState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let action = body.get("action").and_then(|v| v.as_str()).unwrap_or("");
    let cmd = match action {
        "pause" => Control::Pause,
        "resume" => Control::Resume,
        "refresh_meta" => Control::RefreshMeta,
        "refresh_art" => Control::RefreshArt,
        _ => {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "errors": [
                        "action must be 'pause', 'resume', 'refresh_meta', or 'refresh_art'"
                    ]
                })),
            ))
        }
    };
    state
        .control_tx
        .send(cmd)
        .map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "errors": [format!("send: {e}")] })),
            )
        })?;
    Ok(Json(json!({ "ok": true, "action": action })))
}

/// Build the settings JSON object (editable keys → current values).
fn settings_map(opts: &Options) -> Map<String, Value> {
    let mut map = Map::new();
    for key in EDITABLE {
        if let Some(value) = opts.get(key) {
            map.insert((*key).to_string(), Value::String(value));
        }
    }
    map
}

/// Merge edited entries into the existing rc file (creating it if absent),
/// preserving any other entries already present.
fn persist_settings(rc_path: &PathBuf, edits: &[RcEntry]) -> Result<(), crate::config::ConfigError> {
    let mut entries = std::fs::read_to_string(rc_path)
        .map(|text| crate::config::parse_rc(&text).entries)
        .unwrap_or_default();
    for edit in edits {
        match entries.iter_mut().find(|e| e.key == edit.key) {
            Some(e) => e.value = edit.value.clone(),
            None => entries.push(edit.clone()),
        }
    }
    crate::config::write_rc(rc_path, &entries)
}

/// The page markup. Kept as a const so the web slice has no template assets.
const PAGE: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>jack</title>
<style>
:root { color-scheme: dark; }
body { font: 14px/1.5 ui-monospace, monospace; background: #111; color: #ddd;
       margin: 2rem auto; max-width: 46rem; padding: 0 1rem; }
h1 { font-size: 1.1rem; font-weight: 600; color: #9cf; }
h2 { font-size: 1rem; font-weight: 600; color: #9cf; margin-top: 2rem; }
table { border-collapse: collapse; width: 100%; margin: 1rem 0; }
td, th { padding: .3rem .5rem; border-bottom: 1px solid #333; text-align: left; }
.badge { padding: .1rem .5rem; border-radius: .6rem; font-size: .8rem; }
.pending { background: #333; color: #999; }
.reading, .encoding { background: #7a5b00; color: #ffd75e; }
.done { background: #1d4d1d; color: #7ee787; }
.failed { background: #6e1f1f; color: #ff7b72; }
.pulse { animation: pulse 1.2s infinite; }
@keyframes pulse { 50% { opacity: .5; } }
#sum { color: #999; }
.controls { margin: .6rem 0; }
.controls button { margin-right: .4rem; }
.banner { display: flex; justify-content: space-between; align-items: center;
          gap: .6rem; background: #6e1f1f; color: #ff7b72; border: 1px solid #a33;
          border-radius: .3rem; padding: .4rem .7rem; margin: .6rem 0; }
.banner button { background: transparent; color: #ff7b72; border: 0; font: inherit;
          cursor: pointer; padding: 0 .3rem; font-size: 1.1rem; }
#cover { display: none; max-width: 300px; max-height: 300px; border-radius: .3rem;
         margin: 1rem 0; }
form { display: grid; grid-template-columns: max-content 1fr; gap: .4rem .8rem;
       align-items: center; }
form label { color: #bbb; }
form input[type=text], form input[type=number], form select {
       background: #222; color: #ddd; border: 1px solid #444; padding: .2rem .4rem;
       font: inherit; width: 12rem; }
form .wide { grid-column: 1 / -1; }
button { background: #1d4d8f; color: #fff; border: 0; padding: .4rem .8rem;
         font: inherit; cursor: pointer; border-radius: .3rem; }
#settings-status { margin-left: .6rem; }
.topbar { display: flex; justify-content: space-between; align-items: center;
          flex-wrap: wrap; gap: .6rem; margin-bottom: .8rem; }
.view-toggle { display: inline-flex; border: 1px solid #444; border-radius: .3rem;
          overflow: hidden; }
.view-btn { background: #222; color: #bbb; border: 0; padding: .3rem .9rem;
          font: inherit; cursor: pointer; border-radius: 0; }
.view-btn.active { background: #1d4d8f; color: #fff; }
.tui { border: 1px solid #444; border-radius: .3rem; overflow: hidden; margin: 1rem 0; }
.tui-header, .tui-footer { background: #ccc; color: #111; padding: .25rem .6rem;
          white-space: pre; font-weight: 600; }
.tui-sub { background: #1a1a1a; color: #999; padding: .15rem .6rem; white-space: pre; }
.tui-pad { background: #111; color: #ddd; padding: .4rem .6rem; white-space: pre;
          min-height: 9rem; overflow-x: auto; }
.tui-pad .active { color: #ffd75e; }
</style>
</head>
<body>
<div class="topbar">
  <div class="view-toggle" role="group" aria-label="view mode">
    <button id="btn-view-progress" class="view-btn active" type="button">Progress</button>
    <button id="btn-view-tui" class="view-btn" type="button">TUI</button>
  </div>
  <div class="controls">
    <button id="btn-control" type="button">Pause</button>
    <button id="btn-refresh-meta" type="button">Refresh meta</button>
    <button id="btn-refresh-art" type="button">Refresh art</button>
  </div>
</div>

<div id="banner" class="banner" style="display:none" role="alert">
  <span id="banner-msg"></span>
  <button id="banner-close" type="button" aria-label="dismiss">&times;</button>
</div>

<div id="view-progress">
  <h1 id="hdr">jack</h1>
  <div id="sum"></div>
  <img id="cover" src="/cover" alt="cover art" onload="this.style.display='block'">
  <table>
  <thead><tr><th>#</th><th>track</th><th>DAE</th><th>ENC</th></tr></thead>
  <tbody id="tracks"></tbody>
  </table>
</div>

<div id="view-tui" style="display:none">
  <div class="tui">
    <div class="tui-header" id="tui-header">jack</div>
    <div class="tui-sub" id="tui-sub"></div>
    <div class="tui-pad" id="tui-pad"></div>
    <div class="tui-footer" id="tui-footer"></div>
  </div>
</div>

<h2>Settings</h2>
<form id="settings-form">
  <label for="f-encoder_name">encoder</label>
  <input id="f-encoder_name" name="encoder_name" type="text">
  <label for="f-quality">quality (VBR, -1..10)</label>
  <input id="f-quality" name="quality" type="number" min="-1" max="10">
  <label for="f-bitrate">bitrate (CBR, kbit/s)</label>
  <input id="f-bitrate" name="bitrate" type="number" min="1">
  <label for="f-encoders">encoders (parallel)</label>
  <input id="f-encoders" name="encoders" type="number" min="1">
  <label for="f-rippers">rippers (parallel)</label>
  <input id="f-rippers" name="rippers" type="number" min="1">
  <label for="f-ripper_mode">ripper backend</label>
  <select id="f-ripper_mode" name="ripper_mode">
    <option value="lib">lib (in-process)</option>
    <option value="binary">binary (external program)</option>
  </select>
  <label for="f-nice">nice level</label>
  <input id="f-nice" name="nice" type="number">
  <label for="f-max_load">max load</label>
  <input id="f-max_load" name="max_load" type="number" step="0.1">
  <label for="f-vbr">variable bitrate</label>
  <input id="f-vbr" name="vbr" type="checkbox">
  <label for="f-keep_wavs">keep WAVs</label>
  <input id="f-keep_wavs" name="keep_wavs" type="checkbox">
  <label for="f-artifacts_with_tracks" class="wide">artifacts with tracks (progress/toc/metadata/art in the album dir, as the original; off = at the workdir root, metadata/art cache-only)</label>
  <input id="f-artifacts_with_tracks" name="artifacts_with_tracks" type="checkbox">
  <label for="f-set_tag">write tags</label>
  <input id="f-set_tag" name="set_tag" type="checkbox">
  <label for="f-fetch_albumart">fetch cover art</label>
  <input id="f-fetch_albumart" name="fetch_albumart" type="checkbox">
  <label for="f-embed_albumart">embed cover art</label>
  <input id="f-embed_albumart" name="embed_albumart" type="checkbox">
  <label for="f-discogs_token" class="wide">Discogs token (cover-art fallback; empty disables)</label>
  <input id="f-discogs_token" name="discogs_token" type="text" class="wide">
  <label for="f-rename_fmt" class="wide">naming template (%a artist, %l album, %n number, %t title, %y year, %Y smart year, %g genre)</label>
  <input id="f-rename_fmt" name="rename_fmt" type="text" class="wide">
  <label for="f-dir_template" class="wide">directory template (%a artist, %l album; / separates levels, empty = flat)</label>
  <input id="f-dir_template" name="dir_template" type="text" class="wide">
  <label for="f-append_year" class="wide">append year (string %Y expands to when a year is known; empty = no year)</label>
  <input id="f-append_year" name="append_year" type="text" class="wide">
  <label for="f-rename_fmt_va" class="wide">VA naming template (Various Artists compilations; same placeholders)</label>
  <input id="f-rename_fmt_va" name="rename_fmt_va" type="text" class="wide">
  <label for="f-various">various artists (force VA naming)</label>
  <input id="f-various" name="various" type="checkbox">
  <label for="f-unusable_chars" class="wide">unusable chars (comma-separated; /regex/ entries are regexes)</label>
  <input id="f-unusable_chars" name="unusable_chars" type="text" class="wide">
  <label for="f-replacement_chars" class="wide">replacement chars (positionally paired; shorter list is stretched)</label>
  <input id="f-replacement_chars" name="replacement_chars" type="text" class="wide">
  <div class="wide">
    <button type="submit">Save settings</button>
    <span id="settings-status"></span>
  </div>
</form>

<script>
// render current state immediately (the pipeline may have started — or
// finished — before this page was opened), then follow live SSE updates
fetch('/api/status').then(r => r.json()).then(s => {
  if (s && s.tracks) render(s);
}).catch(() => {});
// live ripping view over SSE
const es = new EventSource('/events');
es.onmessage = e => render(JSON.parse(e.data));
es.onerror = () => {
  document.getElementById('sum').textContent += ' — stream closed';
  es.close();
};
function badge(s) {
  const b = document.createElement('span');
  b.className = 'badge ' + s + ((s === 'reading' || s === 'encoding') ? ' pulse' : '');
  b.textContent = s;
  return b;
}

// view mode: 'progress' (structured table) or 'tui' (terminal emulation);
// view-only — the toggle changes presentation, not pipeline behaviour
let viewMode = localStorage.getItem('jack-view-mode') || 'progress';
let lastSnapshot = null;
let spinTick = 0;
const SPINNERS = ['|', '/', '-', '\\'];

function setView(mode) {
  viewMode = mode;
  localStorage.setItem('jack-view-mode', mode);
  document.getElementById('view-progress').style.display = mode === 'progress' ? '' : 'none';
  document.getElementById('view-tui').style.display = mode === 'tui' ? '' : 'none';
  document.getElementById('btn-view-progress').classList.toggle('active', mode === 'progress');
  document.getElementById('btn-view-tui').classList.toggle('active', mode === 'tui');
}
document.getElementById('btn-view-progress').addEventListener('click', () => setView('progress'));
document.getElementById('btn-view-tui').addEventListener('click', () => setView('tui'));
setView(viewMode); // restore the persisted view mode on load

// animate the TUI footer spinner while that view is showing
setInterval(() => {
  spinTick++;
  if (viewMode === 'tui' && lastSnapshot) renderTuiFooter(lastSnapshot);
}, 150);

function render(s) {
  lastSnapshot = s;
  renderProgress(s);
  renderTui(s);
  renderBanner(s);
}
// error banner: show `last_error` until dismissed or cleared by a success
let dismissedError = null;
function renderBanner(s) {
  const banner = document.getElementById('banner');
  const msg = document.getElementById('banner-msg');
  if (!s.last_error) {
    dismissedError = null; // cleared: a future error will show again
    banner.style.display = 'none';
  } else if (s.last_error !== dismissedError) {
    msg.textContent = s.last_error;
    banner.style.display = 'flex';
  } else {
    banner.style.display = 'none';
  }
}
function renderProgress(s) {
  document.getElementById('hdr').textContent = s.release
    ? s.release.artist + ' — ' + s.release.album + '  [' + s.disc_id + ']'
    : 'jack  [' + s.disc_id + ']';
  const tb = document.getElementById('tracks');
  tb.textContent = '';
  let dae = 0, enc = 0, err = 0;
  for (const t of s.tracks) {
    if (t.dae === 'done') dae++;
    if (t.enc === 'done') enc++;
    if (t.dae === 'failed' || t.enc === 'failed') err++;
    const tr = tb.insertRow();
    tr.insertCell().textContent = t.number;
    tr.insertCell().textContent = t.name;
    tr.insertCell().appendChild(badge(t.dae));
    tr.insertCell().appendChild(badge(t.enc));
  }
  document.getElementById('sum').textContent =
    'DAE ' + dae + '/' + s.tracks.length + ' · ENC ' + enc + '/' + s.tracks.length +
    ' · errors ' + err;
}
function renderTui(s) {
  // header bar (mirrors the curses reverse-video header)
  document.getElementById('tui-header').textContent = s.release
    ? ' jack — ' + s.release.artist + ' — ' + s.release.album + '  [' + s.disc_id + ']'
    : ' jack  [' + s.disc_id + ']';
  // subtitle: track count / year / genre, or the workdir
  let sub;
  if (s.release) {
    sub = ' ' + s.tracks.length + ' tracks';
    if (s.release.year) sub += ' · ' + s.release.year;
    if (s.release.genre) sub += ' · ' + s.release.genre;
  } else {
    sub = ' workdir: ' + s.workdir;
  }
  document.getElementById('tui-sub').textContent = sub;
  // track pad: one monospace line per track (curses column layout)
  const pad = document.getElementById('tui-pad');
  pad.textContent = '';
  for (const t of s.tracks) {
    const div = document.createElement('div');
    div.textContent =
      String(t.number).padStart(2) + ' ' +
      t.name.padEnd(28) + ' ' +
      t.dae.padEnd(10) + ' ' +
      t.enc;
    if (t.dae === 'reading' || t.enc === 'encoding') div.className = 'active';
    pad.appendChild(div);
  }
  renderTuiFooter(s);
}
function renderTuiFooter(s) {
  let dae = 0, enc = 0, err = 0;
  for (const t of s.tracks) {
    if (t.dae === 'done') dae++;
    if (t.enc === 'done') enc++;
    if (t.dae === 'failed' || t.enc === 'failed') err++;
  }
  const face = err > 0 ? ':-[' : ':-)';
  const spin = SPINNERS[spinTick % SPINNERS.length];
  document.getElementById('tui-footer').textContent =
    ' ' + spin + ' DAE:' + dae + '/' + s.tracks.length +
    ' ENC:' + enc + '/' + s.tracks.length +
    ' errors:' + err + ' ' + face + (paused ? ' PAUSED' : '') +
    '   [space] pause';
}

// pause/resume toggle (mirrors the curses control keys)
let paused = false;
const btnControl = document.getElementById('btn-control');
btnControl.addEventListener('click', async () => {
  const action = paused ? 'resume' : 'pause';
  try {
    const res = await fetch('/api/control', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ action }),
    });
    if (res.ok) {
      paused = !paused;
      btnControl.textContent = paused ? 'Resume' : 'Pause';
    }
  } catch (err) { /* keep current state on network error */ }
});

// refresh buttons: force a fresh metadata query / cover-art fetch (the banner
// reflects the outcome — an error keeps the previous metadata/art)
function sendControl(action) {
  return fetch('/api/control', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ action }),
  });
}
document.getElementById('btn-refresh-meta').addEventListener('click', () => {
  sendControl('refresh_meta').catch(() => {});
});
document.getElementById('btn-refresh-art').addEventListener('click', () => {
  sendControl('refresh_art').catch(() => {});
});
document.getElementById('banner-close').addEventListener('click', () => {
  dismissedError = lastSnapshot ? lastSnapshot.last_error : null;
  document.getElementById('banner').style.display = 'none';
});

// settings form: prefill from the server, submit edits back
fetch('/api/settings').then(r => r.json()).then(s => {
  for (const [k, v] of Object.entries(s)) {
    const el = document.getElementById('f-' + k);
    if (!el) continue;
    if (el.type === 'checkbox') el.checked = (v === 'true');
    else el.value = v;
  }
}).catch(() => {});
document.getElementById('settings-form').addEventListener('submit', async e => {
  e.preventDefault();
  const status = document.getElementById('settings-status');
  const edits = {};
  for (const el of document.querySelectorAll('#settings-form [name]')) {
    edits[el.name] = el.type === 'checkbox' ? (el.checked ? 'true' : 'false') : el.value;
  }
  try {
    const res = await fetch('/api/settings', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(edits),
    });
    const data = await res.json();
    if (res.ok) {
      status.textContent = 'saved';
      status.style.color = '#7ee787';
    } else {
      status.textContent = (data.errors || ['error']).join('; ');
      status.style.color = '#ff7b72';
    }
  } catch (err) {
    status.textContent = String(err);
    status.style.color = '#ff7b72';
  }
});
</script>
</body>
</html>
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serve_addr_port_only() {
        let addr = parse_serve_addr("2424").unwrap();
        assert_eq!(addr.ip().to_string(), "0.0.0.0");
        assert_eq!(addr.port(), 2424);
    }

    #[test]
    fn serve_addr_leading_colon() {
        let addr = parse_serve_addr(":9000").unwrap();
        assert_eq!(addr.ip().to_string(), "0.0.0.0");
        assert_eq!(addr.port(), 9000);
    }

    #[test]
    fn serve_addr_ip_port() {
        let addr = parse_serve_addr("127.0.0.1:8080").unwrap();
        assert_eq!(addr.to_string(), "127.0.0.1:8080");
    }

    #[test]
    fn serve_addr_hostname() {
        let addr = parse_serve_addr("localhost:2424").unwrap();
        assert_eq!(addr.port(), 2424);
        assert!(addr.ip().is_loopback());
    }

    #[test]
    fn serve_addr_invalid() {
        assert!(parse_serve_addr("no-port").is_err());
        assert!(parse_serve_addr("0.0.0.0:99999").is_err());
        assert!(parse_serve_addr("").is_err());
    }

    #[test]
    fn serve_addr_ipv6() {
        // ":::2424" → host "::" (IPv6 unspecified), port 2424
        let addr = parse_serve_addr(":::2424").unwrap();
        assert_eq!(addr.port(), 2424);
    }

    #[test]
    fn page_has_view_toggle_and_tui() {
        // the view toggle + TUI-emulation view must be present on the page
        assert!(PAGE.contains("btn-view-progress"));
        assert!(PAGE.contains("btn-view-tui"));
        assert!(PAGE.contains("id=\"view-progress\""));
        assert!(PAGE.contains("id=\"view-tui\""));
        // the TUI emulation mirrors the curses layout (header/pad/footer)
        assert!(PAGE.contains("id=\"tui-header\""));
        assert!(PAGE.contains("id=\"tui-pad\""));
        assert!(PAGE.contains("id=\"tui-footer\""));
        // the chosen view mode persists across reloads
        assert!(PAGE.contains("jack-view-mode"));
        // both views render the same live snapshot
        assert!(PAGE.contains("function renderTui"));
        assert!(PAGE.contains("function renderProgress"));
    }

    #[test]
    fn page_has_refresh_controls_and_banner() {
        // the two refresh buttons (meta + art) and the error banner are present
        assert!(PAGE.contains("btn-refresh-meta"));
        assert!(PAGE.contains("btn-refresh-art"));
        assert!(PAGE.contains("id=\"banner\""));
        assert!(PAGE.contains("function renderBanner"));
        // the refresh actions are wired to POST /api/control
        assert!(PAGE.contains("refresh_meta"));
        assert!(PAGE.contains("refresh_art"));
    }

    #[test]
    fn snapshot_serializes_for_sse() {
        use crate::config::MetadataServer;
        use crate::metadata::Release;
        use crate::pipeline::{TrackReport, TrackStatus};
        use crate::todo::{DaeStatus, EncStatus};

        let snap = StatusSnapshot {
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
                ..Default::default()
            }),
            tracks: vec![TrackStatus {
                number: 1,
                name: "track_01".into(),
                dae: DaeStatus::Reading,
                enc: EncStatus::Queued,
                path: None,
            }],
            last_error: None,
        };
        let text = serde_json::to_string(&snap).unwrap();
        assert!(text.contains("\"disc_id\":\"p1.XXX\""));
        assert!(text.contains("\"dae\":\"reading\""));
        assert!(text.contains("\"enc\":\"queued\""));
        // the same shape the Report carries to the UIs
        let _ = TrackReport {
            number: 1,
            name: "track_01".into(),
            dae: DaeStatus::Done,
            enc: EncStatus::Done,
        };
    }

    #[tokio::test]
    async fn status_endpoint_serves_latest_snapshot() {
        let (tx, rx) = broadcast::channel(4);
        let send_tx = tx.clone();
        let (control_tx, _control_rx) = tokio::sync::mpsc::unbounded_channel();
        let state = std::sync::Arc::new(WebState {
            status_tx: tx,
            rc_path: PathBuf::from("/tmp/jackrs-web-status-test"),
            opts: Mutex::new(Options::default()),
            art: Arc::new(Mutex::new(None)),
            latest: Mutex::new(None),
            control_tx,
        });
        // nothing streamed yet → null
        let Json(v) = get_status(State(state.clone())).await;
        assert!(v.is_null());
        // the tracker stores each snapshot as it arrives
        let tracker = state.clone();
        tokio::spawn(async move {
            track_latest(rx, &tracker.latest).await;
        });
        send_tx
            .send(StatusSnapshot {
                workdir: "/w".into(),
                disc_id: "p1.STATUS".into(),
                release: None,
                tracks: vec![],
                last_error: None,
            })
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while state.latest.lock().unwrap().is_none() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("snapshot not stored within 2s");
        let Json(v) = get_status(State(state.clone())).await;
        assert_eq!(v["disc_id"], "p1.STATUS");
    }

    #[tokio::test]
    async fn control_endpoint_sends_commands() {
        let (tx, _rx) = broadcast::channel(4);
        let (control_tx, mut control_rx) = tokio::sync::mpsc::unbounded_channel();
        let state = std::sync::Arc::new(WebState {
            status_tx: tx,
            rc_path: PathBuf::from("/tmp/jackrs-web-control-test"),
            opts: Mutex::new(Options::default()),
            art: Arc::new(Mutex::new(None)),
            latest: Mutex::new(None),
            control_tx,
        });
        // pause → Control::Pause reaches the pipeline
        let Json(v) = post_control(State(state.clone()), Json(json!({ "action": "pause" })))
            .await
            .unwrap();
        assert_eq!(v["action"], "pause");
        assert!(matches!(control_rx.recv().await.unwrap(), Control::Pause));
        // resume → Control::Resume
        let Json(v) = post_control(State(state.clone()), Json(json!({ "action": "resume" })))
            .await
            .unwrap();
        assert_eq!(v["action"], "resume");
        assert!(matches!(control_rx.recv().await.unwrap(), Control::Resume));
        // unknown action → 400
        match post_control(State(state.clone()), Json(json!({ "action": "skip" }))).await {
            Err((status, _)) => assert_eq!(status, StatusCode::BAD_REQUEST),
            Ok(_) => panic!("unknown action should be rejected"),
        }
    }

    #[tokio::test]
    async fn control_endpoint_refresh_actions() {
        let (tx, _rx) = broadcast::channel(4);
        let (control_tx, mut control_rx) = tokio::sync::mpsc::unbounded_channel();
        let state = Arc::new(WebState {
            status_tx: tx,
            rc_path: PathBuf::from("/tmp/jackrs-web-refresh-test"),
            opts: Mutex::new(Options::default()),
            art: Arc::new(Mutex::new(None)),
            latest: Mutex::new(None),
            control_tx,
        });
        // refresh_meta → Control::RefreshMeta reaches the pipeline
        let Json(v) =
            post_control(State(state.clone()), Json(json!({ "action": "refresh_meta" })))
                .await
                .unwrap();
        assert_eq!(v["action"], "refresh_meta");
        assert!(matches!(
            control_rx.recv().await.unwrap(),
            Control::RefreshMeta
        ));
        // refresh_art → Control::RefreshArt
        let Json(v) =
            post_control(State(state.clone()), Json(json!({ "action": "refresh_art" })))
                .await
                .unwrap();
        assert_eq!(v["action"], "refresh_art");
        assert!(matches!(
            control_rx.recv().await.unwrap(),
            Control::RefreshArt
        ));
    }

    #[test]
    fn settings_map_has_editable_keys() {
        let opts = Options::default();
        let map = settings_map(&opts);
        for key in EDITABLE {
            assert!(map.contains_key(*key), "missing editable key {key}");
        }
        // values are strings (rc format)
        assert_eq!(map["encoder_name"], Value::String("oggenc".into()));
    }

    #[test]
    fn naming_keys_validate_and_apply() {
        // the four naming keys are exposed by the web UI ...
        for key in ["rename_fmt_va", "various", "unusable_chars", "replacement_chars"] {
            assert!(EDITABLE.contains(&key), "missing editable key {key}");
        }
        // ... and the post_settings validation path (EDITABLE filter +
        // apply_rc) accepts representative values, retaining them
        let mut opts = Options::default();
        let edits = [
            ("rename_fmt_va", "%n.%a - %t"),
            ("various", "true"),
            ("unusable_chars", "['/', ' ', '/\\s+/']"),
            ("replacement_chars", "['_', '-', '_']"),
        ];
        for (key, value) in edits {
            opts.apply_rc(&RcEntry::new(key.to_string(), Some(value.to_string())))
                .unwrap_or_else(|e| panic!("apply_rc failed for {key}: {e}"));
        }
        assert_eq!(opts.rename_fmt_va, "%n.%a - %t");
        assert!(opts.various);
        assert_eq!(opts.unusable_chars, vec!["/", " ", "/\\s+/"]);
        assert_eq!(opts.replacement_chars, vec!["_", "-", "_"]);
    }

    #[test]
    fn persist_settings_merges_into_existing_rc() {
        let dir = std::env::temp_dir().join(format!("jackrs-web-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let rc = dir.join("jack4rc");
        // seed an rc with an unrelated entry that must survive
        std::fs::write(
            &rc,
            "#jackrc-version:31\nripper: cdrdao\nsearch: [music]\n",
        )
        .unwrap();

        let edits = vec![
            RcEntry::new("encoder_name", Some("flac".into())),
            RcEntry::new("quality", Some("7".into())),
        ];
        persist_settings(&rc, &edits).unwrap();

        let text = std::fs::read_to_string(&rc).unwrap();
        // edited keys present
        assert!(text.contains("encoder_name: flac"));
        assert!(text.contains("quality: 7"));
        // unrelated entries preserved
        assert!(text.contains("ripper: cdrdao"));
        assert!(text.contains("search: [music]"));
        // version line preserved by write_rc
        assert!(text.contains("#jackrc-version:31"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn persist_settings_updates_existing_key() {
        let dir = std::env::temp_dir().join(format!("jackrs-web2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let rc = dir.join("jack4rc");
        std::fs::write(&rc, "#jackrc-version:31\nencoder_name: oggenc\n").unwrap();

        let edits = vec![RcEntry::new("encoder_name", Some("lame".into()))];
        persist_settings(&rc, &edits).unwrap();

        let text = std::fs::read_to_string(&rc).unwrap();
        assert!(text.contains("encoder_name: lame"));
        assert!(!text.contains("encoder_name: oggenc"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}