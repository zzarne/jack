//! Provenance database (SQLite): records the artifacts produced per disc/track.
//!
//! Keyed by MusicBrainz disc id; one row per artifact (wav, encoded file, …),
//! carrying the full path, an integrity checksum, the encoder + effective
//! settings, the deletion state, and the derivation source (lineage). The DB is
//! a *provenance log* — it records what happened; resume stays file-based.
//!
//! Stored at `$XDG_DATA_HOME/jack/jack.db` (default `~/.local/share/jack/jack.db`),
//! created on first write. WAL mode so parallel encoder writes don't contend.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rusqlite::{Connection, Row, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// An artifact to record (insert or update by disc id + track number + path).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactRecord {
    pub disc_id: String,
    pub track_number: u32,
    /// Artifact kind: `wav`, the encoder's extension (`flac`, `ogg`, …).
    pub artifact: String,
    /// Full path to the artifact file.
    pub path: String,
    /// sha256 hex digest of the file bytes (integrity).
    pub checksum: Option<String>,
    /// Encoder that produced it (`None` for the raw WAV / DAE artifact).
    pub encoder: Option<String>,
    /// JSON blob of the effective settings that produced it.
    pub settings: Option<String>,
    /// Whether the track is selected for processing (the web UI checkbox);
    /// `None` = unset. Set when the artifact is recorded and on each toggle.
    pub selected: Option<bool>,
    /// Derivation source (lineage): the device/image the WAV was read from, or
    /// the parent artifact this one was encoded from.
    pub parent_path: Option<String>,
}

/// An artifact row as read back from the DB.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactRow {
    pub disc_id: String,
    pub track_number: u32,
    pub artifact: String,
    pub path: String,
    pub checksum: Option<String>,
    pub encoder: Option<String>,
    pub settings: Option<String>,
    /// Upcoming selection feature (`None` = unset / not selected).
    pub selected: Option<bool>,
    pub deleted: bool,
    /// RFC3339 timestamp of the last change (created or deleted).
    pub last_changed: String,
    pub parent_path: Option<String>,
}

/// A release (disc-level) to record for the library. `dir` is the album
/// directory *relative to the workdir root* (so the library is movable); the
/// metadata fields are `None` until MusicBrainz resolves them (a rip without a
/// resolved release still gets a row, displayed by disc id).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseRecord {
    pub disc_id: String,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub year: Option<String>,
    pub genre: Option<String>,
    /// Album directory, workdir-relative (e.g. `Front 242 - Headhunter 2000`;
    /// `.` for a flat layout where the workdir root is the album dir).
    pub dir: String,
    /// Workdir-relative cover-image path. Nullable groundwork — the library
    /// resolves art from the workdir scan for now, so this stays `None`.
    pub art_path: Option<String>,
}

/// A stored release row: the record plus the last-changed timestamp (bumped on
/// every upsert, so "recent" orders by the latest rip of each disc).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseRow {
    #[serde(flatten)]
    pub record: ReleaseRecord,
    pub last_changed: String,
}

/// A stored track-correction row: the durable histogram + positional
/// timeline (JSON) of one track's read, plus when it was written (the
/// staleness marker for the library modal — a row older than the disc's
/// newest artifact means that rip left the track alone).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct CorrRow {
    pub disc_id: String,
    pub track: i64,
    pub counts: String,
    pub timeline: Option<String>,
    pub last_changed: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("database error at {path}: {source}")]
    Sqlite {
        path: PathBuf,
        #[source]
        source: rusqlite::Error,
    },
    #[error("io error at {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
}

/// The provenance database. Methods are synchronous and take `&self` (the
/// connection is behind a mutex); callers on an async runtime should wrap them
/// in `spawn_blocking`. Every write is an upsert keyed by
/// (disc_id, track_number, path), so re-recording an artifact refreshes it.
pub struct Db {
    conn: Mutex<Connection>,
    path: PathBuf,
}

impl Db {
    /// Default DB path: `$XDG_DATA_HOME/jack/jack.db`, falling back to
    /// `~/.local/share/jack/jack.db`.
    pub fn default_path() -> PathBuf {
        Self::data_path_from(
            std::env::var_os("XDG_DATA_HOME").filter(|s| !s.is_empty()),
            std::env::var_os("HOME").filter(|s| !s.is_empty()),
        )
    }

