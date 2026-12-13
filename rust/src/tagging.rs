//! Metadata tagging via [lofty](https://crates.io/crates/lofty).
//!
//! After a track is encoded, its metadata is written to the file in the
//! original implementation's tag order and key set: the core fields (artist,
//! album, title, genre, track number/total) plus the original's extended set
//! (album artist + sorts, `DATE`/`ORIGINALDATE`/`ORIGINALYEAR`, label +
//! catalog number, barcode, ISRCs, release status/type/country, script,
//! language, ASIN, and the MusicBrainz id tags). lofty auto-detects the
//! container (ID3 for mp3, Vorbis comments for flac/ogg, MP4 ilst for m4a) and
//! maps the fields to the right keys. Keys lofty's `ItemKey` enum cannot
//! represent (`ORIGINALYEAR`, `RELEASESTATUS`, `ASIN`, `MUSICBRAINZ_DISCID`)
//! are spliced into the FLAC comment block as raw Vorbis comments after the
//! save (see [`inject_vorbis_comments`]).

use std::path::{Path, PathBuf};

use lofty::config::{ParseOptions, WriteOptions};
use lofty::file::BoundTaggedFile;
use lofty::picture::{MimeType, Picture, PictureType};
use lofty::prelude::{ItemKey, TaggedFileExt};
use lofty::tag::{ItemValue, Tag, TagItem};

use crate::albumart::AlbumArt;
use crate::pipeline::TrackMeta;

/// Write metadata tags to an encoded audio file, optionally embedding cover
/// art as the front picture.
///
/// Tags are written in the original's order (its `tag.py` TAGS list), only
/// non-empty values (so absent values do not clobber existing tags), and
/// multi-value fields (artists, label, catalog number, release types, isrcs,
/// artist ids) push one item per value. The container is auto-detected from
/// the file. When `art` is `Some`, it is embedded as a front-cover
/// [`Picture`](lofty::picture::Picture). For FLAC files, the keys lofty
/// cannot represent are additionally injected as raw Vorbis comments.
pub fn tag_file(
    path: &Path,
    meta: &TrackMeta,
    number: u32,
    total: u32,
    art: Option<&AlbumArt>,
) -> Result<(), TagError> {
    // Tag atomically: stage an exclusive temp copy (preserving the
    // original's extension), tag the copy, then replace the original in a
    // single atomic rename — a failed or crashed tag write never leaves a
    // partially rewritten audio file (SAFETY-RULES: avoid modifying
    // existing files in place). On failure the staged copy is removed and
    // the original is untouched.
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "tag".to_string());
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().into_owned())
        .unwrap_or_default();
    let name = if ext.is_empty() {
        stem
    } else {
        format!("{stem}.{ext}")
    };
    let temp = crate::fsafety::temp_path(parent, &name);
    std::fs::copy(path, &temp).map_err(|source| TagError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    match tag_staged(&temp, &ext, meta, number, total, art) {
        Ok(()) => std::fs::rename(&temp, path).map_err(|source| TagError::Io {
            path: path.to_path_buf(),
            source,
        }),
        Err(e) => {
            // best-effort removal of the staged copy; the original is intact
            let _ = crate::fsafety::remove(&temp);
            Err(e)
        }
    }
}

