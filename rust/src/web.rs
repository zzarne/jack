//! Web UI: a multi-rip, tab-driven page over a [`SessionManager`].
//!
//! `--serve [ip:]port` starts an axum server. The session owns the global
//! config plus a list of rip tabs (one per disc); the page renders a tab bar
//! (a global settings tab plus one tab per disc) and drives the session:
//!
//! - `GET /` serves a self-contained page (inline CSS/JS, no external assets).
//!   The **global** tab edits the full settings set; a **disc** tab shows that
//!   rip's live view (Progress/TUI toggle) plus its rip-relevant settings.
//! - `GET /api/tabs` lists the tabs (tab bar); `POST /api/tabs` adds one
//!   (reads the configured TOC source — the `+` button); `DELETE /api/tabs/{disc}`
//!   closes one (the `x`, cancelling a current rip).
//! - `GET /api/status?disc=` returns that tab's latest snapshot (`null` before
//!   the first); `GET /api/events?disc=` streams snapshots over SSE.
//! - `GET /cover?disc=` serves the tab's cover art (404 when none).
//! - `POST /api/control` with `{"action": …, "disc": …}` steers a rip
//!   (`start`/`abort`/`refresh_meta`/`refresh_art`).
//! - `GET`/`POST /api/settings` (optional `?disc=`) read/update settings; a
//!   disc edit is transient (seeded from the global), a global edit persists to
//!   the user rc (merging, not clobbering).
//!
//! Bind failures surface synchronously from [`spawn`]; serve errors are logged
//! by the background task.

use std::collections::HashMap;
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, Json};
use axum::routing::{delete, get, post};
use serde_json::{Value, json};
use tokio_stream::{StreamExt, wrappers::BroadcastStream};

use crate::pipeline::Control;
use crate::session::{SessionError, SessionManager, SettingsError};

/// Shared state for the web server: the session it drives.
pub struct WebState {
    pub session: Arc<SessionManager>,
}

/// Parse `[ip:]port` into a [`SocketAddr`].
///
/// - `"2424"` → `0.0.0.0:2424` (all interfaces)
/// - `":2424"` → `0.0.0.0:2424`
/// - `"127.0.0.1:2424"` / `"localhost:2424"` → that address (hostnames resolve)
pub fn parse_serve_addr(spec: &str) -> anyhow::Result<SocketAddr> {
    let (host, port_str) = match spec.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() => (host, port),
        Some((_, port)) => ("0.0.0.0", port), // ":2424"
        None => ("0.0.0.0", spec),            // "2424"
    };
    let port: u16 = port_str.trim().parse().map_err(|_| {
        anyhow::anyhow!("invalid port '{port_str}' (expected [ip:]port, e.g. 2424)")
    })?;
    let mut addrs = format!("{host}:{port}")
        .to_socket_addrs()
        .map_err(|e| anyhow::anyhow!("cannot resolve '{host}': {e}"))?;
    addrs
        .next()
        .ok_or_else(|| anyhow::anyhow!("no addresses found for '{host}'"))
}

/// Bind `addr` and spawn the web server task. Returns the join handle; the
/// process may exit without awaiting it (the server dies with the process).
pub fn spawn(
    addr: SocketAddr,
    session: Arc<SessionManager>,
) -> std::io::Result<tokio::task::JoinHandle<()>> {
    let listener = std::net::TcpListener::bind(addr)?;
    listener.set_nonblocking(true)?;
    let listener = tokio::net::TcpListener::from_std(listener)?;
    let state = Arc::new(WebState { session });
    let app = Router::new()
        .route("/", get(index))
        .route("/api/tabs", get(list_tabs).post(add_tab))
        .route("/api/tabs/{disc}", delete(close_tab))
        .route("/api/status", get(get_status))
        .route("/api/events", get(events))
        .route("/cover", get(cover))
        .route("/api/control", post(post_control))
        .route("/api/select", post(post_select))
        .route("/api/track-details", get(get_track_details))
        .route("/api/settings", get(get_settings).post(post_settings))
        .with_state(state);
    Ok(tokio::spawn(async move {
        eprintln!("web UI: http://{addr}");
        if let Err(e) = axum::serve(listener, app).await {
            eprintln!(" *warning* web UI: {e}");
        }
    }))
}

/// The self-contained reactive page: tab bar + per-tab views + settings form.
async fn index() -> Html<&'static str> {
    Html(PAGE)
}

/// List the tabs (for the tab bar): disc id, lifecycle state, label, track
/// count.
async fn list_tabs(State(state): State<Arc<WebState>>) -> Json<Value> {
    Json(json!(state.session.list_tabs()))
}

/// Add a tab (the `+` button): read the disc from the cdrom and create a disc
/// tab (dedup by disc id). An optional `{"device": …}` body points the read at
/// a different drive; with no body the configured device is used. A TOC-read
/// failure is reported as a 400.
async fn add_tab(
    State(state): State<Arc<WebState>>,
    body: Option<Json<Value>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    // a {"device": …} body overrides the configured cdrom for this read
    let device = body.and_then(|b| {
        b.0.get("device")
            .and_then(|v| v.as_str())
            .map(str::to_string)
    });
    match state.session.add_new_tab(device).await {
        Ok(tab) => Ok(Json(json!({
            "disc_id": tab.disc_id,
            "label": tab.label(),
            "state": *tab.state.lock().unwrap(),
        }))),
        Err(e) => Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "errors": [e.to_string()] })),
        )),
    }
}

/// Close a tab (the `x`): cancel any in-flight fill/rip and remove it.
async fn close_tab(
    State(state): State<Arc<WebState>>,
    Path(disc): Path<String>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    match state.session.close(&disc) {
        Ok(()) => Ok(Json(json!({ "ok": true }))),
        Err(e) => Err(not_found(e)),
    }
}