    /// Pure path computation (testable without touching the environment):
    /// `xdg` when set, else `<home>/.local/share`, else `.`.
    fn data_path_from(
        xdg: Option<std::ffi::OsString>,
        home: Option<std::ffi::OsString>,
    ) -> PathBuf {
        let data = xdg.map(PathBuf::from).unwrap_or_else(|| {
            home.map(|h| PathBuf::from(h).join(".local").join("share"))
                .unwrap_or_else(|| PathBuf::from("."))
        });
        data.join("jack").join("jack.db")
    }

    /// Open (creating if needed) the DB at `path`, running the schema migration.
    pub fn open(path: &Path) -> Result<Db, DbError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| DbError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let conn = Connection::open(path).map_err(|source| DbError::Sqlite {
            path: path.to_path_buf(),
            source,
        })?;
        let db = Db {
            conn: Mutex::new(conn),
            path: path.to_path_buf(),
        };
        db.migrate()?;
        Ok(db)
    }

    fn sqlite_err(&self, source: rusqlite::Error) -> DbError {
        DbError::Sqlite {
            path: self.path.clone(),
            source,
        }
    }

    /// Idempotent schema setup: WAL mode + the artifacts table + disc index +
    /// the releases table (disc-level library metadata).
    fn migrate(&self) -> Result<(), DbError> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS artifacts (
                 id           INTEGER PRIMARY KEY AUTOINCREMENT,
                 disc_id      TEXT NOT NULL,
                 track_number INTEGER NOT NULL,
                 artifact     TEXT NOT NULL,
                 path         TEXT NOT NULL,
                 checksum     TEXT,
                 encoder      TEXT,
                 settings     TEXT,
                 selected     INTEGER,
                 deleted      INTEGER NOT NULL DEFAULT 0,
                 last_changed TEXT NOT NULL,
                 parent_path  TEXT,
                 UNIQUE(disc_id, track_number, path)
             );
             CREATE INDEX IF NOT EXISTS idx_artifacts_disc ON artifacts(disc_id);
             CREATE TABLE IF NOT EXISTS releases (
                 disc_id      TEXT PRIMARY KEY,
                 artist       TEXT,
                 album        TEXT,
                 year         TEXT,
                 genre        TEXT,
                 dir          TEXT NOT NULL,
                 art_path     TEXT,
                 last_changed TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS track_corrections (
                 disc_id      TEXT NOT NULL,
                 track_number INTEGER NOT NULL,
                 counts       TEXT NOT NULL,
                 timeline     TEXT,
                 last_changed TEXT,
                 PRIMARY KEY (disc_id, track_number)
             );",
        )
        .map_err(|e| self.sqlite_err(e))?;
        // migration for dbs created before the timeline columns: add them
        // when missing (idempotent; CREATE TABLE IF NOT EXISTS covers fresh
        // dbs)
        for col in ["timeline", "last_changed"] {
            let present: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM pragma_table_info('track_corrections')
                     WHERE name = ?1",
                    params![col],
                    |r| r.get(0),
                )
                .map_err(|e| self.sqlite_err(e))?;
            if present == 0 {
                conn.execute(
                    &format!("ALTER TABLE track_corrections ADD COLUMN {col} TEXT"),
                    [],
                )
                .map_err(|e| self.sqlite_err(e))?;
            }
        }
        Ok(())
    }

    /// Current UTC time as an RFC3339 string.
    fn now_rfc3339() -> String {
        use time::format_description::well_known::Rfc3339;
        time::OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string())
    }

    /// Insert or update an artifact (upsert keyed by disc id + track + path).
    /// Re-recording an existing artifact refreshes its fields and clears a
    /// previous `deleted` flag (the artifact is present again).
    pub fn record_artifact(&self, rec: &ArtifactRecord) -> Result<(), DbError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO artifacts
                 (disc_id, track_number, artifact, path, checksum, encoder,
                  settings, selected, deleted, last_changed, parent_path)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9, ?10)
             ON CONFLICT(disc_id, track_number, path) DO UPDATE SET
                 artifact     = excluded.artifact,
                 checksum     = excluded.checksum,
                 encoder      = excluded.encoder,
                 settings     = excluded.settings,
                 selected     = excluded.selected,
                 deleted      = 0,
                 last_changed = excluded.last_changed,
                 parent_path  = excluded.parent_path",
            params![
                rec.disc_id,
                rec.track_number as i64,
                rec.artifact,
                rec.path,
                rec.checksum,
                rec.encoder,
                rec.settings,
                rec.selected,
                Db::now_rfc3339(),
                rec.parent_path,
            ],
        )
        .map_err(|e| self.sqlite_err(e))?;
        Ok(())
    }

    /// Mark an artifact deleted (`deleted = 1`, `last_changed = now`). A no-op
    /// if no artifact matches (disc id + track number + path).
    pub fn mark_deleted(&self, disc_id: &str, track: u32, path: &str) -> Result<(), DbError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE artifacts SET deleted = 1, last_changed = ?4
             WHERE disc_id = ?1 AND track_number = ?2 AND path = ?3",
            params![disc_id, track as i64, path, Db::now_rfc3339()],
        )
        .map_err(|e| self.sqlite_err(e))?;
        Ok(())
    }

    /// Move an artifact to a new path (used at finalize, when the working name
    /// is renamed to its templated home). A no-op if no artifact matches the
    /// old path — a stale DB entry (no old row) must not disturb the rows at
    /// either path. If another row already occupies the target path (same disc
    /// + track — e.g. a previous rip's file at the templated name), that row is
    /// replaced: the newest artifact at a path wins.
    pub fn rename_artifact(
        &self,
        disc_id: &str,
        track: u32,
        old_path: &str,
        new_path: &str,
    ) -> Result<(), DbError> {
        if old_path == new_path {
            return Ok(()); // already at the target: nothing to rename
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction().map_err(|e| self.sqlite_err(e))?;
        // Only rename when a row exists at old_path: a stale DB entry (no old
        // row) must not delete the row at the target path.
        let old_exists: bool = tx
            .query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM artifacts
                     WHERE disc_id = ?1 AND track_number = ?2 AND path = ?3
                 )",
                params![disc_id, track as i64, old_path],
                |row| row.get::<_, i64>(0).map(|v| v != 0),
            )
            .map_err(|e| self.sqlite_err(e))?;
        if old_exists {
            // replace any existing row at the target path (same disc + track),
            // so the rename can't violate UNIQUE(disc, track, path)
            tx.execute(
                "DELETE FROM artifacts WHERE disc_id = ?1 AND track_number = ?2 AND path = ?3",
                params![disc_id, track as i64, new_path],
            )
            .map_err(|e| self.sqlite_err(e))?;
            tx.execute(
                "UPDATE artifacts SET path = ?4, last_changed = ?5
                 WHERE disc_id = ?1 AND track_number = ?2 AND path = ?3",
                params![disc_id, track as i64, old_path, new_path, Db::now_rfc3339()],
            )
            .map_err(|e| self.sqlite_err(e))?;
        }
        tx.commit().map_err(|e| self.sqlite_err(e))?;
        Ok(())
    }

    /// Set the `selected` flag for every artifact of a disc + track (called
    /// when the user toggles a track's selection, so the DB reflects the
    /// current choice). A no-op if the track has no artifact rows yet (it has
    /// not been ripped).
    pub fn set_selected(&self, disc_id: &str, track: u32, selected: bool) -> Result<(), DbError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE artifacts SET selected = ?3, last_changed = ?4
             WHERE disc_id = ?1 AND track_number = ?2",
            params![disc_id, track as i64, selected as i64, Db::now_rfc3339()],
        )
        .map_err(|e| self.sqlite_err(e))?;
        Ok(())
    }

    /// All artifacts for a disc, ordered by track number then insertion.
    pub fn artifacts_for_disc(&self, disc_id: &str) -> Result<Vec<ArtifactRow>, DbError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT disc_id, track_number, artifact, path, checksum, encoder,
                        settings, selected, deleted, last_changed, parent_path
                 FROM artifacts WHERE disc_id = ?1
                 ORDER BY track_number, id",
            )
            .map_err(|e| self.sqlite_err(e))?;
        let rows = stmt
            .query_map(params![disc_id], map_artifact_row)
            .map_err(|e| self.sqlite_err(e))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| self.sqlite_err(e))
    }

    /// The artifacts for one track of a disc, in chronological order — its
    /// provenance timeline (the DAE wav, then each encoded artifact, …). Empty
    /// when the track has no artifact rows yet (it has not been ripped).
    pub fn track_artifacts(&self, disc_id: &str, track: u32) -> Result<Vec<ArtifactRow>, DbError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT disc_id, track_number, artifact, path, checksum, encoder,
                        settings, selected, deleted, last_changed, parent_path
                 FROM artifacts WHERE disc_id = ?1 AND track_number = ?2
                 ORDER BY id",
            )
            .map_err(|e| self.sqlite_err(e))?;
        let rows = stmt
            .query_map(params![disc_id, track as i64], map_artifact_row)
            .map_err(|e| self.sqlite_err(e))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| self.sqlite_err(e))
    }

    /// The per-track selection state for a disc, derived from the artifact
    /// rows: `(track_number, selected)`. Only tracks with artifact rows appear
    /// (a track never ripped has no stored state). A track counts as selected
    /// if any of its rows is selected (`NULL` counts as selected — the
    /// default); `set_selected` keeps a track's rows consistent, so this is
    /// the disc's stored selection.
    pub fn track_selection(&self, disc_id: &str) -> Result<Vec<(u32, bool)>, DbError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT track_number, MAX(COALESCE(selected, 1)) AS sel
                 FROM artifacts WHERE disc_id = ?1
                 GROUP BY track_number ORDER BY track_number",
            )
            .map_err(|e| self.sqlite_err(e))?;
        let rows = stmt
            .query_map(params![disc_id], |r| {
                let n: i64 = r.get(0)?;
                let sel: i64 = r.get(1)?;
                Ok((n as u32, sel != 0))
            })
            .map_err(|e| self.sqlite_err(e))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| self.sqlite_err(e))
    }

    /// Insert or update a release (upsert keyed by disc id). The metadata
    /// fields use `COALESCE`, so a re-rip whose metadata did not resolve
    /// (`None`) keeps the last known values; `dir` and `last_changed` always
    /// refresh (the layout and recency of this rip run). `art_path` is
    /// `COALESCE` too (a `None` keeps an existing value).
    pub fn upsert_release(&self, rec: &ReleaseRecord) -> Result<(), DbError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO releases
                 (disc_id, artist, album, year, genre, dir, art_path, last_changed)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(disc_id) DO UPDATE SET
                 artist       = COALESCE(excluded.artist, releases.artist),
                 album        = COALESCE(excluded.album, releases.album),
                 year         = COALESCE(excluded.year, releases.year),
                 genre        = COALESCE(excluded.genre, releases.genre),
                 dir          = excluded.dir,
                 art_path     = COALESCE(excluded.art_path, releases.art_path),
                 last_changed = excluded.last_changed",
            params![
                rec.disc_id,
                rec.artist,
                rec.album,
                rec.year,
                rec.genre,
                rec.dir,
                rec.art_path,
                Db::now_rfc3339(),
            ],
        )
        .map_err(|e| self.sqlite_err(e))?;
        Ok(())
    }

    /// All releases, ordered by disc id (the library endpoint re-orders).
    pub fn all_releases(&self) -> Result<Vec<ReleaseRow>, DbError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT disc_id, artist, album, year, genre, dir, art_path, last_changed
                 FROM releases ORDER BY disc_id",
            )
            .map_err(|e| self.sqlite_err(e))?;
        let rows = stmt
            .query_map([], map_release_row)
            .map_err(|e| self.sqlite_err(e))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| self.sqlite_err(e))
    }

    /// Upsert a track's paranoia correction histogram (JSON `[[label,
    /// count], …]`) — the durable record behind the library correction
    /// strips.
    pub fn set_corrections(
        &self,
        disc_id: &str,
        track: u32,
        counts: &str,
        timeline: &str,
    ) -> Result<(), DbError> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO track_corrections
                 (disc_id, track_number, counts, timeline, last_changed)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(disc_id, track_number) DO UPDATE SET
                 counts = ?3, timeline = ?4, last_changed = ?5",
            (disc_id, track as i64, counts, timeline, Db::now_rfc3339()),
        )
        .map_err(|e| self.sqlite_err(e))?;
        Ok(())
    }

    /// One track's correction row (durable histogram + positional timeline),
    /// if present — seeds fresh snapshots so circles/strips survive a reload.
    pub fn correction_for(&self, disc_id: &str, track: u32) -> Option<CorrRow> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT disc_id, track_number, counts, timeline, last_changed
                 FROM track_corrections WHERE disc_id = ?1 AND track_number = ?2",
            )
            .ok()?;
        stmt.query_row(params![disc_id, track as i64], |r| {
            Ok(CorrRow {
                disc_id: r.get(0)?,
                track: r.get(1)?,
                counts: r.get(2)?,
                timeline: r.get(3)?,
                last_changed: r.get(4)?,
            })
        })
        .ok()
    }

    /// All correction rows (durable histogram + positional timeline).
    pub fn all_corrections(&self) -> Result<Vec<CorrRow>, DbError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT disc_id, track_number, counts, timeline, last_changed
                 FROM track_corrections",
            )
            .map_err(|e| self.sqlite_err(e))?;
        let rows = stmt
            .query_map([], |r| {
                Ok(CorrRow {
                    disc_id: r.get(0)?,
                    track: r.get(1)?,
                    counts: r.get(2)?,
                    timeline: r.get(3)?,
                    last_changed: r.get(4)?,
                })
            })
            .map_err(|e| self.sqlite_err(e))?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| self.sqlite_err(e))
    }

    /// The release for one disc, if present.
    pub fn release_for(&self, disc_id: &str) -> Result<Option<ReleaseRow>, DbError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT disc_id, artist, album, year, genre, dir, art_path, last_changed
                 FROM releases WHERE disc_id = ?1",
            )
            .map_err(|e| self.sqlite_err(e))?;
        let mut rows = stmt
            .query_map(params![disc_id], map_release_row)
            .map_err(|e| self.sqlite_err(e))?;
        match rows.next() {
            Some(r) => Ok(Some(r.map_err(|e| self.sqlite_err(e))?)),
            None => Ok(None),
        }
    }
}