/// The tagging body, operating on the staged copy at `path` (an exclusive
/// temp file; the original's extension is passed separately because the
/// staged name carries jack's `.part` suffix).
fn tag_staged(
    path: &Path,
    ext: &str,
    meta: &TrackMeta,
    number: u32,
    total: u32,
    art: Option<&AlbumArt>,
) -> Result<(), TagError> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|source| TagError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    let mut tagged =
        BoundTaggedFile::read_from(file, ParseOptions::new()).map_err(|e| TagError::Parse {
            path: path.to_path_buf(),
            message: e.to_string(),
        })?;

    // ensure there is a primary tag to write into
    if tagged.primary_tag().is_none() {
        let tag_type = tagged.primary_tag_type();
        tagged.insert_tag(Tag::new(tag_type));
    }
    if let Some(tag) = tagged.primary_tag_mut() {
        // Reset so re-tagging an already-tagged file (e.g. a runtime refresh)
        // is idempotent: drop the previous items and pictures before writing
        // the fresh set, so multi-value fields and cover art do not accumulate
        // across passes.
        tag.retain(|_| false);
        while tag.picture_count() > 0 {
            tag.remove_picture(0);
        }
        // Tags are written in the original's order (its tag.py TAGS list) so
        // the comment sequence matches; only non-empty values are written, and
        // multi-value fields push one item per value. The four lofty-gap keys
        // (marked below) are injected as raw comments after the save.
        set_text_if(tag, ItemKey::AlbumTitle, &meta.album); // ALBUM
        set_text_if(tag, ItemKey::TrackTitle, &meta.title); // TITLE
        set_text_if(tag, ItemKey::TrackArtist, &meta.artist); // ARTIST
        set_text_if(tag, ItemKey::TrackArtistSortOrder, &meta.artist_sort); // ARTISTSORT
        set_text_if(tag, ItemKey::AlbumArtist, &meta.album_artist); // ALBUMARTIST
        set_text_if(tag, ItemKey::AlbumArtistSortOrder, &meta.album_artist_sort); // ALBUMARTISTSORT
        push_text_values(tag, ItemKey::TrackArtists, &meta.artists); // ARTISTS ×n
        set_text_if(tag, ItemKey::RecordingDate, &meta.year); // DATE (not YEAR)
        set_text_if(tag, ItemKey::OriginalReleaseDate, &meta.original_date); // ORIGINALDATE
        // ORIGINALYEAR — injected after save (lofty maps it to the same
        // variant as ORIGINALDATE)
        push_text_values(tag, ItemKey::Label, &meta.label); // LABEL ×n
        tag.insert_text(ItemKey::TrackNumber, number.to_string()); // TRACKNUMBER
        tag.insert_text(ItemKey::TrackTotal, total.to_string()); // TRACKTOTAL
        if meta.disc_number > 0 {
            tag.insert_text(ItemKey::DiscNumber, meta.disc_number.to_string()); // DISCNUMBER
        }
        if meta.disc_total > 0 {
            tag.insert_text(ItemKey::DiscTotal, meta.disc_total.to_string()); // DISCTOTAL
        }
        set_text_if(tag, ItemKey::Genre, &meta.genre); // GENRE
        set_text_if(tag, ItemKey::OriginalMediaType, &meta.media); // MEDIA
        push_text_values(tag, ItemKey::CatalogNumber, &meta.catalog_number); // CATALOGNUMBER ×n
        // RELEASESTATUS — injected after save (no lofty variant)
        push_text_values(tag, ItemKey::MusicBrainzReleaseType, &meta.release_types); // RELEASETYPE ×n
        set_text_if(tag, ItemKey::ReleaseCountry, &meta.release_country); // RELEASECOUNTRY
        set_text_if(tag, ItemKey::Script, &meta.script); // SCRIPT
        set_text_if(tag, ItemKey::Language, &meta.language); // LANGUAGE
        set_text_if(tag, ItemKey::Barcode, &meta.barcode); // BARCODE
        push_text_values(tag, ItemKey::Isrc, &meta.isrcs); // ISRC ×n
        // ASIN — injected after save (no lofty variant)
        set_text_if(tag, ItemKey::MusicBrainzRecordingId, &meta.recording_id); // MUSICBRAINZ_TRACKID
        set_text_if(tag, ItemKey::MusicBrainzTrackId, &meta.track_id); // MUSICBRAINZ_RELEASETRACKID
        set_text_if(tag, ItemKey::MusicBrainzReleaseId, &meta.release_id); // MUSICBRAINZ_ALBUMID
        push_text_values(tag, ItemKey::MusicBrainzArtistId, &meta.artist_ids); // MUSICBRAINZ_ARTISTID ×n
        push_text_values(
            tag,
            ItemKey::MusicBrainzReleaseArtistId,
            &meta.album_artist_ids,
        ); // MUSICBRAINZ_ALBUMARTISTID ×n
        set_text_if(
            tag,
            ItemKey::MusicBrainzReleaseGroupId,
            &meta.release_group_id,
        ); // MUSICBRAINZ_RELEASEGROUPID
        // MUSICBRAINZ_DISCID — injected after save (no lofty variant)

        // embed cover art as the front picture (when provided)
        if let Some(art) = art {
            let picture = Picture::unchecked(art.data.clone())
                .pic_type(PictureType::CoverFront)
                .mime_type(MimeType::from_str(&art.mime))
                .build();
            tag.push_picture(picture);
        }
    }

    tagged
        .save(WriteOptions::default())
        .map_err(|e| TagError::Write {
            path: path.to_path_buf(),
            message: e.to_string(),
        })?;

    // lofty's `ItemKey` cannot represent every key the original writes; splice
    // the missing ones into the FLAC comment block as raw Vorbis comments.
    // (FLAC only — other containers keep lofty's mapped subset.)
    let is_flac = ext.eq_ignore_ascii_case("flac");
    if is_flac {
        let mut inserts = Vec::new();
        if !meta.original_year.is_empty() {
            inserts.push(VorbisInsert {
                key: "ORIGINALYEAR",
                value: meta.original_year.clone(),
                anchor: "ORIGINALDATE",
                after_anchor: true,
            });
        }
        if !meta.release_status.is_empty() {
            inserts.push(VorbisInsert {
                key: "RELEASESTATUS",
                value: meta.release_status.clone(),
                anchor: "RELEASETYPE",
                after_anchor: false,
            });
        }
        if !meta.asin.is_empty() {
            inserts.push(VorbisInsert {
                key: "ASIN",
                value: meta.asin.clone(),
                anchor: "BARCODE",
                after_anchor: true,
            });
        }
        if !meta.disc_id.is_empty() {
            inserts.push(VorbisInsert {
                key: "MUSICBRAINZ_DISCID",
                value: meta.disc_id.clone(),
                anchor: "MUSICBRAINZ_RELEASEGROUPID",
                after_anchor: true,
            });
        }
        if !inserts.is_empty() {
            inject_vorbis_comments(path, &inserts)?;
        }
    }
    Ok(())
}

