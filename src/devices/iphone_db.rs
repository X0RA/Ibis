//! Shared read-only iPhone Photos.sqlite reader for Hidden-gallery safety and metadata (Linux & macOS).
//! Never opens image, video, or thumbnail files.
use crate::devices::{Capture, Metadata, Origin, Visibility, cache::IoResult};
use rusqlite::{Connection, OpenFlags};
use std::{
    collections::{HashMap, HashSet},
    path::{Component, Path},
    time::Duration,
};

pub struct IphoneIndex {
    assets: HashMap<String, Visibility>,
    metadata: HashMap<String, Metadata>,
}

impl IphoneIndex {
    pub fn read_sqlite(
        path: &Path,
        is_cancelled: impl Fn() -> bool + Send + Sync + Clone + 'static,
    ) -> IoResult<Self> {
        let db = open_read_only(path, is_cancelled.clone()).map_err(|error| {
            format!(
                "Cannot read iPhone hidden-status metadata: {error}. No media has been displayed. Return to Devices and try again."
            )
        })?;
        let (assets, metadata) = read_assets_and_metadata(&db, &is_cancelled).map_err(|error| {
            format!(
                "Cannot read iPhone hidden-status metadata: {error}. No media has been displayed. Return to Devices and try again."
            )
        })?;
        Ok(Self { assets, metadata })
    }

    /// Look up visibility for a relative path like `"DCIM/100APPLE/IMG_0001.HEIC"`.
    /// Fails closed to `Visibility::Unknown` for missing, trashed, or conflicting records.
    pub fn visibility(&self, relative_path: &str) -> Visibility {
        self.assets
            .get(relative_path)
            .copied()
            .unwrap_or(Visibility::Unknown)
    }

    pub fn metadata(&self, relative_path: &str) -> Metadata {
        self.metadata
            .get(relative_path)
            .cloned()
            .unwrap_or_default()
    }
}

pub fn asset_path(directory: &str, name: &str) -> Option<String> {
    let path = Path::new(directory);
    if !directory.starts_with("DCIM/")
        || name.is_empty()
        || name.contains('/')
        || name == "."
        || name == ".."
        || !path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return None;
    }
    Some(path.join(name).to_str()?.to_owned())
}

fn open_read_only(
    path: &Path,
    is_cancelled: impl Fn() -> bool + Send + Sync + 'static,
) -> IoResult<Connection> {
    if is_cancelled() {
        return Err("Canceled".into());
    }
    // Keep normal SQLite journal handling: immutable=1 would ignore a live WAL
    // and could report stale hidden flags. Never create or write the database.
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    connection.busy_timeout(Duration::from_secs(2))?;
    connection.pragma_update(None, "query_only", true)?;
    connection.progress_handler(1000, Some(is_cancelled))?;
    Ok(connection)
}

#[allow(dead_code)]
pub fn read_assets(
    path: &Path,
    is_cancelled: impl Fn() -> bool + Send + Sync + Clone + 'static,
) -> IoResult<HashMap<String, Visibility>> {
    let connection = open_read_only(path, is_cancelled.clone())?;
    let mut query = connection
        .prepare("SELECT ZDIRECTORY, ZFILENAME, ZHIDDEN, ZTRASHEDSTATE FROM ZASSET")
        .map_err(|error| format!("Could not prepare metadata query: {error:?}"))?;
    let mut rows = query.query([])?;
    let mut assets = HashMap::new();
    while let Some(row) = rows
        .next()
        .map_err(|error| format!("Could not read metadata rows: {error:?}"))?
    {
        if is_cancelled() {
            return Err("Canceled".into());
        }
        let directory: Option<String> = row.get(0)?;
        let name: Option<String> = row.get(1)?;
        let hidden: Option<i64> = row.get(2)?;
        let trashed: Option<i64> = row.get(3)?;
        let (Some(directory), Some(name)) = (directory, name) else {
            continue;
        };
        let Some(path) = asset_path(&directory, &name) else {
            continue;
        };
        let visibility = match (hidden, trashed) {
            (Some(0), Some(0)) => Visibility::Normal,
            (Some(1), Some(0)) => Visibility::Hidden,
            _ => Visibility::Unknown,
        };
        assets
            .entry(path)
            .and_modify(|old| {
                if *old != visibility {
                    *old = Visibility::Unknown;
                }
            })
            .or_insert(visibility);
    }
    Ok(assets)
}

