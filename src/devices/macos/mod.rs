//! macOS device import backend: USB storage volumes, ImageCaptureCore PTP/MTP cameras,
//! and iPhone/iPad AFC with Photos.sqlite Hidden-gallery parity.
mod camera;
mod iphone;
mod volumes;

use crate::devices::{
    ConflictGate, Device, Message, Request, Visibility,
    cache::{self, IoResult, PartialFile},
    transfer::{CopyError, import_batch},
};
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, metadata::Orientation};
use std::{
    collections::HashMap,
    fs,
    io::Cursor,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub struct Job {
    cancel: Arc<AtomicBool>,
    conflict_gate: Option<Arc<ConflictGate>>,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(gate) = &self.conflict_gate {
            gate.cancel();
        }
    }
}

pub fn discover() -> Result<Vec<Device>, String> {
    let (mut devices, afc_udids) = iphone::discover();
    devices.extend(camera::discover(&afc_udids));
    devices.extend(volumes::discover());
    devices.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.kind.cmp(&b.kind)));
    Ok(devices)
}

pub fn start(request: Request, emit: impl Fn(Message) + Send + 'static) -> Result<Job, String> {
    let cancel = Arc::new(AtomicBool::new(false));
    let conflict_gate = match &request {
        Request::Import { conflict_gate, .. } => Some(conflict_gate.clone()),
        _ => None,
    };
    let worker_cancel = cancel.clone();
    std::thread::Builder::new()
        .name("device-io".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run(request, &worker_cancel, &emit)
            }));
            match result {
                Ok(Err(error)) if !worker_cancel.load(Ordering::Relaxed) => {
                    emit(Message::Error(error.to_string()));
                }
                Err(_) => emit(Message::Error(
                    "Device access stopped unexpectedly. Reconnect the device and try again."
                        .into(),
                )),
                _ => (),
            }
            emit(Message::Exit);
        })
        .map_err(|error| format!("Cannot start device access: {error}"))?;
    Ok(Job {
        cancel,
        conflict_gate,
    })
}

pub(super) fn check_cancelled(cancel: &AtomicBool) -> IoResult<()> {
    if cancel.load(Ordering::Relaxed) {
        Err("Canceled".into())
    } else {
        Ok(())
    }
}

pub(super) fn save_preview_bytes(
    bytes: &[u8],
    target: &Path,
    cancel: &AtomicBool,
) -> IoResult<Option<PathBuf>> {
    check_cancelled(cancel)?;
    let reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let mut decoder = reader.into_decoder()?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut img = DynamicImage::from_decoder(decoder)?;
    img.apply_orientation(orientation);
    let resized = if img.width() > 256 || img.height() > 192 {
        img.thumbnail(256, 192)
    } else {
        img
    };
    check_cancelled(cancel)?;
    let partial = PartialFile::new(target);
    resized.save_with_format(&partial.0, ImageFormat::Png)?;
    fs::rename(&partial.0, target)?;
    Ok(Some(target.to_path_buf()))
}

fn run(request: Request, cancel: &Arc<AtomicBool>, emit: &impl Fn(Message)) -> IoResult<()> {
    check_cancelled(cancel)?;
    match request {
        Request::List(device) => {
            let backend = if !device.backend.is_empty() {
                device.backend.as_str()
            } else if device.phone {
                "afc"
            } else if !device.path.is_empty() {
                "volume"
            } else {
                "image_capture"
            };
            match backend {
                "afc" => {
                    let cache_dir = cache::directory()?;
                    iphone::list_media(&device.serial, &cache_dir, cancel, emit)?;
                }
                "image_capture" => {
                    camera::list_media(&device.serial, cancel, emit)?;
                }
                "volume" => {
                    volumes::list_media(Path::new(&device.path), cancel, emit)?;
                }
                other => {
                    return Err(format!("Unsupported macOS device backend: {other}").into());
                }
            }
            Ok(())
        }
        Request::Thumbnails(items) => {
            let cache_dir = cache::directory()?;
            let mut afc_sessions: HashMap<String, iphone::AfcSession> = HashMap::new();
            for item in items {
                check_cancelled(cancel)?;
                if item.visibility == Visibility::Unknown {
                    continue;
                }
                let path = if let Some((udid, afc_path)) = iphone::parse_uri(&item.uri) {
                    if !afc_sessions.contains_key(udid)
                        && let Ok(session) = iphone::AfcSession::connect(udid)
                    {
                        afc_sessions.insert(udid.to_owned(), session);
                    }
                    afc_sessions.get(udid).and_then(|session| {
                        iphone::thumbnail_with_session(session, afc_path, &item, &cache_dir, cancel)
                            .ok()
                            .flatten()
                    })
                } else if item.uri.starts_with("ic://") {
                    camera::thumbnail(&item, &cache_dir, cancel).ok().flatten()
                } else if item.uri.starts_with("file://") {
                    volumes::thumbnail(&item, &cache_dir, cancel).ok().flatten()
                } else {
                    None
                };
                check_cancelled(cancel)?;
                emit(Message::Thumbnail {
                    uri: item.uri,
                    path,
                });
            }
            Ok(())
        }
        Request::Open(item) => {
            if item.visibility == Visibility::Unknown {
                return Err("Cannot open media with unknown hidden status".into());
            }
            let cache_dir = cache::directory()?;
            let path = if item.uri.starts_with("afc://") {
                iphone::prepare_original(&item, &cache_dir, cancel, emit)?
            } else if item.uri.starts_with("ic://") {
                camera::prepare_original(&item, &cache_dir, cancel, emit)?
            } else if item.uri.starts_with("file://") {
                volumes::prepare_original(&item, &cache_dir, cancel, emit)?
            } else {
                return Err("Unsupported device media URI".into());
            };
            check_cancelled(cancel)?;
            emit(Message::Original(path));
            Ok(())
        }
        Request::Import {
            items,
            destination,
            subfolders,
            conflict_gate,
        } => {
            let mut afc_sessions: HashMap<String, iphone::AfcSession> = HashMap::new();
            let summary = import_batch(
                &items,
                &destination,
                subfolders,
                &conflict_gate,
                || cancel.load(Ordering::Relaxed),
                emit,
                |item, partial, on_progress| {
                    if let Some((udid, afc_path)) = iphone::parse_uri(&item.uri) {
                        if !afc_sessions.contains_key(udid) {
                            let session = iphone::AfcSession::connect(udid)
                                .map_err(|e| CopyError::Failed(e.to_string()))?;
                            afc_sessions.insert(udid.to_owned(), session);
                        }
                        let res = afc_sessions[udid].copy_to_file(
                            afc_path,
                            partial,
                            item.size,
                            cancel,
                            on_progress,
                        );
                        if matches!(res, Err(CopyError::Failed(_))) {
                            afc_sessions.remove(udid);
                        }
                        res
                    } else if item.uri.starts_with("ic://") {
                        camera::copy_item(item, partial, cancel, on_progress)
                    } else if item.uri.starts_with("file://") {
                        let source = volumes::uri_to_path(&item.uri)
                            .map_err(|e| CopyError::Failed(e.to_string()))?;
                        volumes::copy_file_cancellable(&source, partial, cancel, on_progress)
                    } else {
                        Err(CopyError::Failed("Unsupported device media URI".into()))
                    }
                },
            );
            emit(Message::ImportFinished(summary));
            Ok(())
        }
    }
}