/// The latest status snapshot for a tab (`?disc=`), as JSON (`null` before the
/// first snapshot or when no disc is given).
async fn get_status(
    State(state): State<Arc<WebState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    match params.get("disc") {
        Some(disc) => match state.session.get_status(disc) {
            Ok(Some(snap)) => Ok(Json(serde_json::to_value(snap).unwrap_or(Value::Null))),
            Ok(None) => Ok(Json(Value::Null)),
            Err(e) => Err(not_found(e)),
        },
        None => Ok(Json(Value::Null)),
    }
}

/// SSE stream of a tab's status snapshots. Each client gets a fresh receiver so
/// connections do not compete with each other.
async fn events(
    State(state): State<Arc<WebState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<
    Sse<impl tokio_stream::Stream<Item = Result<Event, std::convert::Infallible>>>,
    (StatusCode, Json<Value>),
> {
    let disc = params
        .get("disc")
        .ok_or_else(|| bad_request("a 'disc' query parameter is required"))?;
    let rx = state.session.subscribe(disc).map_err(not_found)?;
    let stream = BroadcastStream::new(rx)
        // skip snapshots dropped because the client lagged behind
        .filter_map(|item| item.ok())
        .map(|snapshot| {
            Event::default()
                .json_data(&snapshot)
                .unwrap_or_else(|_| Event::default().data("{}"))
        })
        .map(Ok);
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

/// Serve a tab's cover art (if any) with its MIME type; 404 when no art was
/// fetched, so the page can simply hide the `<img>` on error.
async fn cover(
    State(state): State<Arc<WebState>>,
    Query(params): Query<HashMap<String, String>>,
) -> impl axum::response::IntoResponse {
    let art = params
        .get("disc")
        .and_then(|d| state.session.art(d).ok().flatten());
    match art {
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

/// Rip control from the page: `{"action": "start"|"abort"|
/// "refresh_meta"|"refresh_art", "disc": …}`. `start` spawns the tab's rip;
/// the rest steer the running pipeline (mirroring the curses control keys).
async fn post_control(
    State(state): State<Arc<WebState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let action = body.get("action").and_then(|v| v.as_str()).unwrap_or("");
    let disc = body.get("disc").and_then(|v| v.as_str()).unwrap_or("");
    if disc.is_empty() {
        return Err(bad_request("a 'disc' is required"));
    }
    let cmd = match action {
        "start" => {
            state.session.start(disc).map_err(session_err)?;
            return Ok(Json(json!({ "ok": true, "action": action })));
        }
        "abort" => Control::Abort,
        "refresh_meta" => Control::RefreshMeta,
        "refresh_art" => Control::RefreshArt,
        _ => {
            return Err(bad_request(
                "action must be 'start', 'abort', 'refresh_meta', or 'refresh_art'",
            ));
        }
    };
    state.session.control(disc, cmd).map_err(session_err)?;
    Ok(Json(json!({ "ok": true, "action": action })))
}

/// Toggle a track's selection: `{"disc": …, "track": N, "selected": bool}`.
/// Rewrites the tab's `tracks` spec (the selection source of truth), records
/// the choice to the provenance DB, and refreshes the live snapshot (the
/// checkbox state). Only selected tracks are processed by the rip.
async fn post_select(
    State(state): State<Arc<WebState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let disc = body.get("disc").and_then(|v| v.as_str()).unwrap_or("");
    if disc.is_empty() {
        return Err(bad_request("a 'disc' is required"));
    }
    let track = body
        .get("track")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| bad_request("a 'track' number is required"))? as u32;
    let selected = body
        .get("selected")
        .and_then(|v| v.as_bool())
        .ok_or_else(|| bad_request("'selected' must be a boolean"))?;
    state
        .session
        .select_track(disc, track, selected)
        .map_err(session_err)?;
    Ok(Json(
        json!({ "ok": true, "track": track, "selected": selected }),
    ))
}

/// The provenance timeline for one track: `?disc=…&track=N`. Returns the
/// artifact rows (DAE wav → encoded, …) in chronological order, for the web
/// UI's collapsible per-track details. An unknown disc is a 404; a track with
/// no artifacts yet (not ripped) returns an empty list.
async fn get_track_details(
    State(state): State<Arc<WebState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let disc = params
        .get("disc")
        .ok_or_else(|| bad_request("a 'disc' query parameter is required"))?;
    let track = params
        .get("track")
        .and_then(|s| s.parse::<u32>().ok())
        .ok_or_else(|| bad_request("a numeric 'track' query parameter is required"))?;
    let rows = state
        .session
        .track_details(disc, track)
        .map_err(session_err)?;
    Ok(Json(json!({ "artifacts": rows })))
}

/// Current settings as a JSON object (rc key → string value): the global set
/// (no `disc`) or a disc tab's rip-relevant subset (`?disc=`).
async fn get_settings(
    State(state): State<Arc<WebState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    match state
        .session
        .get_settings(params.get("disc").map(|s| s.as_str()))
    {
        Ok(map) => Ok(Json(Value::Object(map))),
        Err(e) => Err(not_found(e)),
    }
}

/// Update settings from a JSON object (rc key → string value). A global edit is
/// validated with [`Options::apply_rc`] and persisted to the user rc; a disc
/// edit is transient (never written to the rc). An invalid value rejects the
/// whole batch (400) without changing anything.
async fn post_settings(
    State(state): State<Arc<WebState>>,
    Query(params): Query<HashMap<String, String>>,
    Json(edits): Json<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    match state
        .session
        .set_settings(params.get("disc").map(|s| s.as_str()), &edits)
    {
        Ok(map) => Ok(Json(json!({ "ok": true, "settings": Value::Object(map) }))),
        Err(SettingsError::Invalid(errors)) => {
            Err((StatusCode::BAD_REQUEST, Json(json!({ "errors": errors }))))
        }
        Err(SettingsError::UnknownDisc(d)) => Err(not_found(SessionError::UnknownDisc(d))),
        Err(SettingsError::Rc(e)) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "errors": [format!("rc write: {e}")] })),
        )),
    }
}

/// A 404 JSON error from a [`SessionError`].
fn not_found(e: SessionError) -> (StatusCode, Json<Value>) {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "errors": [e.to_string()] })),
    )
}

