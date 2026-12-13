//! Album art: fetch cover art from providers and embed it into encoded files.
//!
//! Every provider with art contributes its files (the original processes its
//! provider list in order without an early exit): the Cover Art Archive (by
//! MusicBrainz release id, front at the original's `original` + `large`
//! sizes), iTunes (by artist + album, 600x600), then Discogs (by artist +
//! album, requiring an access token). Files are saved under the original's
//! filenames (`jack.caa.front.<size>.jpg`, `jack.itunes.<artist> - <album>.jpg`,
//! `jack.discogs.<image-id>.jpg`) when `artifacts_with_tracks` is on, and
//! always cached under `$XDG_CACHE_HOME/jack/art` so restarts do not
//! re-download. Fetching and embedding are gated separately
//! (`fetch_albumart`, `embed_albumart`), mirroring the original's separation.
//! Only JPEG/PNG are accepted (as in the original). The fetchers are
//! best-effort: a provider that fails or has no art simply contributes
//! nothing.

use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::config::MetadataServer;
use crate::metadata::Release;

/// Fetched cover art: image bytes plus its MIME type (`image/jpeg` /
/// `image/png`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlbumArt {
    pub data: Vec<u8>,
    pub mime: String,
}

impl AlbumArt {
    /// Build cover art from image bytes, detecting the MIME type from the
    /// magic bytes. Returns `None` for anything that is not JPEG or PNG.
    pub fn from_data(data: Vec<u8>) -> Option<Self> {
        let mime = if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
            "image/jpeg"
        } else if data.starts_with(&[0x89, 0x50, 0x4E, 0x47]) {
            "image/png"
        } else {
            return None;
        };
        Some(AlbumArt {
            data,
            mime: mime.to_string(),
        })
    }
}

/// Parse a Cover Art Archive release response, returning the front-cover
/// image URL. Prefers a `Front`-typed image and its full-size `image` URL,
/// falling back to the first image's `large` thumbnail. `None` when the
/// response has no images.
pub fn parse_caa_image_url(json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let images = v.get("images")?.as_array()?;
    let front = caa_front(images)?;
    front
        .get("image")
        .and_then(|i| i.as_str())
        .or_else(|| {
            front
                .get("thumbnails")
                .and_then(|t| t.get("large"))
                .and_then(|i| i.as_str())
        })
        .map(|s| s.to_string())
}

/// The front-cover image entry: the first `Front`-typed image, or the first
/// image when none is typed.
fn caa_front<'a>(images: &'a [serde_json::Value]) -> Option<&'a serde_json::Value> {
    images
        .iter()
        .find(|img| {
            img.get("types")
                .and_then(|t| t.as_array())
                .map(|t| t.iter().any(|ty| ty.as_str() == Some("Front")))
                .unwrap_or(false)
        })
        .or_else(|| images.first())
}

/// The front-cover image's download URLs by size, in the original's default
/// size order: `original` (the full-size `image` URL) and `large` (the
/// thumbnail). Only sizes the response actually offers are returned.
pub fn parse_caa_front_images(json: &str) -> Vec<(String, String)> {
    let v: serde_json::Value = match serde_json::from_str(json) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let images = match v.get("images").and_then(|i| i.as_array()) {
        Some(a) => a,
        None => return Vec::new(),
    };
    let front = match caa_front(images) {
        Some(f) => f,
        None => return Vec::new(),
    };
    let mut out = Vec::new();
    if let Some(u) = front.get("image").and_then(|i| i.as_str()) {
        out.push(("original".to_string(), u.to_string()));
    }
    if let Some(u) = front
        .get("thumbnails")
        .and_then(|t| t.get("large"))
        .and_then(|i| i.as_str())
    {
        out.push(("large".to_string(), u.to_string()));
    }
    out
}

/// Parse an iTunes search response, returning the first result's artwork URL
/// (the 100x100 thumbnail; upscale it with [`upscale_itunes_url`]).
pub fn parse_itunes_artwork_url(json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    v.get("results")?
        .as_array()?
        .first()?
        .get("artworkUrl100")?
        .as_str()
        .map(|s| s.to_string())
}

/// Upscale an iTunes artwork URL from the 100x100 thumbnail to 600x600 (the
/// original's up-scale targets).
pub fn upscale_itunes_url(url: &str) -> String {
    url.replace("100x100bb", "600x600bb")
}