/// A raw Vorbis comment to inject into a FLAC file after lofty's save — for
/// keys lofty's `ItemKey` cannot represent.
pub struct VorbisInsert {
    /// The comment key (e.g. `ORIGINALYEAR`).
    pub key: &'static str,
    /// The comment value.
    pub value: String,
    /// Anchor key the comment is positioned relative to (case-insensitive).
    pub anchor: &'static str,
    /// `true` to insert after the anchor, `false` to insert before it. When
    /// the anchor is absent the comment is appended at the end.
    pub after_anchor: bool,
}

/// Insert raw Vorbis comments into the `VORBIS_COMMENT` metadata block of a
/// FLAC file, positioned relative to an anchor key (case-insensitive). Other
/// metadata blocks (e.g. `PICTURE`) are left untouched.
///
/// The block is decoded (little-endian length-prefixed `KEY=value` strings per
/// the Vorbis comment spec), the comments inserted at their anchor positions,
/// and the block re-encoded and spliced back into the file.
pub fn inject_vorbis_comments(path: &Path, inserts: &[VorbisInsert]) -> Result<(), TagError> {
    let parse_err = |message: String| TagError::Parse {
        path: path.to_path_buf(),
        message,
    };
    let mut data = std::fs::read(path).map_err(|source| TagError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if data.len() < 4 || &data[0..4] != b"fLaC" {
        return Err(parse_err("not a FLAC file (missing fLaC marker)".into()));
    }
    // walk the metadata block list; find the VORBIS_COMMENT (type 4) block
    let mut off = 4usize;
    loop {
        if off + 4 > data.len() {
            return Err(parse_err("truncated metadata block header".into()));
        }
        let header = data[off];
        let btype = header & 0x7f;
        let blen = ((data[off + 1] as usize) << 16)
            | ((data[off + 2] as usize) << 8)
            | (data[off + 3] as usize);
        let data_off = off + 4;
        if data_off + blen > data.len() {
            return Err(parse_err("truncated metadata block body".into()));
        }
        if btype == 4 {
            let (vendor, mut comments) =
                decode_vorbis(&data[data_off..data_off + blen]).map_err(parse_err)?;
            for ins in inserts {
                if ins.value.is_empty() {
                    continue;
                }
                // drop any existing comment with the same key (defensive)
                comments.retain(|(k, _)| !k.eq_ignore_ascii_case(ins.key));
                let pos = comments
                    .iter()
                    .position(|(k, _)| k.eq_ignore_ascii_case(ins.anchor))
                    .map(|i| if ins.after_anchor { i + 1 } else { i })
                    .unwrap_or(comments.len());
                comments.insert(pos, (ins.key.to_string(), ins.value.clone()));
            }
            let new_block = encode_vorbis(&vendor, &comments);
            let nlen = new_block.len();
            data.splice(data_off..data_off + blen, new_block);
            // update the block header's length field (3 bytes, big-endian)
            data[off + 1] = ((nlen >> 16) & 0xff) as u8;
            data[off + 2] = ((nlen >> 8) & 0xff) as u8;
            data[off + 3] = (nlen & 0xff) as u8;
            std::fs::write(path, &data).map_err(|source| TagError::Io {
                path: path.to_path_buf(),
                source,
            })?;
            return Ok(());
        }
        if header & 0x80 != 0 {
            break; // last metadata block reached without a comment block
        }
        off = data_off + blen;
    }
    // no VORBIS_COMMENT block: append a new one after the last metadata block
    // (clearing the previous last-block flag)
    let comments: Vec<(String, String)> = inserts
        .iter()
        .filter(|i| !i.value.is_empty())
        .map(|i| (i.key.to_string(), i.value.clone()))
        .collect();
    let vendor = b"jack".to_vec();
    let block = encode_vorbis(&vendor, &comments);
    let mut new_block = vec![0x84]; // last=1, type=4 (VORBIS_COMMENT)
    let len = block.len();
    new_block.extend_from_slice(&[(len >> 16) as u8, (len >> 8) as u8, len as u8]);
    new_block.extend_from_slice(&block);
    // clear the last-block flag on the block that was last, then insert the
    // new block right after it (before the audio frames)
    data[off] &= 0x7f;
    let last_len = ((data[off + 1] as usize) << 16)
        | ((data[off + 2] as usize) << 8)
        | (data[off + 3] as usize);
    data.splice(off + 4 + last_len..off + 4 + last_len, new_block);
    std::fs::write(path, &data).map_err(|source| TagError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(())
}

/// Decode a Vorbis comment block payload into (vendor, ordered comments).
fn decode_vorbis(payload: &[u8]) -> Result<(Vec<u8>, Vec<(String, String)>), String> {
    if payload.len() < 8 {
        return Err("truncated vorbis comment block".into());
    }
    let vendor_len = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]) as usize;
    if 4 + vendor_len + 4 > payload.len() {
        return Err("truncated vorbis comment vendor string".into());
    }
    let vendor = payload[4..4 + vendor_len].to_vec();
    let mut p = 4 + vendor_len;
    let count =
        u32::from_le_bytes([payload[p], payload[p + 1], payload[p + 2], payload[p + 3]]) as usize;
    p += 4;
    let mut comments = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        if p + 4 > payload.len() {
            return Err("truncated vorbis comment length".into());
        }
        let len = u32::from_le_bytes([payload[p], payload[p + 1], payload[p + 2], payload[p + 3]])
            as usize;
        p += 4;
        if p + len > payload.len() {
            return Err("truncated vorbis comment".into());
        }
        let s = std::str::from_utf8(&payload[p..p + len])
            .map_err(|e| format!("invalid utf-8 in vorbis comment: {e}"))?
            .to_string();
        p += len;
        match s.split_once('=') {
            Some((k, v)) => comments.push((k.to_string(), v.to_string())),
            None => comments.push((s, String::new())),
        }
    }
    Ok((vendor, comments))
}

