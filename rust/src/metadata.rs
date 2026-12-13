//! Metadata clients (MusicBrainz, freedb/gnudb) with a JSON cache.
//!
//! Replaces the original's `exec()`/`eval()`-driven form files with typed
//! records: a query returns candidate [`Release`]s (artist, album, year,
//! genre, track titles). The parsers are pure (unit-tested with fixtures);
//! the HTTP clients are thin wrappers. Results are cached under the XDG
//! cache dir keyed by server + disc id.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::config::MetadataServer;
use crate::discid::DiscIds;
use crate::toc::Toc;

/// A track within a release.
///
/// Beyond number/title (naming), the MB ids and isrcs feed the original's
/// per-track tag set (see `tagging`). New fields are `#[serde(default)]` so a
/// cached result written before they existed still deserializes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackInfo {
    pub number: u32,
    pub title: String,
    #[serde(default)]
    pub recording_id: Option<String>,
    #[serde(default)]
    pub track_id: Option<String>,
    #[serde(default)]
    pub artist_ids: Vec<String>,
    #[serde(default)]
    pub isrcs: Vec<String>,
}

/// A release (album) matched to a disc.
///
/// The core fields (artist/album/year/genre/tracks) feed naming; the rest feed
/// the richer Vorbis tag set the original writes (see `tagging`). New fields
/// are `#[serde(default)]` so a cached result written before they existed still
/// deserializes.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    pub id: String,
    pub artist: String,
    pub album: String,
    /// Release date as MusicBrainz gives it (full date or year); drives the
    /// `DATE` tag and the naming `%y`.
    pub year: Option<String>,
    pub genre: Option<String>,
    pub tracks: Vec<TrackInfo>,
    pub source: MetadataServer,
    // -- richer tagging fields (the original's extended tag set) --
    /// `ARTISTSORT` — artist sort name.
    #[serde(default)]
    pub artist_sort: String,
    /// `ARTISTS` — one value per artist-credit entry.
    #[serde(default)]
    pub artists: Vec<String>,
    /// `ALBUMARTIST` — release-level artist phrase.
    #[serde(default)]
    pub album_artist: String,
    /// `ALBUMARTISTSORT` — release-level artist sort phrase.
    #[serde(default)]
    pub album_artist_sort: String,
    /// `ORIGINALDATE` — release-group first-release-date.
    #[serde(default)]
    pub original_date: Option<String>,
    /// `ORIGINALYEAR` — the first four characters of `original_date`.
    #[serde(default)]
    pub original_year: Option<String>,
    /// `LABEL` — label names (multi).
    #[serde(default)]
    pub label: Vec<String>,
    /// `CATALOGNUMBER` — catalog numbers (multi).
    #[serde(default)]
    pub catalog_number: Vec<String>,
    /// `BARCODE` — release barcode.
    #[serde(default)]
    pub barcode: Option<String>,
    /// `RELEASESTATUS` — release status, lowercased.
    #[serde(default)]
    pub release_status: Option<String>,
    /// `RELEASETYPE` — release-group primary + secondary types, lowercased
    /// (multi-value: one `RELEASETYPE` comment per type).
    #[serde(default)]
    pub release_types: Vec<String>,
    /// `MEDIA` — medium format (e.g. CD).
    #[serde(default)]
    pub media: Option<String>,
    /// `DISCNUMBER` — medium position.
    #[serde(default)]
    pub disc_number: Option<u32>,
    /// `DISCTOTAL` — number of mediums (discs).
    #[serde(default)]
    pub disc_total: Option<u32>,
    /// `ASIN` — release Amazon Standard Identification Number.
    #[serde(default)]
    pub asin: Option<String>,
    /// `RELEASECOUNTRY` — release country code (e.g. DE).
    #[serde(default)]
    pub release_country: Option<String>,
    /// `SCRIPT` — text-representation script (e.g. Latn).
    #[serde(default)]
    pub script: Option<String>,
    /// `LANGUAGE` — text-representation language (e.g. eng).
    #[serde(default)]
    pub language: Option<String>,
    /// `MUSICBRAINZ_RELEASEGROUPID` — release-group id.
    #[serde(default)]
    pub release_group_id: Option<String>,
    /// `MUSICBRAINZ_ALBUMARTISTID` — one value per release-level
    /// artist-credit entry (multi-value).
    #[serde(default)]
    pub album_artist_ids: Vec<String>,
    /// Discogs release ids from the MB relations (`type: discogs`) — the
    /// album-art fetcher uses them to select the exact Discogs release, as
    /// the original does.
    #[serde(default)]
    pub discogs_release_ids: Vec<String>,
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