/// Parse a Discogs database-search response, returning the first result's
/// release id (to fetch full-size images from `/releases/{id}`). Discogs ids
/// are numeric, but a string id is accepted too.
pub fn parse_discogs_search_id(json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    v.get("results")?
        .as_array()?
        .first()?
        .get("id")
        .and_then(|i| {
            i.as_str()
                .map(|s| s.to_string())
                .or_else(|| i.as_u64().map(|n| n.to_string()))
        })
}

/// Parse a Discogs release response, returning the best image URL. Prefers a
/// `primary`-typed image and its full-size `uri` (falling back to `uri600`,
/// `uri300`, `thumb`, `uri150`) — the original downloads the `uri` full-size
/// image.
pub fn parse_discogs_release_image(json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let images = v.get("images")?.as_array()?;
    let primary = images
        .iter()
        .find(|img| img.get("type").and_then(|t| t.as_str()) == Some("primary"))
        .or_else(|| images.first())?;
    for key in ["uri", "uri600", "uri300", "thumb", "uri150"] {
        if let Some(url) = primary.get(key).and_then(|u| u.as_str()) {
            return Some(url.to_string());
        }
    }
    None
}

/// The image id from a signed Discogs image URL, or `None`.
///
/// The URL is imgproxy style: after the signature and the processing options,
/// the trailing path segments hold the source path, base64url encoded (e.g.
/// `s3://discogs-database-images/R-261718-1449656596-1124.jpeg`). The id is
/// that basename without its extension — also what Discogs puts in the
/// Content-Disposition of the download. Mirrors the original's
/// `discogs_image_id`; callers must cope with `None`.
pub fn discogs_image_id(url: &str) -> Option<String> {
    // the URL path: everything after "host/", without query or fragment
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let path = rest
        .split_once('/')
        .map_or("", |(_, after_host)| after_host)
        .split(['?', '#'])
        .next()
        .unwrap_or("");
    let path = strip_ext(path.trim_matches('/'));
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    for start in 0..segments.len() {
        let blob: String = segments[start..].concat();
        let decoded = match base64url_decode(&blob) {
            Some(d) => d,
            None => continue,
        };
        let s = match String::from_utf8(decoded) {
            Ok(s) => s,
            Err(_) => continue,
        };
        if s.starts_with("s3://") {
            let base = s.rsplit('/').next().unwrap_or("");
            return Some(strip_ext(base));
        }
    }
    None
}

/// Strip a trailing file extension (`.xxx`, 2-5 alphanumeric chars), as the
/// original's regex does.
fn strip_ext(s: &str) -> String {
    if let Some((stem, ext)) = s.rsplit_once('.') {
        if !ext.is_empty() && ext.len() <= 5 && ext.chars().all(|c| c.is_ascii_alphanumeric()) {
            return stem.to_string();
        }
    }
    s.to_string()
}

/// Decode base64url (no padding required), or `None` on an invalid character.
fn base64url_decode(input: &str) -> Option<Vec<u8>> {
    const CHARS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut bits = 0u32;
    let mut nbits = 0u32;
    let mut out = Vec::new();
    for b in input.bytes() {
        if b == b'=' {
            continue; // padding
        }
        let v = CHARS.iter().position(|&c| c == b)?;
        bits = (bits << 6) | v as u32;
        nbits += 6;
        if nbits >= 8 {
            nbits -= 8;
            out.push((bits >> nbits) as u8);
        }
    }
    Some(out)
}

/// A filesystem-safe, length-limited name fragment for art filenames (the
/// original runs the iTunes name through its unusable-char map + truncation;
/// the unsafe set matches the port's default naming rules).
fn safe_art_name(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| {
            if "/\\:*?\"<>|´\n\r\t".contains(c) {
                '-'
            } else {
                c
            }
        })
        .collect();
    // collapse runs of whitespace to single spaces, trim, cap the length
    while out.contains("  ") {
        out = out.replace("  ", " ");
    }
    let out = out.trim().to_string();
    let capped: String = out.chars().take(60).collect();
    if capped.trim().is_empty() {
        "albumart".to_string()
    } else {
        capped
    }
}

