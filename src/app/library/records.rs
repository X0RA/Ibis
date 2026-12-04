use super::catalog_db;
use crate::{fileops::path_exists, media::ImageEntry};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

pub fn key(path: &Path) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(path.as_os_str().as_encoded_bytes()))
}

fn stored_to_value(stored: catalog_db::StoredEdit) -> Value {
    let mut map = serde_json::Map::with_capacity(3);
    if let Some(rating) = stored.rating {
        map.insert("rating".into(), json!(rating));
    }
    if let Some(rejected) = stored.rejected {
        map.insert("rejected".into(), json!(rejected));
    }
    map.insert("rotation".into(), json!(stored.rotation));
    Value::Object(map)
}

fn stored_from_legacy_value(v: &Value) -> catalog_db::StoredEdit {
    catalog_db::StoredEdit {
        rating: v["rating"].as_i64().map(|n| n.clamp(0, 5) as i32),
        rejected: v["rejected"].as_bool(),
        rotation: v["rotation"].as_i64().unwrap_or(0).rem_euclid(4) as i32,
    }
}

/// Lists legacy `<64-hex>.json` edit stems present in `data_dir` in a single `readdir`,
/// avoiding per-file `ENOENT` syscalls for every unedited photo in a library.
fn existing_legacy_edit_keys(data_dir: &Path) -> HashSet<String> {
    let mut keys = HashSet::new();
    let Ok(entries) = fs::read_dir(data_dir) else {
        return keys;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if let Some(stem) = name_str.strip_suffix(".json")
            && stem.len() == 64
            && stem.bytes().all(|b| b.is_ascii_hexdigit())
        {
            keys.insert(stem.to_owned());
        }
    }
    keys
}

#[derive(Clone, Debug, Default)]
pub struct Edit {
    pub added_at: Option<i64>,
    pub rating: i32,
    pub rejected: bool,
    pub rotation: i32,
}
impl Edit {
    pub fn load(entry: &ImageEntry, embedded: bool, added_at: Option<i64>) -> Self {
        let k = key(&entry.path);
        let value = Self::load_local_value(&k);
        let mut edit = Self::from_values(&entry.metadata, &value, embedded);
        edit.added_at = added_at;
        edit
    }

    pub fn load_batch(
        entries: &[ImageEntry],
        embedded: bool,
        added: &HashMap<PathBuf, Option<i64>>,
    ) -> HashMap<PathBuf, Self> {
        let keys: Vec<String> = entries.iter().map(|e| key(&e.path)).collect();
        let db_edits = catalog_db::load_edits_batch(&keys);
        let data_dir = crate::paths::data_dir();
        let legacy_keys = existing_legacy_edit_keys(&data_dir);
        let db_available = catalog_db::is_available();
        let mut out = HashMap::with_capacity(entries.len());
        for (entry, k) in entries.iter().zip(keys.iter()) {
            let local = if let Some(&stored) = db_edits.get(k) {
                stored_to_value(stored)
            } else if legacy_keys.contains(k) {
                let legacy_path = data_dir.join(format!("{k}.json"));
                let v: Value = std::fs::read(&legacy_path)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                    .unwrap_or_default();
                if v.is_object() && db_available {
                    let stored = stored_from_legacy_value(&v);
                    if catalog_db::save_edit(k, stored).is_ok() {
                        let _ = std::fs::remove_file(&legacy_path);
                    }
                }
                v
            } else {
                Value::Null
            };
            let mut edit = Self::from_values(&entry.metadata, &local, embedded);
            edit.added_at = added.get(&entry.path).copied().flatten();
            out.insert(entry.path.clone(), edit);
        }
        out
    }

    fn load_local_value(k: &str) -> Value {
        if let Some(stored) = catalog_db::load_edit(k) {
            return stored_to_value(stored);
        }
        std::fs::read(crate::paths::data_dir().join(format!("{k}.json")))
            .ok()
            .and_then(|v| serde_json::from_slice(&v).ok())
            .unwrap_or_default()
    }