/// Encode a Vorbis comment block payload from (vendor, ordered comments).
fn encode_vorbis(vendor: &[u8], comments: &[(String, String)]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    out.extend_from_slice(vendor);
    out.extend_from_slice(&(comments.len() as u32).to_le_bytes());
    for (k, v) in comments {
        let s = format!("{k}={v}");
        out.extend_from_slice(&(s.len() as u32).to_le_bytes());
        out.extend_from_slice(s.as_bytes());
    }
    out
}

/// Insert a single text tag, but only when the value is non-empty (so absent
/// values do not clobber existing tags).
fn set_text_if(tag: &mut Tag, key: ItemKey, value: &str) {
    if !value.is_empty() {
        tag.insert_text(key, value.to_string());
    }
}

/// Push a multi-value text tag — one [`TagItem`] per non-empty value (Vorbis
/// comments allow a key to repeat; `push` appends rather than replaces).
fn push_text_values(tag: &mut Tag, key: ItemKey, values: &[String]) {
    for v in values {
        if !v.is_empty() {
            tag.push(TagItem::new(key, ItemValue::Text(v.clone())));
        }
    }
}

/// Errors tagging a file can hit.
#[derive(Debug, thiserror::Error)]
pub enum TagError {
    #[error("cannot open '{path}': {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("cannot parse '{path}': {message}")]
    Parse { path: PathBuf, message: String },
    #[error("cannot write '{path}': {message}")]
    Write { path: PathBuf, message: String },
}