/// The file extension of a URL's last path segment (default `jpg`),
/// sanitized through [`crate::fsafety::safe_component`] so a remote URL
/// cannot leak separators or traversal into cache/filename paths.
fn url_ext(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or("");
    match path.rsplit_once('.') {
        Some((_, e)) if !e.is_empty() && e.len() <= 5 => crate::fsafety::safe_component(e, "jpg"),
        _ => "jpg".to_string(),
    }
}

const USER_AGENT: &str = "jack-rs/0.1 (https://github.com/jack-cli-cd-ripper/jack)";

/// GET a URL, returning the response body as text; error on non-success.
/// SSRF-safe (destination validated) and bounded via [`crate::netfetch`].
async fn http_get_text(url: &str) -> Result<String, AlbumArtError> {
    crate::netfetch::validate_url(url).map_err(AlbumArtError::Http)?;
    let client =
        crate::netfetch::client(USER_AGENT).map_err(|e| AlbumArtError::Http(e.to_string()))?;
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| AlbumArtError::Http(e.to_string()))?;
    let status = resp.status();
    let bytes = crate::netfetch::read_bounded(resp, crate::netfetch::MAX_TEXT)
        .await
        .map_err(AlbumArtError::Http)?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    if !status.is_success() {
        return Err(AlbumArtError::Http(format!("HTTP {status} for {url}")));
    }
    Ok(text)
}

/// GET a URL, returning the response body as bytes; error on non-success.
/// SSRF-safe (destination validated) and bounded (size cap on the streamed
/// bytes) via [`crate::netfetch`].
async fn http_get_bytes(url: &str) -> Result<Vec<u8>, AlbumArtError> {
    crate::netfetch::validate_url(url).map_err(AlbumArtError::Http)?;
    let client =
        crate::netfetch::client(USER_AGENT).map_err(|e| AlbumArtError::Http(e.to_string()))?;
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| AlbumArtError::Http(e.to_string()))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(AlbumArtError::Http(format!("HTTP {status} for {url}")));
    }
    crate::netfetch::read_bounded(resp, crate::netfetch::MAX_DOWNLOAD)
        .await
        .map_err(AlbumArtError::Http)
}

/// GET a URL with an `Authorization` header, keeping the credential out of the
/// URL (so it never reaches logs, referrers or proxies). SSRF-safe (destination
/// validated) and bounded via [`crate::netfetch`].
async fn http_get_text_auth(url: &str, auth: &str) -> Result<String, AlbumArtError> {
    crate::netfetch::validate_url(url).map_err(AlbumArtError::Http)?;
    let client =
        crate::netfetch::client(USER_AGENT).map_err(|e| AlbumArtError::Http(e.to_string()))?;
    let resp = client
        .get(url)
        .header("Authorization", auth)
        .send()
        .await
        .map_err(|e| AlbumArtError::Http(e.to_string()))?;
    let status = resp.status();
    let bytes = crate::netfetch::read_bounded(resp, crate::netfetch::MAX_TEXT)
        .await
        .map_err(AlbumArtError::Http)?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    if !status.is_success() {
        return Err(AlbumArtError::Http(format!("HTTP {status} for {url}")));
    }
    Ok(text)
}

/// Percent-encode a string for a URL query component (minimal: leaves
/// unreserved characters, encodes the rest).
fn urlencode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// A fetched album-art file: the image plus the filename the original saves
/// it under (`jack.caa.front.original.jpg` etc.) and the provider (its cache
/// subdirectory).
#[derive(Clone, Debug)]
pub struct FetchedArt {
    /// Provider key: `caa`, `itunes`, or `discogs`.
    pub provider: &'static str,
    /// The original-style filename (e.g. `jack.caa.front.large.jpg`).
    pub filename: String,
    /// The image.
    pub art: AlbumArt,
}

/// Persistent album-art cache under `$XDG_CACHE_HOME/jack/art` (default
/// `~/.cache/jack/art`), keyed by provider subdirectory + filename, so a
/// restart (or a re-rip of the same disc) does not re-download.
pub struct ArtCache {
    dir: PathBuf,
}

impl ArtCache {
    /// The cache under the XDG cache dir.
    pub fn xdg() -> Self {
        let base = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
            .unwrap_or_else(|| PathBuf::from(".cache"));
        Self {
            dir: base.join("jack").join("art"),
        }
    }