    pub(super) fn from_values(metadata: &Value, local: &Value, embedded: bool) -> Self {
        let embedded_rating = metadata["Rating"].as_f64().unwrap_or(0.) as i32;
        Self {
            added_at: None,
            rating: if embedded {
                embedded_rating.clamp(0, 5)
            } else {
                local["rating"]
                    .as_i64()
                    .map_or(embedded_rating, |n| n as i32)
                    .clamp(0, 5)
            },
            rejected: if embedded {
                embedded_rating == -1
            } else {
                local["rejected"].as_bool().unwrap_or(embedded_rating == -1)
            },
            rotation: local["rotation"].as_i64().unwrap_or(0).rem_euclid(4) as i32,
        }
    }

    pub fn save_rotation(&self, path: &Path) -> Result<(), String> {
        let k = key(path);
        if catalog_db::is_available() {
            let legacy = crate::paths::data_dir().join(format!("{k}.json"));
            // Preserve existing legacy rating/rejected (including absence) before updating rotation.
            if catalog_db::load_edit(&k).is_none()
                && let Ok(bytes) = std::fs::read(&legacy)
                && let Ok(v) = serde_json::from_slice::<Value>(&bytes)
                && v.is_object()
            {
                let mut stored = stored_from_legacy_value(&v);
                stored.rotation = self.rotation;
                catalog_db::save_edit(&k, stored)?;
                let _ = std::fs::remove_file(legacy);
                return Ok(());
            }
            catalog_db::save_rotation(&k, self.rotation)?;
            let _ = std::fs::remove_file(legacy);
            return Ok(());
        }
        let dest = crate::paths::data_dir().join(format!("{k}.json"));
        let mut value: Value = std::fs::read(&dest)
            .ok()
            .and_then(|v| serde_json::from_slice(&v).ok())
            .unwrap_or_else(|| json!({}));
        if !value.is_object() {
            value = json!({});
        }
        value["rotation"] = json!(self.rotation);
        std::fs::create_dir_all(crate::paths::data_dir()).map_err(|e| e.to_string())?;
        let tmp = dest.with_extension(format!("{}.tmp", std::process::id()));
        std::fs::write(&tmp, value.to_string()).map_err(|e| e.to_string())?;
        std::fs::rename(tmp, dest).map_err(|e| e.to_string())
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let k = key(path);
        if catalog_db::is_available() {
            catalog_db::save_edit(
                &k,
                catalog_db::StoredEdit {
                    rating: Some(self.rating),
                    rejected: Some(self.rejected),
                    rotation: self.rotation,
                },
            )?;
            let _ = std::fs::remove_file(crate::paths::data_dir().join(format!("{k}.json")));
            return Ok(());
        }
        let dir = crate::paths::data_dir();
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let dest = dir.join(format!("{k}.json"));
        let tmp = dest.with_extension(format!("{}.tmp", std::process::id()));
        std::fs::write(
            &tmp,
            json!({"rating":self.rating,"rejected":self.rejected,"rotation":self.rotation})
                .to_string(),
        )
        .map_err(|e| e.to_string())?;
        std::fs::rename(tmp, dest).map_err(|e| e.to_string())
    }
}

/// Resets saved rotation to 0 after baking rotation into converted pixels.
pub fn reset_rotation_in(data_dir: &Path, path: &Path) {
    let k = key(path);
    if data_dir == crate::paths::data_dir() && catalog_db::is_available() {
        catalog_db::reset_rotation(&k);
    }
    let dest = data_dir.join(format!("{k}.json"));
    let Ok(bytes) = fs::read(&dest) else {
        return;
    };
    let Ok(mut value) = serde_json::from_slice::<Value>(&bytes) else {
        return;
    };
    if value.is_object() {
        value["rotation"] = json!(0);
        let tmp = dest.with_extension(format!("{}.tmp", std::process::id()));
        if fs::write(&tmp, value.to_string()).is_ok() {
            let _ = fs::rename(tmp, dest);
        }
    }
}