#[cfg(test)]
mod tests {
    use super::*;
    use lofty::prelude::Accessor;

    /// Create a minimal valid FLAC file (silent, one stream) for tagging tests.
    /// FLAC's layout: "fLaC" marker + a STREAMINFO metadata block + a minimal
    /// frame. lofty only needs a parseable container to read/write tags.
    fn write_minimal_flac(path: &Path) {
        // fLaC marker
        let mut bytes: Vec<u8> = b"fLaC".to_vec();
        // STREAMINFO block header: last=1 (only block), type=0, length=34 (0x22)
        bytes.extend_from_slice(&[0x80, 0x00, 0x00, 0x22]);
        // min blocksize (16 bits) = 4096, max blocksize (16 bits) = 4096
        bytes.extend_from_slice(&[0x10, 0x00, 0x10, 0x00]);
        // min framesize (24 bits) = 0 (unknown), max framesize (24 bits) = 0
        bytes.extend_from_slice(&[0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
        // sample rate (20 bits) + channels-1 (3) + bps-1 (5) + total samples
        // (36) packed big-endian into 8 bytes: 44100 Hz, 2 ch, 16 bps, total=0
        //   44100 = 0x0AC44; channels-1 = 1; bps-1 = 15; total = 0
        //   -> 0x0A 0xC4 0x42 0xF0 0x00 0x00 0x00 0x00
        bytes.extend_from_slice(&[0x0A, 0xC4, 0x42, 0xF0, 0x00, 0x00, 0x00, 0x00]);
        // MD5 signature (16 bytes of zeros = unknown)
        bytes.extend_from_slice(&[0x00; 16]);
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn tag_file_writes_basic_fields() {
        let dir = crate::fsafety::test_temp_dir("tag");
        let path = dir.join("track_01.flac");
        write_minimal_flac(&path);

        let meta = TrackMeta {
            artist: "Front 242".into(),
            album: "Headhunter 2000".into(),
            title: "Headhunter 2000 (Empirion mix)".into(),
            genre: "Electro".into(),
            year: "1999".into(),
            ..Default::default()
        };
        tag_file(&path, &meta, 1, 4, None).unwrap();

        // read back and verify
        let tagged = lofty::read_from_path(&path).unwrap();
        let tag = tagged.primary_tag().expect("has a primary tag");
        assert_eq!(tag.artist().as_deref(), Some("Front 242"));
        assert_eq!(tag.album().as_deref(), Some("Headhunter 2000"));
        assert_eq!(
            tag.title().as_deref(),
            Some("Headhunter 2000 (Empirion mix)")
        );
        assert_eq!(tag.genre().as_deref(), Some("Electro"));
        assert_eq!(tag.track(), Some(1));
        assert_eq!(tag.track_total(), Some(4));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tag_file_skips_empty_fields() {
        let dir = crate::fsafety::test_temp_dir("tag2");
        let path = dir.join("track.flac");
        write_minimal_flac(&path);

        // only artist + title set; album/genre/year empty
        let meta = TrackMeta {
            artist: "Artist".into(),
            title: "Title".into(),
            ..Default::default()
        };
        tag_file(&path, &meta, 2, 2, None).unwrap();

        let tagged = lofty::read_from_path(&path).unwrap();
        let tag = tagged.primary_tag().unwrap();
        assert_eq!(tag.artist().as_deref(), Some("Artist"));
        assert_eq!(tag.title().as_deref(), Some("Title"));
        assert_eq!(tag.album().as_deref(), None); // empty field not written
        assert_eq!(tag.track(), Some(2));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tag_file_embeds_cover_art() {
        let dir = crate::fsafety::test_temp_dir("tag3");
        let path = dir.join("track.flac");
        write_minimal_flac(&path);

        // a minimal JPEG-ish payload (magic bytes + some data)
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0];
        jpeg.extend_from_slice(&[0x00; 32]);
        let art = AlbumArt::from_data(jpeg).unwrap();

        let meta = TrackMeta {
            artist: "Artist".into(),
            ..Default::default()
        };
        tag_file(&path, &meta, 1, 1, Some(&art)).unwrap();

        let tagged = lofty::read_from_path(&path).unwrap();
        let tag = tagged.primary_tag().unwrap();
        // the front-cover picture is embedded
        let pic = tag
            .get_picture_type(lofty::picture::PictureType::CoverFront)
            .expect("front cover picture");
        assert_eq!(pic.pic_type(), lofty::picture::PictureType::CoverFront);
        assert_eq!(pic.data(), &art.data[..]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tag_file_is_idempotent_on_retag() {
        let dir = crate::fsafety::test_temp_dir("tag-idem");
        let path = dir.join("track.flac");
        write_minimal_flac(&path);

        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0];
        jpeg.extend_from_slice(&[0x00; 32]);
        let art = AlbumArt::from_data(jpeg).unwrap();

        // rich metadata exercising the push-based (multi-value) fields, the
        // raw-injected lofty-gap keys, and cover-art embedding
        let meta = TrackMeta {
            artist: "Front 242".into(),
            album: "Headhunter 2000".into(),
            title: "Headhunter 2000 (Empirion mix)".into(),
            artists: vec!["Front 242".into()],
            label: vec!["Universal".into()],
            catalog_number: vec!["123-4".into()],
            release_types: vec!["Album".into()],
            isrcs: vec!["USRAT1988001".into()],
            artist_ids: vec!["artist-id-1".into()],
            album_artist_ids: vec!["aa-id-1".into()],
            original_year: "1988".into(),
            release_status: "Official".into(),
            asin: "B000ABCDEF".into(),
            disc_id: "p1.FR9JSVzAUta7tApFEMqdaRc4-".into(),
            ..Default::default()
        };

        // first pass
        tag_file(&path, &meta, 1, 4, Some(&art)).unwrap();
        let (items1, pics1) = {
            let tagged = lofty::read_from_path(&path).unwrap();
            let tag = tagged.primary_tag().unwrap();
            (tag.item_count(), tag.picture_count())
        };
        assert_eq!(pics1, 1, "first pass embeds exactly one picture");

        // re-tag the same file (as a runtime refresh does): the counts must
        // not grow — multi-value fields and the cover picture are reset, not
        // accumulated
        tag_file(&path, &meta, 1, 4, Some(&art)).unwrap();
        let tagged = lofty::read_from_path(&path).unwrap();
        let tag = tagged.primary_tag().unwrap();
        assert_eq!(tag.item_count(), items1, "re-tagging duplicated items");
        assert_eq!(
            tag.picture_count(),
            pics1,
            "re-tagging duplicated the picture"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Extract the ordered (key, value) Vorbis comments from a FLAC file's
    /// VORBIS_COMMENT block by walking the raw metadata blocks — independent
    /// of lofty, so injected (unmapped) keys are visible.
    fn raw_vorbis_comments(path: &Path) -> Vec<(String, String)> {
        let data = std::fs::read(path).unwrap();
        assert_eq!(&data[0..4], b"fLaC");
        let mut off = 4usize;
        loop {
            let header = data[off];
            let btype = header & 0x7f;
            let blen = ((data[off + 1] as usize) << 16)
                | ((data[off + 2] as usize) << 8)
                | (data[off + 3] as usize);
            let data_off = off + 4;
            if btype == 4 {
                let payload = &data[data_off..data_off + blen];
                let vendor_len =
                    u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]) as usize;
                let mut p = 4 + vendor_len;
                let count = u32::from_le_bytes([
                    payload[p],
                    payload[p + 1],
                    payload[p + 2],
                    payload[p + 3],
                ]) as usize;
                p += 4;
                let mut out = Vec::new();
                for _ in 0..count {
                    let len = u32::from_le_bytes([
                        payload[p],
                        payload[p + 1],
                        payload[p + 2],
                        payload[p + 3],
                    ]) as usize;
                    p += 4;
                    let s = String::from_utf8(payload[p..p + len].to_vec()).unwrap();
                    p += len;
                    let (k, v) = s.split_once('=').unwrap();
                    out.push((k.to_string(), v.to_string()));
                }
                return out;
            }
            assert!(header & 0x80 == 0, "no VORBIS_COMMENT block found");
            off = data_off + blen;
        }
    }

    #[test]
    fn tag_file_matches_original_tag_set_and_order() {
        let dir = crate::fsafety::test_temp_dir("tag4");
        let path = dir.join("track.flac");
        write_minimal_flac(&path);

        // rich metadata covering every field, including the lofty-gap keys
        let meta = TrackMeta {
            artist: "Front 242".into(),
            album: "Headhunter 2000".into(),
            title: "Headhunter 2000 (Empirion mix)".into(),
            genre: "EBM".into(),
            year: "1999".into(),
            artist_sort: "Front 242".into(),
            artists: vec!["Front 242".into()],
            album_artist: "Front 242".into(),
            album_artist_sort: "Front 242".into(),
            original_date: "1998-11-16".into(),
            original_year: "1998".into(),
            label: vec!["Zoth Ommog".into()],
            catalog_number: vec!["CD ZOT 233".into()],
            barcode: "4009880456729".into(),
            release_status: "official".into(),
            release_types: vec!["single".into(), "remix".into()],
            media: "CD".into(),
            disc_number: 1,
            disc_total: 1,
            asin: "B00004ZOY1".into(),
            release_country: "DE".into(),
            script: "Latn".into(),
            language: "eng".into(),
            release_id: "827d3ee0-5fe6-4daf-bacf-4b8d7a0ac25f".into(),
            disc_id: "p1.FR9JSVzAUta7tApFEMqdaRc4-".into(),
            recording_id: "a553c619-ce2b-453a-a22a-5ce98f0fe28b".into(),
            track_id: "b528978f-36d0-3b8c-b21a-e58e398fef1d".into(),
            artist_ids: vec!["8fb6c00f-61d8-4f27-98f9-53e1ba481626".into()],
            album_artist_ids: vec!["8fb6c00f-61d8-4f27-98f9-53e1ba481626".into()],
            release_group_id: "cff02b98-098e-302a-bfcc-ab11169663e3".into(),
            ..Default::default()
        };
        tag_file(&path, &meta, 1, 4, None).unwrap();

        // the comment sequence matches the original's tag order exactly
        let comments = raw_vorbis_comments(&path);
        let keys: Vec<&str> = comments.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "ALBUM",
                "TITLE",
                "ARTIST",
                "ARTISTSORT",
                "ALBUMARTIST",
                "ALBUMARTISTSORT",
                "ARTISTS",
                "DATE",
                "ORIGINALDATE",
                "ORIGINALYEAR",
                "LABEL",
                "TRACKNUMBER",
                "TRACKTOTAL",
                "DISCNUMBER",
                "DISCTOTAL",
                "GENRE",
                "MEDIA",
                "CATALOGNUMBER",
                "RELEASESTATUS",
                "RELEASETYPE",
                "RELEASETYPE",
                "RELEASECOUNTRY",
                "SCRIPT",
                "LANGUAGE",
                "BARCODE",
                "ASIN",
                "MUSICBRAINZ_TRACKID",
                "MUSICBRAINZ_RELEASETRACKID",
                "MUSICBRAINZ_ALBUMID",
                "MUSICBRAINZ_ARTISTID",
                "MUSICBRAINZ_ALBUMARTISTID",
                "MUSICBRAINZ_RELEASEGROUPID",
                "MUSICBRAINZ_DISCID",
            ]
        );
        // the injected (lofty-gap) keys carry their values
        let comments = raw_vorbis_comments(&path);
        let get = |k: &str| {
            comments
                .iter()
                .find(|(kk, _)| kk == k)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get("ORIGINALYEAR"), Some("1998"));
        assert_eq!(get("RELEASESTATUS"), Some("official"));
        assert_eq!(get("ASIN"), Some("B00004ZOY1"));
        assert_eq!(
            get("MUSICBRAINZ_DISCID"),
            Some("p1.FR9JSVzAUta7tApFEMqdaRc4-")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
