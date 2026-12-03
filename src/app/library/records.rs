use crate::{fileops::path_exists, media::ImageEntry};
use serde_json::{Value, json};
use std::{fs, path::Path};

pub fn key(path: &Path) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(path.as_os_str().as_encoded_bytes()))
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
        let value: Value =
            std::fs::read(crate::paths::data_dir().join(format!("{}.json", key(&entry.path))))
                .ok()
                .and_then(|v| serde_json::from_slice(&v).ok())
                .unwrap_or_default();
        let mut edit = Self::from_values(&entry.metadata, &value, embedded);
        edit.added_at = added_at;
        edit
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
        let dest = crate::paths::data_dir().join(format!("{}.json", key(path)));
        let mut value: Value = std::fs::read(&dest)
            .ok()
            .and_then(|v| serde_json::from_slice(&v).ok())
            .unwrap_or_else(|| json!({}));
        if !value.is_object() {
            value = json!({});
        }
        value["rotation"] = json!(self.rotation);
        std::fs::create_dir_all(crate::paths::data_dir()).map_err(|e| e.to_string())?;
        let tmp = dest.with_extension("tmp");
        std::fs::write(&tmp, value.to_string()).map_err(|e| e.to_string())?;
        std::fs::rename(tmp, dest).map_err(|e| e.to_string())
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let dir = crate::paths::data_dir();
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let dest = dir.join(format!("{}.json", key(path)));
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
/// Called by the scan worker, before publishing the library to the UI.
pub fn added_at(path: &Path) -> Option<i64> {
    first_seen(&crate::paths::data_dir().join("added").join(key(path)))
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

/// Testable helper that migrates Ibis records within an explicit `data_dir`.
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

    let records = [
        (
            data_dir.join(format!("{src_key}.json")),
            data_dir.join(format!("{dst_key}.json")),
            true,
        ),
        (
            data_dir.join("added").join(&src_key),
            data_dir.join("added").join(&dst_key),
            false,
        ),
    ];

    for (from, to, is_edit) in records {
        if is_copy {
            if !path_exists(&from) || path_exists(&to) {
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
    result
}

pub fn remove_created_copy_records(data_dir: &Path, item: &crate::app::organize::OrganizeUndoItem) {
    let key = key(&item.target);
    if item.created_edit_record {
        let _ = fs::remove_file(data_dir.join(format!("{key}.json")));
    }
    if item.created_added_record {
        let _ = fs::remove_file(data_dir.join("added").join(&key));
    }
}