/// Restores an edit record (e.g. during conversion undo), updating SQLite when
/// targeting the active application data directory and legacy JSON otherwise.
pub fn restore_edit_in(data_dir: &Path, path: &Path, edit: &Edit) {
    let k = key(path);
    if data_dir == crate::paths::data_dir()
        && catalog_db::is_available()
        && catalog_db::save_edit(
            &k,
            catalog_db::StoredEdit {
                rating: Some(edit.rating),
                rejected: Some(edit.rejected),
                rotation: edit.rotation,
            },
        )
        .is_ok()
    {
        let _ = fs::remove_file(data_dir.join(format!("{k}.json")));
        return;
    }
    let dest = data_dir.join(format!("{k}.json"));
    let _ = fs::create_dir_all(data_dir);
    let mut value: Value = fs::read(&dest)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_else(|| json!({}));
    if !value.is_object() {
        value = json!({});
    }
    value["rating"] = json!(edit.rating);
    value["rejected"] = json!(edit.rejected);
    value["rotation"] = json!(edit.rotation);
    let tmp = dest.with_extension(format!("{}.tmp", std::process::id()));
    if fs::write(&tmp, value.to_string()).is_ok() {
        let _ = fs::rename(tmp, dest);
    }
}

/// Called by the scan worker, before publishing the library to the UI.
#[allow(dead_code)]
pub fn added_at(path: &Path) -> Option<i64> {
    let map = added_at_batch(std::slice::from_ref(&path.to_path_buf()));
    map.get(path).copied().flatten()
}

/// Batch lookup/insert of first-seen timestamps in a single SQLite transaction.
pub fn added_at_batch(paths: &[PathBuf]) -> HashMap<PathBuf, Option<i64>> {
    if paths.is_empty() {
        return HashMap::new();
    }
    let legacy_dir = crate::paths::data_dir().join("added");
    let mut out = if catalog_db::is_available() {
        let items: Vec<(PathBuf, String)> = paths.iter().map(|p| (p.clone(), key(p))).collect();
        catalog_db::load_or_create_added_batch(&items, &legacy_dir)
    } else {
        HashMap::with_capacity(paths.len())
    };
    if out.len() < paths.len() {
        for p in paths {
            out.entry(p.clone())
                .or_insert_with(|| first_seen(&legacy_dir.join(key(p))));
        }
    }
    out
}

