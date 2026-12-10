//! Metadata clients (MusicBrainz, freedb/gnudb) with a JSON cache.
//!
//! Replaces the original's `exec()`/`eval()`-driven form files with typed
//! records: a query returns candidate [`Release`]s (artist, album, year,
//! genre, track titles). The parsers are pure (unit-tested with fixtures);
//! the HTTP clients are thin wrappers. Results are cached under the XDG
//! cache dir keyed by server + disc id.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::config::MetadataServer;
use crate::discid::DiscIds;
use crate::toc::Toc;

/// A track within a release.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackInfo {
    pub number: u32,
    pub title: String,
}

/// A release (album) matched to a disc.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    pub id: String,
    pub artist: String,
    pub album: String,
    pub year: Option<String>,
    pub genre: Option<String>,
    pub tracks: Vec<TrackInfo>,
    pub source: MetadataServer,
}

/// Result of a metadata query: candidate releases (best first).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetadataResult {
    pub releases: Vec<Release>,
}

#[derive(Debug, Error)]
pub enum MetadataError {
    #[error("metadata request failed: {0}")]
    Http(String),
    #[error("cannot parse metadata response: {0}")]
    Parse(String),
    #[error("no metadata match found")]
    NoMatch,
}

/// Parse a MusicBrainz web-service-2 disc-id response
/// (`?fmt=json&inc=recordings+artist-credits`).
pub fn parse_musicbrainz(json: &str) -> Result<MetadataResult, MetadataError> {
    let v: serde_json::Value =
        serde_json::from_str(json).map_err(|e| MetadataError::Parse(e.to_string()))?;
    let mut releases = Vec::new();
    if let Some(arr) = v.get("releases").and_then(|r| r.as_array()) {
        for r in arr {
            let album = r
                .get("title")
                .and_then(|t| t.as_str())
                .unwrap_or("")
                .to_string();
            let year = r
                .get("date")
                .and_then(|d| d.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            let id = r
                .get("id")
                .and_then(|t| t.as_str())
                .unwrap_or("")
                .to_string();
            let artist = r
                .get("artist-credit")
                .and_then(|ac| ac.as_array())
                .map(|credits| {
                    credits
                        .iter()
                        .map(|c| {
                            c.get("name")
                                .and_then(|n| n.as_str())
                                .unwrap_or("")
                                .to_string()
                        })
                        .collect::<String>()
                })
                .unwrap_or_default();
            let mut tracks = Vec::new();
            if let Some(media) = r.get("media").and_then(|m| m.as_array()) {
                for m in media {
                    if let Some(ts) = m.get("tracks").and_then(|t| t.as_array()) {
                        for t in ts {
                            let number = match t.get("position") {
                                Some(serde_json::Value::Number(n)) => {
                                    n.as_u64().unwrap_or(0) as u32
                                }
                                Some(serde_json::Value::String(s)) => s.parse().unwrap_or(0),
                                _ => 0,
                            };
                            let title = t
                                .get("recording")
                                .and_then(|rec| rec.get("title"))
                                .and_then(|s| s.as_str())
                                .unwrap_or("")
                                .to_string();
                            tracks.push(TrackInfo { number, title });
                        }
                    }
                }
            }
            releases.push(Release {
                id,
                artist,
                album,
                year,
                genre: None,
                tracks,
                source: MetadataServer::Musicbrainz,
            });
        }
    }
    if releases.is_empty() {
        return Err(MetadataError::NoMatch);
    }
    Ok(MetadataResult { releases })
}

/// Parse a freedb/gnudb cddb.cgi response.
///
/// - `200` (exact match): album data (`DTITLE`/`DYEAR`/`DGENRE`/`TTITLEn`).
/// - `210`/`211` (multiple/inexact): a match list, one album per line.
pub fn parse_freedb(
    text: &str,
    disc_id: &str,
    server: MetadataServer,
) -> Result<MetadataResult, MetadataError> {
    let mut lines = text.lines();
    let status = lines
        .next()
        .ok_or_else(|| MetadataError::Parse("empty freedb response".to_string()))?;
    let code: String = status
        .split_whitespace()
        .next()
        .unwrap_or("")
        .chars()
        .take(3)
        .collect();
    let mut releases = Vec::new();
    match code.as_str() {
        "200" => {
            let mut artist = String::new();
            let mut album = String::new();
            let mut year = None;
            let mut genre = None;
            let mut tracks = Vec::new();
            for line in lines {
                if let Some(v) = line.strip_prefix("DTITLE=") {
                    match v.split_once(" / ") {
                        Some((a, b)) => {
                            artist = a.trim().to_string();
                            album = b.trim().to_string();
                        }
                        None => album = v.trim().to_string(),
                    }
                } else if let Some(v) = line.strip_prefix("DYEAR=") {
                    if !v.trim().is_empty() {
                        year = Some(v.trim().to_string());
                    }
                } else if let Some(v) = line.strip_prefix("DGENRE=") {
                    if !v.trim().is_empty() {
                        genre = Some(v.trim().to_string());
                    }
                } else if let Some(v) = line.strip_prefix("TTITLE") {
                    if let Some((n, title)) = v.split_once('=') {
                        if let Ok(idx) = n.trim().parse::<u32>() {
                            tracks.push(TrackInfo {
                                number: idx + 1,
                                title: title.trim().to_string(),
                            });
                        }
                    }
                }
            }
            releases.push(Release {
                id: disc_id.to_string(),
                artist,
                album,
                year,
                genre,
                tracks,
                source: server,
            });
        }
        "210" | "211" => {
            // match list: "<category> <id> <artist> / <album> <year>"
            for line in lines {
                let line = line.trim();
                if line.is_empty() || line == "." {
                    continue;
                }
                let mut parts = line.splitn(3, ' ');
                let _category = parts.next().unwrap_or("");
                let id = parts.next().unwrap_or("").to_string();
                let rest = parts.next().unwrap_or("");
                let (artist, rest2) = match rest.split_once(" / ") {
                    Some((a, b)) => (a.trim().to_string(), b.trim().to_string()),
                    None => (String::new(), rest.trim().to_string()),
                };
                let (album, year) = match rest2.rsplit_once(' ') {
                    Some((a, y)) if !y.trim().is_empty() => {
                        (a.to_string(), Some(y.trim().to_string()))
                    }
                    _ => (rest2.clone(), None),
                };
                releases.push(Release {
                    id,
                    artist,
                    album,
                    year,
                    genre: None,
                    tracks: Vec::new(),
                    source: server.clone(),
                });
            }
        }
        other => {
            return Err(MetadataError::Parse(format!(
                "unexpected freedb status '{other}'"
            )));
        }
    }
    if releases.is_empty() {
        return Err(MetadataError::NoMatch);
    }
    Ok(MetadataResult { releases })
}

/// JSON cache for metadata results, keyed by server + disc id.
#[derive(Clone, Debug)]
pub struct Cache {
    dir: PathBuf,
}

impl Cache {
    /// A cache under the XDG cache dir (`$XDG_CACHE_HOME/jack`, default
    /// `~/.cache/jack`).
    pub fn xdg() -> Self {
        let base = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .map(|h| PathBuf::from(h).join(".cache"))
            })
            .unwrap_or_else(|| PathBuf::from(".cache"));
        Cache {
            dir: base.join("jack"),
        }
    }

    /// A cache under an explicit directory (for tests).
    pub fn with_dir(dir: PathBuf) -> Self {
        Cache { dir }
    }

    fn path(&self, server: &MetadataServer, disc_id: &str) -> PathBuf {
        let server = format!("{server:?}").to_lowercase();
        self.dir.join(format!("{server}-{disc_id}.json"))
    }

    /// Look up a cached result.
    pub fn get(&self, server: &MetadataServer, disc_id: &str) -> Option<MetadataResult> {
        let text = std::fs::read_to_string(self.path(server, disc_id)).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// Store a result (best-effort; failures are warned, not fatal).
    pub fn put(&self, server: &MetadataServer, disc_id: &str, result: &MetadataResult) {
        if let Err(e) = std::fs::create_dir_all(&self.dir) {
            eprintln!(" *warning* metadata cache dir: {e}");
            return;
        }
        let path = self.path(server, disc_id);
        match serde_json::to_string_pretty(result) {
            Ok(text) => {
                if let Err(e) = std::fs::write(&path, text) {
                    eprintln!(" *warning* metadata cache write: {e}");
                }
            }
            Err(e) => eprintln!(" *warning* metadata cache serialize: {e}"),
        }
    }
}

