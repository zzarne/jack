//! Web UI: a minimal reactive page plus a Server-Sent-Events stream.
//!
//! `--serve [ip:]port` starts an axum server that renders the same
//! [`StatusSnapshot`] stream the terminal UIs consume: `GET /` serves a
//! self-contained page (inline CSS/JS, no external assets), `GET /events`
//! streams JSON snapshots over SSE. Bind failures surface synchronously from
//! [`spawn`]; serve errors are logged by the background task.

use std::net::{SocketAddr, ToSocketAddrs};

use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::Html;
use axum::routing::get;
use axum::Router;
use tokio::sync::broadcast;
use tokio_stream::{StreamExt, wrappers::BroadcastStream};

use crate::pipeline::StatusSnapshot;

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
pub fn spawn(
    addr: SocketAddr,
    tx: broadcast::Sender<StatusSnapshot>,
) -> std::io::Result<tokio::task::JoinHandle<()>> {
    let listener = std::net::TcpListener::bind(addr)?;
    listener.set_nonblocking(true)?;
    let listener = tokio::net::TcpListener::from_std(listener)?;
    // the sender is the shared state; each SSE client subscribes its own
    // receiver from it so connections do not compete with each other
    let app = Router::new()
        .route("/", get(index))
        .route("/events", get(events))
        .with_state(tx);
    Ok(tokio::spawn(async move {
        eprintln!("web UI: http://{addr}");
        if let Err(e) = axum::serve(listener, app).await {
            eprintln!(" *warning* web UI: {e}");
        }
    }))
}

/// The self-contained reactive page (inline CSS/JS; no external assets).
async fn index() -> Html<&'static str> {
    Html(PAGE)
}

/// SSE stream of status snapshots. Each client gets a fresh receiver so
/// connections do not compete with each other.
async fn events(
    axum::extract::State(tx): axum::extract::State<broadcast::Sender<StatusSnapshot>>,
) -> Sse<impl tokio_stream::Stream<Item = Result<Event, std::convert::Infallible>>> {
    let rx = tx.subscribe();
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
</style>
</head>
<body>
<h1 id="hdr">jack</h1>
<table>
<thead><tr><th>#</th><th>track</th><th>DAE</th><th>ENC</th></tr></thead>
<tbody id="tracks"></tbody>
</table>
<div id="sum"></div>
<script>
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
function render(s) {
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
    fn snapshot_serializes_for_sse() {
        use crate::config::MetadataServer;
        use crate::metadata::Release;
        use crate::pipeline::{TrackStatus, TrackReport};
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
            }),
            tracks: vec![TrackStatus {
                number: 1,
                name: "track_01".into(),
                dae: DaeStatus::Reading,
                enc: EncStatus::Queued,
            }],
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
}