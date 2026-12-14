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
use axum::extract::{Path, Query, Request, State};
use axum::http::StatusCode;
use axum::http::header::{AUTHORIZATION, COOKIE, HOST, HeaderValue, ORIGIN, REFERER, SET_COOKIE};
use axum::middleware::Next;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Json, Response};
use axum::routing::{delete, get, post};
use serde_json::{Value, json};
use tokio_stream::{StreamExt, wrappers::BroadcastStream};

use crate::pipeline::Control;
use crate::session::{SessionError, SessionManager, SettingsError};

/// Shared state for the web server: the session it drives, the per-launch
/// credential, and the hosts allowed in the `Host` header.
pub struct WebState {
    pub session: Arc<SessionManager>,
    /// Unpredictable per-launch credential (hex), enforced on every protected
    /// route via the `Authorization: Bearer` header or the `jack_session`
    /// cookie. Generated fresh each launch, so a captured token dies with the
    /// process and a cross-origin attacker cannot forge one.
    pub token: String,
    /// Hosts permitted in the `Host` header (DNS-rebinding defense): a request
    /// whose Host is not one of these is rejected. Defaults to the loopback
    /// names; [`WebState::new`] adds a specific bound address.
    pub allowed_hosts: Vec<String>,
    /// When the server binds a wildcard address (e.g. `0.0.0.0`) it cannot know
    /// which host the client will use, so any `Host`/`Origin` is accepted (the
    /// per-launch credential and the mutation Origin check still apply). Set by
    /// [`WebState::new`] when the bind IP is unspecified.
    pub allow_any_host: bool,
    /// Per-launch random nonce (not a credential), exposed by `/health` so the
    /// UI can detect a server restart even when the build did not change.
    pub instance: String,
    /// When the server started (for the `/health` uptime).
    pub started: std::time::Instant,
}

/// The session-cookie name carrying [`WebState::token`].
pub const SESSION_COOKIE: &str = "jack_session";

impl WebState {
    /// Build the web state for a server bound to `addr`: generate the
    /// per-launch credential and seed the allowed Hosts with the loopback
    /// names plus the bound address's own host (when it is a specific,
    /// non-wildcard address).
    pub fn new(session: Arc<SessionManager>, addr: SocketAddr) -> Self {
        let mut allowed_hosts = vec![
            "localhost".to_string(),
            "127.0.0.1".to_string(),
            "::1".to_string(),
        ];
        // a specific (non-wildcard) bind address is itself an allowed Host
        let host = addr.ip();
        if !host.is_unspecified() {
            let h = host.to_string();
            if !allowed_hosts.iter().any(|x| *x == h) {
                allowed_hosts.push(h);
            }
        }
        Self {
            session,
            token: generate_token(),
            allowed_hosts,
            // a wildcard bind cannot know the client's host: accept any Host
            allow_any_host: host.is_unspecified(),
            instance: generate_token(),
            started: std::time::Instant::now(),
        }
    }
}

/// Generate an unpredictable per-launch credential (32 random bytes, hex).
///
/// Reads from the OS entropy source (`/dev/urandom`); falls back to a
/// sha2-hashed mix of time + pid + a process-counter if the entropy source is
/// unavailable, so a token is always produced (fail-closed toward *having* a
/// credential, never toward a predictable empty one).
fn generate_token() -> String {
    let mut bytes = [0u8; 32];
    let got = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes));
    if got.is_err() {
        // fallback: hash time + pid + a monotonic-ish counter (still never
        // empty/predictably-short, though less ideal than OS entropy)
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(format!(
            "{}:{}:{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
            std::process::id(),
            bytes.len()
        ));
        hasher.update(&bytes); // bytes is still zeroed; mix it in anyway
        let digest = hasher.finalize();
        bytes.copy_from_slice(&digest);
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Parse `[ip:]port` into a [`SocketAddr`].
///
/// The web interface binds to **localhost by default** (it is not exposed on
/// the network unless an explicit non-loopback address is given):
///
/// - `"2424"` → `127.0.0.1:2424` (localhost only)
/// - `":2424"` → `127.0.0.1:2424`
/// - `"127.0.0.1:2424"` / `"localhost:2424"` → that address (hostnames resolve)
/// - `"0.0.0.0:2424"` → all interfaces (explicit opt-in)
pub fn parse_serve_addr(spec: &str) -> anyhow::Result<SocketAddr> {
    let (host, port_str) = match spec.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() => (host, port),
        Some((_, port)) => ("127.0.0.1", port), // ":2424"
        None => ("127.0.0.1", spec),            // "2424"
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
    let app = router(Arc::new(WebState::new(session, addr)));
    Ok(tokio::spawn(async move {
        eprintln!("web UI: http://{addr}");
        if let Err(e) = axum::serve(listener, app).await {
            eprintln!(" *warning* web UI: {e}");
        }
    }))
}

/// Build the web router: every route, plus the security layer (Host/Origin
/// validation + per-launch credential enforcement) applied to *all* of them —
/// reads, writes, binary artifacts, the audio stream and the SSE event feed
/// alike. Factored out of [`spawn`] so the routing + middleware can be
/// exercised in tests (`tower::ServiceExt::oneshot`) without binding a socket.
pub fn router(state: Arc<WebState>) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/health", get(health))
        .route("/api/tabs", get(list_tabs).post(add_tab))
        .route("/api/tabs/{disc}", delete(close_tab))
        .route("/api/drive", get(get_drive).post(post_drive))
        .route("/api/status", get(get_status))
        .route("/api/events", get(events))
        .route("/cover", get(cover))
        .route("/api/control", post(post_control))
        .route("/api/select", post(post_select))
        .route("/api/track-details", get(get_track_details))
        .route("/api/track-audio", get(get_track_audio))
        .route("/api/delete-artifact", post(post_delete_artifact))
        .route("/api/artifacts", get(get_artifacts))
        .route("/api/settings", get(get_settings).post(post_settings))
        .route("/api/encoders", get(get_encoders))
        .route("/api/library", get(get_library))
        .route("/api/library/art", get(get_library_art))
        .route("/api/library/import", post(post_import_library))
        // bound request bodies (JSON commands / library imports) explicitly —
        // generous for legitimate edits, but never unbounded
        .layer(axum::extract::DefaultBodyLimit::max(4 * 1024 * 1024))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            security_layer,
        ))
        .with_state(state)
}

/// Security layer applied to **every** route: DNS-rebinding-safe `Host`
/// validation, `Origin`/`Referer` validation on browser mutations, and
/// enforcement of the per-launch credential (`jack_session` cookie or
/// `Authorization: Bearer`). `GET /` is the public bootstrap: it serves the
/// page shell and sets the `HttpOnly; SameSite=Strict` session cookie, so
/// subsequent same-origin subresource requests (audio, SSE, images) are
/// authenticated without ever putting the credential in a URL, log or
/// referrer. A request that fails any check is rejected (fail closed).
async fn security_layer(State(state): State<Arc<WebState>>, req: Request, next: Next) -> Response {
    let (parts, body) = req.into_parts();

    // 1. Host validation (DNS-rebinding defense): the Host must be an allowed
    //    host. A missing/unparseable Host is rejected (every real client sends
    //    one).
    let host_ok = match parts.headers.get(HOST).and_then(|v| v.to_str().ok()) {
        // wildcard bind: any (non-empty) Host is acceptable
        Some(h) if state.allow_any_host => !normalize_host(h).is_empty(),
        Some(h) => {
            let normalized = normalize_host(h);
            state
                .allowed_hosts
                .iter()
                .any(|allowed| *allowed == normalized)
        }
        None => false,
    };
    if !host_ok {
        return forbidden("unrecognized Host header");
    }

    // 2. Origin validation on mutations (CSRF defense in depth; the
    //    SameSite=Strict cookie is the primary control). A browser mutation
    //    carries Origin (or Referer); when present it must be allowed.
    //    Non-browser clients (Bearer) may omit it.
    if matches!(
        parts.method,
        axum::http::Method::POST
            | axum::http::Method::PUT
            | axum::http::Method::DELETE
            | axum::http::Method::PATCH
    ) {
        let origin_ok = parts
            .headers
            .get(ORIGIN)
            .or_else(|| parts.headers.get(REFERER))
            .and_then(|v| v.to_str().ok())
            .map(|url| {
                // wildcard bind: any parseable Origin is acceptable
                if state.allow_any_host {
                    url_host(url).is_some()
                } else {
                    url_host(url)
                        .is_some_and(|h| state.allowed_hosts.iter().any(|allowed| *allowed == h))
                }
            })
            .unwrap_or(true); // no Origin/Referer: non-browser / same-origin
        if !origin_ok {
            return forbidden("unrecognized Origin");
        }
    }

    // 3. Credential enforcement: `GET /` (the bootstrap) and `GET /health`
    //    (the liveness/build probe) are public; every other route requires the
    //    per-launch token (cookie or Bearer header), compared in constant time.
    let path = parts.uri.path();
    let is_public = path == "/" || path == "/health";
    let token_ok = bearer_token(&parts)
        .or_else(|| session_cookie(&parts))
        .is_some_and(|t| constant_time_eq(t.as_bytes(), state.token.as_bytes()));
    if !is_public && !token_ok {
        return unauthorized();
    }

    // 4. run the handler, then attach the session cookie so the browser
    //    bootstrap completes (the credential travels in a response header).
    let mut resp = next.run(Request::from_parts(parts, body)).await;
    let cookie = format!(
        "{SESSION_COOKIE}={}; HttpOnly; SameSite=Strict; Path=/",
        state.token
    );
    if let Ok(v) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().append(SET_COOKIE, v);
    }
    resp
}

/// A 401 JSON error (missing/invalid credential).
fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "errors": ["unauthorized"] })),
    )
        .into_response()
}

/// A 403 JSON error (bad Host/Origin).
fn forbidden(detail: &str) -> Response {
    (StatusCode::FORBIDDEN, Json(json!({ "errors": [detail] }))).into_response()
}

/// Extract the bearer token from an `Authorization: Bearer <token>` header.
fn bearer_token(parts: &axum::http::request::Parts) -> Option<String> {
    let value = parts.headers.get(AUTHORIZATION)?.to_str().ok()?;
    let token = value.strip_prefix("Bearer ")?.trim();
    if token.is_empty() {
        None
    } else {
        Some(token.to_string())
    }
}

/// Extract the `jack_session` cookie value from a `Cookie` header.
fn session_cookie(parts: &axum::http::request::Parts) -> Option<String> {
    let cookies = parts.headers.get(COOKIE)?.to_str().ok()?;
    cookies.split(';').find_map(|pair| {
        let (k, v) = pair.trim().split_once('=')?;
        (k.trim() == SESSION_COOKIE).then(|| v.trim().to_string())
    })
}