#[allow(dead_code)]
pub fn read_metadata(
    path: &Path,
    is_cancelled: impl Fn() -> bool + Send + Sync + Clone + 'static,
) -> IoResult<HashMap<String, Metadata>> {
    let db = open_read_only(path, is_cancelled.clone())?;
    read_metadata_connection(&db, &is_cancelled)
}

fn columns(db: &Connection, table: &str) -> rusqlite::Result<HashSet<String>> {
    db.prepare(&format!("PRAGMA table_info({table})"))?
        .query_map([], |row| row.get(1))?
        .collect()
}

fn read_assets_and_metadata(
    db: &Connection,
    is_cancelled: &impl Fn() -> bool,
) -> IoResult<(HashMap<String, Visibility>, HashMap<String, Metadata>)> {
    let asset = columns(db, "ZASSET")?;
    let additional = columns(db, "ZADDITIONALASSETATTRIBUTES")?;
    let extended = columns(db, "ZEXTENDEDATTRIBUTES")?;
    let mut joins = String::new();
    let mut field = |cols: &HashSet<String>, table: &str, alias: &str, fk: &str, names: &[&str]| {
        let joined = if asset.contains(fk) && cols.contains("Z_PK") {
            joins.push_str(&format!(
                " LEFT JOIN {table} {alias} ON {alias}.Z_PK=a.{fk}"
            ));
            true
        } else if asset.contains("Z_PK") && cols.contains("ZASSET") {
            joins.push_str(&format!(
                " LEFT JOIN {table} {alias} ON {alias}.ZASSET=a.Z_PK"
            ));
            true
        } else {
            false
        };
        names
            .iter()
            .map(|name| {
                if joined && cols.contains(*name) {
                    format!("{alias}.{name}")
                } else {
                    "NULL".into()
                }
            })
            .collect::<Vec<_>>()
    };
    let extra = field(
        &additional,
        "ZADDITIONALASSETATTRIBUTES",
        "b",
        "ZADDITIONALATTRIBUTES",
        &[
            "ZIMPORTEDBY",
            "ZIMPORTEDBYDISPLAYNAME",
            "ZIMPORTEDBYBUNDLEIDENTIFIER",
        ],
    );
    let camera = field(
        &extended,
        "ZEXTENDEDATTRIBUTES",
        "e",
        "ZEXTENDEDATTRIBUTES",
        &["ZCAMERAMAKE", "ZCAMERAMODEL"],
    );
    let asset_field = |name: &str| {
        if asset.contains(name) {
            format!("a.{name}")
        } else {
            "NULL".into()
        }
    };
    let sql = format!(
        "SELECT a.ZDIRECTORY,a.ZFILENAME,a.ZHIDDEN,a.ZTRASHEDSTATE,{},{},{},{},{},{},{} FROM ZASSET a{}",
        asset_field("ZKIND"),
        asset_field("ZKINDSUBTYPE"),
        extra[0],
        extra[1],
        extra[2],
        camera[0],
        camera[1],
        joins
    );
    let mut query = db
        .prepare(&sql)
        .map_err(|error| format!("Could not prepare metadata query: {error:?}"))?;
    let mut rows = query.query([])?;
    let mut assets = HashMap::new();
    let mut metadata_map = HashMap::new();
    while let Some(row) = rows
        .next()
        .map_err(|error| format!("Could not read metadata rows: {error:?}"))?
    {
        if is_cancelled() {
            return Err("Canceled".into());
        }
        let (Some(dir), Some(name)) = (
            row.get::<_, Option<String>>(0)?,
            row.get::<_, Option<String>>(1)?,
        ) else {
            continue;
        };
        let Some(path) = asset_path(&dir, &name) else {
            continue;
        };
        let hidden: Option<i64> = row.get(2)?;
        let trashed: Option<i64> = row.get(3)?;
        let visibility = match (hidden, trashed) {
            (Some(0), Some(0)) => Visibility::Normal,
            (Some(1), Some(0)) => Visibility::Hidden,
            _ => Visibility::Unknown,
        };
        assets
            .entry(path.clone())
            .and_modify(|old| {
                if *old != visibility {
                    *old = Visibility::Unknown;
                }
            })
            .or_insert(visibility);

        let text = |index| -> String {
            row.get::<_, Option<String>>(index)
                .ok()
                .flatten()
                .unwrap_or_default()
                .trim()
                .to_owned()
        };
        let metadata = classify(
            row.get(4).ok().flatten(),
            row.get(5).ok().flatten(),
            row.get(6).ok().flatten(),
            text(7),
            text(8),
            text(9),
            text(10),
        );
        metadata_map
            .entry(path)
            .and_modify(|old| {
                if *old != metadata {
                    *old = Metadata::default();
                }
            })
            .or_insert(metadata);
    }
    Ok((assets, metadata_map))
}