    /// A cache at an explicit directory (for tests).
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// Cached bytes for a provider file, if present.
    pub fn get(&self, provider: &str, filename: &str) -> Option<Vec<u8>> {
        std::fs::read(self.dir.join(provider).join(filename)).ok()
    }

    /// Store bytes in the cache. The cache is Jack's mutable internal
    /// state: updates are atomic (exclusive temp + rename), and failures
    /// are logged rather than silently ignored (a lost cache entry only
    /// degrades to a re-download; nothing user-facing is at stake).
    pub fn put(&self, provider: &str, filename: &str, data: &[u8]) {
        let dir = self.dir.join(provider);
        if let Err(e) = std::fs::create_dir_all(&dir) {
            eprintln!(" *warning* art cache dir: {e}");
            return;
        }
        let dest = dir.join(filename);
        if let Err(e) = crate::fsafety::assert_contained(&dir, &dest) {
            eprintln!(" *warning* art cache path: {e}");
            return;
        }
        let temp = crate::fsafety::temp_path(&dir, filename);
        if let Err(e) = std::fs::write(&temp, data).and_then(|()| std::fs::rename(&temp, &dest)) {
            eprintln!(" *warning* art cache write: {e}");
            let _ = crate::fsafety::remove(&temp);
        }
    }
}

/// Fetch one art file: a cache hit returns the bytes, otherwise download and
/// store in the cache. Best-effort (`None` on failure). `force_fresh` skips
/// the cache read (always downloading); the download is stored in the cache
/// either way.
async fn fetch_cached(
    cache: &ArtCache,
    provider: &str,
    filename: &str,
    url: &str,
    force_fresh: bool,
) -> Option<AlbumArt> {
    if !force_fresh {
        if let Some(data) = cache.get(provider, filename) {
            if let Some(art) = AlbumArt::from_data(data) {
                return Some(art);
            }
        }
    }
    let data = http_get_bytes(url).await.ok()?;
    let art = AlbumArt::from_data(data.clone())?;
    cache.put(provider, filename, &data);
    Some(art)
}

/// Fetch cover art for a release from every provider that has art (the
/// original processes its provider list in order without an early exit):
/// CAA (MusicBrainz releases only), then iTunes, then Discogs (needs a
/// token). The files come back in provider order — the first is the one to
/// embed (CAA preferred, matching the original's choice of the CAA front
/// original). Best-effort: `None` only when no provider has art. Downloads
/// are cached (see [`ArtCache`]) so restarts do not re-fetch.
pub async fn fetch_cover_art_files(
    release: &Release,
    discogs_token: &str,
) -> Option<Vec<FetchedArt>> {
    fetch_cover_art_files_with_cache(release, discogs_token, &ArtCache::xdg(), false).await
}

/// [`fetch_cover_art_files`] with an explicit cache (for tests). `force_fresh`
/// bypasses the cache read (always downloading from the providers); the
/// downloads are stored in the cache either way.
pub async fn fetch_cover_art_files_with_cache(
    release: &Release,
    discogs_token: &str,
    cache: &ArtCache,
    force_fresh: bool,
) -> Option<Vec<FetchedArt>> {
    let mut files = Vec::new();
    // Cover Art Archive (only for MusicBrainz releases; their `id` is a real
    // MB release id, unlike freedb/gnudb where it is the disc id).
    if release.source == MetadataServer::Musicbrainz
        && !release.id.is_empty()
        && let Some(mut f) = fetch_caa_files(cache, &release.id, force_fresh).await
    {
        files.append(&mut f);
    }
    // iTunes (search by artist + album).
    if let Some(mut f) =
        fetch_itunes_files(cache, &release.artist, &release.album, force_fresh).await
    {
        files.append(&mut f);
    }
    // Discogs (requires an access token; an empty token skips it). Relation
    // ids from the MB release select the exact Discogs release, as the
    // original does; without them the search flow finds the top match.
    if let Some(mut f) = fetch_discogs_files(
        cache,
        &release.artist,
        &release.album,
        discogs_token,
        &release.discogs_release_ids,
        force_fresh,
    )
    .await
    {
        files.append(&mut f);
    }
    if files.is_empty() { None } else { Some(files) }
}