/// Normalize a `Host` header value to a bare, lowercase hostname: strip the
/// port and any IPv6 brackets (`[::1]:2424` → `::1`, `localhost:2424` →
/// `localhost`).
fn normalize_host(host: &str) -> String {
    let host = host.trim();
    let bare = if let Some(rest) = host.strip_prefix('[') {
        // [::1]:port or [::1]
        rest.split(']').next().unwrap_or(rest)
    } else {
        // host:port — strip the port only when it is purely numeric
        match host.rsplit_once(':') {
            Some((h, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => h,
            _ => host,
        }
    };
    bare.to_ascii_lowercase()
}

/// Extract the normalized hostname from a URL (an `Origin` or `Referer`
/// value): `scheme://host[:port]/...` → host.
fn url_host(url: &str) -> Option<String> {
    let rest = url.split_once("://").map(|(_, r)| r)?;
    let hostport = rest.split(['/', '?', '#']).next()?;
    if hostport.is_empty() {
        None
    } else {
        Some(normalize_host(hostport))
    }
}

/// Constant-time byte equality (avoids leaking the credential through a
/// timing side channel on the token comparison).
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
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
    // a {"device": …} body overrides the configured cdrom for this read; a
    // {"disc_id": …} body (from the Library) opens that disc's tab instead of
    // reading the drive
    let (device, disc_id) = match &body {
        Some(b) => (
            b.0.get("device")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            b.0.get("disc_id")
                .and_then(|v| v.as_str())
                .map(str::to_string),
        ),
        None => (None, None),
    };
    let result = match disc_id {
        Some(disc) => state.session.open_disc(&disc).await,
        None => state.session.add_new_tab(device).await,
    };
    match result {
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
    match state.session.close(&disc).await {
        Ok(()) => Ok(Json(json!({ "ok": true }))),
        Err(e) => Err(not_found(e)),
    }
}

/// `GET /health` — a public liveness/build probe (no credential required,
/// like the `GET /` bootstrap). Reports server uptime, a per-launch instance
/// nonce (so the UI detects restarts even without a rebuild) and build
/// provenance.
async fn health(State(state): State<Arc<WebState>>) -> Json<Value> {
    Json(json!({
        "status": "ok",
        "uptime_secs": state.started.elapsed().as_secs(),
        "instance": state.instance,
        "build": serde_json::to_value(crate::buildinfo::info()).unwrap_or(Value::Null),
    }))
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

/// Library data: the recorded releases (metadata) joined with a workdir scan
/// (which files still exist → live vs. gone; the images → a cover). Partitioned
/// into `recent` (live tracked, newest first, bounded to 20), `tracked` (live),
/// `untracked` (album dirs on disk with no `releases` row, detected
/// best-effort — read-only), and `history` (gone). `?refresh=1` forces a
/// rescan of the workdir.
async fn get_library(
    State(state): State<Arc<WebState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let force = params
        .get("refresh")
        .map(|v| v == "1" || v == "true")
        .unwrap_or(false);
    let workdir = state.session.workdir();
    let db = state.session.db().clone();
    // the DB read + filesystem scan are blocking; keep them off the async runtime
    let workdir_scan = workdir.clone();
    let (releases, snap, corr_rows, tocs) = tokio::task::spawn_blocking(move || {
        let releases = db.all_releases().map_err(|e| e.to_string())?;
        let snap = crate::library::ScanCache::xdg().ensure(&workdir_scan, force);
        // correction strips: best-effort (a missing table on an old db just
        // means no strips)
        let corr_rows = db.all_corrections().unwrap_or_default();
        // per-disc track list (number, start, length) from each row's
        // jack.toc: the modal's axis + the gray rule for never-ripped tracks
        let tocs: HashMap<String, Vec<(u32, u64, u64)>> = releases
            .iter()
            .map(|r| {
                let toc = crate::toc::parse_cdrdao_toc(
                    &std::path::Path::new(&r.record.dir).join(crate::workdir::TOC_FILE),
                )
                .ok()
                .map(|t| {
                    t.audio_tracks()
                        .map(|e| (e.number, e.start, e.length))
                        .collect()
                });
                (r.record.disc_id.clone(), toc.unwrap_or_default())
            })
            .collect();
        Ok::<
            (
                Vec<crate::db::ReleaseRow>,
                crate::library::ScanSnapshot,
                Vec<crate::db::CorrRow>,
                HashMap<String, Vec<(u32, u64, u64)>>,
            ),
            String,
        >((releases, snap, corr_rows, tocs))
    })
    .await
    .map_err(|e| internal_err(&e.to_string()))?
    .map_err(|e| internal_err(&e))?;
    // aggregate per disc: [[label, count], …] rows summed per label; the
    // per-(disc, track) rows drive the modal (timeline + worst + staleness)
    let mut corr_by_disc: HashMap<String, HashMap<String, usize>> = HashMap::new();
    let mut corr_by_track: HashMap<String, HashMap<i64, &crate::db::CorrRow>> = HashMap::new();
    for row in &corr_rows {
        corr_by_track
            .entry(row.disc_id.clone())
            .or_default()
            .insert(row.track, row);
        if let Ok(pairs) = serde_json::from_str::<Vec<(String, usize)>>(&row.counts.clone()) {
            let e = corr_by_disc.entry(row.disc_id.clone()).or_default();
            for (label, n) in pairs {
                *e.entry(label).or_default() += n;
            }
        }
    }

    let mut tracked: Vec<Value> = Vec::new();
    let mut history: Vec<Value> = Vec::new();
    let mut tracked_dirs: std::collections::HashSet<String> = std::collections::HashSet::new();
    for row in &releases {
        let r = &row.record;
        tracked_dirs.insert(r.dir.clone());
        // rows may store absolute dirs (the pipeline persists resolved
        // paths); the scan is workdir-relative — relativize so the live
        // check and cover resolution match either form
        let row_dir = crate::library::rel_to_workdir(&r.dir, &workdir);
        let live = crate::library::album_has_files(&snap, &row_dir);
        // cover = whether a cover image resolved; the page builds the art URL
        // from `dir` (/api/library/art?dir=…)
        let cover =
            crate::library::pick_cover(&crate::library::album_images(&snap, &row_dir)).is_some();
        // modal data: per-track timeline/worst/staleness from the persisted
        // rows; the track list from the disc's jack.toc (a track with no row
        // was never ripped — the UI grays it)
        let tracks_json: Vec<Value> = tocs
            .get(&r.disc_id)
            .map(|tl| {
                tl.iter()
                    .map(|&(num, start, length)| {
                        let corr = corr_by_track
                            .get(&r.disc_id)
                            .and_then(|m| m.get(&(num as i64)));
                        json!({
                            "number": num,
                            "start": start,
                            "length": length,
                            "worst": corr.and_then(|c| {
                                serde_json::from_str::<Vec<(String, usize)>>(&c.counts)
                                    .ok()
                                    .and_then(|p| {
                                        crate::cdda::worst_label(p.iter().map(|(l, _)| l.as_str()))
                                            .map(|w| w.to_string())
                                    })
                            }),
                            "last_changed": corr.and_then(|c| c.last_changed.clone()),
                            "timeline": corr
                                .and_then(|c| c.timeline.as_deref())
                                .and_then(|t| serde_json::from_str::<Value>(t).ok()),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let disc_worst = tracks_json.iter().filter_map(|t| t["worst"].as_str()).fold(
            None,
            |acc: Option<&str>, w| {
                Some(match acc {
                    None => w,
                    Some(a) if crate::cdda::severity_rank(w) < crate::cdda::severity_rank(a) => w,
                    Some(a) => a,
                })
            },
        );
        let entry = json!({
            "disc_id": r.disc_id,
            "artist": r.artist,
            "album": r.album,
            "year": r.year,
            "genre": r.genre,
            "dir": r.dir,
            "last_changed": row.last_changed,
            "cover": cover,
            "corrections": corr_by_disc.get(&r.disc_id).cloned().unwrap_or_default(),
            "worst": disc_worst,
            "tracks": tracks_json,
        });
        if live {
            tracked.push(entry);
        } else {
            history.push(entry);
        }
    }
    // untracked: the scanned album dirs with no releases row, detected
    // best-effort (read-only; no DB writes until import)
    let mut untracked: Vec<Value> = Vec::new();
    let mut dirs: Vec<&String> = snap.albums.keys().collect();
    dirs.sort();
    for dir in dirs {
        if tracked_dirs.contains(dir.as_str()) {
            continue;
        }
        let scan = &snap.albums[dir];
        for album in crate::library::detect_untracked(&workdir, dir, &scan.files, &scan.images) {
            untracked.push(json!({
                "dir": album.dir,
                "artist": album.artist,
                "album": album.album,
                "year": album.year,
                "genre": album.genre,
                "cover": album.cover,
            }));
        }
    }
    // recent = the live tracked albums, newest rip first, bounded to ~20
    tracked.sort_by(|a, b| {
        b["last_changed"]
            .as_str()
            .unwrap_or("")
            .cmp(a["last_changed"].as_str().unwrap_or(""))
    });
    let recent: Vec<Value> = tracked.iter().take(20).cloned().collect();
    Ok(Json(json!({
        "scanned_at": snap.scanned_at,
        "recent": recent,
        "tracked": tracked,
        "untracked": untracked,
        "history": history,
    })))
}

/// Serve a library album's cover image (resolved from the workdir scan via the
/// [`crate::library::pick_cover`] rules), with its MIME type; 404 when the
/// album has no cover image (the page shows a placeholder instead). The album
/// is addressed by its workdir-relative `dir` — no DB lookup, so it works for
/// untracked albums too (the page builds the URL from the album's `dir`).
async fn get_library_art(
    State(state): State<Arc<WebState>>,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    let dir = match params.get("dir") {
        Some(d) if !d.is_empty() => d.clone(),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                [(axum::http::header::CONTENT_TYPE, "text/plain")],
                b"a 'dir' query parameter is required".to_vec(),
            );
        }
    };
    let workdir = state.session.workdir();
    // the row dir may be absolute; the scan is workdir-relative
    let dir = crate::library::rel_to_workdir(&dir, &workdir);
    // resolve the dir's cover image (scan only) off the async runtime; the
    // scan yields a workdir-relative path
    let img = tokio::task::spawn_blocking(move || -> Option<String> {
        let snap = crate::library::ScanCache::xdg().ensure(&workdir, false);
        let images = crate::library::album_images(&snap, &dir);
        let img = crate::library::pick_cover(&images)?;
        Some(img.to_string())
    })
    .await
    .ok()
    .flatten();
    // serve only through the authorized-root resolver (containment + regular
    // file): a scan result that escapes the workdir or is not a regular file
    // is rejected rather than served
    let resolved = img.and_then(|rel| state.session.resolve_serving_path(&rel).ok());
    match resolved.and_then(|p| std::fs::read(&p).ok().map(|data| (p, data))) {
        Some((p, data)) => (
            StatusCode::OK,
            [(axum::http::header::CONTENT_TYPE, image_mime(&p))],
            data,
        ),
        None => (
            StatusCode::NOT_FOUND,
            [(axum::http::header::CONTENT_TYPE, "text/plain")],
            b"no cover art".to_vec(),
        ),
    }
}

/// Import untracked albums into the library — creates their `releases` rows.
/// Body `{"all": true}` imports every detected untracked album (the "Import
/// all" button); `{"items": [{dir, artist, album, year, genre}]}` imports the
/// chosen ones (per-row Import buttons). Idempotent: the disc id comes from
/// the album's `jack.toc` when present, else a deterministic synthetic id
/// (`local-<hash(dir, artist, album)>`), so re-importing refreshes the row
/// instead of duplicating it.
async fn post_import_library(
    State(state): State<Arc<WebState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    // collect the albums to import: `all` re-detects from the scan (read-only);
    // `items` takes them as given (the page already has the detected metadata)
    let workdir = state.session.workdir();
    let db = state.session.db().clone();
    let albums: Vec<crate::library::UntrackedAlbum> =
        if body.get("all").and_then(|v| v.as_bool()).unwrap_or(false) {
            // clone so the branch closure does not consume the originals (the
            // upsert below reuses them)
            let workdir = workdir.clone();
            let db = db.clone();
            tokio::task::spawn_blocking(move || {
                let releases = db.all_releases().map_err(|e| e.to_string())?;
                let snap = crate::library::ScanCache::xdg().ensure(&workdir, false);
                let tracked_dirs: std::collections::HashSet<String> =
                    releases.iter().map(|r| r.record.dir.clone()).collect();
                let mut out = Vec::new();
                let mut dirs: Vec<&String> = snap.albums.keys().collect();
                dirs.sort();
                for dir in dirs {
                    if tracked_dirs.contains(dir.as_str()) {
                        continue;
                    }
                    let scan = &snap.albums[dir];
                    out.extend(crate::library::detect_untracked(
                        &workdir,
                        dir,
                        &scan.files,
                        &scan.images,
                    ));
                }
                Ok::<Vec<crate::library::UntrackedAlbum>, String>(out)
            })
            .await
            .map_err(|e| internal_err(&e.to_string()))?
            .map_err(|e| internal_err(&e))?
        } else if let Some(items) = body.get("items").and_then(|v| v.as_array()) {
            items
                .iter()
                .filter_map(|it| {
                    let dir = it.get("dir").and_then(|v| v.as_str())?;
                    if dir.is_empty() {
                        return None;
                    }
                    let field = |k: &str| it.get(k).and_then(|v| v.as_str()).map(str::to_string);
                    Some(crate::library::UntrackedAlbum {
                        dir: dir.to_string(),
                        artist: field("artist"),
                        album: field("album"),
                        year: field("year"),
                        genre: field("genre"),
                        cover: false,
                    })
                })
                .collect()
        } else {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "body must be {\"all\": true} or {\"items\": [...]}"})),
            ));
        };

    if albums.is_empty() {
        return Ok(Json(json!({"imported": 0, "disc_ids": []})));
    }

    // upsert the releases rows (DB writes + toc reads off the async runtime)
    let disc_ids = tokio::task::spawn_blocking(move || -> Result<Vec<String>, String> {
        let mut ids = Vec::new();
        for a in &albums {
            let disc_id = crate::library::disc_id_for(
                &workdir,
                &a.dir,
                a.artist.as_deref().unwrap_or(""),
                a.album.as_deref().unwrap_or(""),
            );
            db.upsert_release(&crate::db::ReleaseRecord {
                disc_id: disc_id.clone(),
                artist: a.artist.clone(),
                album: a.album.clone(),
                year: a.year.clone(),
                genre: a.genre.clone(),
                dir: a.dir.clone(),
                art_path: None,
            })
            .map_err(|e| e.to_string())?;
            ids.push(disc_id);
        }
        Ok(ids)
    })
    .await
    .map_err(|e| internal_err(&e.to_string()))?
    .map_err(|e| internal_err(&e))?;

    Ok(Json(
        json!({"imported": disc_ids.len(), "disc_ids": disc_ids}),
    ))
}

/// The MIME type for an image path (cover serving).
fn image_mime(path: &std::path::Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => "image/png",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("bmp") => "image/bmp",
        Some("tif") | Some("tiff") => "image/tiff",
        _ => "image/jpeg",
    }
}

/// A 500 JSON error.
fn internal_err(msg: &str) -> (StatusCode, Json<Value>) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "errors": [msg] })),
    )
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
            // the disc guard reads the drive (blocking); keep it off the
            // async runtime
            let st = state.clone();
            let disc_owned = disc.to_string();
            let outcome =
                tokio::task::spawn_blocking(move || st.session.start_checked(&disc_owned))
                    .await
                    .map_err(|e| internal_err(&e.to_string()))?
                    .map_err(session_err)?;
            return Ok(Json(match outcome {
                crate::session::StartOutcome::Confirm(c) => {
                    json!({ "ok": true, "action": action, "confirm": c })
                }
                crate::session::StartOutcome::Started(_) => {
                    json!({ "ok": true, "action": action })
                }
            }));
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

/// `GET /api/drive` — the cached drive state (the watcher refreshes it on
/// media uevents; polling never touches the drive). `running` reflects any
/// tab's active rip (the drive button's Stop role).
async fn get_drive(State(state): State<Arc<WebState>>) -> Json<Value> {
    let d = state.session.drive();
    Json(json!({
        "device": d.device,
        "media": d.media,
        "disc_id": d.disc_id,
        "running": state.session.any_running(),
    }))
}

/// `POST /api/drive` — `{"action": "stop"|"eject"|"load"}`:
/// - `stop`: abort the running rip (the button's role while a tab runs)
/// - `eject`/`load`: tray ioctls (the ioctl may queue behind a running
///   read; the watcher's uevent re-probe refreshes the cached state)
async fn post_drive(
    State(state): State<Arc<WebState>>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let action = body.get("action").and_then(|v| v.as_str()).unwrap_or("");
    match action {
        "stop" => {
            let disc = state
                .session
                .running_disc()
                .ok_or_else(|| bad_request("no rip is running"))?;
            let st = state.clone();
            tokio::task::spawn_blocking(move || st.session.control(&disc, Control::Abort))
                .await
                .map_err(|e| internal_err(&e.to_string()))?
                .map_err(session_err)?;
        }
        "eject" | "load" => {
            // the configured device (the cached state's device only fills
            // after the first probe)
            let device = state.session.drive_source().0;
            let eject = action == "eject";
            let r = tokio::task::spawn_blocking(move || crate::drive::tray(&device, eject))
                .await
                .map_err(|e| internal_err(&e.to_string()))?;
            r.map_err(|e| internal_err(&format!("tray {action}: {e}")))?;
        }
        _ => {
            return Err(bad_request("action must be 'stop', 'eject', or 'load'"));
        }
    }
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

/// Serve a track's playable audio (the encoded file, or the WAV when nothing is
/// encoded yet) so the web UI can play it. 400 on a missing/invalid query,
/// 404 when the track has no playable artifact or the file is gone from disk.
async fn get_track_audio(
    State(state): State<Arc<WebState>>,
    Query(params): Query<HashMap<String, String>>,
    headers: axum::http::HeaderMap,
) -> axum::response::Response {
    let json_err =
        |code: StatusCode, msg: String| (code, Json(json!({ "errors": [msg] }))).into_response();
    let disc = match params.get("disc") {
        Some(d) => d,
        None => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "a 'disc' query parameter is required".to_string(),
            );
        }
    };
    let track = match params.get("track").and_then(|s| s.parse::<u32>().ok()) {
        Some(t) => t,
        None => {
            return json_err(
                StatusCode::BAD_REQUEST,
                "a numeric 'track' query parameter is required".to_string(),
            );
        }
    };
    match state.session.track_audio_path(disc, track) {
        Ok(Some(path)) => {
            use axum::body::Bytes;
            use axum::http::header::{self, HeaderValue};
            use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};
            // open the (resolver-validated) artifact and stream the requested
            // slice in bounded chunks — never buffer the whole range/file.
            let mut file = match tokio::fs::File::open(&path).await {
                Ok(f) => f,
                Err(_) => {
                    return json_err(
                        StatusCode::NOT_FOUND,
                        format!("cannot read the audio file for track {track}"),
                    );
                }
            };
            let size = match file.metadata().await {
                Ok(m) => m.len(),
                Err(_) => {
                    return json_err(
                        StatusCode::NOT_FOUND,
                        format!("cannot read the audio file for track {track}"),
                    );
                }
            };
            // Honor an optional single `Range: bytes=…` header so the player
            // can seek; resolve suffix/open forms against the known size.
            let range = headers
                .get(header::RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(|h| resolve_range(h, size));
            let (start, end, partial) = match range {
                Some((s, e)) if s < size => (s, e.max(s).min(size - 1), true),
                // the requested range starts past the end of the file
                Some(_) => {
                    return (
                        StatusCode::RANGE_NOT_SATISFIABLE,
                        [
                            (header::CONTENT_RANGE, format!("bytes */{size}")),
                            (header::ACCEPT_RANGES, "bytes".to_string()),
                        ],
                        (),
                    )
                        .into_response();
                }
                None => (0, size.saturating_sub(1), false),
            };
            let length = end - start + 1;
            // stream the slice through a bounded channel: a small reader task
            // feeds fixed-size chunks, so a large file (or a full-file request)
            // is never allocated in memory at once. The task ends when the
            // receiver is dropped (the client disconnected) or the slice is
            // fully read.
            let (tx, rx) = tokio::sync::mpsc::channel::<Bytes>(4);
            tokio::spawn(async move {
                if start > 0 && file.seek(SeekFrom::Start(start)).await.is_err() {
                    return;
                }
                let mut buf = vec![0u8; 64 * 1024];
                let mut remaining = length;
                while remaining > 0 {
                    let want = buf.len().min(remaining as usize);
                    match file.read(&mut buf[..want]).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if tx.send(Bytes::copy_from_slice(&buf[..n])).await.is_err() {
                                break; // receiver dropped: client went away
                            }
                            remaining -= n as u64;
                        }
                    }
                }
            });
            let body = axum::body::Body::from_stream(
                tokio_stream::wrappers::ReceiverStream::new(rx)
                    .map(|b| Ok::<Bytes, std::convert::Infallible>(b)),
            );
            let mut resp = (
                if partial {
                    StatusCode::PARTIAL_CONTENT
                } else {
                    StatusCode::OK
                },
                [
                    (header::CONTENT_TYPE, audio_mime(&path)),
                    (header::ACCEPT_RANGES, "bytes"),
                ],
                body,
            )
                .into_response();
            // the exact byte count is known, so advertise Content-Length even
            // though the body is streamed (helps the player seek/progress)
            if let Ok(v) = HeaderValue::from_str(&length.to_string()) {
                resp.headers_mut().insert(header::CONTENT_LENGTH, v);
            }
            if partial {
                if let Ok(v) = HeaderValue::from_str(&format!("bytes {start}-{end}/{size}")) {
                    resp.headers_mut().insert(header::CONTENT_RANGE, v);
                }
            }
            resp
        }
        Ok(None) => json_err(
            StatusCode::NOT_FOUND,
            "this track has no playable artifact yet".to_string(),
        ),
        Err(e) => json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// Resolve a single `Range: bytes=…` spec against a known file size into an
/// inclusive `(start, end)` byte pair. Supports `bytes=S-E`, `bytes=S-`, and
/// `bytes=-E`; only the first range of a multi-range header is honored. `None`
/// when the spec is missing or unparseable (the caller then serves the whole
/// file).
fn resolve_range(header: &str, size: u64) -> Option<(u64, u64)> {
    let spec = header.strip_prefix("bytes=")?.trim();
    let spec = spec.split(',').next()?.trim();
    let (s, e) = spec.split_once('-')?;
    let s = s.trim();
    let e = e.trim();
    match (s, e) {
        ("", "") => None,
        ("", ee) => {
            // bytes=-E → the last E bytes
            let n: u64 = ee.parse().ok()?;
            if n == 0 {
                return Some((0, size.saturating_sub(1)));
            }
            Some((size.saturating_sub(n), size.saturating_sub(1)))
        }
        (ss, "") => {
            // bytes=S- → from S to the end
            let start: u64 = ss.parse().ok()?;
            Some((start, size.saturating_sub(1)))
        }
        (ss, ee) => {
            // bytes=S-E
            let start: u64 = ss.parse().ok()?;
            let end: u64 = ee.parse().ok()?;
            Some((start, end))
        }
    }
}

/// Delete one of a track's artifacts: `{"disc": …, "track": N, "kind":
/// "dae"|"enc"}`. Removes the file and marks it deleted in the provenance DB.
async fn post_delete_artifact(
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
    let kind = body.get("kind").and_then(|v| v.as_str()).unwrap_or("");
    if kind != "dae" && kind != "enc" {
        return Err(bad_request("'kind' must be 'dae' or 'enc'"));
    }
    state
        .session
        .delete_artifact(disc, track, kind)
        .map_err(session_err)?;
    Ok(Json(json!({ "ok": true, "track": track, "kind": kind })))
}

/// Which artifacts exist per track for a disc (drives the web UI's per-artifact
/// delete/play buttons): `{ "tracks": { "<n>": { "dae": <path|null>, "enc":
/// <path|null> } } }`. Only non-deleted artifacts **that still resolve to a
/// regular file under the authorized roots** are listed — the DB is global and
/// outlives workdirs, so stale rows from another workdir must not light up the
/// buttons for a disc not ripped here. Unknown disc → 404.
async fn get_artifacts(
    State(state): State<Arc<WebState>>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let disc = params
        .get("disc")
        .ok_or_else(|| bad_request("a 'disc' query parameter is required"))?;
    state.session.find(disc).map_err(session_err)?;
    let rows = state
        .session
        .db()
        .artifacts_for_disc(disc)
        .map_err(|e| session_err(SessionError::Db(e.to_string())))?;
    let mut tracks = serde_json::Map::new();
    for r in rows.iter().filter(|r| !r.deleted) {
        // report an artifact only when it actually resolves now (regular file
        // under the authorized roots); stale DB rows from another workdir are
        // skipped so the UI's play/delete buttons reflect reality
        if state.session.resolve_serving_path(&r.path).is_err() {
            continue;
        }
        let entry = tracks
            .entry(r.track_number.to_string())
            .or_insert_with(|| json!({ "dae": null, "enc": null }));
        if r.artifact == "wav" {
            entry["dae"] = json!(r.path);
        } else {
            entry["enc"] = json!(r.path);
        }
    }
    Ok(Json(json!({ "tracks": tracks })))
}

/// Map an artifact file's extension to its audio MIME type.
fn audio_mime(path: &std::path::Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "flac" => "audio/flac",
        "mp3" => "audio/mpeg",
        "ogg" | "oga" => "audio/ogg",
        "wav" => "audio/wav",
        "m4a" | "aac" => "audio/mp4",
        "opus" => "audio/opus",
        _ => "application/octet-stream",
    }
}