#[allow(dead_code)]
fn read_metadata_connection(
    db: &Connection,
    is_cancelled: &impl Fn() -> bool,
) -> IoResult<HashMap<String, Metadata>> {
    let asset = columns(db, "ZASSET")?;
    let additional = columns(db, "ZADDITIONALASSETATTRIBUTES")?;
    let extended = columns(db, "ZEXTENDEDATTRIBUTES")?;
    let mut joins = String::new();
    let mut field = |cols: &HashSet<String>, table: &str, alias: &str, fk: &str, names: &[&str]| {
        let joined = if asset.contains(fk) && cols.contains("Z_PK") {
            joins.push_str(&format!(
                " LEFT JOIN {table} {alias} ON {alias}.Z_PK=a.{fk}"
            ));
            true
        } else if asset.contains("Z_PK") && cols.contains("ZASSET") {
            joins.push_str(&format!(
                " LEFT JOIN {table} {alias} ON {alias}.ZASSET=a.Z_PK"
            ));
            true
        } else {
            false
        };
        names
            .iter()
            .map(|name| {
                if joined && cols.contains(*name) {
                    format!("{alias}.{name}")
                } else {
                    "NULL".into()
                }
            })
            .collect::<Vec<_>>()
    };
    let extra = field(
        &additional,
        "ZADDITIONALASSETATTRIBUTES",
        "b",
        "ZADDITIONALATTRIBUTES",
        &[
            "ZIMPORTEDBY",
            "ZIMPORTEDBYDISPLAYNAME",
            "ZIMPORTEDBYBUNDLEIDENTIFIER",
        ],
    );
    let camera = field(
        &extended,
        "ZEXTENDEDATTRIBUTES",
        "e",
        "ZEXTENDEDATTRIBUTES",
        &["ZCAMERAMAKE", "ZCAMERAMODEL"],
    );
    let asset_field = |name: &str| {
        if asset.contains(name) {
            format!("a.{name}")
        } else {
            "NULL".into()
        }
    };
    let sql = format!(
        "SELECT a.ZDIRECTORY,a.ZFILENAME,{},{},{},{},{},{},{} FROM ZASSET a{}",
        asset_field("ZKIND"),
        asset_field("ZKINDSUBTYPE"),
        extra[0],
        extra[1],
        extra[2],
        camera[0],
        camera[1],
        joins
    );
    let mut query = db.prepare(&sql)?;
    let mut rows = query.query([])?;
    let mut result = HashMap::new();
    while let Some(row) = rows.next()? {
        if is_cancelled() {
            return Err("Canceled".into());
        }
        let (Some(dir), Some(name)) = (
            row.get::<_, Option<String>>(0)?,
            row.get::<_, Option<String>>(1)?,
        ) else {
            continue;
        };
        let Some(path) = asset_path(&dir, &name) else {
            continue;
        };
        let text = |index| -> String {
            row.get::<_, Option<String>>(index)
                .ok()
                .flatten()
                .unwrap_or_default()
                .trim()
                .to_owned()
        };
        let metadata = classify(
            row.get(2).ok().flatten(),
            row.get(3).ok().flatten(),
            row.get(4).ok().flatten(),
            text(5),
            text(6),
            text(7),
            text(8),
        );
        result
            .entry(path)
            .and_modify(|old| {
                if *old != metadata {
                    *old = Metadata::default();
                }
            })
            .or_insert(metadata);
    }
    Ok(result)
}