/// Fetch cover art bypassing the art cache (a forced re-download from every
/// provider that has art); the downloads are stored in the cache. For a
/// runtime "refresh art" that should pick up current art, not a cached hit.
pub async fn fetch_cover_art_files_fresh(
    release: &Release,
    discogs_token: &str,
) -> Option<Vec<FetchedArt>> {
    fetch_cover_art_files_with_cache(release, discogs_token, &ArtCache::xdg(), true).await
}

/// Fetch a single cover art image for a release (the first/best hit: the CAA
/// front original when available). Convenience wrapper around
/// [`fetch_cover_art_files`].
pub async fn fetch_cover_art(release: &Release, discogs_token: &str) -> Option<AlbumArt> {
    fetch_cover_art_files(release, discogs_token)
        .await
        .and_then(|mut f| f.drain(..).next().map(|x| x.art))
}

/// Cover Art Archive: the front image at the original's default sizes
/// (`original` + `large`), under the original's filenames
/// (`jack.caa.front.<size>.<ext>`). Best-effort per size; `None` when the
/// release has no front image (or every download fails).
async fn fetch_caa_files(
    cache: &ArtCache,
    release_id: &str,
    force_fresh: bool,
) -> Option<Vec<FetchedArt>> {
    let url = format!("https://coverartarchive.org/release/{}/", release_id);
    let json = http_get_text(&url).await.ok()?;
    let mut files = Vec::new();
    for (size, img_url) in parse_caa_front_images(&json) {
        let filename = format!("jack.caa.front.{size}.{}", url_ext(&img_url));
        if let Some(art) = fetch_cached(cache, "caa", &filename, &img_url, force_fresh).await {
            files.push(FetchedArt {
                provider: "caa",
                filename,
                art,
            });
        }
    }
    if files.is_empty() { None } else { Some(files) }
}

/// Fetch cover art from iTunes: search by artist + album, upscale the first
/// result's thumbnail to 600x600 (the original's `standard` size), save as
/// `jack.itunes.<artist> - <album>.jpg`. Best-effort.
async fn fetch_itunes_files(
    cache: &ArtCache,
    artist: &str,
    album: &str,
    force_fresh: bool,
) -> Option<Vec<FetchedArt>> {
    let term = format!("{artist} {album}").trim().to_string();
    let url = format!(
        "https://itunes.apple.com/search?term={}&entity=album&limit=1",
        urlencode(&term)
    );
    let json = http_get_text(&url).await.ok()?;
    let img_url = parse_itunes_artwork_url(&json)?;
    let filename = format!(
        "jack.itunes.{}.{}",
        safe_art_name(&format!("{artist} - {album}")),
        url_ext(&upscale_itunes_url(&img_url))
    );
    let art = fetch_cached(
        cache,
        "itunes",
        &filename,
        &upscale_itunes_url(&img_url),
        force_fresh,
    )
    .await?;
    Some(vec![FetchedArt {
        provider: "itunes",
        filename,
        art,
    }])
}

/// The `Content-Disposition` filename for an image URL (the name the server
/// serves the file under), or `None` — the original names the Discogs file
/// after it (falling back to a hash-derived name there; the port falls back
/// to the image id).
async fn content_disposition_filename(url: &str) -> Option<String> {
    // SSRF-safe: validate the destination before the HEAD probe
    crate::netfetch::validate_url(url).ok()?;
    let client = crate::netfetch::client(USER_AGENT).ok()?;
    let resp = client.head(url).send().await.ok()?;
    let cd = resp.headers().get("content-disposition")?.to_str().ok()?;
    let name = cd
        .split_once("filename=")?
        .1
        .trim()
        .trim_matches('"')
        .to_string();
    if name.is_empty() { None } else { Some(name) }
}

