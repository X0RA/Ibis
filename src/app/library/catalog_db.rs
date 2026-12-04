//! Persistent WAL-mode SQLite catalog store for scan metadata cache, user edits,
//! first-seen (`added_at`) timestamps, and perceptual-hash signatures.
//!
//! On platforms without `rusqlite` (Windows), callers fall back cleanly to the
//! existing file-based storage without requiring extra Cargo dependencies.

use crate::media::ScanCache;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StoredEdit {
    pub rating: Option<i32>,
    pub rejected: Option<bool>,
    pub rotation: i32,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod imp {
    use super::*;
    use crate::media::{ExifDecoder, ImageEntry, ScanFilter};
    use chrono::{DateTime, Utc};
    use rusqlite::{Connection, OpenFlags, OptionalExtension, params, types::Value as SqlValue};
    use serde::{Deserialize, Serialize};
    use serde_json::Value;
    use std::{
        cell::RefCell,
        sync::{
            Arc, Mutex, OnceLock,
            atomic::{AtomicU64, Ordering},
        },
    };

    const SCAN_CACHE_SCHEMA_VERSION: i64 = 3;
    const QUERY_CHUNK_SIZE: usize = 400;
    const SCAN_CACHE_MAX_ROWS: i64 = 250_000;
    const PHASH_CACHE_MAX_ROWS: i64 = 100_000;

    static SCAN_STORE_COUNT: AtomicU64 = AtomicU64::new(0);
    static PHASH_STORE_COUNT: AtomicU64 = AtomicU64::new(0);

    #[derive(Serialize, Deserialize)]
    struct CachedScanEntry {
        format: String,
        orientation: u8,
        video: bool,
        date_secs: Option<i64>,
        date_subsec_nanos: u32,
        source: String,
        metadata: Value,
    }

    fn intern_source(s: &str) -> &'static str {
        match s {
            "EXIF capture date" => "EXIF capture date",
            "EXIF digitized date" => "EXIF digitized date",
            "File timestamp" => "File timestamp",
            "File modified" => "File modified",
            "Unknown" => "Unknown",
            _ => "Unknown",
        }
    }

    fn decoder_filter_key(decoder: ExifDecoder, scan_filter: ScanFilter) -> i64 {
        let dec = match decoder {
            ExifDecoder::Auto => 0,
            ExifDecoder::Rust => 1,
            ExifDecoder::Exiftool => 2,
            ExifDecoder::Exiv2 => 3,
        };
        let flt = match scan_filter {
            ScanFilter::MagicBytes => 0,
            ScanFilter::Extension => 1,
        };
        dec * 2 + flt
    }

    fn db_path() -> PathBuf {
        crate::paths::data_dir().join("catalog.sqlite3")
    }

    fn migrate_schema(conn: &mut Connection) -> rusqlite::Result<()> {
        // Migrate v1 `edits` table (where rating/rejected were NOT NULL) to nullable columns
        // so rotation-only records never override embedded EXIF ratings.
        let mut rating_notnull = false;
        {
            let mut stmt = conn.prepare("PRAGMA table_info(edits)")?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(1)?, r.get::<_, i64>(3)?)))?;
            for row in rows.flatten() {
                if row.0 == "rating" && row.1 != 0 {
                    rating_notnull = true;
                }
            }
        }
        if rating_notnull {
            let tx = conn.transaction()?;
            tx.execute_batch(
                "ALTER TABLE edits RENAME TO edits_v1;
                 CREATE TABLE edits (
                     path_key TEXT PRIMARY KEY,
                     rating INTEGER,
                     rejected INTEGER,
                     rotation INTEGER NOT NULL
                 );
                 INSERT INTO edits (path_key, rating, rejected, rotation)
                     SELECT path_key, rating, rejected, rotation FROM edits_v1;
                 DROP TABLE edits_v1;",
            )?;
            tx.commit()?;
        }

        // Recreate v1 `scan_cache` (regenerable cache) if it lacks `stamp` / `updated_at`.
        let mut has_stamp = false;
        let mut has_updated_at = false;
        {
            let mut stmt = conn.prepare("PRAGMA table_info(scan_cache)")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
            for name in rows.flatten() {
                if name == "stamp" {
                    has_stamp = true;
                } else if name == "updated_at" {
                    has_updated_at = true;
                }
            }
        }
        if !has_stamp || !has_updated_at {
            conn.execute_batch(
                "DROP TABLE IF EXISTS scan_cache;
                 CREATE TABLE scan_cache (
                     path TEXT NOT NULL,
                     decoder INTEGER NOT NULL,
                     schema_version INTEGER NOT NULL,
                     size INTEGER NOT NULL,
                     mtime_ns INTEGER NOT NULL,
                     stamp INTEGER NOT NULL,
                     entry_json TEXT NOT NULL,
                     updated_at INTEGER NOT NULL,
                     PRIMARY KEY (path, decoder)
                 );
                 CREATE INDEX IF NOT EXISTS idx_scan_cache_updated_at
                     ON scan_cache(updated_at DESC);",
            )?;
        }
        Ok(())
    }

    fn open_db() -> Option<Connection> {
        let dir = crate::paths::data_dir();
        std::fs::create_dir_all(&dir).ok()?;
        let mut conn = Connection::open(db_path()).ok()?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA temp_store = MEMORY;
             PRAGMA busy_timeout = 5000;
             CREATE TABLE IF NOT EXISTS scan_cache (
                 path TEXT NOT NULL,
                 decoder INTEGER NOT NULL,
                 schema_version INTEGER NOT NULL,
                 size INTEGER NOT NULL,
                 mtime_ns INTEGER NOT NULL,
                 stamp INTEGER NOT NULL,
                 entry_json TEXT NOT NULL,
                 updated_at INTEGER NOT NULL,
                 PRIMARY KEY (path, decoder)
             );
             CREATE TABLE IF NOT EXISTS edits (
                 path_key TEXT PRIMARY KEY,
                 rating INTEGER,
                 rejected INTEGER,
                 rotation INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS added (
                 path_key TEXT PRIMARY KEY,
                 added_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS phash_cache (
                 path TEXT PRIMARY KEY,
                 size INTEGER NOT NULL,
                 mtime_ns INTEGER NOT NULL,
                 is_video INTEGER NOT NULL,
                 payload_json TEXT NOT NULL,
                 updated_at INTEGER NOT NULL
             );",
        )
        .ok()?;
        migrate_schema(&mut conn).ok()?;
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_scan_cache_updated_at
                 ON scan_cache(updated_at DESC);
             CREATE INDEX IF NOT EXISTS idx_phash_updated_at
                 ON phash_cache(updated_at DESC);",
        )
        .ok()?;
        Some(conn)
    }

    fn db() -> Option<&'static Mutex<Connection>> {
        static DB: OnceLock<Option<Mutex<Connection>>> = OnceLock::new();
        DB.get_or_init(|| open_db().map(Mutex::new)).as_ref()
    }

    thread_local! {
        static READ_CONN: RefCell<Option<Connection>> = const { RefCell::new(None) };
    }

    /// Executes a read-only query on a thread-local WAL reader connection so background
    /// scans and duplicate lookups never contend with UI-thread writes on the writer mutex.
    fn with_reader<T>(f: impl FnOnce(&Connection) -> T) -> Option<T> {
        // Ensure schema and WAL mode have been initialized first.
        db()?;
        READ_CONN.with(|slot| {
            let mut borrow = slot.borrow_mut();
            if borrow.is_none() {
                let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
                let conn = Connection::open_with_flags(db_path(), flags).ok()?;
                let _ = conn.execute_batch(
                    "PRAGMA query_only = ON;
                     PRAGMA temp_store = MEMORY;
                     PRAGMA busy_timeout = 5000;",
                );
                *borrow = Some(conn);
            }
            borrow.as_ref().map(f)
        })
    }

    fn placeholders(count: usize) -> String {
        let mut s = String::with_capacity(count * 2);
        for i in 0..count {
            if i > 0 {
                s.push(',');
            }
            s.push('?');
        }
        s
    }

    pub struct SqliteScanCache;

    impl ScanCache for SqliteScanCache {
        fn load_batch(
            &self,
            items: &[(PathBuf, u64, i128, u64)],
            decoder: ExifDecoder,
            scan_filter: ScanFilter,
        ) -> HashMap<PathBuf, ImageEntry> {
            let mut out = HashMap::new();
            if items.is_empty() {
                return out;
            }
            let dec = decoder_filter_key(decoder, scan_filter);
            // Lookup map from UTF-8 path string to expected (PathBuf, size, mtime_ns, stamp).
            let mut expected: HashMap<&str, (&PathBuf, u64, i128, u64)> =
                HashMap::with_capacity(items.len());
            let mut path_strs: Vec<&str> = Vec::with_capacity(items.len());
            for (path, size, mtime_ns, stamp) in items {
                if let Some(s) = path.to_str()
                    && expected
                        .insert(s, (path, *size, *mtime_ns, *stamp))
                        .is_none()
                {
                    path_strs.push(s);
                }
            }
            if path_strs.is_empty() {
                return out;
            }

            // Read raw JSON strings in chunked IN(...) queries without holding the writer lock,
            // then deserialize JSON outside SQLite completely.
            let raw_rows: Vec<(PathBuf, u64, i128, String)> = with_reader(|conn| {
                let mut rows_out = Vec::new();
                for chunk in path_strs.chunks(QUERY_CHUNK_SIZE) {
                    let sql = format!(
                        "SELECT path, size, mtime_ns, stamp, schema_version, entry_json
                         FROM scan_cache
                         WHERE decoder = ? AND path IN ({})",
                        placeholders(chunk.len())
                    );
                    let Ok(mut stmt) = conn.prepare(&sql) else {
                        continue;
                    };
                    let mut params_vec: Vec<SqlValue> = Vec::with_capacity(chunk.len() + 1);
                    params_vec.push(SqlValue::Integer(dec));
                    for &p in chunk {
                        params_vec.push(SqlValue::Text(p.to_owned()));
                    }
                    let Ok(mut rows) = stmt.query(rusqlite::params_from_iter(params_vec)) else {
                        continue;
                    };
                    while let Ok(Some(r)) = rows.next() {
                        let Ok(path_s) = r.get::<_, String>(0) else {
                            continue;
                        };
                        let Some(&(path_buf, size, mtime_ns, stamp)) =
                            expected.get(path_s.as_str())
                        else {
                            continue;
                        };
                        let Ok(c_size) = r.get::<_, i64>(1) else {
                            continue;
                        };
                        let Ok(c_mtime) = r.get::<_, i64>(2) else {
                            continue;
                        };
                        let Ok(c_stamp) = r.get::<_, i64>(3) else {
                            continue;
                        };
                        let Ok(c_ver) = r.get::<_, i64>(4) else {
                            continue;
                        };
                        let Ok(mtime_i) = i64::try_from(mtime_ns) else {
                            continue;
                        };
                        if c_size != size as i64
                            || c_mtime != mtime_i
                            || c_stamp != stamp as i64
                            || c_ver != SCAN_CACHE_SCHEMA_VERSION
                        {
                            continue;
                        }
                        if let Ok(json_str) = r.get::<_, String>(5) {
                            rows_out.push((path_buf.clone(), size, mtime_ns, json_str));
                        }
                    }
                }
                rows_out
            })
            .unwrap_or_default();

            for (path, size, mtime_ns, json_str) in raw_rows {
                if let Ok(cached) = serde_json::from_str::<CachedScanEntry>(&json_str) {
                    let date = cached.date_secs.and_then(|secs| {
                        DateTime::<Utc>::from_timestamp(secs, cached.date_subsec_nanos)
                    });
                    out.insert(
                        path.clone(),
                        ImageEntry {
                            path,
                            format: cached.format,
                            orientation: cached.orientation,
                            video: cached.video,
                            date,
                            metadata: Arc::new(cached.metadata),
                            source: intern_source(&cached.source),
                            file_size: Some(size),
                            mtime_ns: Some(mtime_ns),
                        },
                    );
                }
            }
            out
        }

        fn store_batch(
            &self,
            entries: &[ImageEntry],
            stamps: &HashMap<PathBuf, u64>,
            decoder: ExifDecoder,
            scan_filter: ScanFilter,
        ) {
            if entries.is_empty() {
                return;
            }
            let dec = decoder_filter_key(decoder, scan_filter);
            let now = Utc::now().timestamp();
            // Serialize JSON before acquiring the writer mutex.
            let mut prepared: Vec<(&str, i64, i64, i64, String)> =
                Vec::with_capacity(entries.len());
            for entry in entries {
                let Some(path_str) = entry.path.to_str() else {
                    continue;
                };
                let (Some(size), Some(mtime_ns)) = (entry.file_size, entry.mtime_ns) else {
                    continue;
                };
                let Ok(mtime_i) = i64::try_from(mtime_ns) else {
                    continue;
                };
                let stamp = stamps.get(&entry.path).copied().unwrap_or(0) as i64;
                let cached = CachedScanEntry {
                    format: entry.format.clone(),
                    orientation: entry.orientation,
                    video: entry.video,
                    date_secs: entry.date.map(|d| d.timestamp()),
                    date_subsec_nanos: entry.date.map(|d| d.timestamp_subsec_nanos()).unwrap_or(0),
                    source: entry.source.to_owned(),
                    metadata: (*entry.metadata).clone(),
                };
                if let Ok(json_str) = serde_json::to_string(&cached) {
                    prepared.push((path_str, size as i64, mtime_i, stamp, json_str));
                }
            }
            if prepared.is_empty() {
                return;
            }
            let Some(mutex) = db() else {
                return;
            };
            let Ok(mut conn) = mutex.lock() else {
                return;
            };
            let Ok(tx) = conn.transaction() else {
                return;
            };
            let write_res: rusqlite::Result<()> = (|| {
                let mut stmt = tx.prepare_cached(
                    "INSERT INTO scan_cache
                         (path, decoder, schema_version, size, mtime_ns, stamp, entry_json, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT(path, decoder) DO UPDATE SET
                         schema_version = excluded.schema_version,
                         size = excluded.size,
                         mtime_ns = excluded.mtime_ns,
                         stamp = excluded.stamp,
                         entry_json = excluded.entry_json,
                         updated_at = excluded.updated_at",
                )?;
                for (path_str, size_i, mtime_i, stamp_i, json_str) in &prepared {
                    stmt.execute(params![
                        path_str,
                        dec,
                        SCAN_CACHE_SCHEMA_VERSION,
                        size_i,
                        mtime_i,
                        stamp_i,
                        json_str,
                        now,
                    ])?;
                }
                if SCAN_STORE_COUNT
                    .fetch_add(1, Ordering::Relaxed)
                    .is_multiple_of(16)
                {
                    tx.execute(
                        "DELETE FROM scan_cache WHERE rowid IN (
                             SELECT rowid FROM scan_cache
                             ORDER BY updated_at DESC
                             LIMIT -1 OFFSET ?1
                         )",
                        params![SCAN_CACHE_MAX_ROWS],
                    )?;
                }
                Ok(())
            })();
            if write_res.is_ok() {
                let _ = tx.commit();
            }
        }
    }

    pub fn scan_cache() -> Option<&'static dyn ScanCache> {
        static INSTANCE: SqliteScanCache = SqliteScanCache;
        db().map(|_| &INSTANCE as &dyn ScanCache)
    }

    /// Evicts cached scan rows for `path` across all decoders (e.g. after ExifTool writes).
    pub fn invalidate_scan_cache(path: &Path) {
        let Some(path_str) = path.to_str() else {
            return;
        };
        if let Some(mutex) = db()
            && let Ok(conn) = mutex.lock()
        {
            let _ = conn.execute("DELETE FROM scan_cache WHERE path = ?1", params![path_str]);
        }
    }

    fn decode_stored_edit(r: &rusqlite::Row<'_>) -> rusqlite::Result<StoredEdit> {
        let rating: Option<i32> = r.get(0)?;
        let rejected: Option<i64> = r.get(1)?;
        let rotation: i32 = r.get(2)?;
        Ok(StoredEdit {
            rating,
            rejected: rejected.map(|v| v != 0),
            rotation,
        })
    }

    pub fn load_edit(path_key: &str) -> Option<StoredEdit> {
        with_reader(|conn| {
            let mut stmt = conn
                .prepare_cached("SELECT rating, rejected, rotation FROM edits WHERE path_key = ?1")
                .ok()?;
            stmt.query_row(params![path_key], decode_stored_edit)
                .optional()
                .ok()
                .flatten()
        })
        .flatten()
    }

    pub fn load_edits_batch(keys: &[String]) -> HashMap<String, StoredEdit> {
        let mut out = HashMap::new();
        if keys.is_empty() {
            return out;
        }
        with_reader(|conn| {
            for chunk in keys.chunks(QUERY_CHUNK_SIZE) {
                let sql = format!(
                    "SELECT path_key, rating, rejected, rotation
                     FROM edits
                     WHERE path_key IN ({})",
                    placeholders(chunk.len())
                );
                let Ok(mut stmt) = conn.prepare(&sql) else {
                    continue;
                };
                let params_iter = chunk.iter().map(|k| SqlValue::Text(k.clone()));
                let Ok(mut rows) = stmt.query(rusqlite::params_from_iter(params_iter)) else {
                    continue;
                };
                while let Ok(Some(r)) = rows.next() {
                    if let (Ok(k), Ok(rating), Ok(rejected), Ok(rotation)) = (
                        r.get::<_, String>(0),
                        r.get::<_, Option<i32>>(1),
                        r.get::<_, Option<i64>>(2),
                        r.get::<_, i32>(3),
                    ) {
                        out.insert(
                            k,
                            StoredEdit {
                                rating,
                                rejected: rejected.map(|v| v != 0),
                                rotation,
                            },
                        );
                    }
                }
            }
        });
        out
    }

    pub fn save_edit(path_key: &str, edit: StoredEdit) -> Result<(), String> {
        let Some(mutex) = db() else {
            return Err("Catalog database unavailable".into());
        };
        let conn = mutex.lock().map_err(|e| e.to_string())?;
        conn.execute(
            "INSERT INTO edits (path_key, rating, rejected, rotation)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(path_key) DO UPDATE SET
                 rating = excluded.rating,
                 rejected = excluded.rejected,
                 rotation = excluded.rotation",
            params![
                path_key,
                edit.rating,
                edit.rejected.map(i64::from),
                edit.rotation,
            ],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn save_rotation(path_key: &str, rotation: i32) -> Result<(), String> {
        let Some(mutex) = db() else {
            return Err("Catalog database unavailable".into());
        };
        let conn = mutex.lock().map_err(|e| e.to_string())?;
        conn.execute(
            "INSERT INTO edits (path_key, rating, rejected, rotation)
             VALUES (?1, NULL, NULL, ?2)
             ON CONFLICT(path_key) DO UPDATE SET rotation = excluded.rotation",
            params![path_key, rotation],
        )
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn reset_rotation(path_key: &str) {
        if let Some(mutex) = db()
            && let Ok(conn) = mutex.lock()
        {
            let _ = conn.execute(
                "UPDATE edits SET rotation = 0 WHERE path_key = ?1",
                params![path_key],
            );
        }
    }

    pub fn has_edit_or_added(path_key: &str) -> (bool, bool) {
        with_reader(|conn| {
            let has_edit = conn
                .prepare_cached("SELECT 1 FROM edits WHERE path_key = ?1")
                .ok()
                .and_then(|mut s| s.query_row(params![path_key], |_| Ok(())).optional().ok())
                .flatten()
                .is_some();
            let has_added = conn
                .prepare_cached("SELECT 1 FROM added WHERE path_key = ?1")
                .ok()
                .and_then(|mut s| s.query_row(params![path_key], |_| Ok(())).optional().ok())
                .flatten()
                .is_some();
            (has_edit, has_added)
        })
        .unwrap_or((false, false))
    }

    pub fn delete_edit(path_key: &str) {
        if let Some(mutex) = db()
            && let Ok(conn) = mutex.lock()
        {
            let _ = conn.execute("DELETE FROM edits WHERE path_key = ?1", params![path_key]);
        }
    }

    pub fn delete_added(path_key: &str) {
        if let Some(mutex) = db()
            && let Ok(conn) = mutex.lock()
        {
            let _ = conn.execute("DELETE FROM added WHERE path_key = ?1", params![path_key]);
        }
    }

    pub fn load_or_create_added_batch(
        items: &[(PathBuf, String)],
        legacy_dir: &Path,
    ) -> HashMap<PathBuf, Option<i64>> {
        if items.is_empty() {
            return HashMap::new();
        }
        // First do a lock-free chunked read of all existing keys.
        let mut existing_by_key: HashMap<String, i64> = HashMap::with_capacity(items.len());
        with_reader(|conn| {
            for chunk in items.chunks(QUERY_CHUNK_SIZE) {
                let sql = format!(
                    "SELECT path_key, added_at FROM added WHERE path_key IN ({})",
                    placeholders(chunk.len())
                );
                let Ok(mut stmt) = conn.prepare(&sql) else {
                    continue;
                };
                let params_iter = chunk.iter().map(|(_, k)| SqlValue::Text(k.clone()));
                let Ok(mut rows) = stmt.query(rusqlite::params_from_iter(params_iter)) else {
                    continue;
                };
                while let Ok(Some(r)) = rows.next() {
                    if let (Ok(k), Ok(ts)) = (r.get::<_, String>(0), r.get::<_, i64>(1)) {
                        existing_by_key.insert(k, ts);
                    }
                }
            }
        });

        let mut missing: Vec<(&PathBuf, &str)> = Vec::new();
        let mut out = HashMap::with_capacity(items.len());
        for (path, key) in items {
            if let Some(&ts) = existing_by_key.get(key) {
                out.insert(path.clone(), Some(ts));
            } else {
                missing.push((path, key.as_str()));
            }
        }
        if missing.is_empty() {
            return out;
        }

        // Check whether legacy `added/` directory exists at all before probing legacy files.
        let legacy_exists = legacy_dir.is_dir();
        let now = Utc::now().timestamp_micros();
        let mut to_insert: Vec<(&PathBuf, &str, i64)> = Vec::with_capacity(missing.len());
        for (path, key) in missing {
            let legacy_ts = if legacy_exists {
                std::fs::read_to_string(legacy_dir.join(key))
                    .ok()
                    .and_then(|s| s.trim().parse::<i64>().ok())
            } else {
                None
            };
            to_insert.push((path, key, legacy_ts.unwrap_or(now)));
        }

        let Some(mutex) = db() else {
            return out;
        };
        let Ok(mut conn) = mutex.lock() else {
            return out;
        };
        let Ok(tx) = conn.transaction() else {
            return out;
        };
        let mut inserted_vals: Vec<(PathBuf, i64)> = Vec::with_capacity(to_insert.len());
        let write_res: rusqlite::Result<()> = (|| {
            let mut ins = tx.prepare_cached(
                "INSERT OR IGNORE INTO added (path_key, added_at) VALUES (?1, ?2)",
            )?;
            let mut sel = tx.prepare_cached("SELECT added_at FROM added WHERE path_key = ?1")?;
            for (path, key, ts) in &to_insert {
                ins.execute(params![key, ts])?;
                let actual: i64 = sel.query_row(params![key], |r| r.get(0))?;
                inserted_vals.push(((*path).clone(), actual));
            }
            Ok(())
        })();
        if write_res.is_err() || tx.commit().is_err() {
            return out;
        }
        for (path, ts) in inserted_vals {
            out.insert(path, Some(ts));
        }
        out
    }

    pub fn migrate_records(src_key: &str, dst_key: &str, is_copy: bool) -> (bool, bool) {
        let Some(mutex) = db() else {
            return (false, false);
        };
        let Ok(mut conn) = mutex.lock() else {
            return (false, false);
        };
        let Ok(tx) = conn.transaction() else {
            return (false, false);
        };
        let res: rusqlite::Result<(bool, bool)> = (|| {
            let mut created_edit = false;
            let mut created_added = false;
            let src_edit: Option<StoredEdit> = tx
                .query_row(
                    "SELECT rating, rejected, rotation FROM edits WHERE path_key = ?1",
                    params![src_key],
                    decode_stored_edit,
                )
                .optional()?;
            let dst_has_edit: bool = tx
                .query_row(
                    "SELECT 1 FROM edits WHERE path_key = ?1",
                    params![dst_key],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if is_copy {
                if let Some(edit) = src_edit
                    && !dst_has_edit
                {
                    tx.execute(
                        "INSERT INTO edits (path_key, rating, rejected, rotation)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![
                            dst_key,
                            edit.rating,
                            edit.rejected.map(i64::from),
                            edit.rotation,
                        ],
                    )?;
                    created_edit = true;
                }
            } else if let Some(edit) = src_edit {
                tx.execute(
                    "INSERT INTO edits (path_key, rating, rejected, rotation)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(path_key) DO UPDATE SET
                         rating = excluded.rating,
                         rejected = excluded.rejected,
                         rotation = excluded.rotation",
                    params![
                        dst_key,
                        edit.rating,
                        edit.rejected.map(i64::from),
                        edit.rotation,
                    ],
                )?;
                tx.execute("DELETE FROM edits WHERE path_key = ?1", params![src_key])?;
            } else if dst_has_edit {
                tx.execute("DELETE FROM edits WHERE path_key = ?1", params![dst_key])?;
            }

            let src_added: Option<i64> = tx
                .query_row(
                    "SELECT added_at FROM added WHERE path_key = ?1",
                    params![src_key],
                    |r| r.get(0),
                )
                .optional()?;
            let dst_has_added: bool = tx
                .query_row(
                    "SELECT 1 FROM added WHERE path_key = ?1",
                    params![dst_key],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if is_copy {
                if let Some(ts) = src_added
                    && !dst_has_added
                {
                    tx.execute(
                        "INSERT INTO added (path_key, added_at) VALUES (?1, ?2)",
                        params![dst_key, ts],
                    )?;
                    created_added = true;
                }
            } else if let Some(ts) = src_added {
                tx.execute(
                    "INSERT INTO added (path_key, added_at) VALUES (?1, ?2)
                     ON CONFLICT(path_key) DO UPDATE SET added_at = excluded.added_at",
                    params![dst_key, ts],
                )?;
                tx.execute("DELETE FROM added WHERE path_key = ?1", params![src_key])?;
            } else if dst_has_added {
                tx.execute("DELETE FROM added WHERE path_key = ?1", params![dst_key])?;
            }
            Ok((created_edit, created_added))
        })();

        match res {
            Ok(flags) if tx.commit().is_ok() => flags,
            _ => (false, false),
        }
    }

    pub fn phash_load_batch(items: &[(String, u64, i128, bool)]) -> HashMap<String, String> {
        let mut out = HashMap::new();
        if items.is_empty() {
            return out;
        }
        let mut expected: HashMap<&str, (u64, i128, bool)> = HashMap::with_capacity(items.len());
        let mut paths: Vec<&str> = Vec::with_capacity(items.len());
        for (path, size, mtime_ns, is_video) in items {
            if expected
                .insert(path.as_str(), (*size, *mtime_ns, *is_video))
                .is_none()
            {
                paths.push(path.as_str());
            }
        }
        with_reader(|conn| {
            for chunk in paths.chunks(QUERY_CHUNK_SIZE) {
                let sql = format!(
                    "SELECT path, size, mtime_ns, is_video, payload_json
                     FROM phash_cache
                     WHERE path IN ({})",
                    placeholders(chunk.len())
                );
                let Ok(mut stmt) = conn.prepare(&sql) else {
                    continue;
                };
                let params_iter = chunk.iter().map(|&p| SqlValue::Text(p.to_owned()));
                let Ok(mut rows) = stmt.query(rusqlite::params_from_iter(params_iter)) else {
                    continue;
                };
                while let Ok(Some(r)) = rows.next() {
                    let Ok(path_s) = r.get::<_, String>(0) else {
                        continue;
                    };
                    let Some(&(size, mtime_ns, is_video)) = expected.get(path_s.as_str()) else {
                        continue;
                    };
                    let Ok(mtime_i) = i64::try_from(mtime_ns) else {
                        continue;
                    };
                    let (Ok(c_size), Ok(c_mtime), Ok(c_vid), Ok(payload)) = (
                        r.get::<_, i64>(1),
                        r.get::<_, i64>(2),
                        r.get::<_, i64>(3),
                        r.get::<_, String>(4),
                    ) else {
                        continue;
                    };
                    if c_size == size as i64 && c_mtime == mtime_i && (c_vid != 0) == is_video {
                        out.insert(path_s, payload);
                    }
                }
            }
        });
        out
    }

    pub fn phash_upsert_batch(items: &[(String, u64, i128, bool, String)]) {
        if items.is_empty() {
            return;
        }
        let Some(mutex) = db() else {
            return;
        };
        let Ok(mut conn) = mutex.lock() else {
            return;
        };
        let Ok(tx) = conn.transaction() else {
            return;
        };
        let now = Utc::now().timestamp();
        let write_res: rusqlite::Result<()> = (|| {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO phash_cache (path, size, mtime_ns, is_video, payload_json, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(path) DO UPDATE SET
                     size = excluded.size,
                     mtime_ns = excluded.mtime_ns,
                     is_video = excluded.is_video,
                     payload_json = excluded.payload_json,
                     updated_at = excluded.updated_at",
            )?;
            for (path, size, mtime_ns, is_video, payload) in items {
                if let Ok(mtime_i) = i64::try_from(*mtime_ns) {
                    stmt.execute(params![
                        path,
                        *size as i64,
                        mtime_i,
                        i64::from(*is_video),
                        payload,
                        now,
                    ])?;
                }
            }
            if PHASH_STORE_COUNT
                .fetch_add(1, Ordering::Relaxed)
                .is_multiple_of(8)
            {
                tx.execute(
                    "DELETE FROM phash_cache WHERE path IN (
                         SELECT path FROM phash_cache
                         ORDER BY updated_at DESC
                         LIMIT -1 OFFSET ?1
                     )",
                    params![PHASH_CACHE_MAX_ROWS],
                )?;
            }
            Ok(())
        })();
        if write_res.is_ok() {
            let _ = tx.commit();
        }
    }

    pub fn is_available() -> bool {
        db().is_some()
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod imp {
    use super::*;

    pub fn scan_cache() -> Option<&'static dyn ScanCache> {
        None
    }

    pub fn invalidate_scan_cache(_path: &Path) {}

    pub fn load_edit(_path_key: &str) -> Option<StoredEdit> {
        None
    }

    pub fn load_edits_batch(_keys: &[String]) -> HashMap<String, StoredEdit> {
        HashMap::new()
    }

    pub fn save_edit(_path_key: &str, _edit: StoredEdit) -> Result<(), String> {
        Err("SQLite unavailable".into())
    }

    pub fn save_rotation(_path_key: &str, _rotation: i32) -> Result<(), String> {
        Err("SQLite unavailable".into())
    }

    pub fn reset_rotation(_path_key: &str) {}

    pub fn has_edit_or_added(_path_key: &str) -> (bool, bool) {
        (false, false)
    }

    pub fn delete_edit(_path_key: &str) {}

    pub fn delete_added(_path_key: &str) {}

    pub fn load_or_create_added_batch(
        _items: &[(PathBuf, String)],
        _legacy_dir: &Path,
    ) -> HashMap<PathBuf, Option<i64>> {
        HashMap::new()
    }

    pub fn migrate_records(_src_key: &str, _dst_key: &str, _is_copy: bool) -> (bool, bool) {
        (false, false)
    }

    pub fn phash_load_batch(_items: &[(String, u64, i128, bool)]) -> HashMap<String, String> {
        HashMap::new()
    }

    pub fn phash_upsert_batch(_items: &[(String, u64, i128, bool, String)]) {}

    pub fn is_available() -> bool {
        false
    }
}

pub use imp::*;