// A separate record survives rating/rotation saves and metadata preference changes.
// Paths use the same identity as app edits; a newly encountered path is a new import.
pub(super) fn first_seen(path: &Path) -> Option<i64> {
    use std::io::Write;
    if let Ok(value) = std::fs::read_to_string(path) {
        return value.trim().parse().ok();
    }
    std::fs::create_dir_all(path.parent()?).ok()?;
    let now = chrono::Utc::now().timestamp_micros();
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(mut file) => {
            if write!(file, "{now}").is_err() {
                let _ = std::fs::remove_file(path);
                return None;
            }
            Some(now)
        }
        Err(_) => std::fs::read_to_string(path).ok()?.trim().parse().ok(),
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct MigratedRecords {
    pub created_edit: bool,
    pub created_added: bool,
}

/// Migrates (moves or copies) Ibis per-file edit and first-seen records from `src` to `dst`.
pub fn migrate_ibis_records(src: &Path, dst: &Path, is_copy: bool) -> MigratedRecords {
    migrate_ibis_records_in(&crate::paths::data_dir(), src, dst, is_copy)
}

/// Testable helper that migrates Ibis records within an explicit `data_dir`
/// (and in SQLite when `data_dir` is the active application data directory).
///
/// For Move (`is_copy == false`), any stale leftover record at `dst` is replaced or cleared so
/// the moved file never inherits edits from an unrelated previous occupant of that path.
pub fn migrate_ibis_records_in(
    data_dir: &Path,
    src: &Path,
    dst: &Path,
    is_copy: bool,
) -> MigratedRecords {
    let mut result = MigratedRecords::default();
    let src_key = key(src);
    let dst_key = key(dst);
    if src_key == dst_key {
        return result;
    }

    let use_sqlite = data_dir == crate::paths::data_dir() && catalog_db::is_available();
    // Check pre-existing destination records across BOTH stores before copying so an undo
    // can never delete a destination record that already existed in the other store.
    let (dst_db_has_edit, dst_db_has_added) = if is_copy && use_sqlite {
        catalog_db::has_edit_or_added(&dst_key)
    } else {
        (false, false)
    };
    let dst_legacy_edit_existed = is_copy && path_exists(&data_dir.join(format!("{dst_key}.json")));
    let dst_legacy_added_existed = is_copy && path_exists(&data_dir.join("added").join(&dst_key));

    let records = [
        (
            data_dir.join(format!("{src_key}.json")),
            data_dir.join(format!("{dst_key}.json")),
            true,
            dst_db_has_edit,
        ),
        (
            data_dir.join("added").join(&src_key),
            data_dir.join("added").join(&dst_key),
            false,
            dst_db_has_added,
        ),
    ];

    for (from, to, is_edit, dst_in_db) in records {
        if is_copy {
            if !path_exists(&from) || path_exists(&to) || dst_in_db {
                continue;
            }
            if let Some(parent) = to.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if fs::copy(&from, &to).is_ok() {
                if is_edit {
                    result.created_edit = true;
                } else {
                    result.created_added = true;
                }
            }
        } else if path_exists(&from) {
            if let Some(parent) = to.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let _ = fs::remove_file(&to);
            if fs::rename(&from, &to).is_err() && fs::copy(&from, &to).is_ok() {
                let _ = fs::remove_file(&from);
            }
        } else if path_exists(&to) {
            // Clear stale record from a prior deleted occupant of `dst`.
            let _ = fs::remove_file(&to);
        }
    }

    if use_sqlite {
        let (db_edit, db_added) = catalog_db::migrate_records(&src_key, &dst_key, is_copy);
        if is_copy {
            result.created_edit |= db_edit && !dst_legacy_edit_existed;
            result.created_added |= db_added && !dst_legacy_added_existed;
        }
    }
    result
}

pub fn remove_created_copy_records(data_dir: &Path, item: &crate::app::organize::OrganizeUndoItem) {
    let k = key(&item.target);
    let default_dir = crate::paths::data_dir();
    if item.created_edit_record {
        let _ = fs::remove_file(data_dir.join(format!("{k}.json")));
        if data_dir == default_dir {
            catalog_db::delete_edit(&k);
        }
    }
    if item.created_added_record {
        let _ = fs::remove_file(data_dir.join("added").join(&k));
        if data_dir == default_dir {
            catalog_db::delete_added(&k);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotation_only_stored_edit_preserves_embedded_rating_and_rejection() {
        let stored = catalog_db::StoredEdit {
            rating: None,
            rejected: None,
            rotation: 2,
        };
        let local = stored_to_value(stored);
        assert!(local.get("rating").is_none());
        assert!(local.get("rejected").is_none());
        let rated_meta = json!({"Rating": 4});
        let edit = Edit::from_values(&rated_meta, &local, false);
        assert_eq!(edit.rating, 4);
        assert!(!edit.rejected);
        assert_eq!(edit.rotation, 2);

        let rejected_meta = json!({"Rating": -1});
        let edit_rej = Edit::from_values(&rejected_meta, &local, false);
        assert_eq!(edit_rej.rating, 0);
        assert!(edit_rej.rejected);
        assert_eq!(edit_rej.rotation, 2);

        let legacy_rotation_only = json!({"rotation": 3});
        let parsed = stored_from_legacy_value(&legacy_rotation_only);
        assert_eq!(parsed.rating, None);
        assert_eq!(parsed.rejected, None);
        assert_eq!(parsed.rotation, 3);
    }
}