/// Fetch cover art from Discogs. With relation ids (from the MB release's
/// `type: discogs` relations, as the original does), each release is fetched
/// directly; without them, the search flow finds the top release by
/// artist + album. The primary (full-size) image is saved as
/// `jack.discogs.<image-id>.<ext>` (the image id from the signed URL, falling
/// back to the release id). Requires an access token, so an empty token skips
/// it (returns `None`); any failure is best-effort (`None`).
async fn fetch_discogs_files(
    cache: &ArtCache,
    artist: &str,
    album: &str,
    token: &str,
    release_ids: &[String],
    force_fresh: bool,
) -> Option<Vec<FetchedArt>> {
    if token.is_empty() {
        return None;
    }
    // the token travels in the Authorization header (not a URL query param),
    // so it never leaks into logs, referrers or proxies
    let auth = format!("Discogs token {token}");
    // the discogs release ids to fetch: the MB relations when present,
    // otherwise a search for the top match
    let ids: Vec<String> = if release_ids.is_empty() {
        let term = format!("{artist} {album}").trim().to_string();
        let search_url = format!(
            "https://api.discogs.com/database/search?q={}&type=release",
            urlencode(&term)
        );
        let json = http_get_text_auth(&search_url, &auth).await.ok()?;
        vec![parse_discogs_search_id(&json)?]
    } else {
        release_ids.to_vec()
    };
    let mut files = Vec::new();
    for release_id in ids {
        let release_url = format!("https://api.discogs.com/releases/{}", release_id);
        let json = match http_get_text_auth(&release_url, &auth).await {
            Ok(j) => j,
            Err(_) => continue, // best-effort per release
        };
        let img_url = match parse_discogs_release_image(&json) {
            Some(u) => u,
            None => continue,
        };
        let image_id = discogs_image_id(&img_url).unwrap_or(release_id.clone());
        // the original names the file after Discogs' Content-Disposition
        // basename (e.g. `R-23699-1199378583.jpg`); fall back to the image id
        let basename = match content_disposition_filename(&img_url).await {
            Some(name) => safe_art_name(&name),
            None => format!("{image_id}.{}", url_ext(&img_url)),
        };
        let filename = format!("jack.discogs.{basename}");
        if let Some(art) = fetch_cached(cache, "discogs", &filename, &img_url, force_fresh).await {
            files.push(FetchedArt {
                provider: "discogs",
                filename,
                art,
            });
        }
    }
    if files.is_empty() { None } else { Some(files) }
}

/// Save fetched art files into a directory under their original-style
/// filenames (the album dir, when `artifacts_with_tracks` is on). Each file
/// is staged in an exclusive temp copy and published atomically: a free
/// destination receives the art, an existing *regular-file* destination in
/// Jack's art namespace (the `jack.*` names) is replaced — so re-rips stay
/// idempotent without ever clobbering a non-regular or unexpected entry.
/// Filenames are containment-checked so a metadata-derived name cannot
/// escape the album dir.
pub fn save_art_files(dir: &Path, files: &[FetchedArt]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    for f in files {
        let dest = dir.join(&f.filename);
        // Containment: the art filename (a sanitized `jack.*` name) must
        // stay inside the album dir.
        crate::fsafety::assert_contained(dir, &dest)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e.to_string()))?;
        // An occupied destination must be a regular file: directories and
        // symlinks at an art name are refused rather than clobbered.
        if let Ok(m) = std::fs::symlink_metadata(&dest) {
            if !m.file_type().is_file() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "art destination '{}' exists but is not a regular file",
                        f.filename
                    ),
                ));
            }
        }
        let temp = crate::fsafety::temp_path(dir, &format!("art-{}", f.filename));
        std::fs::write(&temp, &f.art.data)?;
        // Atomic publish: free destination → place; regular-file
        // destination → replace (Jack's art namespace).
        crate::fsafety::publish(&temp, &dest)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e.to_string()))?;
    }
    Ok(())
}

/// Errors fetching album art (fetching is best-effort; callers usually map
/// these to `None`).
#[derive(Debug, Error)]
pub enum AlbumArtError {
    #[error("album art fetch: {0}")]
    Http(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_caa_picks_front_image() {
        let json = r#"{
            "images": [
                {"types": ["Back"], "image": "https://caa.example/back.jpg"},
                {"types": ["Front"], "image": "https://caa.example/front.jpg",
                 "thumbnails": {"large": "https://caa.example/front-large.jpg"}}
            ]
        }"#;
        assert_eq!(
            parse_caa_image_url(json),
            Some("https://caa.example/front.jpg".to_string())
        );
    }