/// artist-credit-phrase: each credit's name (or its `artist.name` fallback)
/// followed by its joinphrase — the original's `artist_credit_name`.
fn artist_credit_phrase(credits: &[serde_json::Value]) -> String {
    let mut out = String::new();
    for c in credits {
        let name = c
            .get("name")
            .and_then(|n| n.as_str())
            .or_else(|| {
                c.get("artist")
                    .and_then(|a| a.get("name"))
                    .and_then(|n| n.as_str())
            })
            .unwrap_or("");
        out.push_str(name);
        out.push_str(c.get("joinphrase").and_then(|j| j.as_str()).unwrap_or(""));
    }
    out
}

/// artist-credit-phrase-sort: each credit's artist sort-name (or name fallback)
/// followed by its joinphrase.
fn artist_credit_phrase_sort(credits: &[serde_json::Value]) -> String {
    let mut out = String::new();
    for c in credits {
        let sort = c
            .get("artist")
            .and_then(|a| a.get("sort-name"))
            .and_then(|n| n.as_str())
            .or_else(|| c.get("name").and_then(|n| n.as_str()))
            .or_else(|| {
                c.get("artist")
                    .and_then(|a| a.get("name"))
                    .and_then(|n| n.as_str())
            })
            .unwrap_or("");
        out.push_str(sort);
        out.push_str(c.get("joinphrase").and_then(|j| j.as_str()).unwrap_or(""));
    }
    out
}

/// One `ARTISTS` value per artist-credit entry: the credit name (or
/// `artist.name` fallback).
fn artist_credit_names(credits: &[serde_json::Value]) -> Vec<String> {
    let mut out = Vec::new();
    for c in credits {
        if let Some(name) = c.get("name").and_then(|n| n.as_str()).or_else(|| {
            c.get("artist")
                .and_then(|a| a.get("name"))
                .and_then(|n| n.as_str())
        }) {
            if !name.is_empty() {
                out.push(name.to_string());
            }
        }
    }
    out
}

/// One artist id per artist-credit entry (non-empty only) — feeds the
/// original's multi-value `MUSICBRAINZ_ARTISTID` / `MUSICBRAINZ_ALBUMARTISTID`.
fn credit_ids(credits: &[serde_json::Value]) -> Vec<String> {
    let mut out = Vec::new();
    for c in credits {
        if let Some(id) = c
            .get("artist")
            .and_then(|a| a.get("id"))
            .and_then(|s| s.as_str())
            .filter(|s| !s.is_empty())
        {
            out.push(id.to_string());
        }
    }
    out
}