/// A 400 JSON error.
fn bad_request(msg: &str) -> (StatusCode, Json<Value>) {
    (StatusCode::BAD_REQUEST, Json(json!({ "errors": [msg] })))
}

/// Map a [`SessionError`] to a 409 (conflict) JSON error — the session errors
/// are state conflicts (busy/preparing/unknown disc), not server faults.
fn session_err(e: SessionError) -> (StatusCode, Json<Value>) {
    let code = match e {
        SessionError::Busy | SessionError::Preparing => StatusCode::CONFLICT,
        SessionError::UnknownDisc(_) => StatusCode::NOT_FOUND,
        SessionError::Toc(_) => StatusCode::BAD_REQUEST,
        SessionError::Db(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (code, Json(json!({ "errors": [e.to_string()] })))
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
.aborted { background: #7a3d00; color: #ffb454; }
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
.toast { position: fixed; bottom: 1.2rem; left: 50%; transform: translateX(-50%);
          background: #1d4d8f; color: #fff; border-radius: .3rem; padding: .5rem .9rem;
          max-width: 40rem; box-shadow: 0 2px 8px rgba(0,0,0,.5); z-index: 10; }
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
button:disabled { background: #333; color: #888; cursor: default; }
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
/* tab bar */
#tabbar { display: flex; gap: .3rem; flex-wrap: wrap; align-items: center;
          margin-bottom: .8rem; }
.tab { background: #222; color: #bbb; border: 1px solid #444; padding: .3rem .7rem;
          cursor: pointer; border-radius: .3rem; font: inherit; display: inline-flex;
          align-items: center; gap: .45rem; }
.tab.active { background: #1d4d8f; color: #fff; border-color: #1d4d8f; }
.tab .tab-x { opacity: .6; font-weight: 700; }
.tab .tab-x:hover { opacity: 1; color: #ff7b72; }
#btn-add { background: #1d4d1d; color: #7ee787; border: 1px solid #444;
          padding: .3rem .8rem; cursor: pointer; border-radius: .3rem; font: inherit;
          font-weight: 700; }
/* per-track collapsible details (timeline + provenance) */
.track-toggle { background: #222; color: #9cf; border: 1px solid #444; padding: .05rem .45rem;
          cursor: pointer; font-size: .85rem; line-height: 1.3; border-radius: .25rem; }
.track-toggle:hover { background: #333; color: #fff; border-color: #666; }
tr.track-details > td { background: #1a1a1a; border-bottom: 1px solid #333;
          padding: .5rem .8rem .6rem 2rem; }
.details-list { display: flex; flex-direction: column; gap: .35rem; }
.details-entry { display: flex; flex-wrap: wrap; align-items: baseline; gap: .5rem;
          font-size: .85rem; }
.details-entry.deleted { opacity: .55; }
.details-when { color: #888; min-width: 8.5rem; }
.details-type { min-width: 3rem; text-align: center; }
.details-meta { color: #ccc; word-break: break-all; }
.details-sub { flex-basis: 100%; color: #777; font-size: .8rem; padding-left: .2rem; }
.details-empty { color: #777; font-style: italic; }
</style>
</head>
<body>
<div id="tabbar">
  <button class="tab active" id="tab-global" type="button">Global</button>
  <button id="btn-add" type="button" title="Add a rip — reads the drive's TOC">+</button>
</div>

<div id="banner" class="banner" style="display:none" role="alert">
  <span id="banner-msg"></span>
  <button id="banner-close" type="button" aria-label="dismiss">&times;</button>
</div>

<div id="toast" class="toast" style="display:none" role="status"></div>

<div id="rip-section" style="display:none">
  <div class="topbar">
    <div class="view-toggle" role="group" aria-label="view mode">
      <button id="btn-view-progress" class="view-btn active" type="button">Progress</button>
      <button id="btn-view-tui" class="view-btn" type="button">TUI</button>
    </div>
    <div class="controls">
      <button id="btn-rip" type="button">Start</button>
      <button id="btn-refresh-meta" type="button">Refresh meta</button>
      <button id="btn-refresh-art" type="button">Refresh art</button>
    </div>
  </div>

  <div id="view-progress">
    <h1 id="hdr">jack</h1>
    <div id="sum"></div>
    <img id="cover" src="" alt="cover art">
    <table>
    <thead><tr><th title="select"></th><th>#</th><th>track</th><th>DAE</th><th>ENC</th><th></th></tr></thead>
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
</div>

<h2>Settings</h2>
<form id="settings-form">
  <label for="f-device" class="wide">device (cdrom drive or disc image; the + button reads this)</label>
  <input id="f-device" name="device" type="text" class="wide">
  <label for="f-encoder_name">encoder</label>
  <input id="f-encoder_name" name="encoder_name" type="text">
  <label for="f-quality">quality (VBR, -1..10)</label>
  <input id="f-quality" name="quality" type="number" min="-1" max="10">
  <label for="f-bitrate">bitrate (CBR, kbit/s)</label>
  <input id="f-bitrate" name="bitrate" type="number" min="1">
  <label for="f-encoders">encoders (parallel)</label>
  <input id="f-encoders" name="encoders" type="number" min="1">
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
// --- state ---
let selected = 'global';       // 'global' or a disc id
let tabs = [];                 // [{disc_id, state, label, track_count}]
let eventSource = null;        // SSE for the selected disc tab
let lastSnapshot = null;
let viewMode = localStorage.getItem('jack-view-mode') || 'progress';
let spinTick = 0;
const SPINNERS = ['|', '/', '-', '\\'];

// --- tab bar ---
function renderTabBar() {
  const bar = document.getElementById('tabbar');
  const addBtn = document.getElementById('btn-add');
  const existing = new Map();
  bar.querySelectorAll('.tab[data-disc]').forEach(el => existing.set(el.dataset.disc, el));
  // drop tabs that are gone
  for (const [disc, el] of existing) {
    if (!tabs.find(t => t.disc_id === disc)) { el.remove(); existing.delete(disc); }
  }
  // add / update disc tabs (in place, to avoid flicker on poll)
  for (const t of tabs) {
    let btn = existing.get(t.disc_id);
    if (!btn) {
      btn = document.createElement('button');
      btn.className = 'tab';
      btn.dataset.disc = t.disc_id;
      btn.type = 'button';
      const label = document.createElement('span');
      label.className = 'tab-label';
      const x = document.createElement('span');
      x.className = 'tab-x';
      x.textContent = '\u00d7';
      x.title = 'Close this rip';
      x.addEventListener('click', ev => { ev.stopPropagation(); closeTab(t.disc_id); });
      btn.appendChild(label);
      btn.appendChild(x);
      btn.addEventListener('click', () => selectTab(t.disc_id));
      bar.insertBefore(btn, addBtn);
    }
    btn.querySelector('.tab-label').textContent = t.label || t.disc_id;
    btn.classList.toggle('active', selected === t.disc_id);
    btn.dataset.state = t.state;
  }
  document.getElementById('tab-global').classList.toggle('active', selected === 'global');
  updateRipButton();
}

function selectTab(tabId) {
  selected = tabId;
  renderTabBar();
  const ripSection = document.getElementById('rip-section');
  if (tabId === 'global') {
    ripSection.style.display = 'none';
    if (eventSource) { eventSource.close(); eventSource = null; }
    loadSettings(null);
  } else {
    ripSection.style.display = '';
    loadSettings(tabId);
    loadRip(tabId);
  }
}

async function refreshTabs() {
  try {
    const r = await fetch('/api/tabs');
    tabs = await r.json();
  } catch (e) { /* keep the previous tabs */ }
  renderTabBar();
}

function addTab() {
  // capture the discs already open, so we can tell a fresh tab from a dedup
  const before = new Set(tabs.map(t => t.disc_id));
  fetch('/api/tabs', { method: 'POST' }).then(async r => {
    const data = await r.json();
    if (r.ok) {
      const isNew = !before.has(data.disc_id);
      await refreshTabs();
      selectTab(data.disc_id);
      if (!isNew) {
        showToast('"' + (data.label || data.disc_id) +
          '" is already open — change its device in Settings (Global), or swap the disc in the drive, then press + to add another.');
      }
    } else {
      showBanner((data.errors || ['error']).join('; '));
    }
  }).catch(err => showBanner(String(err)));
}

function closeTab(disc) {
  const t = tabs.find(t => t.disc_id === disc);
  const state = t ? t.state : 'ready';
  // a current rip needs confirmation (it will be cancelled)
  if (state === 'running' &&
      !confirm('This rip is ' + state + '. Close the tab and cancel it?')) {
    return;
  }
  fetch('/api/tabs/' + encodeURIComponent(disc), { method: 'DELETE' }).then(r => {
    if (r.ok) {
      tabs = tabs.filter(t => t.disc_id !== disc);
      if (selected === disc) selected = tabs.length ? tabs[0].disc_id : 'global';
      renderTabBar();
      selectTab(selected);
    }
  }).catch(() => {});
}

// the tab bar's static buttons (Global, +) are not created by renderTabBar, so
// wire their clicks here; the script runs after the tabbar markup, so they exist
document.getElementById('tab-global').addEventListener('click', () => selectTab('global'));
document.getElementById('btn-add').addEventListener('click', () => addTab());

// --- settings ---
function loadSettings(disc) {
  const url = disc ? '/api/settings?disc=' + encodeURIComponent(disc) : '/api/settings';
  fetch(url).then(r => r.json()).then(applySettings).catch(() => {});
}

function applySettings(s) {
  for (const el of document.querySelectorAll('#settings-form [name]')) {
    const key = el.name;
    const show = Object.prototype.hasOwnProperty.call(s, key);
    const label = document.querySelector('label[for="f-' + key + '"]');
    el.style.display = show ? '' : 'none';
    if (label) label.style.display = show ? '' : 'none';
    if (show) {
      if (el.type === 'checkbox') el.checked = (s[key] === 'true');
      else el.value = s[key];
    }
  }
}

document.getElementById('settings-form').addEventListener('submit', async e => {
  e.preventDefault();
  const status = document.getElementById('settings-status');
  const edits = {};
  for (const el of document.querySelectorAll('#settings-form [name]')) {
    if (el.style.display === 'none') continue; // skip context-inapplicable fields
    edits[el.name] = el.type === 'checkbox' ? (el.checked ? 'true' : 'false') : el.value;
  }
  const url = selected === 'global' ? '/api/settings'
    : '/api/settings?disc=' + encodeURIComponent(selected);
  try {
    const res = await fetch(url, {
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

// --- rip view (disc tabs) ---
function loadRip(disc) {
  if (eventSource) { eventSource.close(); eventSource = null; }
  lastSnapshot = null;
  // a fresh tab starts with all tracks collapsed and no cached details
  expandedTracks.clear();
  detailsCache.clear();
  // reset the view first: a fresh tab is 'filling' with no snapshot yet, and
  // without this the previous tab's tracks/header would linger on screen
  document.getElementById('tracks').innerHTML = '';
  document.getElementById('hdr').textContent = 'jack';
  document.getElementById('sum').textContent = '';
  // render current state immediately (the rip may have started/finished before)
  fetch('/api/status?disc=' + encodeURIComponent(disc)).then(r => r.json()).then(s => {
    if (s && s.tracks) render(s);
  }).catch(() => {});
  // cover art (hidden on error — no art fetched)
  const cover = document.getElementById('cover');
  cover.style.display = 'none';
  cover.src = '/cover?disc=' + encodeURIComponent(disc);
  // live SSE for this disc
  eventSource = new EventSource('/api/events?disc=' + encodeURIComponent(disc));
  eventSource.onmessage = e => render(JSON.parse(e.data));
  eventSource.onerror = () => { /* keep the last state; the poll retries */ };
}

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
function showBanner(msg) {
  document.getElementById('banner-msg').textContent = msg;
  document.getElementById('banner').style.display = 'flex';
}
// transient toast (informational; auto-hides) — separate from the error banner,
// which SSE clears on the next snapshot
let toastTimer = null;
function showToast(msg) {
  const t = document.getElementById('toast');
  t.textContent = msg;
  t.style.display = 'block';
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => { t.style.display = 'none'; }, 6000);
}
document.getElementById('banner-close').addEventListener('click', () => {
  dismissedError = lastSnapshot ? lastSnapshot.last_error : null;
  document.getElementById('banner').style.display = 'none';
});

function badge(s) {
  const b = document.createElement('span');
  b.className = 'badge ' + s + ((s === 'reading' || s === 'encoding') ? ' pulse' : '');
  b.textContent = s;
  return b;
}

// view mode: 'progress' (structured table) or 'tui' (terminal emulation);
// view-only — the toggle changes presentation, not pipeline behaviour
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

// animate the TUI footer spinner while that view is showing
setInterval(() => {
  spinTick++;
  if (viewMode === 'tui' && lastSnapshot) renderTuiFooter(lastSnapshot);
}, 150);

function renderProgress(s) {
  document.getElementById('hdr').textContent = s.release
    ? s.release.artist + ' — ' + s.release.album + '  [' + s.disc_id + ']'
    : 'jack  [' + s.disc_id + ']';
  const tb = document.getElementById('tracks');
  tb.textContent = '';
  let dae = 0, enc = 0, err = 0, aborted = 0;
  for (const t of s.tracks) {
    if (t.dae === 'done') dae++;
    if (t.enc === 'done') enc++;
    if (t.dae === 'failed' || t.enc === 'failed') err++;
    if (t.dae === 'aborted' || t.enc === 'aborted') aborted++;
    const tr = tb.insertRow();
    tr.dataset.disc = s.disc_id;
    tr.dataset.track = t.number;
    const cb = tr.insertCell().appendChild(document.createElement('input'));
    cb.type = 'checkbox';
    cb.checked = t.selected;
    cb.title = 'select track ' + t.number + ' for processing';
    cb.addEventListener('change', () => selectTrack(t.number, cb.checked, cb));
    tr.insertCell().textContent = t.number;
    tr.insertCell().textContent = t.name;
    tr.insertCell().appendChild(badge(t.dae));
    tr.insertCell().appendChild(badge(t.enc));
    // toggle at the right end of the row (its own column)
    const toggleCell = tr.insertCell();
    toggleCell.style.textAlign = 'right';
    const toggle = document.createElement('button');
    toggle.type = 'button';
    toggle.className = 'track-toggle';
    toggle.title = 'show/hide details for track ' + t.number;
    toggle.textContent = expandedTracks.has(trackKey(s.disc_id, t.number)) ? '\u25be' : '\u25b8';
    toggle.addEventListener('click', () => toggleTrackDetails(s.disc_id, t.number));
    toggleCell.appendChild(toggle);
    // collapsible details row: shown when expanded, hidden entirely when collapsed
    const detailRow = tb.insertRow();
    detailRow.className = 'track-details';
    detailRow.insertCell().colSpan = 6;
    if (expandedTracks.has(trackKey(s.disc_id, t.number))) {
      detailRow.style.display = '';
      renderTrackDetails(s.disc_id, t.number);
    } else {
      detailRow.style.display = 'none';
    }
  }
  document.getElementById('sum').textContent =
    'DAE ' + dae + '/' + s.tracks.length + ' · ENC ' + enc + '/' + s.tracks.length +
    ' · errors ' + err + (aborted ? ' · aborted ' + aborted : '');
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
  let dae = 0, enc = 0, err = 0, aborted = 0;
  for (const t of s.tracks) {
    if (t.dae === 'done') dae++;
    if (t.enc === 'done') enc++;
    if (t.dae === 'failed' || t.enc === 'failed') err++;
    if (t.dae === 'aborted' || t.enc === 'aborted') aborted++;
  }
  const face = err > 0 ? ':-[' : ':-)';
  const spin = SPINNERS[spinTick % SPINNERS.length];
  document.getElementById('tui-footer').textContent =
    ' ' + spin + ' DAE:' + dae + '/' + s.tracks.length +
    ' ENC:' + enc + '/' + s.tracks.length +
    ' errors:' + err + (aborted ? ' aborted:' + aborted : '') + ' ' + face;
}

// --- rip control (state machine) ---
function ripAction(action) {
  fetch('/api/control', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ action, disc: selected }),
  }).then(() => refreshTabs()).catch(() => {});
}

// --- track selection (a checkbox to the left of each track) ---
function selectTrack(track, on, cb) {
    fetch('/api/select', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ disc: selected, track: track, selected: on }),
    }).then(r => {
        if (!r.ok) { cb.checked = !on; showBanner('select failed for track ' + track); }
    }).catch(() => { cb.checked = !on; showBanner('select failed for track ' + track); });
}

// --- per-track collapsible details (timeline + provenance) ---
// `expandedTracks` holds the open 'disc:track' keys; `detailsCache` stores each
// track's artifact rows so a snapshot re-render (which rebuilds the table) does
// not refetch. Details are fetched lazily on first expand.
const expandedTracks = new Set();
const detailsCache = new Map(); // 'disc:track' -> array of artifact rows

function trackKey(disc, track) { return disc + ':' + track; }

function toggleTrackDetails(disc, track) {
  const key = trackKey(disc, track);
  if (expandedTracks.has(key)) expandedTracks.delete(key);
  else expandedTracks.add(key);
  updateTrackDetailRow(disc, track);
}

// show/hide a track's details row + update its toggle glyph (no refetch)
function updateTrackDetailRow(disc, track) {
  const row = document.querySelector('tr[data-disc="' + disc + '"][data-track="' + track + '"]');
  if (!row) return;
  const open = expandedTracks.has(trackKey(disc, track));
  const toggle = row.querySelector('.track-toggle');
  if (toggle) toggle.textContent = open ? '\u25be' : '\u25b8';
  const detailRow = row.nextElementSibling;
  if (detailRow && detailRow.classList.contains('track-details')) {
    detailRow.style.display = open ? '' : 'none';
    if (open) renderTrackDetails(disc, track);
  }
}

// render a track's details from the cache, or fetch them once (lazily)
function renderTrackDetails(disc, track) {
  const key = trackKey(disc, track);
  const row = document.querySelector('tr[data-disc="' + disc + '"][data-track="' + track + '"]');
  if (!row) return;
  const detailRow = row.nextElementSibling;
  if (!detailRow || !detailRow.classList.contains('track-details')) return;
  const cell = detailRow.querySelector('td');
  if (!cell) return;
  if (detailsCache.has(key)) {
    const rows = detailsCache.get(key);
    if (rows === null) { cell.textContent = 'loading\u2026'; return; } // fetch in flight
    cell.textContent = '';
    if (!rows.length) {
      const empty = document.createElement('span');
      empty.className = 'details-empty';
      empty.textContent = 'no provenance yet \u2014 this track has not been ripped';
      cell.appendChild(empty);
      return;
    }
    const list = document.createElement('div');
    list.className = 'details-list';
    for (const a of rows) list.appendChild(detailsEntry(a));
    cell.appendChild(list);
  } else {
    // not fetched yet: show a placeholder and fetch once
    cell.textContent = 'loading\u2026';
    detailsCache.set(key, null); // mark loading so we don't refetch
    fetch('/api/track-details?disc=' + encodeURIComponent(disc) + '&track=' + track)
      .then(r => r.json())
      .then(data => {
        detailsCache.set(key, data.artifacts || []);
        renderTrackDetails(disc, track); // re-render now that data is here
      })
      .catch(() => {
        detailsCache.set(key, []);
        renderTrackDetails(disc, track);
      });
  }
}

// one timeline entry: timestamp, type, path/meta, lineage + settings
function detailsEntry(a) {
  const div = document.createElement('div');
  div.className = 'details-entry' + (a.deleted ? ' deleted' : '');
  const when = document.createElement('span');
  when.className = 'details-when';
  when.textContent = shortTime(a.last_changed);
  when.title = a.last_changed || '';
  div.appendChild(when);
  const type = document.createElement('span');
  type.className = 'badge details-type';
  type.textContent = a.artifact;
  div.appendChild(type);
  const meta = document.createElement('span');
  meta.className = 'details-meta';
  let txt = a.path;
  if (a.encoder) txt += ' \u00b7 ' + a.encoder;
  if (a.checksum) txt += ' \u00b7 sha256:' + a.checksum.slice(0, 12);
  meta.textContent = txt;
  div.appendChild(meta);
  if (a.deleted) {
    const del = document.createElement('span');
    del.className = 'badge deleted';
    del.textContent = 'deleted';
    div.appendChild(del);
  }
  // second line: lineage + settings (only when there's something to show)
  let sub = '';
  if (a.parent_path) sub += 'from ' + a.parent_path;
  if (a.settings) sub += (sub ? ' \u00b7 ' : '') + 'settings ' + a.settings;
  if (sub) {
    const subEl = document.createElement('div');
    subEl.className = 'details-sub';
    subEl.textContent = sub;
    div.appendChild(subEl);
  }
  return div;
}

// 'YYYY-MM-DDTHH:MM:SS…' -> 'MM-DD HH:MM' (compact timeline stamp)
function shortTime(iso) {
  if (!iso) return '';
  const m = iso.match(/^\d{4}-(\d{2}-\d{2})T(\d{2}:\d{2})/);
  return m ? m[1] + ' ' + m[2] : iso;
}

document.getElementById('btn-rip').addEventListener('click', () => {
  const t = tabs.find(t => t.disc_id === selected);
  const state = t ? t.state : 'ready';
  // running → abort (stop the rip); ready / finished / failed → start
  const action = state === 'running' ? 'abort' : 'start';
  ripAction(action);
});
document.getElementById('btn-refresh-meta').addEventListener('click', () => ripAction('refresh_meta'));
document.getElementById('btn-refresh-art').addEventListener('click', () => ripAction('refresh_art'));

// the Start/Abort button follows the selected tab's lifecycle state
function updateRipButton() {
  const btn = document.getElementById('btn-rip');
  const t = tabs.find(t => t.disc_id === selected);
  if (selected === 'global' || !t) { btn.textContent = 'Start'; btn.disabled = true; return; }
  btn.disabled = false;
  switch (t.state) {
    case 'filling': btn.textContent = 'Preparing\u2026'; btn.disabled = true; break;
    case 'ready': btn.textContent = 'Start'; break;
    case 'running': btn.textContent = 'Abort'; break;
    case 'finished': btn.textContent = 'Start'; break; // re-rip
    case 'failed': btn.textContent = 'Start'; break;   // retry
    default: btn.textContent = 'Start';
  }
}

// --- boot ---
setView(viewMode); // restore the persisted view mode on load
refreshTabs().then(() => selectTab('global'));
// keep the tab bar fresh while backgrounds run (fill / rip transitions)
setInterval(refreshTabs, 2000);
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
    fn page_has_tab_bar_and_add() {
        // the tab bar (global + disc tabs) and the + (add) button are present
        assert!(PAGE.contains("id=\"tabbar\""));
        assert!(PAGE.contains("id=\"tab-global\""));
        assert!(PAGE.contains("id=\"btn-add\""));
        // the static tab-bar buttons must be WIRED (a present-but-unwired button
        // is the exact bug this guards against): Global selects the global tab,
        // + adds a disc tab
        assert!(PAGE.contains("getElementById('tab-global').addEventListener('click'"));
        assert!(PAGE.contains("getElementById('btn-add').addEventListener('click'"));
        // disc tabs carry a close (x) affordance
        assert!(PAGE.contains("tab-x"));
        // the tab lifecycle drives the Start/Abort button
        assert!(PAGE.contains("id=\"btn-rip\""));
        assert!(PAGE.contains("function updateRipButton"));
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
    fn page_has_track_selection() {
        // each track row carries a selection checkbox (leftmost column), the
        // toggle POSTs /api/select, and the snapshot's `selected` drives it
        assert!(PAGE.contains("<th title=\"select\"></th>"));
        assert!(PAGE.contains("cb.type = 'checkbox'"));
        assert!(PAGE.contains("cb.checked = t.selected"));
        assert!(PAGE.contains("function selectTrack"));
        assert!(PAGE.contains("/api/select"));
    }

    #[test]
    fn page_has_track_details() {
        // each track row carries a collapse toggle; expanding it lazily fetches
        // the track's provenance timeline from /api/track-details
        assert!(PAGE.contains("track-toggle"));
        assert!(PAGE.contains("function toggleTrackDetails"));
        assert!(PAGE.contains("function renderTrackDetails"));
        assert!(PAGE.contains("/api/track-details?disc="));
        assert!(PAGE.contains("details-list"));
        assert!(PAGE.contains("no provenance yet"));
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
    fn page_routes_per_disc() {
        // status / events / cover / control / settings are disc-scoped
        assert!(PAGE.contains("/api/status?disc="));
        assert!(PAGE.contains("/api/events?disc="));
        assert!(PAGE.contains("/cover?disc="));
        assert!(PAGE.contains("/api/settings?disc="));
        // the tabs endpoints (list / add / close)
        assert!(PAGE.contains("/api/tabs"));
    }

    // -- endpoint tests (handlers called directly, no server) --
    // Path/Query/State/Json/json/StatusCode/HashMap/Arc/SessionManager come
    // from `super::*`; only these need importing:
    use crate::config::Options;
    use crate::db::Db;
    use crate::session::RipState;
    use crate::toc::Toc;
    use std::path::PathBuf;

    /// A session over a throwaway workdir, for endpoint tests.
    fn web_session(name: &str) -> (Arc<SessionManager>, PathBuf) {
        let wd = std::env::temp_dir().join(format!("jackrs-web-{name}"));
        let _ = std::fs::remove_dir_all(&wd);
        std::fs::create_dir_all(&wd).unwrap();
        let mut opts = Options::default();
        opts.workdir = wd.clone();
        opts.search = vec![wd.display().to_string()];
        let db = Arc::new(Db::open(&wd.join("jack.db")).unwrap());
        (
            Arc::new(SessionManager::new(opts, wd.join("jack4rc"), db)),
            wd,
        )
    }

    /// A minimal device-mode TOC (three audio tracks).
    fn sample_toc() -> Toc {
        crate::toc::parse_cdparanoia_toc(
            r#"cdparanoia III release 10.2

  1. 19431 0
  2. 15282 19431
  3. 13428 34713
"#,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn control_endpoint_routes_per_disc() {
        let (session, wd) = web_session("control");
        let state = Arc::new(WebState {
            session: session.clone(),
        });
        let tab = session.add_tab(sample_toc()).unwrap();
        *tab.state.lock().unwrap() = RipState::Ready;
        // start → spawns the rip (state → Running)
        let Json(v) = post_control(
            State(state.clone()),
            Json(json!({ "action": "start", "disc": tab.disc_id })),
        )
        .await
        .unwrap();
        assert_eq!(v["action"], "start");
        assert_eq!(*tab.state.lock().unwrap(), RipState::Running);
        // abort / refresh route to the rip's control channel
        for action in ["abort", "refresh_meta", "refresh_art"] {
            let Json(v) = post_control(
                State(state.clone()),
                Json(json!({ "action": action, "disc": tab.disc_id })),
            )
            .await
            .unwrap();
            assert_eq!(v["action"], action);
        }
        // missing disc → 400
        match post_control(State(state.clone()), Json(json!({ "action": "abort" }))).await {
            Err((status, _)) => assert_eq!(status, StatusCode::BAD_REQUEST),
            Ok(_) => panic!("missing disc should be rejected"),
        }
        // unknown action → 400
        match post_control(
            State(state.clone()),
            Json(json!({ "action": "skip", "disc": tab.disc_id })),
        )
        .await
        {
            Err((status, _)) => assert_eq!(status, StatusCode::BAD_REQUEST),
            Ok(_) => panic!("unknown action should be rejected"),
        }
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn status_endpoint_is_disc_scoped() {
        let (session, wd) = web_session("status");
        let state = Arc::new(WebState {
            session: session.clone(),
        });
        let tab = session.add_tab(sample_toc()).unwrap();
        // a disc with no snapshot yet → null
        let Json(v) = get_status(
            State(state.clone()),
            Query([("disc".to_string(), tab.disc_id.clone())].into()),
        )
        .await
        .unwrap();
        assert!(v.is_null());
        // an unknown disc → 404
        match get_status(
            State(state.clone()),
            Query([("disc".to_string(), "p1.NOPE".to_string())].into()),
        )
        .await
        {
            Err((status, _)) => assert_eq!(status, StatusCode::NOT_FOUND),
            Ok(_) => panic!("unknown disc should be rejected"),
        }
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn tabs_endpoints_list_and_close() {
        let (session, wd) = web_session("tabs");
        let state = Arc::new(WebState {
            session: session.clone(),
        });
        let tab = session.add_tab(sample_toc()).unwrap();
        // list → the tab appears
        let Json(v) = list_tabs(State(state.clone())).await;
        let arr = v.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["disc_id"], tab.disc_id);
        // close → the tab is removed
        let Json(v) = close_tab(State(state.clone()), Path(tab.disc_id.clone()))
            .await
            .unwrap();
        assert_eq!(v["ok"], true);
        let Json(v) = list_tabs(State(state.clone())).await;
        assert_eq!(v.as_array().unwrap().len(), 0);
        // closing an unknown disc → 404
        match close_tab(State(state.clone()), Path("p1.NOPE".to_string())).await {
            Err((status, _)) => assert_eq!(status, StatusCode::NOT_FOUND),
            Ok(_) => panic!("unknown disc should be rejected"),
        }
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn settings_endpoints_global_vs_disc() {
        let (session, wd) = web_session("settings");
        let state = Arc::new(WebState {
            session: session.clone(),
        });
        let tab = session.add_tab(sample_toc()).unwrap();
        // global get → the full editable set (incl. device, the + source)
        let Json(v) = get_settings(State(state.clone()), Query(HashMap::new()))
            .await
            .unwrap();
        assert!(v.get("encoder_name").is_some());
        assert!(v.get("device").is_some(), "device is web-editable (global)");
        // disc get → the rip-relevant subset (no device/workdir/terminal keys)
        let Json(v) = get_settings(
            State(state.clone()),
            Query([("disc".to_string(), tab.disc_id.clone())].into()),
        )
        .await
        .unwrap();
        assert!(v.get("encoder_name").is_some());
        assert!(
            v.get("device").is_none(),
            "device stays global (not a per-disc option)"
        );
        // global post → persists; an invalid value → 400
        let mut edits = HashMap::new();
        edits.insert("encoder_name".to_string(), "flac".to_string());
        let Json(v) = post_settings(
            State(state.clone()),
            Query(HashMap::new()),
            Json(edits.clone()),
        )
        .await
        .unwrap();
        assert_eq!(v["ok"], true);
        let mut bad = HashMap::new();
        bad.insert("quality".to_string(), "99".to_string()); // out of range
        match post_settings(
            State(state.clone()),
            Query([("disc".to_string(), tab.disc_id.clone())].into()),
            Json(bad),
        )
        .await
        {
            Err((status, _)) => assert_eq!(status, StatusCode::BAD_REQUEST),
            Ok(_) => panic!("invalid value should be rejected"),
        }
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn select_endpoint_toggles_track() {
        let (session, wd) = web_session("select_ep");
        let state = Arc::new(WebState {
            session: session.clone(),
        });
        let tab = session.add_tab(sample_toc()).unwrap();
        let disc = tab.disc_id.clone();
        // toggle track 2 off → ok, echoing the track + state
        let Json(v) = post_select(
            State(state.clone()),
            Json(serde_json::json!({ "disc": disc, "track": 2, "selected": false })),
        )
        .await
        .unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["track"], 2);
        assert_eq!(v["selected"], false);
        // the selection was recorded on the tab (a tracks spec now exists)
        assert!(tab.opts.lock().unwrap().tracks.is_some());
        // missing disc → 400
        match post_select(
            State(state.clone()),
            Json(serde_json::json!({ "track": 1, "selected": true })),
        )
        .await
        {
            Err((status, _)) => assert_eq!(status, StatusCode::BAD_REQUEST),
            Ok(_) => panic!("missing disc should be rejected"),
        }
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn track_details_endpoint_returns_timeline() {
        let (session, wd) = web_session("details_ep");
        let state = Arc::new(WebState {
            session: session.clone(),
        });
        let tab = session.add_tab(sample_toc()).unwrap();
        let disc = tab.disc_id.clone();
        // record a wav + flac for track 1 (its provenance timeline)
        session
            .db()
            .record_artifact(&crate::db::ArtifactRecord {
                disc_id: disc.clone(),
                track_number: 1,
                artifact: "wav".into(),
                path: "/w/t1.wav".into(),
                checksum: None,
                encoder: None,
                settings: None,
                selected: Some(true),
                parent_path: None,
            })
            .unwrap();
        session
            .db()
            .record_artifact(&crate::db::ArtifactRecord {
                disc_id: disc.clone(),
                track_number: 1,
                artifact: "flac".into(),
                path: "/w/t1.flac".into(),
                checksum: Some("abc".into()),
                encoder: Some("flac".into()),
                settings: None,
                selected: Some(true),
                parent_path: Some("/w/t1.wav".into()),
            })
            .unwrap();
        // GET /api/track-details?disc=…&track=1 → the two rows, in order
        let Json(v) = get_track_details(
            State(state.clone()),
            Query(
                [
                    ("disc".to_string(), disc.clone()),
                    ("track".to_string(), "1".to_string()),
                ]
                .into(),
            ),
        )
        .await
        .unwrap();
        let arts = v["artifacts"].as_array().unwrap();
        assert_eq!(arts.len(), 2, "wav + flac timeline");
        assert_eq!(arts[0]["artifact"], "wav");
        assert_eq!(arts[1]["artifact"], "flac");
        assert_eq!(arts[1]["parent_path"], "/w/t1.wav", "lineage serialized");
        // a track with no rows → an empty list (not an error)
        let Json(v) = get_track_details(
            State(state.clone()),
            Query(
                [
                    ("disc".to_string(), disc.clone()),
                    ("track".to_string(), "9".to_string()),
                ]
                .into(),
            ),
        )
        .await
        .unwrap();
        assert_eq!(v["artifacts"].as_array().unwrap().len(), 0);
        // missing disc → 400
        match get_track_details(
            State(state.clone()),
            Query([("track".to_string(), "1".to_string())].into()),
        )
        .await
        {
            Err((status, _)) => assert_eq!(status, StatusCode::BAD_REQUEST),
            Ok(_) => panic!("missing disc should be rejected"),
        }
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[test]
    fn snapshot_serializes_for_sse() {
        use crate::config::MetadataServer;
        use crate::metadata::Release;
        use crate::pipeline::{TrackReport, TrackStatus};
        use crate::todo::{DaeStatus, EncStatus};

        let snap = crate::pipeline::StatusSnapshot {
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
                enc: EncStatus::Pending,
                selected: true,
                path: None,
            }],
            last_error: None,
        };
        let json = serde_json::to_string(&snap).unwrap();
        assert!(json.contains("\"disc_id\":\"p1.XXX\""));
        assert!(json.contains("\"dae\":\"reading\""));
        assert!(json.contains("\"selected\":true"));
        // the unused imports keep the test honest about the types involved
        let _ = TrackReport {
            number: 1,
            name: "track_01".into(),
            dae: DaeStatus::Done,
            enc: EncStatus::Done,
        };
    }
}