    #[test]
    fn parse_caa_falls_back_to_thumbnail() {
        let json = r#"{
            "images": [
                {"types": ["Front"], "thumbnails": {"large": "https://caa.example/front-large.jpg"}}
            ]
        }"#;
        assert_eq!(
            parse_caa_image_url(json),
            Some("https://caa.example/front-large.jpg".to_string())
        );
    }

    #[test]
    fn parse_caa_no_images() {
        assert_eq!(parse_caa_image_url(r#"{"images": []}"#), None);
        assert_eq!(parse_caa_image_url("{}"), None);
        assert_eq!(parse_caa_image_url("not json"), None);
    }

    #[test]
    fn parse_itunes_picks_first_artwork() {
        let json = r#"{"results": [{"artworkUrl100": "https://itunes.example/100x100bb.jpg"}]}"#;
        assert_eq!(
            parse_itunes_artwork_url(json),
            Some("https://itunes.example/100x100bb.jpg".to_string())
        );
        assert_eq!(parse_itunes_artwork_url(r#"{"results": []}"#), None);
        assert_eq!(parse_itunes_artwork_url("{}"), None);
    }

    #[test]
    fn upscale_itunes_url_replaces_size() {
        assert_eq!(
            upscale_itunes_url("https://x/100x100bb.jpg"),
            "https://x/600x600bb.jpg"
        );
    }

    #[test]
    fn album_art_detects_mime() {
        let jpeg = AlbumArt::from_data(vec![0xFF, 0xD8, 0xFF, 0xE0]);
        assert_eq!(jpeg.unwrap().mime, "image/jpeg");
        let png = AlbumArt::from_data(vec![0x89, 0x50, 0x4E, 0x47, 0x0D]);
        assert_eq!(png.unwrap().mime, "image/png");
        // unsupported format (e.g. GIF magic) is rejected
        assert!(AlbumArt::from_data(vec![b'G', b'I', b'F', b'8']).is_none());
    }

    #[test]
    fn urlencode_search_term() {
        assert_eq!(
            urlencode("Front 242 Headhunter"),
            "Front%20242%20Headhunter"
        );
        assert_eq!(urlencode("a-b.c~d_e"), "a-b.c~d_e");
    }

    #[test]
    fn parse_discogs_search_id_picks_first() {
        // numeric id (Discogs' actual shape)
        let json = r#"{"results": [{"id": 12345, "title": "Album"}, {"id": 999}]}"#;
        assert_eq!(parse_discogs_search_id(json), Some("12345".to_string()));
        // a string id is accepted too
        assert_eq!(
            parse_discogs_search_id(r#"{"results": [{"id": "777"}]}"#),
            Some("777".to_string())
        );
        assert_eq!(parse_discogs_search_id(r#"{"results": []}"#), None);
        assert_eq!(parse_discogs_search_id("{}"), None);
    }

    #[test]
    fn parse_discogs_release_image_prefers_primary_largest() {
        let json = r#"{"images": [
            {"type": "secondary", "uri600": "https://d/secondary600.jpg"},
            {"type": "primary", "uri300": "https://d/primary300.jpg",
             "uri600": "https://d/primary600.jpg"}
        ]}"#;
        assert_eq!(
            parse_discogs_release_image(json),
            Some("https://d/primary600.jpg".to_string())
        );
    }

    #[test]
    fn parse_discogs_release_image_falls_back() {
        // no "primary" type and only the smallest size present
        let json = r#"{"images": [{"uri150": "https://d/only150.jpg"}]}"#;
        assert_eq!(
            parse_discogs_release_image(json),
            Some("https://d/only150.jpg".to_string())
        );
        assert_eq!(parse_discogs_release_image(r#"{"images": []}"#), None);
        assert_eq!(parse_discogs_release_image("{}"), None);
    }

    #[test]
    fn parse_discogs_release_image_prefers_full_size_uri() {
        // the original downloads the `uri` full-size image when present
        let json = r#"{"images": [
            {"type": "secondary", "uri600": "https://d/sec.jpg"},
            {"type": "primary", "uri": "https://d/full.jpg", "uri600": "https://d/p600.jpg"}
        ]}"#;
        assert_eq!(
            parse_discogs_release_image(json),
            Some("https://d/full.jpg".to_string())
        );
    }

    #[test]
    fn parse_caa_front_images_lists_sizes() {
        let json = r#"{
            "images": [
                {"types": ["Back"], "image": "https://caa.example/back.png"},
                {"types": ["Front"], "image": "https://caa.example/front.jpg",
                 "thumbnails": {"large": "https://caa.example/front-large.jpg"}}
            ]
        }"#;
        assert_eq!(
            parse_caa_front_images(json),
            vec![
                (
                    "original".to_string(),
                    "https://caa.example/front.jpg".to_string()
                ),
                (
                    "large".to_string(),
                    "https://caa.example/front-large.jpg".to_string()
                ),
            ]
        );
        // only the thumbnail is offered
        let json = r#"{"images": [{"types": ["Front"], "thumbnails": {"large": "https://caa.example/f-l.jpg"}}]}"#;
        assert_eq!(
            parse_caa_front_images(json),
            vec![(
                "large".to_string(),
                "https://caa.example/f-l.jpg".to_string()
            )]
        );
        // no images / bad json
        assert!(parse_caa_front_images(r#"{"images": []}"#).is_empty());
        assert!(parse_caa_front_images("not json").is_empty());
    }

    #[test]
    fn discogs_image_id_decodes_s3_source_path() {
        // base64url of "s3://discogs-database-images/R-261718-1449656596-1124.jpeg"
        let blob =
            "czM6Ly9kaXNjb2dzLWRhdGFiYXNlLWltYWdlcy9SLTI2MTcxOC0xNDQ5NjU2NTk2LTExMjQuanBlZw==";
        let url = format!("https://image.discogs.com/sigabc/600x600/{blob}");
        assert_eq!(
            discogs_image_id(&url),
            Some("R-261718-1449656596-1124".to_string())
        );
        // an undecodable path yields None (callers fall back to the release id)
        assert_eq!(discogs_image_id("https://x/plain"), None);
    }

    #[test]
    fn safe_art_name_maps_unusable_and_caps() {
        assert_eq!(
            safe_art_name("Front 242 - Headhunter 2000"),
            "Front 242 - Headhunter 2000"
        );
        assert_eq!(safe_art_name("AC/DC: rock*?\"<>'|´"), "AC-DC- rock-----'--");
        // whitespace runs collapse, result is trimmed and capped
        assert_eq!(safe_art_name("  a   b  "), "a b");
        let long: String = "x".repeat(100);
        assert_eq!(safe_art_name(&long).len(), 60);
        // unsafe chars map to '-', even when that's all there is
        assert_eq!(safe_art_name("///"), "---");
        // an empty result falls back to "albumart"
        assert_eq!(safe_art_name("   "), "albumart");
    }

    #[test]
    fn url_ext_takes_last_segment() {
        assert_eq!(url_ext("https://x/a/b.jpg"), "jpg");
        assert_eq!(url_ext("https://x/a/b.png?raw=1"), "png");
        assert_eq!(url_ext("https://x/noext"), "jpg");
    }

    #[test]
    fn art_cache_roundtrip() {
        let dir = crate::fsafety::test_temp_dir("artcache");
        let cache = ArtCache::new(dir.clone());
        // miss before put
        assert!(cache.get("caa", "jack.caa.front.original.jpg").is_none());
        // put creates the provider subdir; get round-trips
        let jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x01];
        cache.put("caa", "jack.caa.front.original.jpg", &jpeg);
        assert_eq!(
            cache.get("caa", "jack.caa.front.original.jpg"),
            Some(jpeg.clone())
        );
        // other providers are separate keys
        assert!(
            cache
                .get("discogs", "jack.caa.front.original.jpg")
                .is_none()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_art_files_writes_original_style_names() {
        let dir = crate::fsafety::test_temp_dir("saveart");
        let jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x02];
        let files = vec![
            FetchedArt {
                provider: "caa",
                filename: "jack.caa.front.original.jpg".to_string(),
                art: AlbumArt::from_data(jpeg.clone()).unwrap(),
            },
            FetchedArt {
                provider: "discogs",
                filename: "jack.discogs.R-1-2.jpg".to_string(),
                art: AlbumArt::from_data(jpeg).unwrap(),
            },
        ];
        save_art_files(&dir, &files).unwrap();
        assert!(dir.join("jack.caa.front.original.jpg").is_file());
        assert!(dir.join("jack.discogs.R-1-2.jpg").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