fn classify(
    kind: Option<i64>,
    subtype: Option<i64>,
    imported_by: Option<i64>,
    source_app: String,
    source_bundle: String,
    camera_make: String,
    camera_model: String,
) -> Metadata {
    let native = matches!(imported_by, Some(1 | 2));
    let external_camera = !camera_make.is_empty() && !camera_make.eq_ignore_ascii_case("Apple");
    let capture = match (kind, subtype) {
        (Some(0), Some(10)) => Capture::Screenshot,
        (Some(1), Some(103)) => Capture::ScreenRecording,
        _ if native || !camera_make.is_empty() || !camera_model.is_empty() => Capture::Camera,
        _ => Capture::Unknown,
    };
    let origin = if native && !external_camera {
        Origin::NativeCamera
    } else if external_camera || matches!(imported_by, Some(3 | 6 | 8 | 9 | 12)) {
        Origin::Imported
    } else {
        Origin::Unknown
    };
    Metadata {
        capture,
        origin,
        camera_make,
        camera_model,
        source_app,
        source_bundle,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    #[test]
    fn metadata_classification_is_exact_and_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("photos.sqlite");
        let db = Connection::open(&path).unwrap();
        db.pragma_update(None, "journal_mode", "WAL").unwrap();
        db.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        db.execute_batch(
            "CREATE TABLE ZASSET (ZDIRECTORY TEXT, ZFILENAME TEXT, ZHIDDEN INTEGER, ZTRASHEDSTATE INTEGER);
            INSERT INTO ZASSET VALUES
            ('DCIM/100APPLE','normal.HEIC',0,0),
            ('DCIM/100APPLE','hidden.JPG',1,0),
            ('DCIM/100APPLE','trashed.JPG',0,1),
            ('DCIM/100APPLE','null.JPG',NULL,0),
            ('DCIM/100APPLE','conflict.JPG',0,0),
            ('DCIM/100APPLE','conflict.JPG',1,0),
            ('DCIM/../outside','invalid.JPG',0,0);",
        )
        .unwrap();
        let index = IphoneIndex::read_sqlite(&path, || false).unwrap();
        assert_eq!(
            index.visibility("DCIM/100APPLE/normal.HEIC"),
            Visibility::Normal
        );
        assert_eq!(
            index.visibility("DCIM/100APPLE/hidden.JPG"),
            Visibility::Hidden
        );
        for name in [
            "trashed.JPG",
            "null.JPG",
            "conflict.JPG",
            "missing.JPG",
            "normal.MOV",
        ] {
            assert_eq!(
                index.visibility(&format!("DCIM/100APPLE/{name}")),
                Visibility::Unknown
            );
        }
        assert!(!index.assets.contains_key("DCIM/../outside/invalid.JPG"));
        db.execute(
            "UPDATE ZASSET SET ZHIDDEN = 1 WHERE ZFILENAME = 'normal.HEIC'",
            [],
        )
        .unwrap();
        let refreshed = read_assets(&path, || false).unwrap();
        assert_eq!(refreshed["DCIM/100APPLE/normal.HEIC"], Visibility::Hidden);
        let cancel = Arc::new(AtomicBool::new(true));
        let c = cancel.clone();
        assert!(read_assets(&path, move || c.load(Ordering::Relaxed)).is_err());
        db.execute_batch("DROP TABLE ZASSET").unwrap();
        assert!(read_assets(&path, || false).is_err());
    }

    #[test]
    fn native_camera_and_unknown_codes_are_not_guessed_as_imports() {
        let native = classify(
            Some(0),
            Some(0),
            Some(1),
            String::new(),
            String::new(),
            "Apple".into(),
            "Synthetic iPhone".into(),
        );
        assert_eq!(native.origin, Origin::NativeCamera);
        assert_eq!(native.capture, Capture::Camera);
        let unknown = classify(
            Some(0),
            Some(0),
            Some(999),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
        );
        assert_eq!(unknown, Metadata::default());
    }

    #[test]
    fn asset_foreign_keys_take_precedence_over_reverse_links() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE ZASSET(ZDIRECTORY TEXT,ZFILENAME TEXT,ZKIND INTEGER,ZKINDSUBTYPE INTEGER,ZADDITIONALATTRIBUTES INTEGER,ZEXTENDEDATTRIBUTES INTEGER);
            INSERT INTO ZASSET VALUES('DCIM/100APPLE','a.JPG',0,0,7,8);
            CREATE TABLE ZADDITIONALASSETATTRIBUTES(Z_PK INTEGER,ZIMPORTEDBY INTEGER,ZIMPORTEDBYDISPLAYNAME TEXT,ZIMPORTEDBYBUNDLEIDENTIFIER TEXT);
            INSERT INTO ZADDITIONALASSETATTRIBUTES VALUES(7,1,'Camera','com.apple.camera');
            CREATE TABLE ZEXTENDEDATTRIBUTES(Z_PK INTEGER,ZCAMERAMAKE TEXT,ZCAMERAMODEL TEXT);
            INSERT INTO ZEXTENDEDATTRIBUTES VALUES(8,'Apple','Synthetic iPhone');",
        )
        .unwrap();
        let result = read_metadata_connection(&db, &|| false).unwrap();
        assert_eq!(result["DCIM/100APPLE/a.JPG"].origin, Origin::NativeCamera);
        assert_eq!(
            result["DCIM/100APPLE/a.JPG"].camera_model,
            "Synthetic iPhone"
        );
    }

    #[test]
    fn optional_schema_and_exact_metadata_join() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE ZASSET(Z_PK INTEGER, ZDIRECTORY TEXT, ZFILENAME TEXT, ZKIND INTEGER, ZKINDSUBTYPE INTEGER);
            INSERT INTO ZASSET VALUES(1,'DCIM/100APPLE','a.JPG',0,10),(2,'DCIM/100APPLE','b.MOV',1,103),(3,'DCIM/100APPLE','c.JPG',0,0);",
        )
        .unwrap();
        let result = read_metadata_connection(&db, &|| false).unwrap();
        assert_eq!(result["DCIM/100APPLE/a.JPG"].capture, Capture::Screenshot);
        assert_eq!(
            result["DCIM/100APPLE/b.MOV"].capture,
            Capture::ScreenRecording
        );
        assert_eq!(result["DCIM/100APPLE/c.JPG"].origin, Origin::Unknown);
        db.execute_batch(
            "CREATE TABLE ZEXTENDEDATTRIBUTES(ZASSET INTEGER,ZCAMERAMAKE TEXT,ZCAMERAMODEL TEXT);
            INSERT INTO ZEXTENDEDATTRIBUTES VALUES(3,'FUJIFILM','Synthetic camera');
            CREATE TABLE ZADDITIONALASSETATTRIBUTES(ZASSET INTEGER,ZIMPORTEDBY INTEGER,ZIMPORTEDBYBUNDLEIDENTIFIER TEXT);
            INSERT INTO ZADDITIONALASSETATTRIBUTES VALUES(1,8,'com.apple.springboard');",
        )
        .unwrap();
        let result = read_metadata_connection(&db, &|| false).unwrap();
        assert_eq!(result["DCIM/100APPLE/c.JPG"].origin, Origin::Imported);
        assert_eq!(result["DCIM/100APPLE/c.JPG"].capture, Capture::Camera);
        assert_eq!(
            result["DCIM/100APPLE/a.JPG"].source_bundle,
            "com.apple.springboard"
        );
        db.execute_batch("INSERT INTO ZEXTENDEDATTRIBUTES VALUES(3,'Apple','Conflicting camera');")
            .unwrap();
        assert_eq!(
            read_metadata_connection(&db, &|| false).unwrap()["DCIM/100APPLE/c.JPG"],
            Metadata::default()
        );
        assert!(read_metadata_connection(&db, &|| true).is_err());
    }
}
