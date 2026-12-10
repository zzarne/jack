//! Album art: fetch cover art from providers and embed it into encoded files.
//!
//! Providers are tried in order — the Cover Art Archive (by MusicBrainz
//! release id), then iTunes (by artist + album) — and the first hit wins.
//! Fetching and embedding are gated separately (`fetch_albumart`,
//! `embed_albumart`), mirroring the original's separation. Only JPEG/PNG are
//! accepted (as in the original). The fetchers are best-effort: a provider
//! that fails or has no art simply yields `None`.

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
    let front = images
        .iter()
        .find(|img| {
            img.get("types")
                .and_then(|t| t.as_array())
                .map(|t| {
                    t.iter()
                        .any(|ty| ty.as_str() == Some("Front"))
                })
                .unwrap_or(false)
        })
        .or_else(|| images.first())?;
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

const USER_AGENT: &str = "jack-rs/0.1 (https://github.com/jack-cli-cd-ripper/jack)";

/// GET a URL, returning the response body as text; error on non-success.
async fn http_get_text(url: &str) -> Result<String, AlbumArtError> {
    let client = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .build()
        .map_err(|e| AlbumArtError::Http(e.to_string()))?;
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| AlbumArtError::Http(e.to_string()))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| AlbumArtError::Http(e.to_string()))?;
    if !status.is_success() {
        return Err(AlbumArtError::Http(format!("HTTP {status} for {url}")));
    }
    Ok(text)
}

/// GET a URL, returning the response body as bytes; error on non-success.
async fn http_get_bytes(url: &str) -> Result<Vec<u8>, AlbumArtError> {
    let client = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .build()
        .map_err(|e| AlbumArtError::Http(e.to_string()))?;
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| AlbumArtError::Http(e.to_string()))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(AlbumArtError::Http(format!("HTTP {status} for {url}")));
    }
    resp.bytes()
        .await
        .map(|b| b.to_vec())
        .map_err(|e| AlbumArtError::Http(e.to_string()))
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

/// Fetch cover art for a release: try the Cover Art Archive (by MusicBrainz
/// release id), then iTunes (by artist + album). Best-effort — returns `None`
/// when no provider has art.
pub async fn fetch_cover_art(release: &Release) -> Option<AlbumArt> {
    // Cover Art Archive (only for MusicBrainz releases; their `id` is a real
    // MB release id, unlike freedb/gnudb where it is the disc id).
    if release.source == MetadataServer::Musicbrainz
        && !release.id.is_empty()
        && let Some(art) = fetch_caa(&release.id).await
    {
        return Some(art);
    }
    // iTunes fallback (search by artist + album).
    fetch_itunes(&release.artist, &release.album).await
}

/// Fetch cover art from the Cover Art Archive by MusicBrainz release id:
/// query the release, pick the front-cover image, download it. Best-effort.
async fn fetch_caa(release_id: &str) -> Option<AlbumArt> {
    let url = format!("https://coverartarchive.org/release/{}/", release_id);
    let json = http_get_text(&url).await.ok()?;
    let img_url = parse_caa_image_url(&json)?;
    let data = http_get_bytes(&img_url).await.ok()?;
    AlbumArt::from_data(data)
}

/// Fetch cover art from iTunes: search by artist + album, upscale the first
/// result's thumbnail, download it. Best-effort.
async fn fetch_itunes(artist: &str, album: &str) -> Option<AlbumArt> {
    let term = format!("{artist} {album}").trim().to_string();
    let url = format!(
        "https://itunes.apple.com/search?term={}&entity=album&limit=1",
        urlencode(&term)
    );
    let json = http_get_text(&url).await.ok()?;
    let img_url = parse_itunes_artwork_url(&json)?;
    let data = http_get_bytes(&upscale_itunes_url(&img_url)).await.ok()?;
    AlbumArt::from_data(data)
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
        assert_eq!(urlencode("Front 242 Headhunter"), "Front%20242%20Headhunter");
        assert_eq!(urlencode("a-b.c~d_e"), "a-b.c~d_e");
    }
}