/// The Discogs release ids from a release's MB relations (`type:
/// discogs`): the last path segment of each relation's URL resource (e.g.
/// `https://www.discogs.com/release/23699` → `23699`). The album-art fetcher
/// uses them to select the exact Discogs release, as the original does.
fn discogs_ids_from_relations(release: &serde_json::Value) -> Vec<String> {
    release
        .get("relations")
        .and_then(|r| r.as_array())
        .map(|rels| {
            rels.iter()
                .filter(|r| r.get("type").and_then(|t| t.as_str()) == Some("discogs"))
                .filter_map(|r| {
                    r.get("url")
                        .and_then(|u| u.get("resource"))
                        .and_then(|s| s.as_str())
                        .and_then(|res| res.split('/').rev().find(|s| !s.is_empty()))
                        .map(|s| s.to_string())
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The highest-count genre(s): the name(s) whose `count` equals the maximum,
/// standardized via [`crate::genre::standardize_genre`] and deduplicated, joined
/// with ", ". Mirrors the original's `_genres_` computation (it picks the genres
/// whose count equals the max across recording/release/release-group).
fn top_genre(genres: &[(String, u32)]) -> Option<String> {
    let max_count = genres.iter().map(|(_, c)| *c).max()?;
    if max_count == 0 {
        return None;
    }
    let mut picked: Vec<String> = Vec::new();
    for (name, count) in genres {
        if *count == max_count {
            let std = crate::genre::standardize_genre(name);
            if !std.is_empty() && !picked.contains(&std) {
                picked.push(std);
            }
        }
    }
    if picked.is_empty() {
        None
    } else {
        Some(picked.join(", "))
    }
}

/// Parse a MusicBrainz web-service-2 disc-id response
/// (`?fmt=json&inc=artists+artist-credits+recordings+release-groups+labels+genres`).
///
/// Extracts the core naming fields (artist/album/year/tracks) plus the original's
/// richer tag set: album artist + sorts, original date/year, label/catalog,
/// barcode, release status/type, media, disc number/total, and the top-count
/// genre (standardized via [`crate::genre`]).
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
            let credits = r
                .get("artist-credit")
                .and_then(|ac| ac.as_array())
                .map(|c| c.as_slice())
                .unwrap_or_default();
            let artist = artist_credit_phrase(credits);
            let artist_sort = artist_credit_phrase_sort(credits);
            let artists = artist_credit_names(credits);

            let mut tracks = Vec::new();
            let mut genre_counts: Vec<(String, u32)> = Vec::new();
            let mut media_format = None;
            let mut disc_number = None;
            let mut disc_total = 0usize;
            if let Some(media) = r.get("media").and_then(|m| m.as_array()) {
                disc_total = media.len();
                if let Some(first) = media.first() {
                    media_format = first
                        .get("format")
                        .and_then(|f| f.as_str())
                        .map(|s| s.to_string());
                    disc_number = first
                        .get("position")
                        .and_then(|p| p.as_u64())
                        .map(|p| p as u32);
                }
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
                            // the recording's genres feed the top-count pick
                            if let Some(gs) = t
                                .get("recording")
                                .and_then(|rec| rec.get("genres"))
                                .and_then(|g| g.as_array())
                            {
                                for g in gs {
                                    if let (Some(name), Some(count)) = (
                                        g.get("name").and_then(|n| n.as_str()),
                                        g.get("count").and_then(|c| c.as_u64()),
                                    ) {
                                        genre_counts.push((name.to_string(), count as u32));
                                    }
                                }
                            }
                            let recording = t.get("recording").unwrap_or(&serde_json::Value::Null);
                            let recording_id = recording
                                .get("id")
                                .and_then(|s| s.as_str())
                                .filter(|s| !s.is_empty())
                                .map(|s| s.to_string());
                            let track_id = t
                                .get("id")
                                .and_then(|s| s.as_str())
                                .filter(|s| !s.is_empty())
                                .map(|s| s.to_string());
                            // per-track artist ids: the track's own
                            // artist-credit, falling back to the recording's
                            // (the original's mbpaths order)
                            let credit_source = t
                                .get("artist-credit")
                                .and_then(|ac| ac.as_array())
                                .or_else(|| {
                                    recording.get("artist-credit").and_then(|ac| ac.as_array())
                                })
                                .map(|c| c.as_slice())
                                .unwrap_or_default();
                            let artist_ids = credit_ids(credit_source);
                            let isrcs = recording
                                .get("isrcs")
                                .and_then(|i| i.as_array())
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(|s| s.as_str())
                                        .filter(|s| !s.is_empty())
                                        .map(|s| s.to_string())
                                        .collect()
                                })
                                .unwrap_or_default();
                            tracks.push(TrackInfo {
                                number,
                                title,
                                recording_id,
                                track_id,
                                artist_ids,
                                isrcs,
                            });
                        }
                    }
                }
            }
            // release + release-group genres also feed the top-count pick
            for genres in [
                r.get("genres"),
                r.get("release-group").and_then(|rg| rg.get("genres")),
            ] {
                if let Some(gs) = genres.and_then(|g| g.as_array()) {
                    for g in gs {
                        if let (Some(name), Some(count)) = (
                            g.get("name").and_then(|n| n.as_str()),
                            g.get("count").and_then(|c| c.as_u64()),
                        ) {
                            genre_counts.push((name.to_string(), count as u32));
                        }
                    }
                }
            }
            let genre = top_genre(&genre_counts);

            let rg = r.get("release-group");
            let original_date = rg
                .and_then(|rg| rg.get("first-release-date"))
                .and_then(|d| d.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            let original_year = original_date.as_ref().and_then(|d| {
                let y: String = d.chars().take(4).collect();
                if y.chars().all(|c| c.is_ascii_digit()) && y.len() == 4 {
                    Some(y)
                } else {
                    None
                }
            });
            // RELEASETYPE: primary type + each secondary type, lowercased
            // (one value per type — the original writes them multi-value)
            let mut release_types: Vec<String> = Vec::new();
            if let Some(primary) = rg
                .and_then(|rg| rg.get("primary-type"))
                .and_then(|t| t.as_str())
                .filter(|s| !s.is_empty())
            {
                release_types.push(primary.to_lowercase());
            }
            if let Some(secondaries) = rg
                .and_then(|rg| rg.get("secondary-types"))
                .and_then(|s| s.as_array())
            {
                for s in secondaries {
                    if let Some(t) = s.as_str().filter(|t| !t.is_empty()) {
                        let lower = t.to_lowercase();
                        if !release_types.contains(&lower) {
                            release_types.push(lower);
                        }
                    }
                }
            }

            let mut label = Vec::new();
            let mut catalog_number = Vec::new();
            if let Some(lis) = r.get("label-info").and_then(|l| l.as_array()) {
                for li in lis {
                    if let Some(name) = li
                        .get("label")
                        .and_then(|l| l.get("name"))
                        .and_then(|n| n.as_str())
                    {
                        if !name.is_empty() && !label.contains(&name.to_string()) {
                            label.push(name.to_string());
                        }
                    }
                    if let Some(cat) = li.get("catalog-number").and_then(|c| c.as_str()) {
                        if !cat.is_empty() && !catalog_number.contains(&cat.to_string()) {
                            catalog_number.push(cat.to_string());
                        }
                    }
                }
            }

            releases.push(Release {
                id,
                artist: artist.clone(),
                album,
                year,
                genre,
                tracks,
                source: MetadataServer::Musicbrainz,
                artist_sort: artist_sort.clone(),
                artists,
                album_artist: artist,
                album_artist_sort: artist_sort,
                original_date,
                original_year,
                label,
                catalog_number,
                barcode: r
                    .get("barcode")
                    .and_then(|b| b.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string()),
                release_status: r
                    .get("status")
                    .and_then(|s| s.as_str())
                    .map(|s| s.to_lowercase()),
                release_types,
                media: media_format,
                disc_number,
                disc_total: if disc_total > 0 {
                    Some(disc_total as u32)
                } else {
                    None
                },
                asin: r
                    .get("asin")
                    .and_then(|s| s.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string()),
                release_country: r
                    .get("country")
                    .and_then(|s| s.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string()),
                script: r
                    .get("text-representation")
                    .and_then(|tr| tr.get("script"))
                    .and_then(|s| s.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string()),
                language: r
                    .get("text-representation")
                    .and_then(|tr| tr.get("language"))
                    .and_then(|s| s.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string()),
                release_group_id: rg
                    .and_then(|rg| rg.get("id"))
                    .and_then(|s| s.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string()),
                album_artist_ids: credit_ids(credits),
                discogs_release_ids: discogs_ids_from_relations(r),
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
                                ..Default::default()
                            });
                        }
                    }
                }
            }
            releases.push(Release {
                id: disc_id.to_string(),
                artist: artist.clone(),
                album,
                year,
                genre,
                tracks,
                source: server,
                // freedb carries no sort names, labels, or release metadata;
                // the album artist is the same as the artist
                artist_sort: String::new(),
                artists: Vec::new(),
                album_artist: artist,
                album_artist_sort: String::new(),
                original_date: None,
                original_year: None,
                label: Vec::new(),
                catalog_number: Vec::new(),
                barcode: None,
                release_status: None,
                release_types: Vec::new(),
                media: None,
                disc_number: None,
                disc_total: None,
                asin: None,
                release_country: None,
                script: None,
                language: None,
                release_group_id: None,
                album_artist_ids: Vec::new(),
                discogs_release_ids: Vec::new(),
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
                    artist: artist.clone(),
                    album,
                    year,
                    genre: None,
                    tracks: Vec::new(),
                    source: server.clone(),
                    artist_sort: String::new(),
                    artists: Vec::new(),
                    album_artist: artist,
                    album_artist_sort: String::new(),
                    original_date: None,
                    original_year: None,
                    label: Vec::new(),
                    catalog_number: Vec::new(),
                    barcode: None,
                    release_status: None,
                    release_types: Vec::new(),
                    media: None,
                    disc_number: None,
                    disc_total: None,
                    asin: None,
                    release_country: None,
                    script: None,
                    language: None,
                    release_group_id: None,
                    album_artist_ids: Vec::new(),
                    discogs_release_ids: Vec::new(),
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
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
            .unwrap_or_else(|| PathBuf::from(".cache"));
        Cache {
            dir: base.join("jack"),
        }
    }

    /// A cache under an explicit directory (for tests).
    pub fn with_dir(dir: PathBuf) -> Self {
        Cache { dir }
    }

    /// The cache directory (for reporting where metadata is cached).
    pub fn dir(&self) -> &Path {
        &self.dir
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

/// Write the metadata form file (`jack.musicbrainz` / `jack.freedb`) into
/// `dir`, mirroring the original: an existing file is rotated to `.bak`, and
/// the new one holds the query id, query date, program version, chosen
/// release index, and the parsed result. The XDG cache remains the source of
/// truth for resuming; the form file is the alongside-the-tracks artifact.
pub fn write_form_file(
    dir: &Path,
    file_stem: &str,
    disc_id: &str,
    result: &MetadataResult,
) -> std::io::Result<PathBuf> {
    let path = dir.join(file_stem);
    if path.exists() {
        // rotate the existing form file to .bak before overwriting it; a failed
        // rotation is surfaced rather than silently losing the old content
        std::fs::rename(&path, dir.join(format!("{file_stem}.bak")))?;
    }
    let query = serde_json::json!({
        "query_id": disc_id,
        "query_date": iso_timestamp(),
        "prog_version": concat!("jack-rs ", env!("CARGO_PKG_VERSION")),
        "chosen_release": 0,
        "result": result,
    });
    let mut text = serde_json::to_string_pretty(&query)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    text.push('\n');
    std::fs::create_dir_all(dir)?;
    std::fs::write(&path, text)?;
    Ok(path)
}

/// An ISO-8601 UTC timestamp (`YYYY-MM-DDTHH:MM:SS`) for the form file's
/// `query_date` (the original uses naive local time; UTC keeps it
/// unambiguous).
fn iso_timestamp() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = secs / 86400;
    let tod = secs % 86400;
    // civil calendar from days since the epoch (Howard Hinnant's algorithm)
    let z = days + 719468;
    let era = z / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}",
        tod / 3600,
        (tod % 3600) / 60,
        tod % 60
    )
}