const USER_AGENT: &str = "jack-rs/0.1 (https://github.com/jack-cli-cd-ripper/jack)";

/// GET a URL, returning the body text; error on a non-success status.
async fn http_get(url: &str) -> Result<String, MetadataError> {
    let client = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .build()
        .map_err(|e| MetadataError::Http(e.to_string()))?;
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| MetadataError::Http(e.to_string()))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| MetadataError::Http(e.to_string()))?;
    if !status.is_success() {
        return Err(MetadataError::Http(format!("HTTP {status}: {text}")));
    }
    Ok(text)
}

/// Query MusicBrainz by disc id.
pub async fn fetch_musicbrainz(disc_id: &str) -> Result<MetadataResult, MetadataError> {
    let url = format!(
        "https://musicbrainz.org/ws/2/discid/{disc_id}?fmt=json&inc=recordings+artist-credits"
    );
    let text = http_get(&url).await?;
    parse_musicbrainz(&text)
}

/// Query freedb/gnudb (cddb.cgi) by disc id + per-track sector offsets and
/// the lead-out position in seconds.
pub async fn fetch_freedb(
    server: MetadataServer,
    disc_id: &str,
    offsets: &[u32],
    total_seconds: u32,
) -> Result<MetadataResult, MetadataError> {
    let mut qs = format!("cmd=cddb query {disc_id} {}", offsets.len());
    for off in offsets {
        qs.push_str(&format!(" {off}"));
    }
    qs.push_str(&format!(" {total_seconds}"));
    let url = format!(
        "https://gnudb.gnudb.org/~cddb/cddb.cgi?{qs}&hello=jack-rs localhost jack-rs/0.1&proto=6"
    );
    let text = http_get(&url).await?;
    parse_freedb(&text, disc_id, server)
}