/// Current settings as a JSON object (rc key → string value): the global set
/// (no `disc`) or a disc tab's rip-relevant subset (`?disc=`).
/// GET /api/encoders — the built-in encoder targets + installed state + the
/// install hint for the detected package manager (drives the settings
/// targets checklist: uninstalled targets are disabled + hinted).
async fn get_encoders() -> Json<Value> {
    Json(json!({ "targets": crate::pipeline::encoder_targets() }))
}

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
/// are state conflicts (busy/preparing/locked/unknown disc), not server faults.
fn session_err(e: SessionError) -> (StatusCode, Json<Value>) {
    let code = match e {
        SessionError::Busy | SessionError::Preparing | SessionError::Locked(_) => {
            StatusCode::CONFLICT
        }
        SessionError::UnknownDisc(_) => StatusCode::NOT_FOUND,
        SessionError::Toc(_) => StatusCode::BAD_REQUEST,
        SessionError::Db(_) | SessionError::Path(_) => StatusCode::INTERNAL_SERVER_ERROR,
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
       margin: 0; padding: 0; }
h1 { font-size: 1.1rem; font-weight: 600; color: #9cf; }
h2 { font-size: 1rem; font-weight: 600; color: #9cf; margin-top: 2rem; }
table { border-collapse: collapse; width: 100%; margin: 1rem 0; }
td, th { padding: .3rem .5rem; border-bottom: 1px solid #333; text-align: left; }
.badge { padding: .1rem .5rem; border-radius: .6rem; font-size: .8rem; }
/* live DAE progress: thin bar + % beside the badge while the track reads */
.track-progress { display: inline-block; width: 90px; height: 4px; margin-left: .45rem; background: #21324a; border-radius: 2px; overflow: hidden; vertical-align: middle; }
.track-progress-fill { display: block; height: 100%; background: #58a6ff; }
.track-progress-pct { margin-left: .35rem; font-size: .75rem; color: #8b949e; }
/* paranoia correction strip beside the DAE badge + library album cell:
   one segment per event class, width = share, tooltip = meaning */
.corr-strip { display: inline-flex; width: 120px; height: 6px; margin-left: .45rem; border-radius: 3px; overflow: hidden; background: #21324a; vertical-align: middle; }
.corr-seg { display: block; height: 100%; }
/* worst-color circle (track + album): severity color of the worst class */
.corr-circle { display: inline-block; width: 10px; height: 10px; border-radius: 50%; margin-left: .45rem; vertical-align: middle; cursor: pointer; }
.corr-circle-gray { cursor: default; }
/* positional timeline: uniform-width 1 s buckets, dominant-class color */
.corr-timeline-wrap { display: inline-block; vertical-align: middle; margin-left: .45rem; }
.corr-timeline { display: flex; height: 8px; border-radius: 2px; overflow: hidden; background: #161b22; }
.corr-bucket { flex: 0 0 2px; width: 2px; height: 100%; }
.corr-axes { margin-top: 2px; }
.corr-axis { display: flex; align-items: baseline; gap: 4px; }
.corr-axis-label { width: 42px; font-size: .65rem; color: #6e7681; }
.corr-axis-ticks { display: flex; flex: 1; justify-content: space-between; font-size: .65rem; color: #6e7681; }
/* full-data modal */
.corr-modal { position: fixed; inset: 0; background: rgba(1, 4, 9, .6); display: flex; align-items: center; justify-content: center; z-index: 60; }
.corr-modal-box { background: #0d1117; border: 1px solid #30363d; border-radius: 8px; padding: 1rem 1.2rem; max-width: 960px; max-height: 80vh; overflow: auto; }
.corr-modal-head { display: flex; gap: .9rem; align-items: baseline; margin-bottom: .7rem; font-weight: 600; }
.corr-modal-worst, .corr-modal-lc { font-size: .75rem; font-weight: 400; color: #8b949e; }
.corr-modal-sec { margin-bottom: .9rem; }
.corr-modal-sec-head { display: flex; gap: .6rem; align-items: baseline; font-size: .8rem; font-weight: 600; margin-bottom: .3rem; }
.corr-modal-counts { font-size: .7rem; color: #8b949e; margin: .25rem 0; }
/* failed-stage reason: inline next to the badge + in the track details */
.stage-error { color: #ff7b72; font-size: .85em; margin-left: .4rem; }
.details-error { color: #ff7b72; margin: .3rem 0; }
.track-length { color: #8b949e; font-size: .85rem; white-space: nowrap; }
.pending { background: #333; color: #999; }
.queued { background: #24303c; color: #9cf; }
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
          border-radius: .3rem; padding: .4rem .7rem; margin: .6rem 1.5rem; }
.banner button { background: transparent; color: #ff7b72; border: 0; font: inherit;
          cursor: pointer; padding: 0 .3rem; font-size: 1.1rem; }
.toast { position: fixed; bottom: 1.2rem; left: 50%; transform: translateX(-50%);
          background: #1d4d8f; color: #fff; border-radius: .3rem; padding: .5rem .9rem;
          max-width: 40rem; box-shadow: 0 2px 8px rgba(0,0,0,.5); z-index: 10; }
/* brand chip (header left, before the tabs): clickable → version popup;
   the dot reflects the /health connection state (green ok / amber stale) */
#brand { display: inline-flex; align-items: center; gap: .45rem; background: transparent;
          border: 0; color: #ddd; font: inherit; font-weight: 600; cursor: pointer;
          padding: .2rem .4rem; border-radius: .3rem; }
#brand:hover { color: #9cf; background: #1a1a1a; }
#brand .dot { width: .55rem; height: .55rem; border-radius: 50%; flex: 0 0 auto; }
.dot.ok { background: #3fb950; }
.dot.warn { background: #d29922; }
#brand-ver { color: #8b949e; font-weight: 400; }
/* reload prompt: info-styled banner (blue, not the red error banner) with a
   Reload action; reused .banner layout */
#reload-banner { background: #1d4d8f; color: #fff; border-color: #2a5ca8; }
/* white text on the blue banner is for the × dismiss only; scoping it to
   #reload-close keeps #reload-go's own blue-on-white readable (a broad
   `#reload-banner button` would outrank #reload-go by specificity) */
#reload-banner #reload-close { color: #fff; }
.banner-actions { display: inline-flex; gap: .5rem; align-items: center; }
#reload-go { background: #fff; color: #1d4d8f; border: 0; border-radius: .3rem;
          padding: .2rem .7rem; cursor: pointer; font: inherit; font-weight: 600; }
/* version popup (modal overlay) */
#verpop { position: fixed; inset: 0; background: rgba(0,0,0,.6); display: flex;
          align-items: center; justify-content: center; z-index: 50; }
#verpop-card { background: #1a1a1a; border: 1px solid #444; border-radius: .5rem;
          padding: 1rem 1.2rem; max-width: 34rem; width: 90%;
          box-shadow: 0 4px 20px rgba(0,0,0,.6); }
#verpop-head { display: flex; justify-content: space-between; align-items: center;
          font-weight: 600; color: #9cf; margin-bottom: .6rem; }
#verpop-close { background: transparent; border: 0; color: #999; font-size: 1.2rem;
          cursor: pointer; padding: 0 .2rem; }
#verpop-close:hover { color: #fff; }
.vp-row { display: flex; gap: .8rem; padding: .15rem 0; }
.vp-k { color: #8b949e; min-width: 6.5rem; flex: 0 0 auto; }
.vp-v { color: #ddd; word-break: break-word; }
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
#settings-disclosure summary { font-size: 1rem; font-weight: 600; color: #9cf; cursor: pointer; margin: 2rem 0 1rem; user-select: none; }
/* targets checklist: wav + encoder rows, uninstalled disabled + hinted */
.targets-wide { display: flex; flex-direction: column; gap: .25rem; }
.targets-label { color: #8b949e; font-size: .85rem; }
.targets-row { display: flex; align-items: center; gap: .5rem; }
.targets-hint { color: #d29922; font-size: .8rem; }
/* the paranoia hint is a bare span: give it its own full-width grid row so
   it does not shift every following label/field pair by one cell */
#hint-paranoia { grid-column: 1 / -1; }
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
/* summary row + no-paranoia warning chip (amber = degraded quality mode) */
#sumrow { display: flex; align-items: center; gap: .6rem; }
.chip-warn { background: #d29922; color: #1a1a1a; border-radius: .6rem; padding: .1rem .55rem; font-size: .8rem; font-weight: 600; }
.tui-pad { background: #111; color: #ddd; padding: .4rem .6rem; white-space: pre;
          min-height: 9rem; overflow-x: auto; }
.tui-pad .active { color: #ffd75e; }
/* top header: a full-width bar — tabs anchored top-left, the player top-right;
   sticky on scroll. The page is full-width (no centered column), so the header
   spans to the left/right borders. */
#header { display: flex; align-items: center; justify-content: flex-start; gap: .8rem;
          position: sticky; top: 0; z-index: 20; background: #111;
          padding: .3rem 1.5rem; border-bottom: 1px solid #2a2a2a;
          /* stable height: the player (audio controls) fits within it, so the
             header doesn't resize when the player appears/disappears */
          min-height: 2.5rem; }
/* tab bar */
#tabbar { display: flex; gap: .3rem; flex-wrap: wrap; align-items: center; }
.tab { background: #222; color: #bbb; border: 1px solid #444; padding: .3rem .7rem;
          cursor: pointer; border-radius: .3rem; font: inherit; display: inline-flex;
          align-items: center; gap: .45rem; }
.tab.active { background: #1d4d8f; color: #fff; border-color: #1d4d8f; }
.tab .tab-x { opacity: .6; font-weight: 700; }
.tab .tab-x:hover { opacity: 1; color: #ff7b72; }
#btn-add { background: #1d4d1d; color: #7ee787; border: 1px solid #444;
          padding: .3rem .8rem; cursor: pointer; border-radius: .3rem; font: inherit;
          font-weight: 700; }
/* the tab with an active rip: amber ring (the drive button's Stop role
   mirrors the same state) */
.tab.tab-running { border-color: #d29922; box-shadow: inset 0 0 0 1px #d29922; }
.tab.tab-running .tab-label { color: #ffd75e; }
/* drive button: role-switches Stop > Eject > Load (the cached /api/drive
   state; the watcher's uevent probe refreshes it) */
#btn-drive { background: #222; color: #bbb; border: 1px solid #444;
          padding: .3rem .7rem; cursor: pointer; border-radius: .3rem; font: inherit; }
#btn-drive:hover { background: #2d2d2d; color: #fff; }
#btn-drive[data-role="stop"] { background: #6e2b2b; color: #ffd7d7; border-color: #d29922; }
/* per-track row controls: play (primary), collapse toggle (subtle), delete */
.track-play { background: #1d4d8f; color: #fff; border: 0; border-radius: .3rem;
          padding: 0; width: 1.7rem; height: 1.5rem; cursor: pointer; display: inline-flex;
          align-items: center; justify-content: center; vertical-align: middle; }
.track-play:hover { background: #2a5ca8; }
.track-play svg { display: block; }
.track-toggle { background: transparent; color: #9cf; border: 0; padding: .1rem .35rem;
          cursor: pointer; font-size: .9rem; }
.track-toggle:hover { color: #fff; }
.artifact-delete { background: transparent; color: #999; border: 0; padding: .1rem .3rem;
          cursor: pointer; font-size: .85rem; margin-left: .3rem; }
.artifact-delete:hover { color: #ff7b72; }
tr.playing { background: #16202e; }
/* now-playing player: floats top-right of the header (no panel/background —
   just the title + audio controls); compact so it fits the header's stable
   min-height without resizing it. Persistent across tabs while audio plays. */
#now-playing { display: flex; align-items: center; gap: .8rem;
          padding: 0; flex: 0 0 auto; margin-left: auto; }
/* full-width page: the content sections carry their own horizontal padding so
   they line up with the header (which spans to the borders) */
#rip-section, #library-section, #settings-section { padding: 1rem 1.5rem; }
#np-title { color: #9cf; white-space: nowrap; overflow: hidden; text-overflow: ellipsis;
          max-width: 16rem; }
#now-playing audio { flex: 1; min-width: 0; height: 2rem; }
/* per-track collapsible details (timeline + provenance) */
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
/* library tab */
.lib-meta { color: #777; font-size: .8rem; margin: .3rem 0 .6rem; }
.lib-grid { display: grid; grid-template-columns: repeat(auto-fill, minmax(9rem, 1fr));
            gap: .8rem; }
.lib-card { background: #1a1a1a; border: 1px solid #333; border-radius: .4rem;
            padding: .5rem; cursor: pointer; text-align: center; font: inherit;
            color: inherit; display: flex; flex-direction: column; gap: .4rem; }
.lib-card:hover { border-color: #1d4d8f; background: #16202e; }
.lib-art-wrap { aspect-ratio: 1; display: flex; align-items: center; justify-content: center;
                background: #111; border-radius: .3rem; overflow: hidden; }
.lib-art { width: 100%; height: 100%; object-fit: cover; display: block; }
.lib-art-placeholder { font-size: 2.5rem; color: #444; }
.lib-card-meta { display: flex; flex-direction: column; gap: .1rem; }
.lib-artist { color: #9cf; font-size: .85rem; overflow: hidden; text-overflow: ellipsis;
              white-space: nowrap; }
.lib-album { color: #ccc; font-size: .8rem; overflow: hidden; text-overflow: ellipsis;
             white-space: nowrap; }
.lib-search { width: 100%; max-width: 24rem; padding: .35rem .5rem;
              background: #111; color: #ddd; border: 1px solid #444; border-radius: .3rem;
              font: inherit; }
/* filter bar above a library table (search + import-all) */
.lib-filter-bar { display: flex; gap: .6rem; align-items: center; margin-bottom: .6rem; }
.lib-filter-bar .lib-search { flex: 1; }
.lib-table th[data-sort] { cursor: pointer; user-select: none; }
.lib-table th[data-sort]:hover { color: #9cf; }
.lib-table tbody tr { cursor: pointer; }
.lib-table tbody tr:hover { background: #16202e; }
/* import affordances (untracked staging area) */
.lib-import-btn, #btn-import-all { background: #1a1a1a; color: #9cf; border: 1px solid #444;
              border-radius: .3rem; padding: .3rem .7rem; cursor: pointer; font: inherit;
              white-space: nowrap; }
.lib-import-btn:hover, #btn-import-all:hover { border-color: #1d4d8f; background: #16202e; }
/* untracked row preview (expanded by clicking the row) */
.lib-preview-row > td { background: #161616; }
.lib-preview { display: flex; gap: .8rem; align-items: flex-start; padding: .2rem 0 .5rem; }
.lib-preview-art { width: 5rem; height: 5rem; object-fit: cover; border-radius: .3rem; }
.lib-preview-info { display: flex; flex-direction: column; gap: .4rem; align-items: flex-start; }
.lib-preview-dir { color: #9cf; font-size: .85rem; }
.lib-preview-tags { color: #8b949e; font-size: .85rem; }
#btn-import-all { background: #1d4d8f; color: #fff; border-color: #1d4d8f; }
#btn-import-all:hover { background: #2a6bc4; border-color: #2a6bc4; }
.lib-history-row { display: flex; justify-content: space-between; gap: .8rem; width: 100%;
                   background: #1a1a1a; border: 1px solid #333; border-radius: .3rem;
                   padding: .4rem .6rem; margin-bottom: .35rem; cursor: pointer;
                   font: inherit; color: inherit; text-align: left; }
.lib-history-row:hover { border-color: #1d4d8f; background: #16202e; }
.lib-h-title { color: #ccc; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.lib-h-disc { color: #777; font-size: .8rem; white-space: nowrap; }
.lib-empty { color: #777; font-style: italic; padding: .6rem 0; }
</style>
</head>
<body>
<div id="header">
  <button id="brand" type="button" title="Version info">
    <span id="brand-dot" class="dot ok"></span><span>jack</span><span id="brand-ver"></span>
  </button>
  <div id="tabbar">
    <button class="tab" id="tab-global" type="button">Settings</button>
    <button class="tab active" id="tab-library" type="button">Library</button>
    <button id="btn-add" type="button" title="Add a rip — reads the drive's TOC">+</button>
    <button id="btn-drive" type="button" data-role="" title="Drive">…</button>
  </div>
  <div id="now-playing" style="display:none">
    <span id="np-title"></span>
    <audio id="player" controls preload="none"></audio>
  </div>
</div>

<div id="banner" class="banner" style="display:none" role="alert">
  <span id="banner-msg"></span>
  <button id="banner-close" type="button" aria-label="dismiss">&times;</button>
</div>

<div id="toast" class="toast" style="display:none" role="status"></div>
<div id="corr-modal" class="corr-modal" style="display:none" role="dialog" aria-modal="true"><div class="corr-modal-box"></div></div>

<div id="reload-banner" class="banner" style="display:none" role="alert">
  <span id="reload-msg"></span>
  <span class="banner-actions">
    <button id="reload-go" type="button">Reload</button>
    <button id="reload-close" type="button" aria-label="dismiss">&times;</button>
  </span>
</div>

<div id="verpop" style="display:none">
  <div id="verpop-card">
    <div id="verpop-head"><span>jack — version</span>
      <button id="verpop-close" type="button" aria-label="close">&times;</button></div>
    <div id="verpop-body"></div>
  </div>
</div>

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
    <div id="sumrow"><div id="sum"></div><span id="paranoia-chip" class="chip-warn" style="display:none" title="paranoia correction disabled (fast testing mode): scratched discs rip imperfectly">⚠ no-paranoia — fast testing mode, imperfect rips on scratched discs</span></div>
    <img id="cover" src="" alt="cover art">
    <table>
    <thead><tr><th title="select"></th><th>#</th><th title="play"></th><th>track</th><th title="length">length</th><th>DAE</th><th>ENC</th><th></th></tr></thead>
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

<div id="library-section">
  <div class="topbar">
    <div class="view-toggle" role="radiogroup" aria-label="library view" id="lib-view-toggle">
      <button class="view-btn active" data-view="recent" type="button" role="radio" aria-checked="true">Recent</button>
      <button class="view-btn" data-view="tracked" type="button" role="radio" aria-checked="false">Tracked</button>
      <button class="view-btn" data-view="untracked" type="button" role="radio" aria-checked="false">Untracked</button>
      <button class="view-btn" data-view="history" type="button" role="radio" aria-checked="false">History</button>
    </div>
    <div class="controls">
      <button id="btn-lib-refresh" type="button" title="Rescan the workdir">Refresh</button>
    </div>
  </div>
  <div id="lib-scanned" class="lib-meta"></div>
  <div id="lib-recent" class="lib-grid"></div>
  <div id="lib-tracked" style="display:none">
    <div class="lib-filter-bar">
      <input id="lib-search" class="lib-search" type="search" placeholder="Filter artist or album…" aria-label="filter the tracked albums">
    </div>
    <table id="lib-table" class="lib-table">
      <thead><tr>
        <th data-sort="artist" title="sort by artist">Artist</th>
        <th data-sort="album" title="sort by album">Album</th>
        <th data-sort="year" title="sort by year">Year</th>
        <th data-sort="genre" title="sort by genre">Genre</th>
      </tr></thead>
      <tbody id="lib-tracked-body"></tbody>
    </table>
  </div>
  <div id="lib-untracked" style="display:none">
    <div class="lib-filter-bar">
      <input id="lib-untracked-search" class="lib-search" type="search" placeholder="Filter artist or album…" aria-label="filter the untracked albums">
      <button id="btn-import-all" type="button" title="Import the albums shown into the library">Import all</button>
    </div>
    <table id="lib-untracked-table" class="lib-table">
      <thead><tr>
        <th data-sort="artist" title="sort by artist">Artist</th>
        <th data-sort="album" title="sort by album">Album</th>
        <th data-sort="year" title="sort by year">Year</th>
        <th data-sort="genre" title="sort by genre">Genre</th>
        <th title="import into the library">Import</th>
      </tr></thead>
      <tbody id="lib-untracked-body"></tbody>
    </table>
  </div>
  <div id="lib-history" style="display:none"></div>
</div>

<div id="settings-section" style="display:none">
<details id="settings-disclosure">
<summary>Settings</summary>
<form id="settings-form">
  <label for="f-device" class="wide">device (cdrom drive or disc image; the + button reads this)</label>
  <input id="f-device" name="device" type="text" class="wide">
  <label for="f-auto_read" class="wide">auto-read (a disc closing in the drive runs the + flow automatically — adds/refreshes its tab; an already-open tab is just selected)</label>
  <input id="f-auto_read" name="auto_read" type="checkbox">
  <div class="wide targets-wide">
    <span class="targets-label">targets (what this rip produces; uninstalled encoders are disabled)</span>
    <div class="targets-row"><label for="f-keep_wavs">keep WAV (.wav)</label><input id="f-keep_wavs" name="keep_wavs" type="checkbox"><span class="targets-hint" id="hint-wav"></span></div>
    <div class="targets-row"><label for="f-t-oggenc">.ogg (oggenc)</label><input id="f-t-oggenc" name="targets" value="oggenc" type="checkbox"><span class="targets-hint" id="hint-oggenc"></span></div>
    <div class="targets-row"><label for="f-t-flac">.flac (flac)</label><input id="f-t-flac" name="targets" value="flac" type="checkbox"><span class="targets-hint" id="hint-flac"></span></div>
    <div class="targets-row"><label for="f-t-lame">.mp3 (lame)</label><input id="f-t-lame" name="targets" value="lame" type="checkbox"><span class="targets-hint" id="hint-lame"></span></div>
    <div class="targets-row"><label for="f-t-fdkaac">.m4a (fdkaac)</label><input id="f-t-fdkaac" name="targets" value="fdkaac" type="checkbox"><span class="targets-hint" id="hint-fdkaac"></span></div>
  </div>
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
  <label for="f-paranoia">paranoia</label>
  <select id="f-paranoia" name="paranoia">
    <option value="full">full (accurate; scratched discs ok)</option>
    <option value="disable">disable (fast testing; imperfect on scratches)</option>
  </select>
  <span id="hint-paranoia" class="targets-hint"></span>
  <label for="f-nice">nice level</label>
  <input id="f-nice" name="nice" type="number">
  <label for="f-max_load">max load</label>
  <input id="f-max_load" name="max_load" type="number" step="0.1">
  <label for="f-vbr">variable bitrate</label>
  <input id="f-vbr" name="vbr" type="checkbox">

  <label for="f-artifacts_with_tracks" class="wide">artifacts with tracks (progress/toc/metadata/art in the album dir, as the original; off = at the workdir root, metadata/art cache-only)</label>
  <input id="f-artifacts_with_tracks" name="artifacts_with_tracks" type="checkbox">
  <label for="f-set_tag">write tags</label>
  <input id="f-set_tag" name="set_tag" type="checkbox">
  <label for="f-fetch_albumart">fetch cover art</label>
  <input id="f-fetch_albumart" name="fetch_albumart" type="checkbox">
  <label for="f-embed_albumart">embed cover art</label>
  <input id="f-embed_albumart" name="embed_albumart" type="checkbox">
  <label for="f-discogs_token" class="wide">Discogs token (cover-art fallback; empty disables)</label>
  <input id="f-discogs_token" name="discogs_token" type="password" class="wide" autocomplete="off">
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
    <span id="settings-status"></span>
  </div>
</form>
</details>
</div>

<script>
// --- state ---
let selected = 'library';      // 'library', 'global', or a disc id
let tabs = [];                 // [{disc_id, state, label, track_count}]
let eventSource = null;        // SSE for the selected disc tab
let lastSnapshot = null;
let viewMode = localStorage.getItem('jack-view-mode') || 'progress';
let spinTick = 0;
const SPINNERS = ['|', '/', '-', '\\'];
let artifactsByTrack = {}; // { track: { dae: <path|null>, enc: <path|null> } } — drives the delete buttons
let currentTrack = null;   // { disc, track, name } loaded in the player
let playQueue = [];        // [{number, name}] of the playing disc (for auto-advance)
// --- library ---
let libraryData = { recent: [], tracked: [], untracked: [], history: [], scanned_at: null };
let libView = localStorage.getItem('jack-library-view') || 'recent';
let libSort = { key: 'artist', dir: 1 };  // table sort (Tracked/Untracked share it; dir 1 = asc)
let libQuery = '';                        // Tracked-table search filter
let libUntrackedQuery = '';               // Untracked-table search filter

// inline SVG icons for the play button — font-independent (the ⏸/▶ unicode
// glyphs fall back to an emoji font for some codepoints) and inherit currentColor
const ICON_PLAY = '<svg viewBox="0 0 16 16" width="11" height="11" fill="currentColor" aria-hidden="true"><path d="M4.5 2.3v11.4L13.4 8z"/></svg>';
const ICON_PAUSE = '<svg viewBox="0 0 16 16" width="11" height="11" fill="currentColor" aria-hidden="true"><path d="M4 2.5h3.1v11H4zM8.9 2.5H12v11H8.9z"/></svg>';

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
    // the tab with an active rip: amber ring (the drive button's Stop role
    // mirrors the same state)
    btn.classList.toggle('tab-running', t.state === 'running');
  }
  document.getElementById('tab-global').classList.toggle('active', selected === 'global');
  document.getElementById('tab-library').classList.toggle('active', selected === 'library');
  updateRipButton();
}

function selectTab(tabId) {
  selected = tabId;
  renderTabBar();
  const ripSection = document.getElementById('rip-section');
  const settingsSection = document.getElementById('settings-section');
  const librarySection = document.getElementById('library-section');
  librarySection.style.display = 'none';
  settingsSection.style.display = 'none';
  if (tabId === 'library') {
    ripSection.style.display = 'none';
    librarySection.style.display = '';
    if (eventSource) { eventSource.close(); eventSource = null; }
    loadLibrary(false);
  } else if (tabId === 'global') {
    ripSection.style.display = 'none';
    settingsSection.style.display = '';
    if (eventSource) { eventSource.close(); eventSource = null; }
    loadSettings(null);
    document.getElementById('settings-disclosure').open = true;
  } else {
    ripSection.style.display = '';
    settingsSection.style.display = '';
    loadSettings(tabId);
    // collapsed on disc tabs: the ~50-field form stacked under the track
    // table pushed the rip progress below the fold; open it on demand
    document.getElementById('settings-disclosure').open = false;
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
          '" is already open — change its device in Settings, or swap the disc in the drive, then press + to add another.');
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
      if (selected === disc) selected = tabs.length ? tabs[0].disc_id : 'library';
      renderTabBar();
      selectTab(selected);
    }
  }).catch(() => {});
}

// the tab bar's static buttons (Settings, Library, +, drive) are not created
// by renderTabBar, so wire their clicks here; the script runs after the
// tabbar markup, so they exist
document.getElementById('tab-global').addEventListener('click', () => selectTab('global'));
document.getElementById('tab-library').addEventListener('click', () => selectTab('library'));
document.getElementById('btn-add').addEventListener('click', () => addTab());

// --- drive button: Stop > Eject > Load (the cached /api/drive state; the
// watcher's uevent probe refreshes it — polling never touches the drive) ---
async function refreshDrive() {
  let d;
  try {
    d = await (await fetch('/api/drive')).json();
  } catch (e) {
    return;
  }
  const b = document.getElementById('btn-drive');
  if (d.running) {
    b.dataset.role = 'stop';
    b.textContent = '■ Stop';
    b.title = 'Stop the running rip (the disc stays until eject)';
  } else if (d.media) {
    b.dataset.role = 'eject';
    b.textContent = '⏏ Eject';
    b.title = 'Eject ' + (d.device || 'the drive');
  } else {
    b.dataset.role = 'load';
    b.textContent = '⏏ Load';
    b.title = 'Close the tray' + (d.device ? ' (' + d.device + ')' : '');
  }
}
document.getElementById('btn-drive').addEventListener('click', () => {
  const role = document.getElementById('btn-drive').dataset.role || 'load';
  const action = role === 'stop' ? 'stop' : role; // 'eject' | 'load'
  fetch('/api/drive', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ action }),
  })
    .then(() => refreshDrive())
    .catch(() => {});
});

// --- settings ---
function loadSettings(disc) {
  clearTimeout(saveTimer); // a pending auto-save from the previous context must not fire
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
  // the targets checklist reflects the stored target list
  const snapTargets = String(s['targets'] || '')
    .split(',')
    .map((x) => x.trim())
    .filter(Boolean);
  document.querySelectorAll('#settings-form [name="targets"]').forEach((el) => {
    el.checked = snapTargets.includes(el.value);
  });
  updateParanoiaHint();
}

// correction strips: color per paranoia event class; segment tooltips carry
// the meaning ("what each color means"). read = plain reads (the base),
// verify = verify pass, the rest are the corrected reads.
const CORR_COLORS = {
  read: '#3fb950', verify: '#58a6ff', scratch: '#d29922', repair: '#f778ba',
  jitter: '#bc8cff', correction: '#ff7b72', backoff: '#79c0ff', overlap: '#ffa657',
  'cache error': '#8b949e', skip: '#6e7681', drift: '#6e7681',
  dropped: '#6e7681', duped: '#6e7681',
};
const CORR_DESC = {
  read: 'plain read', verify: 'verify pass', scratch: 'scratch detected',
  repair: 'scratch repair', jitter: 'jitter fixup', correction: 'atom fixup',
  backoff: 'retry backoff', overlap: 'overlap re-read', 'cache error': 'cache error',
  skip: 'skip', drift: 'drift', dropped: 'dropped atom', duped: 'duped atom',
};
function corrStrip(counts) {
  const strip = document.createElement('span');
  strip.className = 'corr-strip';
  const arr = Array.isArray(counts) ? counts : Object.entries(counts || {});
  const tot = arr.reduce((s, x) => s + (Number(x[1]) || 0), 0);
  if (!tot) return strip;
  for (const x of arr) {
    const n = Number(x[1]) || 0;
    if (!n) continue;
    const seg = document.createElement('span');
    seg.className = 'corr-seg';
    seg.style.background = CORR_COLORS[x[0]] || '#6e7681';
    seg.style.width = (n / tot) * 100 + '%';
    seg.title = x[0] + ': ' + n + ' — ' + (CORR_DESC[x[0]] || '');
    strip.appendChild(seg);
  }
  return strip;
}

// --- correction circles, positional timelines, full-data modal ------------
const CORR_BUCKET = 75; // sectors per timeline bucket (1 s of CDDA audio)

function mmss(sec) {
  sec = Math.max(0, Math.round(sec));
  return String(Math.floor(sec / 60)).padStart(2, '0') + ':' + String(sec % 60).padStart(2, '0');
}

function flatCounts(obj) {
  return Array.isArray(obj) ? obj.map(x => [x[0], x[1]]) : Object.entries(obj || {});
}

function countsFromBuckets(buckets) {
  const m = {};
  for (const b of buckets || []) for (const l of b[1]) m[l[0]] = (m[l[0]] || 0) + l[1];
  return Object.entries(m);
}

// worst-color circle: the severity color of the worst class; gray when no
// data exists (never ripped). Hover = worst + counts, click = full-data modal.
function corrCircle(info) {
  const c = document.createElement('span');
  c.className = 'corr-circle';
  const has = info.worst || (info.counts || []).length;
  c.style.background = has ? (CORR_COLORS[info.worst] || '#6e7681') : '#30363d';
  if (has) {
    c.title = 'worst: ' + info.worst + ' — ' + (CORR_DESC[info.worst] || '') +
      ((info.counts || []).length
        ? '\n' + info.counts.map(x => x[0] + ': ' + x[1]).join(', ')
        : '');
    c.addEventListener('click', ev => { ev.stopPropagation(); openCorrModal(info); });
  } else {
    c.classList.add('corr-circle-gray');
    c.title = 'no correction data — never ripped';
  }
  return c;
}

// positional timeline: one uniform-width bucket per second, color = dominant
// class, x = track-relative sector. `axes` adds sector/relative/absolute ticks.
function corrTimeline(buckets, start, sectors, axes) {
  const wrap = document.createElement('div');
  wrap.className = 'corr-timeline-wrap';
  const strip = document.createElement('div');
  strip.className = 'corr-timeline';
  const by = new Map((buckets || []).map(b => [b[0], b[1]]));
  const n = Math.max(1, Math.ceil((sectors || 0) / CORR_BUCKET));
  for (let i = 0; i < n; i++) {
    const labels = by.get(i);
    const seg = document.createElement('span');
    seg.className = 'corr-bucket';
    if (labels && labels.length) {
      const dom = labels.slice().sort((a, b) => b[1] - a[1])[0];
      seg.style.background = CORR_COLORS[dom[0]] || '#6e7681';
      seg.title = 'sectors ' + (i * CORR_BUCKET) + '–' + ((i + 1) * CORR_BUCKET) +
        ' (' + mmss(i) + '–' + mmss(i + 1) + '): ' +
        labels.map(l => l[0] + ' ' + l[1]).join(', ');
    } else {
      seg.style.background = '#161b22';
    }
    strip.appendChild(seg);
  }
  wrap.appendChild(strip);
  if (axes) wrap.appendChild(corrAxes(start || 0, sectors || 0));
  return wrap;
}

// stacked axes: sector, relative time (mm:ss within the track), absolute time
// (mm:ss from the disc start — the track's TOC offset)
function corrAxes(start, sectors) {
  const ax = document.createElement('div');
  ax.className = 'corr-axes';
  const mk = (label, fn) => {
    const row = document.createElement('div');
    row.className = 'corr-axis';
    const l = document.createElement('span');
    l.className = 'corr-axis-label';
    l.textContent = label;
    row.appendChild(l);
    const ticks = document.createElement('div');
    ticks.className = 'corr-axis-ticks';
    for (let f = 0; f <= 4; f++) {
      const t = document.createElement('span');
      t.textContent = fn(start + (sectors * f) / 4);
      ticks.appendChild(t);
    }
    row.appendChild(ticks);
    ax.appendChild(row);
  };
  mk('sector', s => Math.round(s));
  mk('rel', s => mmss(s / CORR_BUCKET));
  mk('abs', s => mmss((s + start) / CORR_BUCKET));
  return ax;
}

// full-data modal (circle click): per-class counts + histogram + positional
// timeline with axes. `info.tracks` stacks one timeline per track (album
// level); a track without data renders gray.
let corrModalEsc = null;
function openCorrModal(info) {
  const ov = document.getElementById('corr-modal');
  const box = ov.querySelector('.corr-modal-box');
  box.innerHTML = '';
  const h = document.createElement('div');
  h.className = 'corr-modal-head';
  h.textContent = info.title || 'corrections';
  const w = document.createElement('span');
  w.className = 'corr-modal-worst';
  w.textContent = info.worst ? 'worst: ' + info.worst : 'clean';
  w.style.color = info.worst ? (CORR_COLORS[info.worst] || '#8b949e') : '#3fb950';
  h.appendChild(w);
  if (info.last_changed) {
    const lc = document.createElement('span');
    lc.className = 'corr-modal-lc';
    lc.textContent = (info.stale ? 'stale: ' : 'ripped: ') + info.last_changed;
    h.appendChild(lc);
  }
  box.appendChild(h);
  for (const s of info.tracks || [info]) {
    const sec = document.createElement('div');
    sec.className = 'corr-modal-sec';
    if (info.tracks) {
      const sh = document.createElement('div');
      sh.className = 'corr-modal-sec-head';
      sh.textContent = s.title || '';
      const sw = document.createElement('span');
      sw.className = 'corr-modal-worst';
      sw.textContent = s.worst ? 'worst: ' + s.worst : 'clean';
      sw.style.color = s.worst ? (CORR_COLORS[s.worst] || '#8b949e') : '#3fb950';
      sh.appendChild(sw);
      if (s.last_changed) {
        const sl = document.createElement('span');
        sl.className = 'corr-modal-lc';
        sl.textContent = (s.stale ? 'stale: ' : 'ripped: ') + s.last_changed;
        sh.appendChild(sl);
      }
      sec.appendChild(sh);
    }
    const counts = s.counts || [];
    if (counts.length) {
      sec.appendChild(corrStrip(counts));
      const list = document.createElement('div');
      list.className = 'corr-modal-counts';
      list.textContent = counts.map(x => x[0] + ': ' + x[1]).join(' · ');
      sec.appendChild(list);
    }
    sec.appendChild(corrTimeline(s.buckets, s.start, s.sectors, true));
    box.appendChild(sec);
  }
  ov.style.display = 'flex';
}
document.getElementById('corr-modal').addEventListener('click', ev => {
  if (ev.target.id === 'corr-modal') ev.target.style.display = 'none';
});
document.addEventListener('keydown', ev => {
  if (ev.key === 'Escape') document.getElementById('corr-modal').style.display = 'none';
});

// the paranoia select's degraded-quality hint (shown when disable is on)
function updateParanoiaHint() {
  const sel = document.getElementById('f-paranoia');
  const hint = document.getElementById('hint-paranoia');
  if (!sel || !hint) return;
  hint.textContent =
    sel.value === 'disable'
      ? '⚠ no correction: ~3x faster testing mode — scratched discs rip imperfectly'
      : '';
}
document.getElementById('f-paranoia').addEventListener('change', updateParanoiaHint);

// disable uninstalled encoder targets + show the package-manager install hint
async function renderTargetHints() {
  let d;
  try {
    d = await (await fetch('/api/encoders')).json();
  } catch (e) {
    return;
  }
  for (const t of d.targets || []) {
    const hint = document.getElementById('hint-' + t.name);
    if (hint) hint.textContent = t.installed ? '' : t.hint;
    const cb = document.querySelector('#settings-form [name="targets"][value="' + t.name + '"]');
    if (cb && !t.installed) cb.disabled = true;
  }
}

// --- settings auto-save (no explicit save button) ---
let saveTimer = null;
let statusFadeTimer = null;
function collectSettings() {
  const edits = {};
  for (const el of document.querySelectorAll('#settings-form [name]')) {
    if (el.style.display === 'none') continue; // skip context-inapplicable fields
    if (el.name === 'targets') continue; // gathered as a list below
    edits[el.name] = el.type === 'checkbox' ? (el.checked ? 'true' : 'false') : el.value;
  }
  // the targets checklist is a list of checked encoder values
  edits['targets'] = Array.from(
    document.querySelectorAll('#settings-form [name="targets"]:checked')
  ).map((el) => el.value).join(',');
  return edits;
}
function scheduleAutoSave() {
  clearTimeout(saveTimer);
  saveTimer = setTimeout(saveSettings, 500); // debounce: batch rapid edits into one save
}
async function saveSettings() {
  // auto-open so the saved/error status is visible
  document.getElementById('settings-disclosure').open = true;
  const status = document.getElementById('settings-status');
  const url = selected === 'global' ? '/api/settings'
    : '/api/settings?disc=' + encodeURIComponent(selected);
  try {
    const res = await fetch(url, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(collectSettings()),
    });
    const data = await res.json();
    if (res.ok) {
      status.textContent = 'saved';
      status.style.color = '#7ee787';
      clearTimeout(statusFadeTimer);
      statusFadeTimer = setTimeout(() => { status.textContent = ''; }, 1500);
    } else {
      status.textContent = (data.errors || ['error']).join('; ');
      status.style.color = '#ff7b72';
    }
  } catch (err) {
    status.textContent = String(err);
    status.style.color = '#ff7b72';
  }
}
// auto-save on any field change (input covers typing, change covers select/checkbox)
for (const el of document.querySelectorAll('#settings-form [name]')) {
  el.addEventListener('input', scheduleAutoSave);
  el.addEventListener('change', scheduleAutoSave);
}
// Enter must not reload the page — auto-save handles persistence
document.getElementById('settings-form').addEventListener('submit', e => e.preventDefault());

// --- rip view (disc tabs) ---
function loadRip(disc) {
  if (eventSource) { eventSource.close(); eventSource = null; }
  lastSnapshot = null;
  // a fresh tab starts with all tracks collapsed and no cached details
  expandedTracks.clear();
  detailsCache.clear();
  // artifact existence is reloaded per disc (drives the delete buttons)
  artifactsByTrack = {};
  // reset the view first: a fresh tab is 'filling' with no snapshot yet, and
  // without this the previous tab's tracks/header would linger on screen
  document.getElementById('tracks').innerHTML = '';
  document.getElementById('hdr').textContent = 'jack';
  document.getElementById('sum').textContent = '';
  // render current state immediately (the rip may have started/finished before)
  fetch('/api/status?disc=' + encodeURIComponent(disc)).then(r => r.json()).then(s => {
    if (s && s.tracks) render(s);
  }).catch(() => {});
  // which artifacts exist per track (delete buttons)
  loadArtifacts(disc);
  // cover art (hidden on error — no art fetched)
  const cover = document.getElementById('cover');
  cover.style.display = 'none';
  cover.src = '/cover?disc=' + encodeURIComponent(disc);
  // live SSE for this disc
  eventSource = new EventSource('/api/events?disc=' + encodeURIComponent(disc));
  eventSource.onmessage = e => render(JSON.parse(e.data));
  eventSource.onerror = () => { /* keep the last state; the poll retries */ };
}

let artifactRefreshPending = false;
function render(s) {
  lastSnapshot = s;
  renderProgress(s);
  renderTui(s);
  renderBanner(s);
  // keep the artifact map fresh as tracks complete (drives the play/delete
  // buttons): refetch once if a *finished stage's* artifact isn't listed yet.
  // Checked per stage (not "the whole track is empty") so a track that moves
  // from "has wav" to "has flac" — the ENC stage deletes the wav and creates
  // the encoded file — also refreshes; otherwise the map would stick at the
  // DAE-stage snapshot. Guarded against re-entry, since loadArtifacts re-renders.
  if (s.tracks && !artifactRefreshPending && s.tracks.some(t =>
      (t.dae === 'done' && !artifactExists(t.number, 'dae')) ||
      (t.enc === 'done' && !artifactExists(t.number, 'enc')))) {
    artifactRefreshPending = true;
    loadArtifacts(s.disc_id).finally(() => { artifactRefreshPending = false; });
  }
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

// ---- build / health: poll /health, detect restarts & rebuilds, drive the
// brand chip (connection dot + version) and the version popup ----
let lastHealth = null;
let connected = true;
const HEALTH_MS = 15000;
function setBrandDot(ok) {
  const d = document.getElementById('brand-dot');
  if (d) d.className = 'dot ' + (ok ? 'ok' : 'warn');
}
async function checkHealth() {
  let h;
  try {
    const r = await fetch('/health', { headers: { Accept: 'application/json' } });
    if (!r.ok) throw new Error(String(r.status));
    h = await r.json();
  } catch (e) {
    // not connected: keep the stale page, just flag it
    if (connected) {
      connected = false;
      setBrandDot(false);
      showToast('jack: not connected — showing stale page');
    }
    return;
  }
  if (!connected) {
    connected = true;
    setBrandDot(true);
  }
  // mismatch: server restarted (instance nonce) or was rebuilt (revision /
  // dirty / built timestamp changed) → offer a reload, don't force it
  if (lastHealth) {
    const a = lastHealth.build,
      b = h.build;
    if (
      lastHealth.instance !== h.instance ||
      a.revision !== b.revision ||
      a.dirty !== b.dirty ||
      a.built !== b.built
    ) {
      showReloadBanner('Server was restarted or rebuilt — reload to update.');
    }
  }
  lastHealth = h;
  const bv = document.getElementById('brand-ver');
  if (bv && h.build && h.build.version) bv.textContent = 'v' + h.build.version;
}
function showReloadBanner(msg) {
  document.getElementById('reload-msg').textContent = msg;
  document.getElementById('reload-banner').style.display = 'flex';
}
document.getElementById('reload-go').addEventListener('click', () => location.reload());
document.getElementById('reload-close').addEventListener('click', () => {
  document.getElementById('reload-banner').style.display = 'none';
});
// version popup: render the /health build info as label/value rows (DOM nodes
// + textContent, so any metadata stays inert — no HTML injection)
function showVersionPop() {
  const render = (b) => {
    const body = document.getElementById('verpop-body');
    body.textContent = '';
    const rows = [
      ['version', 'v' + b.version + ' (' + b.profile + ' build)'],
      ['revision', b.revision + (b.dirty ? '[+dirty]' : '') + ' on ' + b.branch],
      ['built', b.built],
      ['target', b.target],
      ['features', b.features],
      ['rustc', b.rustc],
      ['copyright', '(C)' + b.copyright_year + ' ' + b.authors],
      ['license', b.license + ' · ' + b.url],
    ];
    for (const [k, v] of rows) {
      const row = document.createElement('div');
      row.className = 'vp-row';
      const kk = document.createElement('span');
      kk.className = 'vp-k';
      kk.textContent = k;
      const vv = document.createElement('span');
      vv.className = 'vp-v';
      vv.textContent = v;
      row.appendChild(kk);
      row.appendChild(vv);
      body.appendChild(row);
    }
    document.getElementById('verpop').style.display = 'flex';
  };
  if (lastHealth && lastHealth.build) render(lastHealth.build);
  else
    fetch('/health')
      .then((r) => r.json())
      .then((h) => {
        lastHealth = h;
        render(h.build);
      })
      .catch(() => {});
}
document.getElementById('brand').addEventListener('click', showVersionPop);
document.getElementById('verpop-close').addEventListener('click', () => {
  document.getElementById('verpop').style.display = 'none';
});
// close the popup on overlay click or Escape
document.getElementById('verpop').addEventListener('click', (e) => {
  if (e.target.id === 'verpop') document.getElementById('verpop').style.display = 'none';
});
document.addEventListener('keydown', (e) => {
  if (e.key === 'Escape') document.getElementById('verpop').style.display = 'none';
});
// start polling immediately, then every 15s
checkHealth();
setInterval(checkHealth, HEALTH_MS);
renderTargetHints();

function badge(s, err) {
  const b = document.createElement('span');
  b.className = 'badge ' + s + ((s === 'reading' || s === 'encoding') ? ' pulse' : '');
  b.textContent = s;
  if (err) b.title = err; // surface *why* a failed stage failed on hover
  return b;
}
// inline red reason next to a failed-stage badge
function stageError(msg) {
  const el = document.createElement('span');
  el.className = 'stage-error';
  el.textContent = msg;
  return el;
}
// the per-track failure reason from the live snapshot, as a details row
function trackErrorEl(track) {
  if (!lastSnapshot || !lastSnapshot.tracks) return null;
  const t = lastSnapshot.tracks.find((x) => x.number === track);
  if (!t || !t.error) return null;
  const el = document.createElement('div');
  el.className = 'details-error';
  el.textContent = t.error;
  return el;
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
    // ▶ play (its own column, between the number and the name) — only when
    // there is something to play (a live encoded file or WAV)
    const playCell = tr.insertCell();
    if (artifactExists(t.number, 'enc') || artifactExists(t.number, 'dae')) {
      const play = document.createElement('button');
      play.type = 'button';
      play.className = 'track-play';
      play.title = 'play track ' + t.number;
      play.innerHTML = ICON_PLAY;
      play.addEventListener('click', () => playTrack(s.disc_id, t.number, t.name));
      playCell.appendChild(play);
    }
    // track name
    tr.insertCell().textContent = t.name;
    // length (MM:SS.FF) — its own column so the times align
    const lenCell = tr.insertCell();
    lenCell.className = 'track-length';
    lenCell.textContent = t.length;
    // DAE (badge + inline failure reason + delete the wav, when it exists)
    const daeCell = tr.insertCell();
    daeCell.appendChild(badge(t.dae, t.error));
    // live DAE progress (sector fraction from the read callback) while reading
    if (t.dae === 'reading' && typeof t.progress === 'number') {
      const pct = Math.round(t.progress * 100);
      const bar = document.createElement('span');
      bar.className = 'track-progress';
      const fill = document.createElement('span');
      fill.className = 'track-progress-fill';
      fill.style.width = pct + '%';
      bar.appendChild(fill);
      daeCell.appendChild(bar);
      const label = document.createElement('span');
      label.className = 'track-progress-pct';
      label.textContent = pct + '%';
      daeCell.appendChild(label);
    }
    if (t.dae === 'failed' && t.error) daeCell.appendChild(stageError(t.error));
    // paranoia correction strip (what the disc forced paranoia to correct);
    // sticky after the track finishes, segment tooltips explain the colors
    if (t.correction_counts) daeCell.appendChild(corrStrip(t.correction_counts));
    // positional timeline (live while reading, sticky after): which part of
    // the track paranoia corrected; plus the worst-color circle (click = modal)
    if (t.correction_timeline) {
      daeCell.appendChild(corrTimeline(t.correction_timeline, t.start, t.sectors, false));
    }
    daeCell.appendChild(corrCircle({
      worst: t.worst,
      counts: t.correction_counts,
      title: 'track ' + t.number + ' (' + t.name + ')',
      buckets: t.correction_timeline,
      start: t.start,
      sectors: t.sectors,
    }));
    if (artifactExists(t.number, 'dae')) daeCell.appendChild(deleteButton(s.disc_id, t.number, 'dae'));
    // ENC (badge + inline failure reason + delete the encoded file, when it exists)
    const encCell = tr.insertCell();
    encCell.appendChild(badge(t.enc, t.error));
    if (t.enc === 'failed' && t.error) encCell.appendChild(stageError(t.error));
    if (artifactExists(t.number, 'enc')) encCell.appendChild(deleteButton(s.disc_id, t.number, 'enc'));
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
    detailRow.insertCell().colSpan = 8;
    if (expandedTracks.has(trackKey(s.disc_id, t.number))) {
      detailRow.style.display = '';
      renderTrackDetails(s.disc_id, t.number);
    } else {
      detailRow.style.display = 'none';
    }
  }
  updatePlayState(); // reflect the current playback state on the freshly built rows
  document.getElementById('sum').textContent =
    'DAE ' + dae + '/' + s.tracks.length + ' · ENC ' + enc + '/' + s.tracks.length +
    ' · errors ' + err + (aborted ? ' · aborted ' + aborted : '');
  // clear visual hint while no-paranoia (fast testing mode) is on
  document.getElementById('paranoia-chip').style.display = s.no_paranoia ? '' : 'none';
  // the button label is owned by updateRipButton (the single writer: lifecycle
  // state + resume-awareness from lastSnapshot, which render() set above);
  // a second writer here fought it — Resume on every snapshot vs Abort while
  // running — toggling the label mid-rip
  updateRipButton();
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
    if (s.no_paranoia) sub += ' · no-paranoia';
  } else {
    sub = ' workdir: ' + s.workdir;
    if (s.no_paranoia) sub += ' · no-paranoia';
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
      t.length.padEnd(9) + ' ' +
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
  })
    .then(async (r) => {
      // surface control errors (Locked/Busy while a previous run winds
      // down): spamming abort/resume otherwise looks like a dead button
      const j = await r.json().catch(() => ({}));
      if (!r.ok) {
        showBanner((j.errors || ['control failed for track action ' + action])[0]);
      } else if (j.confirm) {
        handleStartConfirm(j.confirm);
      }
      refreshTabs();
    })
    .catch(() => {});
}

// stale-tab disc guard: the drive holds a different disc than this tab's
// TOC. `known` = another open tab holds it (switch + start there); `db` = a
// ripped release matches (open + start/resume there, resuming in place);
// `unknown` = nothing open (add + start there). Decline = banner, no start.
function handleStartConfirm(c) {
  const msg =
    c.kind === 'known'
      ? 'The drive holds a different disc — already open as "' + (c.label || c.disc_id) + '". Switch to it and start/resume there?'
      : c.kind === 'db'
      ? 'The drive holds a disc jack has ripped before: ' +
          [c.artist, c.album].filter(Boolean).join(' — ') +
          (c.last_changed ? ' (' + c.last_changed.slice(0, 10) + ')' : '') +
          '. Open it and start/resume there?'
      : 'The drive holds ' + (c.detail || 'a disc') + ' that jack has not opened. Add it and start there?';
  if (!confirm(msg)) {
    showBanner('disc guard: start from a tab matching the drive (or press + )');
    return;
  }
  const go = d =>
    fetch('/api/control', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ action: 'start', disc: d }),
    }).then(async r => {
      if (!r.ok) {
        const b = await r.json().catch(() => ({}));
        showBanner((b.errors || ['start failed'])[0]);
      }
      refreshTabs();
    });
  if (c.kind === 'known') {
    selectTab(c.disc_id);
    go(c.disc_id);
    return;
  }
  // add-tab flow identifies the drive and selects the new tab; poll for it
  addTab();
  const tryGo = () => {
    if (tabs.some(t => t.disc_id === c.disc_id)) go(c.disc_id);
    else setTimeout(tryGo, 400);
  };
  tryGo();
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
  const row = Array.from(document.querySelectorAll('tr[data-disc]')).find(
    (el) => el.dataset.disc === String(disc) && el.dataset.track === String(track)
  );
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
  const row = Array.from(document.querySelectorAll('tr[data-disc]')).find(
    (el) => el.dataset.disc === String(disc) && el.dataset.track === String(track)
  );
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
      const errEl = trackErrorEl(track);
      if (errEl) cell.appendChild(errEl);
      return;
    }
    const list = document.createElement('div');
    list.className = 'details-list';
    for (const a of rows) list.appendChild(detailsEntry(a));
    const errEl = trackErrorEl(track);
    if (errEl) cell.appendChild(errEl);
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

// --- playback (one track at a time, auto-advance) ---
const player = document.getElementById('player');
const nowPlaying = document.getElementById('now-playing');

function playTrack(disc, track, name) {
  if (currentTrack && currentTrack.disc === disc && currentTrack.track === track) {
    // the same track: toggle pause/play
    if (player.paused) player.play(); else player.pause();
    return;
  }
  currentTrack = { disc, track, name };
  // capture this disc's track list for auto-advance (the row lives in the open tab)
  if (lastSnapshot && lastSnapshot.disc_id === disc) {
    playQueue = lastSnapshot.tracks.map(t => ({ number: t.number, name: t.name }));
  }
  player.src = '/api/track-audio?disc=' + encodeURIComponent(disc) + '&track=' + track;
  document.getElementById('np-title').textContent =
    (lastSnapshot && lastSnapshot.release)
      ? lastSnapshot.release.artist + ' — ' + lastSnapshot.release.album
      : 'jack';
  nowPlaying.style.display = '';
  player.play();
  updatePlayState();
}

// keep the row play buttons + highlight in sync with the player
function updatePlayState() {
  document.querySelectorAll('#tracks tr[data-track]').forEach(tr => {
    const isCurrent = currentTrack && currentTrack.disc === tr.dataset.disc
      && String(currentTrack.track) === tr.dataset.track;
    tr.classList.toggle('playing', isCurrent);
    const btn = tr.querySelector('.track-play');
    if (!btn) return; // a track with nothing to play has no button, but still highlights
    const playing = isCurrent && !player.paused;
    btn.innerHTML = playing ? ICON_PAUSE : ICON_PLAY;
    btn.title = (playing ? 'pause' : 'play') + ' track ' + tr.dataset.track;
  });
}

// auto-advance: when a track ends, play the next one (stop at the last)
player.addEventListener('ended', () => {
  if (!currentTrack || !playQueue.length) return;
  const idx = playQueue.findIndex(t => t.number === currentTrack.track);
  if (idx >= 0 && idx < playQueue.length - 1) {
    const next = playQueue[idx + 1];
    playTrack(currentTrack.disc, next.number, next.name);
  }
});
player.addEventListener('play', updatePlayState);
player.addEventListener('pause', updatePlayState);

// --- per-artifact delete (WAV / encoded), shown only when the artifact exists ---
function artifactExists(track, kind) {
  const a = artifactsByTrack[track];
  return !!(a && a[kind]);
}
function deleteButton(disc, track, kind) {
  const del = document.createElement('button');
  del.type = 'button';
  del.className = 'artifact-delete';
  del.title = kind === 'dae'
    ? 'delete the WAV for track ' + track
    : 'delete the encoded file for track ' + track;
  del.textContent = '\uD83D\uDDD1'; // wastebasket
  del.addEventListener('click', () => deleteArtifact(disc, track, kind));
  return del;
}
function deleteArtifact(disc, track, kind) {
  if (!confirm('Delete the ' + (kind === 'dae' ? 'WAV' : 'encoded file') + ' for track ' + track + '?')) return;
  fetch('/api/delete-artifact', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ disc, track, kind }),
  }).then(r => {
    if (r.ok) {
      if (artifactsByTrack[track]) artifactsByTrack[track][kind] = null;
      if (lastSnapshot) render(lastSnapshot); // refresh the delete buttons
    } else {
      showBanner('delete failed for track ' + track);
    }
  }).catch(() => showBanner('delete failed for track ' + track));
}
// load which artifacts exist per track (drives the play/delete buttons)
function loadArtifacts(disc) {
  return fetch('/api/artifacts?disc=' + encodeURIComponent(disc))
    .then(r => r.json())
    .then(data => {
      artifactsByTrack = data.tracks || {};
      if (lastSnapshot) render(lastSnapshot); // refresh the play/delete buttons
    })
    .catch(() => {});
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
  if (selected === 'global' || !t) { btn.textContent = 'Start'; btn.title = ''; btn.disabled = true; return; }
  btn.disabled = false;
  // contextual Start/Resume: once a track has progressed (DAE/ENC done) and
  // the tab is not running, the button says Resume and reports what a
  // restart will do (resume N · skip M). This is the single writer for the
  // label (renderProgress delegates here); the lifecycle switch below only
  // runs when the resume rule does not apply.
  const tracks = lastSnapshot && lastSnapshot.tracks;
  if (t.state !== 'running' && tracks && tracks.some(x => x.dae === 'done' || x.enc === 'done')) {
    const fullyDone = tracks.filter(x => x.enc === 'done').length;
    const resumeN = tracks.filter(x => x.selected && x.enc !== 'done').length;
    btn.textContent = 'Resume';
    btn.title = 'resume ' + resumeN + ' · skip ' + fullyDone;
    return;
  }
  btn.title = '';
  switch (t.state) {
    case 'filling': btn.textContent = 'Preparing\u2026'; btn.disabled = true; break;
    case 'ready': btn.textContent = 'Start'; break;
    case 'running': btn.textContent = 'Abort'; break;
    case 'finished': btn.textContent = 'Start'; break; // re-rip
    case 'failed': btn.textContent = 'Start'; break;   // retry
    default: btn.textContent = 'Start';
  }
}

// --- library ---
function loadLibrary(force) {
  const url = '/api/library' + (force ? '?refresh=1' : '');
  fetch(url).then(r => r.json()).then(data => {
    libraryData = data;
    renderLibrary();
  }).catch(err => showBanner('library: ' + String(err)));
}

function selectLibView(view) {
  libView = view;
  localStorage.setItem('jack-library-view', view);
  renderLibrary();
}

function renderLibrary() {
  // radio-group state
  document.querySelectorAll('#lib-view-toggle .view-btn').forEach(btn => {
    const on = btn.dataset.view === libView;
    btn.classList.toggle('active', on);
    btn.setAttribute('aria-checked', on ? 'true' : 'false');
  });
  // show the selected view
  document.getElementById('lib-recent').style.display = libView === 'recent' ? '' : 'none';
  document.getElementById('lib-tracked').style.display = libView === 'tracked' ? '' : 'none';
  document.getElementById('lib-untracked').style.display = libView === 'untracked' ? '' : 'none';
  document.getElementById('lib-history').style.display = libView === 'history' ? '' : 'none';
  document.getElementById('lib-scanned').textContent =
    libraryData.scanned_at ? 'scanned ' + libraryData.scanned_at : '';
  if (libView === 'recent') renderRecent();
  else if (libView === 'tracked') renderTracked();
  else if (libView === 'untracked') renderUntracked();
  else renderHistory();
}

function renderRecent() {
  const grid = document.getElementById('lib-recent');
  grid.innerHTML = '';
  const items = libraryData.recent || [];
  if (!items.length) {
    grid.innerHTML = '<div class="lib-empty">No albums yet — press + to rip a disc.</div>';
    return;
  }
  for (const a of items) grid.appendChild(albumCard(a));
}

// the shared Tracked/Untracked sort (libSort key/direction)
function libSorted(rows) {
  const k = libSort.key;
  return rows.slice().sort((x, y) =>
    (x[k] || '').localeCompare(y[k] || '', undefined, { numeric: true }) * libSort.dir);
}

function renderTracked() {
  const body = document.getElementById('lib-tracked-body');
  body.innerHTML = '';
  let rows = libraryData.tracked || [];
  if (libQuery) {
    const q = libQuery.toLowerCase();
    rows = rows.filter(a =>
      (a.artist || '').toLowerCase().includes(q) ||
      (a.album || '').toLowerCase().includes(q));
  }
  rows = libSorted(rows);
  if (!rows.length) {
    body.innerHTML = '<tr><td colspan="4" class="lib-empty">No matching albums.</td></tr>';
    return;
  }
  for (const a of rows) {
    const tr = document.createElement('tr');
    tr.addEventListener('click', () => openDiscFromLibrary(a.disc_id));
    for (const key of ['artist', 'album', 'year', 'genre']) {
      const td = document.createElement('td');
      td.textContent = a[key] || (key === 'year' || key === 'genre' ? '' : '\u2014');
      // correction strip (aggregated per disc); segment tooltips explain
      // what each color means
      if (key === 'album' && a.corrections && Object.keys(a.corrections).length)
        td.appendChild(corrStrip(a.corrections));
      // album-level worst circle (worst across tracks); click stacks one
      // timeline per track in the modal; never-ripped tracks render gray
      if (key === 'album') {
        td.appendChild(corrCircle({
          worst: a.worst,
          counts: flatCounts(a.corrections),
          title: (a.artist || '') + ' — ' + (a.album || ''),
          tracks: (a.tracks || []).map(t => ({
            title: 'track ' + t.number,
            buckets: t.timeline,
            start: t.start,
            sectors: t.length,
            counts: countsFromBuckets(t.timeline),
            worst: t.worst,
            last_changed: t.last_changed,
            stale: !!t.last_changed && !!a.last_changed && a.last_changed > t.last_changed,
          })),
        }));
      }
      tr.appendChild(td);
    }
    body.appendChild(tr);
  }
}

// the untracked rows currently shown: the detected albums narrowed by the
// filter input and ordered by the shared sort — the single source of truth
// for both rendering the table and "Import all"
function untrackedShown() {
  let rows = libraryData.untracked || [];
  if (libUntrackedQuery) {
    const q = libUntrackedQuery.toLowerCase();
    rows = rows.filter(a =>
      (a.artist || '').toLowerCase().includes(q) ||
      (a.album || '').toLowerCase().includes(q));
  }
  return libSorted(rows);
}

function renderUntracked() {
  const body = document.getElementById('lib-untracked-body');
  body.innerHTML = '';
  const rows = untrackedShown();
  if (!rows.length) {
    // distinguish "the filter matched nothing" from "nothing left to import"
    const msg = (libraryData.untracked || []).length
      ? 'No albums match the filter.'
      : 'No untracked albums — every album dir is imported.';
    body.innerHTML = '<tr><td colspan="5" class="lib-empty">' + msg + '</td></tr>';
    return;
  }
  for (const a of rows) {
    const tr = document.createElement('tr');
    // clicking a row toggles its preview (dir, cover, tags); importing only
    // happens through an explicit Import button
    const pv = document.createElement('tr');
    pv.className = 'lib-preview-row';
    pv.style.display = 'none';
    const toggle = () => {
      pv.style.display = pv.style.display === 'none' ? '' : 'none';
    };
    tr.addEventListener('click', toggle);
    for (const key of ['artist', 'album', 'year', 'genre']) {
      const td = document.createElement('td');
      td.textContent = a[key] || (key === 'year' || key === 'genre' ? '' : '\u2014');
      tr.appendChild(td);
    }
    const td = document.createElement('td');
    const btn = document.createElement('button');
    btn.className = 'lib-import-btn';
    btn.type = 'button';
    btn.textContent = 'Import';
    btn.title = 'Import \u201c' + (a.album || a.dir) + '\u201d into the library';
    btn.addEventListener('click', e => { e.stopPropagation(); importAlbums([a]); });
    td.appendChild(btn);
    tr.appendChild(td);
    body.appendChild(tr);
    // preview row: what the import will create — cover, dir, detected tags
    const pd = document.createElement('td');
    pd.colSpan = 5;
    const wrap = document.createElement('div');
    wrap.className = 'lib-preview';
    if (a.cover) {
      const img = document.createElement('img');
      img.className = 'lib-preview-art';
      img.src = '/api/library/art?dir=' + encodeURIComponent(a.dir);
      img.alt = '';
      wrap.appendChild(img);
    }
    const info = document.createElement('div');
    info.className = 'lib-preview-info';
    const dirEl = document.createElement('div');
    dirEl.className = 'lib-preview-dir';
    dirEl.textContent = a.dir;
    info.appendChild(dirEl);
    const tagsEl = document.createElement('div');
    tagsEl.className = 'lib-preview-tags';
    const tags = [a.artist, a.album, a.year, a.genre].filter(s => s);
    tagsEl.textContent = tags.length
      ? tags.join(' \u00b7 ')
      : 'no tags \u2014 the dir name will be used';
    info.appendChild(tagsEl);
    const pbtn = document.createElement('button');
    pbtn.className = 'lib-import-btn';
    pbtn.type = 'button';
    pbtn.textContent = 'Import';
    pbtn.title = 'Import \u201c' + (a.album || a.dir) + '\u201d into the library';
    pbtn.addEventListener('click', e => { e.stopPropagation(); importAlbums([a]); });
    info.appendChild(pbtn);
    wrap.appendChild(info);
    pd.appendChild(wrap);
    pv.appendChild(pd);
    pv.addEventListener('click', toggle);
    body.appendChild(pv);
  }
}

function renderHistory() {
  const el = document.getElementById('lib-history');
  el.innerHTML = '';
  const items = libraryData.history || [];
  if (!items.length) {
    el.innerHTML = '<div class="lib-empty">No history — no albums with gone files.</div>';
    return;
  }
  for (const a of items) {
    const row = document.createElement('button');
    row.className = 'lib-history-row';
    row.type = 'button';
    row.addEventListener('click', () => openDiscFromLibrary(a.disc_id));
    const title = document.createElement('span');
    title.className = 'lib-h-title';
    title.textContent = (a.artist || 'Unknown artist') + ' \u2014 ' + (a.album || a.disc_id);
    const disc = document.createElement('span');
    disc.className = 'lib-h-disc';
    disc.textContent = a.disc_id;
    row.appendChild(title);
    row.appendChild(disc);
    el.appendChild(row);
  }
}

function albumCard(a) {
  const card = document.createElement('button');
  card.className = 'lib-card';
  card.type = 'button';
  card.title = (a.artist || 'Unknown artist') + ' \u2014 ' + (a.album || a.disc_id);
  card.addEventListener('click', () => openDiscFromLibrary(a.disc_id));
  const wrap = document.createElement('div');
  wrap.className = 'lib-art-wrap';
  if (a.cover) {
    const img = document.createElement('img');
    img.className = 'lib-art';
    img.loading = 'lazy';
    img.alt = '';
    // the cover flag is just "has art"; the URL addresses the album by dir
    img.src = '/api/library/art?dir=' + encodeURIComponent(a.dir);
    // a missing/unreadable cover falls back to the placeholder
    img.addEventListener('error', () => img.replaceWith(libPlaceholder()));
    wrap.appendChild(img);
  } else {
    wrap.appendChild(libPlaceholder());
  }
  const meta = document.createElement('div');
  meta.className = 'lib-card-meta';
  const artist = document.createElement('div');
  artist.className = 'lib-artist';
  artist.textContent = a.artist || 'Unknown artist';
  const album = document.createElement('div');
  album.className = 'lib-album';
  album.textContent = a.album || a.disc_id;
  meta.appendChild(artist);
  meta.appendChild(album);
  card.appendChild(wrap);
  card.appendChild(meta);
  return card;
}

function libPlaceholder() {
  const ph = document.createElement('div');
  ph.className = 'lib-art-placeholder';
  ph.textContent = '\u266a'; // musical note
  return ph;
}

function openDiscFromLibrary(disc) {
  fetch('/api/tabs', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ disc_id: disc }),
  }).then(async r => {
    const data = await r.json();
    if (r.ok) {
      await refreshTabs();
      selectTab(data.disc_id);
    } else {
      showBanner((data.errors || ['error']).join('; '));
    }
  }).catch(err => showBanner(String(err)));
}

// import untracked album(s) into the library (creates releases rows). `items`
// is an array of detected albums, or `null` for "import all". Idempotent on
// the server (re-import refreshes), so this is safe to repeat.
function importAlbums(items) {
  const body = items
    ? { items: items.map(a => ({ dir: a.dir, artist: a.artist, album: a.album, year: a.year, genre: a.genre })) }
    : { all: true };
  fetch('/api/library/import', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body),
  }).then(async r => {
    const data = await r.json();
    if (r.ok) {
      const n = data.imported || 0;
      showToast('imported ' + n + ' album' + (n === 1 ? '' : 's'));
      loadLibrary(false); // re-partition (imported albums move to tracked/recent)
    } else {
      showBanner('import: ' + (data.error || 'failed'));
    }
  }).catch(err => showBanner('import: ' + String(err)));
}

// library wiring: view radio group, refresh, search, sortable headers, import
document.querySelectorAll('#lib-view-toggle .view-btn').forEach(btn => {
  btn.addEventListener('click', () => selectLibView(btn.dataset.view));
});
document.getElementById('btn-lib-refresh').addEventListener('click', () => loadLibrary(true));
document.getElementById('lib-search').addEventListener('input', e => {
  libQuery = e.target.value;
  renderTracked();
});
document.getElementById('lib-untracked-search').addEventListener('input', e => {
  libUntrackedQuery = e.target.value;
  renderUntracked();
});
document.getElementById('btn-import-all').addEventListener('click', () => importAlbums(untrackedShown()));
document.querySelectorAll('.lib-table th[data-sort]').forEach(th => {
  th.addEventListener('click', () => {
    const k = th.dataset.sort;
    if (libSort.key === k) libSort.dir *= -1;
    else { libSort.key = k; libSort.dir = 1; }
    renderLibrary(); // re-render whichever table view is active (shared sort)
  });
});

// --- boot ---
setView(viewMode); // restore the persisted view mode on load
refreshTabs().then(() => selectTab('library'));
// keep the tab bar fresh while backgrounds run (fill / rip transitions)
setInterval(refreshTabs, 2000);
// keep the drive button's role fresh (tray changes + rip transitions)
refreshDrive();
setInterval(refreshDrive, 2000);
</script>
</body>
</html>
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use tower::ServiceExt;

    #[test]
    fn serve_addr_port_only() {
        // no host given → localhost by default (not exposed on the network)
        let addr = parse_serve_addr("2424").unwrap();
        assert_eq!(addr.ip().to_string(), "127.0.0.1");
        assert_eq!(addr.port(), 2424);
    }

    #[test]
    fn serve_addr_leading_colon() {
        let addr = parse_serve_addr(":9000").unwrap();
        assert_eq!(addr.ip().to_string(), "127.0.0.1");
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
    fn serve_addr_explicit_all_interfaces() {
        // an explicit 0.0.0.0 opts in to all interfaces (overriding the
        // localhost-by-default binding)
        let addr = parse_serve_addr("0.0.0.0:2424").unwrap();
        assert_eq!(addr.ip().to_string(), "0.0.0.0");
        assert_eq!(addr.port(), 2424);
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
        // the top header anchors the tabs top-left with the player top-right,
        // and holds the tab bar (settings + library + disc tabs) and the + button
        assert!(PAGE.contains("id=\"header\""));
        assert!(PAGE.contains("id=\"tabbar\""));
        assert!(PAGE.contains("id=\"tab-global\""));
        assert!(PAGE.contains("id=\"tab-library\""));
        assert!(PAGE.contains("id=\"btn-add\""));
        // the header is anchored (sticky) so the tabs stay at the top on scroll
        assert!(PAGE.contains("position: sticky"));
        // the header has a stable min-height so the player appearing/disappearing
        // doesn't resize it (the layout below stays put)
        assert!(PAGE.contains("min-height: 2.5rem"));
        // the settings tab is labeled "Settings" (not "Global")
        assert!(PAGE.contains(">Settings</button>"));
        assert!(!PAGE.contains(">Global</button>"));
        // the static tab-bar buttons must be WIRED (a present-but-unwired button
        // is the exact bug this guards against): Settings selects the settings
        // tab, Library selects the library tab, + adds a disc tab
        assert!(PAGE.contains("getElementById('tab-global').addEventListener('click'"));
        assert!(PAGE.contains("getElementById('tab-library').addEventListener('click'"));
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
        // the settings collapser is click-to-toggle, not text to select
        assert!(PAGE.contains("user-select: none"));
        // control errors surface (spam-clicked abort/resume is not silent)
        assert!(PAGE.contains("control failed for track action"));
        // paranoia select + degraded-quality hints (settings hint + rip chip)
        assert!(PAGE.contains("f-paranoia"));
        assert!(PAGE.contains("updateParanoiaHint"));
        assert!(PAGE.contains("paranoia-chip"));
        // live DAE progress bar (sector fraction + % beside the badge)
        assert!(PAGE.contains("track-progress-fill"));
        // paranoia correction strip (segment tooltips explain colors)
        assert!(PAGE.contains("corr-strip"));
        assert!(PAGE.contains("CORR_COLORS"));
        // worst circles + positional timelines + full-data modal
        assert!(PAGE.contains("corrCircle"));
        assert!(PAGE.contains("corrTimeline"));
        assert!(PAGE.contains("CORR_BUCKET"));
        assert!(PAGE.contains("corr-modal"));
        // stale-tab disc guard: confirm wording + switch/add-and-start paths
        assert!(PAGE.contains("handleStartConfirm"));
        assert!(PAGE.contains("disc guard"));
        assert!(PAGE.contains("typeof t.progress === 'number'"));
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
    fn page_shows_track_length() {
        // each track row shows its length (MM:SS.FF) in its own column (so the
        // times align), in both the progress view (a dedicated cell) and the
        // TUI view (a column)
        assert!(PAGE.contains("track-length"));
        assert!(PAGE.contains("lenCell.textContent = t.length"));
        assert!(PAGE.contains("t.length.padEnd(9)"));
        // the header carries a length column
        assert!(PAGE.contains("<th title=\"length\">length</th>"));
    }

    #[test]
    fn page_has_playback_delete_autosave() {
        // playback: a per-row play button, a persistent now-playing bar, and
        // the audio endpoint feeding the player
        assert!(PAGE.contains("track-play"));
        assert!(PAGE.contains("function playTrack"));
        assert!(PAGE.contains("id=\"now-playing\""));
        assert!(PAGE.contains("/api/track-audio?disc="));
        // the play/pause icons are inline SVG (font-independent, no emoji frame)
        assert!(PAGE.contains("ICON_PLAY"));
        assert!(PAGE.contains("ICON_PAUSE"));
        // the play button only appears when there is something to play (a live
        // encoded file or WAV), and the artifact map stays fresh mid-rip
        assert!(
            PAGE.contains(
                "if (artifactExists(t.number, 'enc') || artifactExists(t.number, 'dae'))"
            )
        );
        assert!(PAGE.contains("artifactRefreshPending"));
        // the refresh guard checks each *stage* independently, so a track that
        // moves wav→flac (ENC deletes the wav, creates the encoded file) also
        // refreshes — not just tracks with a wholly empty artifact map
        assert!(
            PAGE.contains("(t.dae === 'done' && !artifactExists(t.number, 'dae')) ||")
                && PAGE.contains("(t.enc === 'done' && !artifactExists(t.number, 'enc'))")
        );
        // per-artifact delete: buttons shown only when the artifact exists
        assert!(PAGE.contains("artifact-delete"));
        assert!(PAGE.contains("function deleteArtifact"));
        assert!(PAGE.contains("/api/delete-artifact"));
        assert!(PAGE.contains("/api/artifacts?disc="));
        // settings auto-save (no explicit save button)
        assert!(PAGE.contains("function scheduleAutoSave"));
        assert!(!PAGE.contains("Save settings"));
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
        // the drive button: role machine (Stop > Eject > Load) over the
        // cached /api/drive state, the active-rip tab highlight, auto-read
        assert!(PAGE.contains("id=\"btn-drive\""));
        assert!(PAGE.contains("function refreshDrive"));
        assert!(PAGE.contains("/api/drive"));
        assert!(PAGE.contains("tab-running"));
        assert!(PAGE.contains("id=\"f-auto_read\""));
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
        let wd = crate::fsafety::test_temp_dir(&format!("web-{name}"));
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
            allow_any_host: false,
            instance: "test-instance".to_string(),
            started: std::time::Instant::now(),
            session: session.clone(),
            token: "test-token".to_string(),
            allowed_hosts: vec![
                "localhost".to_string(),
                "127.0.0.1".to_string(),
                "::1".to_string(),
            ],
        });
        let tab = session.add_tab(sample_toc()).unwrap();
        *tab.state.lock().unwrap() = RipState::Ready;
        // no drive in the test env: the disc guard skips (read fails)
        tab.opts.lock().unwrap().device = String::new();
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
    async fn drive_endpoint_shape() {
        let (session, wd) = web_session("drive");
        let state = Arc::new(WebState {
            allow_any_host: false,
            instance: "test-instance".to_string(),
            started: std::time::Instant::now(),
            session: session.clone(),
            token: "test-token".to_string(),
            allowed_hosts: vec![
                "localhost".to_string(),
                "127.0.0.1".to_string(),
                "::1".to_string(),
            ],
        });
        // GET: the cached state + the running flag (nothing probed/open yet)
        let Json(v) = get_drive(State(state.clone())).await;
        assert!(v.get("device").is_some());
        assert_eq!(v["media"], false);
        assert!(v.get("disc_id").is_some());
        assert_eq!(v["running"], false);
        // POST stop with nothing running → 400; unknown action → 400
        match post_drive(State(state.clone()), Json(json!({ "action": "stop" }))).await {
            Err((status, _)) => assert_eq!(status, StatusCode::BAD_REQUEST),
            Ok(_) => panic!("stop without a running rip should be rejected"),
        }
        match post_drive(State(state.clone()), Json(json!({ "action": "bogus" }))).await {
            Err((status, _)) => assert_eq!(status, StatusCode::BAD_REQUEST),
            Ok(_) => panic!("unknown action should be rejected"),
        }
        // eject/load through a file device (the no-tray test seam): ok
        let img = wd.join("drive.bin");
        std::fs::write(&img, [0u8; 16]).unwrap();
        session
            .set_settings(
                None,
                &HashMap::from([("device".to_string(), img.to_string_lossy().into_owned())]),
            )
            .unwrap();
        for action in ["eject", "load"] {
            let Json(v) = post_drive(State(state.clone()), Json(json!({ "action": action })))
                .await
                .unwrap();
            assert_eq!(v["action"], action);
        }
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn status_endpoint_is_disc_scoped() {
        let (session, wd) = web_session("status");
        let state = Arc::new(WebState {
            allow_any_host: false,
            instance: "test-instance".to_string(),
            started: std::time::Instant::now(),
            session: session.clone(),
            token: "test-token".to_string(),
            allowed_hosts: vec![
                "localhost".to_string(),
                "127.0.0.1".to_string(),
                "::1".to_string(),
            ],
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
            allow_any_host: false,
            instance: "test-instance".to_string(),
            started: std::time::Instant::now(),
            session: session.clone(),
            token: "test-token".to_string(),
            allowed_hosts: vec![
                "localhost".to_string(),
                "127.0.0.1".to_string(),
                "::1".to_string(),
            ],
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
            allow_any_host: false,
            instance: "test-instance".to_string(),
            started: std::time::Instant::now(),
            session: session.clone(),
            token: "test-token".to_string(),
            allowed_hosts: vec![
                "localhost".to_string(),
                "127.0.0.1".to_string(),
                "::1".to_string(),
            ],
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
            allow_any_host: false,
            instance: "test-instance".to_string(),
            started: std::time::Instant::now(),
            session: session.clone(),
            token: "test-token".to_string(),
            allowed_hosts: vec![
                "localhost".to_string(),
                "127.0.0.1".to_string(),
                "::1".to_string(),
            ],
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
            allow_any_host: false,
            instance: "test-instance".to_string(),
            started: std::time::Instant::now(),
            session: session.clone(),
            token: "test-token".to_string(),
            allowed_hosts: vec![
                "localhost".to_string(),
                "127.0.0.1".to_string(),
                "::1".to_string(),
            ],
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

    #[tokio::test]
    async fn track_audio_endpoint_serves_artifact() {
        let (session, wd) = web_session("audio_ep");
        let state = Arc::new(WebState {
            allow_any_host: false,
            instance: "test-instance".to_string(),
            started: std::time::Instant::now(),
            session: session.clone(),
            token: "test-token".to_string(),
            allowed_hosts: vec![
                "localhost".to_string(),
                "127.0.0.1".to_string(),
                "::1".to_string(),
            ],
        });
        let tab = session.add_tab(sample_toc()).unwrap();
        let disc = tab.disc_id.clone();
        // record a flac artifact for track 1, backed by a real file
        let flac = wd.join("t1.flac");
        std::fs::write(&flac, b"fake flac bytes").unwrap();
        session
            .db()
            .record_artifact(&crate::db::ArtifactRecord {
                disc_id: disc.clone(),
                track_number: 1,
                artifact: "flac".into(),
                path: flac.to_string_lossy().into_owned(),
                checksum: None,
                encoder: Some("flac".into()),
                settings: None,
                selected: Some(true),
                parent_path: Some(wd.join("t1.wav").to_string_lossy().into_owned()),
            })
            .unwrap();
        // GET /api/track-audio?disc=…&track=1 (no Range) → 200 + audio/flac,
        // advertising byte-range support so the player can seek
        let resp = get_track_audio(
            State(state.clone()),
            Query(
                [
                    ("disc".to_string(), disc.clone()),
                    ("track".to_string(), "1".to_string()),
                ]
                .into(),
            ),
            axum::http::HeaderMap::new(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(axum::http::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or(""),
            "audio/flac"
        );
        assert_eq!(
            resp.headers()
                .get(axum::http::header::ACCEPT_RANGES)
                .and_then(|v| v.to_str().ok())
                .unwrap_or(""),
            "bytes"
        );
        // a Range request → 206 with the requested slice + Content-Range
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::RANGE,
            axum::http::HeaderValue::from_str("bytes=0-3").unwrap(),
        );
        let resp = get_track_audio(
            State(state.clone()),
            Query(
                [
                    ("disc".to_string(), disc.clone()),
                    ("track".to_string(), "1".to_string()),
                ]
                .into(),
            ),
            headers,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            resp.headers()
                .get(axum::http::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or(""),
            "bytes 0-3/15"
        );
        let body = axum::body::to_bytes(resp.into_body(), 64).await.unwrap();
        assert_eq!(&body[..], &b"fake"[..]);
        // missing disc → 400
        let resp = get_track_audio(
            State(state.clone()),
            Query([("track".to_string(), "1".to_string())].into()),
            axum::http::HeaderMap::new(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        // a track with no artifact recorded → 404
        let resp = get_track_audio(
            State(state.clone()),
            Query(
                [
                    ("disc".to_string(), disc.clone()),
                    ("track".to_string(), "3".to_string()),
                ]
                .into(),
            ),
            axum::http::HeaderMap::new(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn encoders_endpoint_lists_targets() {
        let Json(v) = get_encoders().await;
        let arr = v["targets"].as_array().unwrap();
        assert_eq!(arr.len(), 4);
        for t in arr {
            assert!(t["name"].is_string() && t["ext"].is_string());
            assert!(t["installed"].is_boolean() && t["hint"].is_string());
        }
    }

    #[tokio::test]
    async fn track_audio_falls_back_to_wav_when_enc_record_is_stale() {
        // a non-deleted enc record whose file is gone (stale workdir) must not
        // hide a playable wav: the pick skips unresolvable records
        let (session, wd) = web_session("audio_fb");
        let tab = session.add_tab(sample_toc()).unwrap();
        let disc = tab.disc_id.clone();
        // a real wav (resolvable) + a missing flac (unresolvable enc record)
        let wav = wd.join("t1.wav");
        std::fs::write(&wav, b"fake wav bytes").unwrap();
        session
            .db()
            .record_artifact(&crate::db::ArtifactRecord {
                disc_id: disc.clone(),
                track_number: 1,
                artifact: "flac".into(),
                path: wd.join("gone.flac").to_string_lossy().into_owned(),
                checksum: None,
                encoder: Some("flac".into()),
                settings: None,
                selected: Some(true),
                parent_path: Some(wav.to_string_lossy().into_owned()),
            })
            .unwrap();
        session
            .db()
            .record_artifact(&crate::db::ArtifactRecord {
                disc_id: disc.clone(),
                track_number: 1,
                artifact: "wav".into(),
                path: wav.to_string_lossy().into_owned(),
                checksum: None,
                encoder: None,
                settings: None,
                selected: Some(true),
                parent_path: None,
            })
            .unwrap();
        // the enc record is preferred but unresolvable → the wav is served
        let pick = session.track_audio_path(&disc, 1).unwrap();
        assert_eq!(pick, Some(wav), "a stale enc record falls back to the wav");
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn delete_artifact_endpoint_removes_artifact() {
        let (session, wd) = web_session("delete_ep");
        let state = Arc::new(WebState {
            allow_any_host: false,
            instance: "test-instance".to_string(),
            started: std::time::Instant::now(),
            session: session.clone(),
            token: "test-token".to_string(),
            allowed_hosts: vec![
                "localhost".to_string(),
                "127.0.0.1".to_string(),
                "::1".to_string(),
            ],
        });
        let tab = session.add_tab(sample_toc()).unwrap();
        let disc = tab.disc_id.clone();
        // record a wav + flac for track 1, backed by real files
        let wav = wd.join("t1.wav");
        let flac = wd.join("t1.flac");
        std::fs::write(&wav, b"wav").unwrap();
        std::fs::write(&flac, b"flac").unwrap();
        for (artifact, path) in [("wav", &wav), ("flac", &flac)] {
            session
                .db()
                .record_artifact(&crate::db::ArtifactRecord {
                    disc_id: disc.clone(),
                    track_number: 1,
                    artifact: artifact.into(),
                    path: path.to_string_lossy().into_owned(),
                    checksum: None,
                    encoder: None,
                    settings: None,
                    selected: Some(true),
                    parent_path: None,
                })
                .unwrap();
        }
        // delete the encoded file → the file is gone and marked deleted in the DB
        let Json(v) = post_delete_artifact(
            State(state.clone()),
            Json(json!({ "disc": disc, "track": 1, "kind": "enc" })),
        )
        .await
        .unwrap();
        assert_eq!(v["ok"], true);
        assert!(!flac.exists(), "the encoded file is removed from disk");
        assert!(wav.exists(), "the wav is untouched");
        let rows = session.db().track_artifacts(&disc, 1).unwrap();
        assert!(rows.iter().find(|r| r.artifact == "flac").unwrap().deleted);
        assert!(!rows.iter().find(|r| r.artifact == "wav").unwrap().deleted);
        // invalid kind → 400
        match post_delete_artifact(
            State(state.clone()),
            Json(json!({ "disc": disc, "track": 1, "kind": "bogus" })),
        )
        .await
        {
            Err((status, _)) => assert_eq!(status, StatusCode::BAD_REQUEST),
            Ok(_) => panic!("invalid kind should be rejected"),
        }
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn artifacts_endpoint_lists_existence() {
        let (session, wd) = web_session("artifacts_ep");
        let state = Arc::new(WebState {
            allow_any_host: false,
            instance: "test-instance".to_string(),
            started: std::time::Instant::now(),
            session: session.clone(),
            token: "test-token".to_string(),
            allowed_hosts: vec![
                "localhost".to_string(),
                "127.0.0.1".to_string(),
                "::1".to_string(),
            ],
        });
        let tab = session.add_tab(sample_toc()).unwrap();
        let disc = tab.disc_id.clone();
        // track 1: wav + flac; track 2: flac only (its wav is deleted → excluded)
        let t1wav = wd.join("t1.wav");
        let t1flac = wd.join("t1.flac");
        let t2wav = wd.join("t2.wav");
        let t2flac = wd.join("t2.flac");
        for path in [&t1wav, &t1flac, &t2wav, &t2flac] {
            std::fs::write(path, b"x").unwrap();
        }
        for (track, artifact, path) in [
            (1u32, "wav", &t1wav),
            (1, "flac", &t1flac),
            (2, "wav", &t2wav),
            (2, "flac", &t2flac),
        ] {
            session
                .db()
                .record_artifact(&crate::db::ArtifactRecord {
                    disc_id: disc.clone(),
                    track_number: track,
                    artifact: artifact.into(),
                    path: path.to_string_lossy().into_owned(),
                    checksum: None,
                    encoder: None,
                    settings: None,
                    selected: Some(true),
                    parent_path: None,
                })
                .unwrap();
        }
        // the track-2 wav is deleted → excluded from the listing
        session
            .db()
            .mark_deleted(&disc, 2, &t2wav.to_string_lossy())
            .unwrap();
        // GET /api/artifacts?disc=… → per-track dae/enc existence
        let Json(v) = get_artifacts(
            State(state.clone()),
            Query([("disc".to_string(), disc.clone())].into()),
        )
        .await
        .unwrap();
        let tracks = &v["tracks"];
        assert_eq!(tracks["1"]["dae"].as_str(), Some(t1wav.to_str().unwrap()));
        assert_eq!(tracks["1"]["enc"].as_str(), Some(t1flac.to_str().unwrap()));
        // track 2: the deleted wav is gone; only the live flac remains
        assert_eq!(tracks["2"]["dae"], serde_json::Value::Null);
        assert_eq!(tracks["2"]["enc"].as_str(), Some(t2flac.to_str().unwrap()));
        // missing disc → 400
        match get_artifacts(State(state.clone()), Query([].into())).await {
            Err((status, _)) => assert_eq!(status, StatusCode::BAD_REQUEST),
            Ok(_) => panic!("missing disc should be rejected"),
        }
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[test]
    fn page_has_library_tab() {
        // the Library tab sits right of Settings and is the default selection
        assert!(PAGE.contains("id=\"tab-library\""));
        assert!(PAGE.contains("id=\"library-section\""));
        // the view switcher is a 4-option radio group (Recent/Tracked/Untracked/History)
        assert!(PAGE.contains("role=\"radiogroup\""));
        assert!(PAGE.contains("data-view=\"recent\""));
        assert!(PAGE.contains("data-view=\"tracked\""));
        assert!(PAGE.contains("data-view=\"untracked\""));
        assert!(PAGE.contains("data-view=\"history\""));
        // the view choice persists in the browser
        assert!(PAGE.contains("jack-library-view"));
        // library is the default tab on load
        assert!(PAGE.contains("selectTab('library')"));
        // the library data endpoint + the four view renderers + a card
        assert!(PAGE.contains("/api/library"));
        assert!(PAGE.contains("function renderRecent"));
        assert!(PAGE.contains("function renderTracked"));
        assert!(PAGE.contains("function renderUntracked"));
        assert!(PAGE.contains("function renderHistory"));
        assert!(PAGE.contains("function albumCard"));
        // the untracked staging area: import endpoint + per-row import + import-all
        assert!(PAGE.contains("/api/library/import"));
        assert!(PAGE.contains("lib-import-btn"));
        assert!(PAGE.contains("btn-import-all"));
        // the filter input says "Filter"; import-all imports the shown rows
        assert!(PAGE.contains("Filter artist or album"));
        assert!(PAGE.contains("importAlbums(untrackedShown())"));
        assert!(PAGE.contains("No albums match the filter"));
        // clicking an untracked row expands a preview (dir/cover/tags) rather
        // than importing; the import stays an explicit button action
        assert!(PAGE.contains("lib-preview-row"));
        assert!(PAGE.contains("lib-preview-dir"));
        // failure reasons surface: badge tooltip + inline + details error row
        assert!(PAGE.contains("function stageError"));
        assert!(PAGE.contains("function trackErrorEl"));
        assert!(PAGE.contains("if (err) b.title = err"));
        assert!(PAGE.contains("stage-error"));
        assert!(PAGE.contains("details-error"));
        // targets checklist (multi + wav) + installed/hint wiring
        assert!(PAGE.contains("f-t-oggenc"));
        assert!(PAGE.contains("targets-label"));
        assert!(PAGE.contains("hint-oggenc"));
        assert!(PAGE.contains("/api/encoders"));
        assert!(PAGE.contains("renderTargetHints"));
    }

    #[tokio::test]
    async fn library_endpoint_partitions_views() {
        let (session, wd) = web_session("library_ep");
        let state = Arc::new(WebState {
            allow_any_host: false,
            instance: "test-instance".to_string(),
            started: std::time::Instant::now(),
            session: session.clone(),
            token: "test-token".to_string(),
            allowed_hosts: vec![
                "localhost".to_string(),
                "127.0.0.1".to_string(),
                "::1".to_string(),
            ],
        });
        // a live release (files on disk) and a gone release (no dir on disk)
        session
            .db()
            .upsert_release(&crate::db::ReleaseRecord {
                disc_id: "p1.LIVE".into(),
                artist: Some("Live Artist".into()),
                album: Some("Live Album".into()),
                year: Some("2001".into()),
                genre: Some("Electronic".into()),
                dir: "Live Album".into(),
                art_path: None,
            })
            .unwrap();
        session
            .db()
            .upsert_release(&crate::db::ReleaseRecord {
                disc_id: "p1.GONE".into(),
                artist: Some("Gone Artist".into()),
                album: Some("Gone Album".into()),
                year: None,
                genre: None,
                dir: "Gone Album".into(),
                art_path: None,
            })
            .unwrap();
        // materialize the live album's dir + a cover image; the gone album
        // has no dir on disk. A third dir on disk with no releases row is
        // detected as untracked.
        std::fs::create_dir_all(wd.join("Live Album")).unwrap();
        std::fs::write(wd.join("Live Album/01.Track.flac"), b"x").unwrap();
        std::fs::write(wd.join("Live Album/cover.jpg"), b"x").unwrap();
        std::fs::create_dir_all(wd.join("New Album")).unwrap();
        std::fs::write(wd.join("New Album/01.Track.flac"), b"x").unwrap();

        // refresh=1 forces a rescan (deterministic regardless of cache state)
        let Json(v) = get_library(
            State(state),
            Query([("refresh".to_string(), "1".to_string())].into()),
        )
        .await
        .unwrap();
        // live → recent + tracked; gone → history; the no-row dir → untracked
        let tracked = v["tracked"].as_array().unwrap();
        let recent = v["recent"].as_array().unwrap();
        let history = v["history"].as_array().unwrap();
        let untracked = v["untracked"].as_array().unwrap();
        assert_eq!(tracked.len(), 1, "only the live album is tracked");
        assert_eq!(tracked[0]["disc_id"], "p1.LIVE");
        assert_eq!(tracked[0]["artist"], "Live Artist");
        assert_eq!(tracked[0]["album"], "Live Album");
        assert_eq!(recent.len(), 1);
        assert_eq!(history.len(), 1);
        assert_eq!(history[0]["disc_id"], "p1.GONE");
        // the live album resolves a cover (exactly one image → used); cover is
        // a bool now (the page builds the art URL from `dir`)
        assert_eq!(tracked[0]["cover"], true);
        assert_eq!(recent[0]["cover"], true);
        // the untracked dir is detected (junk-byte track → dir name is the album)
        assert_eq!(untracked.len(), 1);
        assert_eq!(untracked[0]["dir"], "New Album");
        assert_eq!(untracked[0]["album"], "New Album");
        assert_eq!(untracked[0]["cover"], false, "no images → placeholder");
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn library_art_endpoint_serves_by_dir() {
        let (session, wd) = web_session("library_art");
        let state = Arc::new(WebState {
            allow_any_host: false,
            instance: "test-instance".to_string(),
            started: std::time::Instant::now(),
            session: session.clone(),
            token: "test-token".to_string(),
            allowed_hosts: vec![
                "localhost".to_string(),
                "127.0.0.1".to_string(),
                "::1".to_string(),
            ],
        });
        // an album dir with a cover image, no releases row (untracked is fine)
        std::fs::create_dir_all(wd.join("Art Album")).unwrap();
        std::fs::write(wd.join("Art Album/front.jpg"), b"jpeg-bytes").unwrap();

        let resp = get_library_art(
            State(state.clone()),
            Query([("dir".to_string(), "Art Album".to_string())].into()),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 64).await.unwrap();
        assert_eq!(&body[..], &b"jpeg-bytes"[..]);

        // a dir with no images → 404 (the page shows a placeholder)
        std::fs::create_dir_all(wd.join("No Art")).unwrap();
        std::fs::write(wd.join("No Art/01.Track.flac"), b"x").unwrap();
        let resp = get_library_art(
            State(state.clone()),
            Query([("dir".to_string(), "No Art".to_string())].into()),
        )
        .await
        .into_response();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // no `dir` param → 400
        let resp = get_library_art(State(state), Query([].into()))
            .await
            .into_response();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn library_import_creates_release_rows() {
        let (session, wd) = web_session("library_import");
        let state = Arc::new(WebState {
            allow_any_host: false,
            instance: "test-instance".to_string(),
            started: std::time::Instant::now(),
            session: session.clone(),
            token: "test-token".to_string(),
            allowed_hosts: vec![
                "localhost".to_string(),
                "127.0.0.1".to_string(),
                "::1".to_string(),
            ],
        });
        // two album dirs on disk, no releases rows
        std::fs::create_dir_all(wd.join("Album One")).unwrap();
        std::fs::write(wd.join("Album One/01.Track.flac"), b"x").unwrap();
        std::fs::create_dir_all(wd.join("Album Two")).unwrap();
        std::fs::write(wd.join("Album Two/01.Track.flac"), b"x").unwrap();

        // {"all": true} imports every detected album
        let Json(v) = post_import_library(State(state.clone()), Json(json!({"all": true})))
            .await
            .unwrap();
        assert_eq!(v["imported"], 2);
        let ids = v["disc_ids"].as_array().unwrap();
        assert_eq!(ids.len(), 2);
        // no jack.toc → deterministic synthetic ids
        for id in ids {
            assert!(id.as_str().unwrap().starts_with("local-"), "{id}");
        }
        // the rows exist with the detected metadata
        let releases = session.db().all_releases().unwrap();
        assert_eq!(releases.len(), 2);
        let mut dirs: Vec<&str> = releases.iter().map(|r| r.record.dir.as_str()).collect();
        dirs.sort();
        assert_eq!(dirs, vec!["Album One", "Album Two"]);

        // re-running "import all" is idempotent: the albums are now tracked,
        // so nothing new is detected and no duplicate rows are created
        let Json(v2) = post_import_library(State(state), Json(json!({"all": true})))
            .await
            .unwrap();
        assert_eq!(
            v2["imported"], 0,
            "already-tracked albums are not re-detected"
        );
        assert_eq!(
            session.db().all_releases().unwrap().len(),
            2,
            "no duplicate rows"
        );
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn library_import_items_subset() {
        let (session, wd) = web_session("library_import_items");
        let state = Arc::new(WebState {
            allow_any_host: false,
            instance: "test-instance".to_string(),
            started: std::time::Instant::now(),
            session: session.clone(),
            token: "test-token".to_string(),
            allowed_hosts: vec![
                "localhost".to_string(),
                "127.0.0.1".to_string(),
                "::1".to_string(),
            ],
        });
        std::fs::create_dir_all(wd.join("Chosen")).unwrap();
        std::fs::write(wd.join("Chosen/01.Track.flac"), b"x").unwrap();
        std::fs::create_dir_all(wd.join("Other")).unwrap();
        std::fs::write(wd.join("Other/01.Track.flac"), b"x").unwrap();

        // import just one, with explicit metadata
        let Json(v) = post_import_library(
            State(state.clone()),
            Json(json!({"items": [{
                "dir": "Chosen",
                "artist": "Some Artist",
                "album": "Chosen Album",
                "year": "2024",
                "genre": "Rock"
            }]})),
        )
        .await
        .unwrap();
        assert_eq!(v["imported"], 1);
        let releases = session.db().all_releases().unwrap();
        assert_eq!(releases.len(), 1, "only the chosen album is imported");
        let r = &releases[0].record;
        assert_eq!(r.dir, "Chosen");
        assert_eq!(r.artist.as_deref(), Some("Some Artist"));
        assert_eq!(r.album.as_deref(), Some("Chosen Album"));
        assert_eq!(r.year.as_deref(), Some("2024"));
        assert_eq!(r.genre.as_deref(), Some("Rock"));

        // a bad body → 400
        let err = post_import_library(State(state), Json(json!({"nope": 1})))
            .await
            .unwrap_err();
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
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
                length: "04:19.06".into(),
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
                error: Some("encoder failed for track 1: exit status: 127".into()),
                path: None,
            }],
            no_paranoia: false,
            last_error: None,
        };
        let json = serde_json::to_string(&snap).unwrap();
        assert!(json.contains("\"disc_id\":\"p1.XXX\""));
        assert!(json.contains("\"dae\":\"reading\""));
        assert!(json.contains("\"selected\":true"));
        assert!(json.contains("\"length\":\"04:19.06\""));
        // progress is serialized (null when not reading) for the UI
        assert!(json.contains("\"progress\":null"));
        // corrections summary is serialized (null when nothing corrected)
        assert!(json.contains("\"corrections\":null"));
        assert!(json.contains("\"correction_counts\":null"));
        // positional timeline + worst class serialize (null when no read)
        assert!(json.contains("\"correction_timeline\":null"));
        assert!(json.contains("\"worst\":null"));
        // axis origins serialize (TOC start + sector count)
        assert!(json.contains("\"start\":0"));
        assert!(json.contains("\"sectors\":0"));
        // the no-paranoia flag rides the snapshot for the UI hint
        assert!(json.contains("\"no_paranoia\":false"));
        // the per-track failure reason serialises (drives the UI error rows)
        assert!(json.contains("encoder failed for track 1: exit status: 127"));
        // the unused imports keep the test honest about the types involved
        let _ = TrackReport {
            number: 1,
            name: "track_01".into(),
            dae: DaeStatus::Done,
            enc: EncStatus::Done,
        };
    }

    // ---- Part 5 (WEB): the security layer (credential + Host/Origin) ----

    /// Build a `WebState` for security tests with a fixed token and hosts.
    fn security_state(name: &str, token: &str, hosts: &[&str]) -> (Arc<WebState>, PathBuf) {
        let (session, wd) = web_session(name);
        let state = Arc::new(WebState {
            allow_any_host: false,
            instance: "test-instance".to_string(),
            started: std::time::Instant::now(),
            session,
            token: token.to_string(),
            allowed_hosts: hosts.iter().map(|h| h.to_string()).collect(),
        });
        (state, wd)
    }

    #[test]
    fn security_helper_host_normalization() {
        // Host header → bare lowercase hostname (port + IPv6 brackets stripped)
        assert_eq!(normalize_host("localhost:2424"), "localhost");
        assert_eq!(normalize_host("127.0.0.1:80"), "127.0.0.1");
        assert_eq!(normalize_host("[::1]:2424"), "::1");
        assert_eq!(normalize_host("LOCALHOST"), "localhost");
        // URL → hostname (an Origin / Referer value)
        assert_eq!(
            url_host("http://localhost:2424").as_deref(),
            Some("localhost")
        );
        assert_eq!(
            url_host("https://127.0.0.1/x?y=1").as_deref(),
            Some("127.0.0.1")
        );
        assert_eq!(url_host("not a url"), None);
    }

    #[test]
    fn security_helper_credential_extraction() {
        let mk = |headers: Vec<(&'static str, &'static str)>| {
            let mut b = axum::http::request::Builder::new();
            for (k, v) in headers {
                b = b.header(k, v);
            }
            let (parts, _) = b.body(Body::empty()).unwrap().into_parts();
            parts
        };
        // Bearer + session-cookie extraction
        let parts = mk(vec![("Authorization", "Bearer abc123")]);
        assert_eq!(bearer_token(&parts).as_deref(), Some("abc123"));
        let parts = mk(vec![("Cookie", "other=1; jack_session=tok9; x=2")]);
        assert_eq!(session_cookie(&parts).as_deref(), Some("tok9"));
        // no credential → None
        let parts = mk(vec![]);
        assert!(bearer_token(&parts).is_none());
        assert!(session_cookie(&parts).is_none());
        // constant-time equality
        assert!(constant_time_eq(b"tok", b"tok"));
        assert!(!constant_time_eq(b"tok", b"toc"));
        assert!(!constant_time_eq(b"tok", b"token"));
    }

    #[tokio::test]
    async fn security_protected_route_requires_credential() {
        let (state, wd) = security_state("sec-auth", "secret-token", &["localhost"]);
        // no credential → 401
        let req = Request::get("/api/tabs")
            .header(HOST, "localhost")
            .body(Body::empty())
            .unwrap();
        let resp = router(state.clone()).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        // Bearer credential → passes the layer (the handler runs → 200)
        let req = Request::get("/api/tabs")
            .header(HOST, "localhost")
            .header(AUTHORIZATION, "Bearer secret-token")
            .body(Body::empty())
            .unwrap();
        let resp = router(state.clone()).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        // session-cookie credential → passes
        let req = Request::get("/api/tabs")
            .header(HOST, "localhost")
            .header(COOKIE, "jack_session=secret-token")
            .body(Body::empty())
            .unwrap();
        let resp = router(state.clone()).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        // wrong token → 401
        let req = Request::get("/api/tabs")
            .header(HOST, "localhost")
            .header(AUTHORIZATION, "Bearer wrong")
            .body(Body::empty())
            .unwrap();
        let resp = router(state.clone()).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn security_bootstrap_sets_session_cookie() {
        let (state, wd) = security_state("sec-bootstrap", "tok", &["localhost"]);
        // GET / is the public bootstrap: 200 + an HttpOnly SameSite=Strict
        // cookie carrying the credential (never in a URL / log / referrer)
        let req = Request::get("/")
            .header(HOST, "localhost")
            .body(Body::empty())
            .unwrap();
        let resp = router(state.clone()).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let cookie = resp
            .headers()
            .get(SET_COOKIE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        assert!(cookie.contains("jack_session=tok"), "{cookie}");
        assert!(cookie.contains("HttpOnly"), "{cookie}");
        assert!(cookie.contains("SameSite=Strict"), "{cookie}");
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn security_host_validation() {
        let (state, wd) = security_state("sec-host", "tok", &["localhost", "127.0.0.1"]);
        // unknown Host (DNS-rebinding) → 403
        let req = Request::get("/api/tabs")
            .header(HOST, "evil.example.com")
            .header(AUTHORIZATION, "Bearer tok")
            .body(Body::empty())
            .unwrap();
        let resp = router(state.clone()).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        // allowed Host (with a port) → passes
        let req = Request::get("/api/tabs")
            .header(HOST, "localhost:2424")
            .header(AUTHORIZATION, "Bearer tok")
            .body(Body::empty())
            .unwrap();
        let resp = router(state.clone()).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn health_endpoint_is_public_and_informative() {
        let (state, wd) = security_state("health-pub", "tok", &["localhost"]);
        // /health is public (like the GET / bootstrap): no credential required
        let req = Request::get("/health")
            .header(HOST, "localhost")
            .body(Body::empty())
            .unwrap();
        let resp = router(state.clone()).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["status"], "ok");
        assert!(v["instance"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(v["uptime_secs"].is_number());
        // build provenance is present and shaped for the version popup
        assert!(v["build"]["version"].is_string());
        assert!(v["build"]["revision"].is_string());
        assert!(v["build"]["dirty"].is_boolean());
        assert!(v["build"]["copyright_year"].is_string());
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn health_rejects_bad_host() {
        let (state, wd) = security_state("health-host", "tok", &["localhost"]);
        // Host validation still applies to the public /health route
        let req = Request::get("/health")
            .header(HOST, "evil.example.com")
            .body(Body::empty())
            .unwrap();
        let resp = router(state.clone()).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn wildcard_bind_accepts_any_host() {
        // a wildcard bind (0.0.0.0) cannot know the client's host, so any Host
        // is accepted — including a non-loopback one that a strict bind rejects
        let (session, wd) = web_session("health-wildcard");
        let state = Arc::new(WebState {
            allow_any_host: true,
            instance: "test-instance".to_string(),
            started: std::time::Instant::now(),
            session,
            token: "tok".to_string(),
            allowed_hosts: vec!["localhost".to_string()],
        });
        // public route with a non-loopback Host → 200
        let req = Request::get("/health")
            .header(HOST, "192.168.1.50:2424")
            .body(Body::empty())
            .unwrap();
        let resp = router(state.clone()).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        // protected route with a non-loopback Host + credential → 200
        let req = Request::get("/api/tabs")
            .header(HOST, "192.168.1.50:2424")
            .header(AUTHORIZATION, "Bearer tok")
            .body(Body::empty())
            .unwrap();
        let resp = router(state.clone()).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn security_origin_validation_on_mutation() {
        let (state, wd) = security_state("sec-origin", "tok", &["localhost"]);
        // mutation with a foreign Origin → 403
        let req = Request::post("/api/control")
            .header(HOST, "localhost")
            .header(AUTHORIZATION, "Bearer tok")
            .header(ORIGIN, "http://evil.example.com")
            .body(Body::empty())
            .unwrap();
        let resp = router(state.clone()).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        // mutation with an allowed Origin → passes the layer (not 403)
        let req = Request::post("/api/control")
            .header(HOST, "localhost")
            .header(AUTHORIZATION, "Bearer tok")
            .header(ORIGIN, "http://localhost:2424")
            .body(Body::empty())
            .unwrap();
        let resp = router(state.clone()).oneshot(req).await.unwrap();
        assert_ne!(resp.status(), StatusCode::FORBIDDEN);
        // non-browser mutation (no Origin) with Bearer → passes the layer
        let req = Request::post("/api/control")
            .header(HOST, "localhost")
            .header(AUTHORIZATION, "Bearer tok")
            .body(Body::empty())
            .unwrap();
        let resp = router(state.clone()).oneshot(req).await.unwrap();
        assert_ne!(resp.status(), StatusCode::FORBIDDEN);
        let _ = std::fs::remove_dir_all(&wd);
    }

    #[tokio::test]
    async fn security_streams_and_sse_are_protected() {
        let (state, wd) = security_state("sec-streams", "tok", &["localhost"]);
        // the audio stream and the SSE event feed require the credential too
        for path in ["/api/track-audio?disc=x&track=1", "/api/events?disc=x"] {
            let req = Request::get(path)
                .header(HOST, "localhost")
                .body(Body::empty())
                .unwrap();
            let resp = router(state.clone()).oneshot(req).await.unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::UNAUTHORIZED,
                "{path} must require a credential"
            );
        }
        let _ = std::fs::remove_dir_all(&wd);
    }
}