/// GET a URL, returning the body text; error on a non-success status.
/// SSRF-safe (destination validated) and bounded (size cap on the streamed
/// bytes) via the shared [`crate::netfetch`] policy.
async fn http_get(url: &str) -> Result<String, MetadataError> {
    crate::netfetch::validate_url(url).map_err(MetadataError::Http)?;
    let client =
        crate::netfetch::client(USER_AGENT).map_err(|e| MetadataError::Http(e.to_string()))?;
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| MetadataError::Http(e.to_string()))?;
    let status = resp.status();
    let bytes = crate::netfetch::read_bounded(resp, crate::netfetch::MAX_TEXT)
        .await
        .map_err(MetadataError::Http)?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    if !status.is_success() {
        return Err(MetadataError::Http(format!("HTTP {status}: {text}")));
    }
    Ok(text)
}

/// Query MusicBrainz by disc id.
///
/// Requests the same `inc` units as the original implementation, so the
/// response carries every field the original's tag map reads (artist credits +
/// sorts, recordings + their genres/isrcs, release groups for original
/// date/type, labels for label/catalog number, genres, and the relations the
/// extended tag set may use).
pub async fn fetch_musicbrainz(disc_id: &str) -> Result<MetadataResult, MetadataError> {
    let url = format!(
        "https://musicbrainz.org/ws/2/discid/{disc_id}?fmt=json\
         &inc=artists+artist-credits+artist-rels+recordings+release-groups+release-rels+recording-rels+release-group-rels+isrcs+labels+label-rels+genres+url-rels+work-rels"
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
///
/// `force_fresh` bypasses the cache read (always querying the server); the
/// result is stored in the cache either way, so a fresh query also warms the
/// cache for subsequent runs.
pub async fn query(
    server: MetadataServer,
    disc_ids: &DiscIds,
    toc: &Toc,
    cache: &Cache,
    force_fresh: bool,
) -> Result<MetadataResult, MetadataError> {
    let key = match server {
        MetadataServer::Musicbrainz => disc_ids.musicbrainz.clone(),
        MetadataServer::Gnudb | MetadataServer::Freedb => disc_ids.freedb.clone(),
    };
    if !force_fresh && let Some(result) = cache.get(&server, &key) {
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
        let dir = crate::fsafety::test_temp_dir("meta-cache");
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
                ..Default::default()
            }],
        };
        assert!(cache.get(&MetadataServer::Musicbrainz, "rel-1").is_none());
        cache.put(&MetadataServer::Musicbrainz, "rel-1", &result);
        let loaded = cache.get(&MetadataServer::Musicbrainz, "rel-1").unwrap();
        assert_eq!(loaded, result);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_form_file_rotates_and_shapes() {
        let dir = crate::fsafety::test_temp_dir("formfile");
        let result = MetadataResult {
            releases: vec![Release {
                id: "rel-1".into(),
                artist: "A".into(),
                album: "B".into(),
                ..Default::default()
            }],
        };
        // first write: no rotation
        let path = write_form_file(&dir, "jack.musicbrainz", "disc-1", &result).unwrap();
        assert_eq!(path, dir.join("jack.musicbrainz"));
        assert!(!dir.join("jack.musicbrainz.bak").exists());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.ends_with('\n'));
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["query_id"], "disc-1");
        assert_eq!(v["chosen_release"], 0);
        assert!(v["prog_version"].as_str().unwrap().starts_with("jack-rs "));
        assert!(v["query_date"].as_str().unwrap().contains('T'));
        assert_eq!(v["result"]["releases"][0]["album"], "B");
        // second write: the old file rotates to .bak
        write_form_file(&dir, "jack.musicbrainz", "disc-1", &result).unwrap();
        assert!(dir.join("jack.musicbrainz.bak").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn iso_timestamp_shape() {
        let ts = iso_timestamp();
        // YYYY-MM-DDTHH:MM:SS (UTC)
        assert_eq!(ts.len(), 19, "{ts}");
        let mut parts = ts.split('T');
        let date = parts.next().unwrap();
        let time = parts.next().unwrap();
        assert_eq!(date.len(), 10);
        assert_eq!(time.len(), 8);
        // sanity: the year is recent
        assert!(date.starts_with("20"), "{ts}");
    }

    #[test]
    fn parses_discogs_relations() {
        // the album-art fetcher selects the Discogs release from the MB
        // relations (type "discogs"), as the original does
        let json = r#"{
            "releases": [{
                "title": "X",
                "id": "rel-1",
                "relations": [
                    {"type": "amazon asin", "url": {"resource": "https://www.amazon.de/x"}},
                    {"type": "discogs", "url": {"resource": "https://www.discogs.com/release/23699"}},
                    {"type": "discogs", "url": {"resource": "https://www.discogs.com/release/123/"}},
                    {"type": "other"}
                ]
            }]
        }"#;
        let result = parse_musicbrainz(json).unwrap();
        assert_eq!(
            result.releases[0].discogs_release_ids,
            vec!["23699".to_string(), "123".to_string()]
        );
    }
}
