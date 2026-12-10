//! Metadata tagging via [lofty](https://crates.io/crates/lofty).
//!
//! After a track is encoded, its basic metadata (artist, album, title, genre,
//! year, track number/total) is written to the file. lofty auto-detects the
//! container (ID3 for mp3, Vorbis comments for flac/ogg, MP4 ilst for m4a) and
//! maps the fields to the right keys, so the port writes typed fields rather
//! than the original's per-format mutagen branches.

use std::path::{Path, PathBuf};

use lofty::config::{ParseOptions, WriteOptions};
use lofty::file::BoundTaggedFile;
use lofty::picture::{MimeType, Picture, PictureType};
use lofty::prelude::{Accessor, ItemKey, TaggedFileExt};
use lofty::tag::Tag;

use crate::albumart::AlbumArt;
use crate::pipeline::TrackMeta;

/// Write basic metadata tags to an encoded audio file, optionally embedding
/// cover art as the front picture.
///
/// Only non-empty metadata fields are written (so absent values do not
/// clobber existing tags); the track number and total are always set. The
/// container is auto-detected from the file. When `art` is `Some`, it is
/// embedded as a front-cover [`Picture`](lofty::picture::Picture).
pub fn tag_file(
    path: &Path,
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
    let mut tagged = BoundTaggedFile::read_from(file, ParseOptions::new()).map_err(|e| {
        TagError::Parse {
            path: path.to_path_buf(),
            message: e.to_string(),
        }
    })?;

    // ensure there is a primary tag to write into
    if tagged.primary_tag().is_none() {
        let tag_type = tagged.primary_tag_type();
        tagged.insert_tag(Tag::new(tag_type));
    }
    if let Some(tag) = tagged.primary_tag_mut() {
        if !meta.artist.is_empty() {
            tag.set_artist(meta.artist.clone());
        }
        if !meta.title.is_empty() {
            tag.set_title(meta.title.clone());
        }
        if !meta.album.is_empty() {
            tag.set_album(meta.album.clone());
        }
        if !meta.genre.is_empty() {
            tag.set_genre(meta.genre.clone());
        }
        if !meta.year.is_empty() {
            tag.insert_text(ItemKey::Year, meta.year.clone());
        }
        tag.set_track(number);
        tag.set_track_total(total);
        // embed cover art as the front picture (when provided)
        if let Some(art) = art {
            let picture = Picture::unchecked(art.data.clone())
                .pic_type(PictureType::CoverFront)
                .mime_type(MimeType::from_str(&art.mime))
                .build();
            tag.push_picture(picture);
        }
    }

    tagged.save(WriteOptions::default()).map_err(|e| TagError::Write {
        path: path.to_path_buf(),
        message: e.to_string(),
    })?;
    Ok(())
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
        let dir = std::env::temp_dir().join(format!("jackrs-tag-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("track_01.flac");
        write_minimal_flac(&path);

        let meta = TrackMeta {
            artist: "Front 242".into(),
            album: "Headhunter 2000".into(),
            title: "Headhunter 2000 (Empirion mix)".into(),
            genre: "Electro".into(),
            year: "1999".into(),
        };
        tag_file(&path, &meta, 1, 4, None).unwrap();

        // read back and verify
        let tagged = lofty::read_from_path(&path).unwrap();
        let tag = tagged.primary_tag().expect("has a primary tag");
        assert_eq!(tag.artist().as_deref(), Some("Front 242"));
        assert_eq!(tag.album().as_deref(), Some("Headhunter 2000"));
        assert_eq!(tag.title().as_deref(), Some("Headhunter 2000 (Empirion mix)"));
        assert_eq!(tag.genre().as_deref(), Some("Electro"));
        assert_eq!(tag.track(), Some(1));
        assert_eq!(tag.track_total(), Some(4));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tag_file_skips_empty_fields() {
        let dir = std::env::temp_dir().join(format!("jackrs-tag2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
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
        let dir = std::env::temp_dir().join(format!("jackrs-tag3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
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
}