/// Query metadata for a disc, using the cache when available.
///
/// MusicBrainz needs only the disc id; freedb/gnudb also need the per-track
/// sector offsets (audio start + [`MSF_OFFSET`](crate::discid::MSF_OFFSET))
/// and the lead-out position in seconds, derived from the TOC.
pub async fn query(
    server: MetadataServer,
    disc_ids: &DiscIds,
    toc: &Toc,
    cache: &Cache,
) -> Result<MetadataResult, MetadataError> {
    let key = match server {
        MetadataServer::Musicbrainz => disc_ids.musicbrainz.clone(),
        MetadataServer::Gnudb | MetadataServer::Freedb => disc_ids.freedb.clone(),
    };
    if let Some(result) = cache.get(&server, &key) {
        return Ok(result);
    }
    let result = match server {
        MetadataServer::Musicbrainz => fetch_musicbrainz(&disc_ids.musicbrainz).await,
        MetadataServer::Gnudb | MetadataServer::Freedb => {
            let audio: Vec<_> = toc.entries.iter().filter(|e| e.is_ripped()).collect();
            let offsets: Vec<u32> = audio
                .iter()
                .map(|e| (e.start + u64::from(crate::discid::MSF_OFFSET)) as u32)
                .collect();
            let total = audio
                .last()
                .map(|e| {
                    (e.start + e.length + u64::from(crate::discid::MSF_OFFSET))
                        / u64::from(crate::cdtime::CDDA_BLOCKS_PER_SECOND)
                })
                .unwrap_or(0) as u32;
            fetch_freedb(server.clone(), &disc_ids.freedb, &offsets, total).await
        }
    }?;
    cache.put(&server, &key, &result);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_musicbrainz_fixture() {
        let json = r#"{
            "releases": [{
                "title": "Album X",
                "date": "2001",
                "id": "rel-1",
                "artist-credit": [{"name": "Artist Y", "joinphrase": ""}],
                "media": [{"tracks": [
                    {"position": 1, "recording": {"title": "Song A", "length": 1000}},
                    {"position": 2, "recording": {"title": "Song B", "length": 2000}}
                ]}]
            }]
        }"#;
        let result = parse_musicbrainz(json).unwrap();
        assert_eq!(result.releases.len(), 1);
        let r = &result.releases[0];
        assert_eq!(r.album, "Album X");
        assert_eq!(r.artist, "Artist Y");
        assert_eq!(r.year.as_deref(), Some("2001"));
        assert_eq!(r.id, "rel-1");
        assert_eq!(r.tracks.len(), 2);
        assert_eq!(r.tracks[0].number, 1);
        assert_eq!(r.tracks[0].title, "Song A");
        assert_eq!(r.source, MetadataServer::Musicbrainz);
    }

    #[test]
    fn parse_musicbrainz_no_match() {
        assert!(matches!(
            parse_musicbrainz(r#"{"releases": []}"#),
            Err(MetadataError::NoMatch)
        ));
        assert!(matches!(
            parse_musicbrainz("not json"),
            Err(MetadataError::Parse(_))
        ));
    }

    #[test]
    fn parse_freedb_exact() {
        let text = "200 Album found Rock/800A1B23\n\
                    DTITLE=Artist Y / Album X\n\
                    DYEAR=2001\n\
                    DGENRE=Electronic\n\
                    TTITLE0=Song A\n\
                    TTITLE1=Song B\n";
        let result = parse_freedb(text, "800a1b23", MetadataServer::Freedb).unwrap();
        assert_eq!(result.releases.len(), 1);
        let r = &result.releases[0];
        assert_eq!(r.id, "800a1b23");
        assert_eq!(r.artist, "Artist Y");
        assert_eq!(r.album, "Album X");
        assert_eq!(r.year.as_deref(), Some("2001"));
        assert_eq!(r.genre.as_deref(), Some("Electronic"));
        assert_eq!(r.tracks.len(), 2);
        assert_eq!(r.tracks[0].number, 1); // TTITLE0 -> track 1
        assert_eq!(r.tracks[1].title, "Song B");
    }

    #[test]
    fn parse_freedb_match_list() {
        let text = "210 2 matches found\n\
                    Rock 800A1B23 Artist Y / Album X 2001\n\
                    Pop 800C4D5E Artist Z / Album Z 2002\n\
                    .\n";
        let result = parse_freedb(text, "x", MetadataServer::Gnudb).unwrap();
        assert_eq!(result.releases.len(), 2);
        assert_eq!(result.releases[0].id, "800A1B23");
        assert_eq!(result.releases[0].artist, "Artist Y");
        assert_eq!(result.releases[0].album, "Album X");
        assert_eq!(result.releases[0].year.as_deref(), Some("2001"));
        assert_eq!(result.releases[1].album, "Album Z");
        assert_eq!(result.releases[1].source, MetadataServer::Gnudb);
    }

    #[test]
    fn cache_roundtrip() {
        let dir = std::env::temp_dir().join("jackrs-meta-cache");
        let _ = std::fs::remove_dir_all(&dir);
        let cache = Cache::with_dir(dir.clone());
        let result = MetadataResult {
            releases: vec![Release {
                id: "rel-1".into(),
                artist: "A".into(),
                album: "B".into(),
                year: Some("2001".into()),
                genre: None,
                tracks: vec![],
                source: MetadataServer::Musicbrainz,
            }],
        };
        assert!(cache.get(&MetadataServer::Musicbrainz, "rel-1").is_none());
        cache.put(&MetadataServer::Musicbrainz, "rel-1", &result);
        let loaded = cache.get(&MetadataServer::Musicbrainz, "rel-1").unwrap();
        assert_eq!(loaded, result);
        let _ = std::fs::remove_dir_all(&dir);
    }
}