/// Map one `releases` row to a [`ReleaseRow`]. Shared by the list and
/// single-disc queries (both select the same columns in the same order).
fn map_release_row(r: &Row) -> rusqlite::Result<ReleaseRow> {
    Ok(ReleaseRow {
        record: ReleaseRecord {
            disc_id: r.get(0)?,
            artist: r.get(1)?,
            album: r.get(2)?,
            year: r.get(3)?,
            genre: r.get(4)?,
            dir: r.get(5)?,
            art_path: r.get(6)?,
        },
        last_changed: r.get(7)?,
    })
}

/// Map one `artifacts` row to an [`ArtifactRow`]. Shared by the per-disc and
/// per-track queries (both select the same columns in the same order), so the
/// row layout is defined once.
fn map_artifact_row(r: &Row) -> rusqlite::Result<ArtifactRow> {
    Ok(ArtifactRow {
        disc_id: r.get(0)?,
        track_number: r.get::<_, i64>(1)? as u32,
        artifact: r.get(2)?,
        path: r.get(3)?,
        checksum: r.get(4)?,
        encoder: r.get(5)?,
        settings: r.get(6)?,
        selected: r.get::<_, Option<i64>>(7)?.map(|v| v != 0),
        deleted: r.get::<_, i64>(8)? != 0,
        last_changed: r.get(9)?,
        parent_path: r.get(10)?,
    })
}

/// sha256 hex digest of a file's bytes (integrity checksum).
pub fn sha256_file(path: &Path) -> Result<String, DbError> {
    let data = std::fs::read(path).map_err(|source| DbError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut hasher = Sha256::new();
    hasher.update(&data);
    Ok(format!("{:x}", hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db(name: &str) -> (Db, PathBuf) {
        let dir = crate::fsafety::test_temp_dir(&format!("db-{name}"));
        let path = dir.join("jack").join("jack.db");
        let db = Db::open(&path).unwrap();
        (db, dir)
    }

    fn rec(disc: &str, track: u32, artifact: &str, path: &str) -> ArtifactRecord {
        ArtifactRecord {
            disc_id: disc.into(),
            track_number: track,
            artifact: artifact.into(),
            path: path.into(),
            checksum: Some("abc123".into()),
            encoder: if artifact == "wav" {
                None
            } else {
                Some("flac".into())
            },
            settings: None,
            selected: Some(true),
            parent_path: None,
        }
    }

    #[test]
    fn open_creates_schema_and_defaults() {
        let (db, dir) = temp_db("open");
        assert!(db.path.exists());
        // the disc index + table exist: a query on an empty DB returns []
        let rows = db.artifacts_for_disc("p1.XXX").unwrap();
        assert!(rows.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn record_and_query_round_trip() {
        let (db, dir) = temp_db("round_trip");
        db.record_artifact(&rec("p1.DISC", 1, "wav", "/w/t1.wav"))
            .unwrap();
        db.record_artifact(&rec("p1.DISC", 1, "flac", "/w/t1.flac"))
            .unwrap();
        let rows = db.artifacts_for_disc("p1.DISC").unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].artifact, "wav");
        assert_eq!(rows[0].track_number, 1);
        assert_eq!(rows[0].encoder, None);
        assert!(!rows[0].deleted);
        assert_eq!(rows[0].checksum.as_deref(), Some("abc123"));
        assert_eq!(rows[1].artifact, "flac");
        assert_eq!(rows[1].encoder.as_deref(), Some("flac"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn record_is_upsert_on_disc_track_path() {
        let (db, dir) = temp_db("upsert");
        db.record_artifact(&rec("p1.D", 1, "flac", "/w/t1.flac"))
            .unwrap();
        // re-record the same key with a new checksum: refreshes, no duplicate
        let mut r = rec("p1.D", 1, "flac", "/w/t1.flac");
        r.checksum = Some("def456".into());
        db.record_artifact(&r).unwrap();
        let rows = db.artifacts_for_disc("p1.D").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].checksum.as_deref(), Some("def456"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mark_deleted_sets_flag_and_timestamp() {
        let (db, dir) = temp_db("delete");
        db.record_artifact(&rec("p1.D", 2, "wav", "/w/t2.wav"))
            .unwrap();
        db.mark_deleted("p1.D", 2, "/w/t2.wav").unwrap();
        let rows = db.artifacts_for_disc("p1.D").unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].deleted);
        assert!(rows[0].last_changed.contains('T'));
        // marking a non-existent artifact is a no-op (no error, no row change)
        db.mark_deleted("p1.D", 2, "/w/nope.wav").unwrap();
        let rows = db.artifacts_for_disc("p1.D").unwrap();
        assert_eq!(rows.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_artifact_moves_path() {
        let (db, dir) = temp_db("rename");
        db.record_artifact(&rec("p1.D", 1, "flac", "/w/track_01.flac"))
            .unwrap();
        db.rename_artifact("p1.D", 1, "/w/track_01.flac", "/w/Album/01.Title.flac")
            .unwrap();
        let rows = db.artifacts_for_disc("p1.D").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path, "/w/Album/01.Title.flac");
        // renaming a non-existent artifact is a no-op
        db.rename_artifact("p1.D", 1, "/w/nope", "/w/x").unwrap();
        let rows = db.artifacts_for_disc("p1.D").unwrap();
        assert_eq!(rows.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_artifact_replaces_existing_target() {
        // re-rip: a previous run's row already sits at the templated path;
        // renaming the working row there replaces it (newest wins) instead of
        // failing on the UNIQUE(disc, track, path) constraint
        let (db, dir) = temp_db("rename-collision");
        db.record_artifact(&rec("p1.D", 1, "flac", "/w/01.Title.flac"))
            .unwrap(); // previous run's row at the templated path
        db.record_artifact(&rec("p1.D", 1, "flac", "/w/track_01.flac"))
            .unwrap(); // this run's working row
        db.rename_artifact("p1.D", 1, "/w/track_01.flac", "/w/01.Title.flac")
            .unwrap();
        let rows = db.artifacts_for_disc("p1.D").unwrap();
        assert_eq!(rows.len(), 1, "the old row at the target is replaced");
        assert_eq!(rows[0].path, "/w/01.Title.flac");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_artifact_stale_entry_keeps_target_row() {
        // checklist #9: a stale DB entry (no row at the old path) must not
        // delete the row at the target path — the rename is a no-op.
        let (db, dir) = temp_db("rename-stale");
        db.record_artifact(&rec("p1.D", 1, "flac", "/w/01.Title.flac"))
            .unwrap(); // an existing row at the target path
        // rename from a path that has no row (a stale entry)
        db.rename_artifact("p1.D", 1, "/w/track_01.flac", "/w/01.Title.flac")
            .unwrap();
        // the target row survives (the stale rename did not delete it)
        let rows = db.artifacts_for_disc("p1.D").unwrap();
        assert_eq!(rows.len(), 1, "the target row survives the stale rename");
        assert_eq!(rows[0].path, "/w/01.Title.flac");
        assert!(!rows[0].deleted);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_artifact_same_path_is_noop() {
        // renaming to the same path leaves the row unchanged (no spurious
        // delete + re-insert)
        let (db, dir) = temp_db("rename-same");
        db.record_artifact(&rec("p1.D", 1, "flac", "/w/track_01.flac"))
            .unwrap();
        db.rename_artifact("p1.D", 1, "/w/track_01.flac", "/w/track_01.flac")
            .unwrap();
        let rows = db.artifacts_for_disc("p1.D").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path, "/w/track_01.flac");
        assert!(!rows[0].deleted);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrections_round_trip() {
        let (db, dir) = temp_db("corrections");
        let _ = &dir;
        db.set_corrections("p1.D", 1, "[[\"read\",9]]", "[[0,[[\"read\",9]]]]")
            .unwrap();
        db.set_corrections(
            "p1.D",
            1,
            "[[\"read\",9],[\"scratch\",2]]",
            "[[0,[[\"read\",9]]],[[3,[[\"scratch\",2]]]]]",
        )
        .unwrap(); // upsert
        db.set_corrections("p1.D", 2, "[[\"read\",4]]", "[[0,[[\"read\",4]]]]")
            .unwrap();
        let mut rows = db.all_corrections().unwrap();
        rows.sort();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].disc_id, "p1.D");
        assert!(rows[0].counts.contains("scratch"));
        // upsert replaced the timeline and stamped last_changed
        assert!(rows[0].timeline.as_deref().unwrap().contains("scratch"));
        assert!(rows[0].last_changed.as_deref().unwrap().ends_with('Z'));
    }

    #[test]
    fn set_selected_updates_track_rows() {
        let (db, dir) = temp_db("set_selected");
        db.record_artifact(&rec("p1.D", 1, "wav", "/w/track_01.wav"))
            .unwrap();
        db.record_artifact(&rec("p1.D", 1, "flac", "/w/track_01.flac"))
            .unwrap();
        db.record_artifact(&rec("p1.D", 2, "flac", "/w/track_02.flac"))
            .unwrap();
        // deselect track 1 → both its rows flip; track 2 is untouched
        db.set_selected("p1.D", 1, false).unwrap();
        let rows = db.artifacts_for_disc("p1.D").unwrap();
        for r in rows.iter().filter(|r| r.track_number == 1) {
            assert_eq!(r.selected, Some(false), "track 1 artifact deselected");
        }
        for r in rows.iter().filter(|r| r.track_number == 2) {
            assert_eq!(
                r.selected,
                Some(true),
                "track 2 untouched (rec defaults selected)"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn track_selection_derives_per_track_state() {
        let (db, dir) = temp_db("track_selection");
        // rec defaults selected=Some(true); toggle track 2 off
        db.record_artifact(&rec("p1.D", 1, "flac", "/w/01.flac"))
            .unwrap();
        db.record_artifact(&rec("p1.D", 2, "flac", "/w/02.flac"))
            .unwrap();
        db.set_selected("p1.D", 2, false).unwrap();
        // track 3 has no rows (never ripped) → absent from the selection
        let sel = db.track_selection("p1.D").unwrap();
        assert_eq!(sel, vec![(1, true), (2, false)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn track_artifacts_returns_one_tracks_timeline() {
        let (db, dir) = temp_db("track_artifacts");
        // track 1: a wav then its encoded flac (two rows, chronological)
        db.record_artifact(&rec("p1.D", 1, "wav", "/w/t1.wav"))
            .unwrap();
        db.record_artifact(&rec("p1.D", 1, "flac", "/w/t1.flac"))
            .unwrap();
        // track 2: one artifact
        db.record_artifact(&rec("p1.D", 2, "flac", "/w/t2.flac"))
            .unwrap();
        // only track 1's rows come back, in insertion order
        let rows = db.track_artifacts("p1.D", 1).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].artifact, "wav");
        assert_eq!(rows[1].artifact, "flac");
        assert!(rows.iter().all(|r| r.track_number == 1));
        // a track with no rows yields an empty timeline (not an error)
        assert!(db.track_artifacts("p1.D", 9).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn re_record_clears_deleted() {
        let (db, dir) = temp_db("re_record");
        db.record_artifact(&rec("p1.D", 1, "flac", "/w/t1.flac"))
            .unwrap();
        db.mark_deleted("p1.D", 1, "/w/t1.flac").unwrap();
        assert!(db.artifacts_for_disc("p1.D").unwrap()[0].deleted);
        // re-recording the same key clears the deleted flag (present again)
        db.record_artifact(&rec("p1.D", 1, "flac", "/w/t1.flac"))
            .unwrap();
        assert!(!db.artifacts_for_disc("p1.D").unwrap()[0].deleted);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sha256_file_matches_known_vector() {
        let dir = crate::fsafety::test_temp_dir("db-sha");
        // "abc" is the canonical sha256 test vector
        let f = dir.join("abc.txt");
        std::fs::write(&f, b"abc").unwrap();
        let digest = sha256_file(&f).unwrap();
        assert_eq!(
            digest,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_path_respects_xdg() {
        // XDG_DATA_HOME set → <xdg>/jack/jack.db
        let p = Db::data_path_from(Some("/xdg/data".into()), Some("/home/tester".into()));
        assert_eq!(p, PathBuf::from("/xdg/data/jack/jack.db"));
        // XDG unset → ~/.local/share/jack/jack.db
        let p = Db::data_path_from(None, Some("/home/tester".into()));
        assert_eq!(p, PathBuf::from("/home/tester/.local/share/jack/jack.db"));
        // both unset → ./jack/jack.db
        let p = Db::data_path_from(None, None);
        assert_eq!(p, PathBuf::from("./jack/jack.db"));
    }

    fn rel(disc: &str, artist: Option<&str>, album: Option<&str>, dir: &str) -> ReleaseRecord {
        ReleaseRecord {
            disc_id: disc.into(),
            artist: artist.map(Into::into),
            album: album.map(Into::into),
            year: None,
            genre: None,
            dir: dir.into(),
            art_path: None,
        }
    }

    #[test]
    fn upsert_release_round_trip() {
        let (db, dir) = temp_db("release_round_trip");
        db.upsert_release(&rel(
            "p1.D",
            Some("Front 242"),
            Some("Headhunter"),
            "Front 242 - Headhunter",
        ))
        .unwrap();
        let all = db.all_releases().unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].record.disc_id, "p1.D");
        assert_eq!(all[0].record.artist.as_deref(), Some("Front 242"));
        assert_eq!(all[0].record.album.as_deref(), Some("Headhunter"));
        assert_eq!(all[0].record.dir, "Front 242 - Headhunter");
        assert!(all[0].last_changed.contains('T'));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn upsert_release_is_keyed_by_disc_and_preserves_metadata() {
        let (db, dir) = temp_db("release_upsert");
        db.upsert_release(&rel(
            "p1.D",
            Some("Artist"),
            Some("Album"),
            "Artist - Album",
        ))
        .unwrap();
        // re-rip with metadata unresolved (None): the row is updated, the
        // known metadata is kept (COALESCE), the dir + timestamp refresh
        db.upsert_release(&rel("p1.D", None, None, "Artist - Album (re-rip)"))
            .unwrap();
        let all = db.all_releases().unwrap();
        assert_eq!(all.len(), 1, "upsert by disc id, no duplicate");
        assert_eq!(
            all[0].record.artist.as_deref(),
            Some("Artist"),
            "metadata preserved"
        );
        assert_eq!(all[0].record.album.as_deref(), Some("Album"));
        assert_eq!(
            all[0].record.dir, "Artist - Album (re-rip)",
            "dir refreshes"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn release_for_finds_one_disc() {
        let (db, dir) = temp_db("release_for");
        db.upsert_release(&rel("p1.A", Some("A"), Some("Album A"), "A - Album A"))
            .unwrap();
        db.upsert_release(&rel("p1.B", Some("B"), Some("Album B"), "B - Album B"))
            .unwrap();
        let a = db.release_for("p1.A").unwrap().unwrap();
        assert_eq!(a.record.disc_id, "p1.A");
        assert_eq!(a.record.album.as_deref(), Some("Album A"));
        assert!(db.release_for("p1.MISSING").unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
