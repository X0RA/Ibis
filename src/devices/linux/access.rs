//! Cancellable device jobs and routing between shared and device-specific access.
use gio::{Cancellable, File, glib, prelude::*};

use super::{gvfs, iphone};
use crate::devices::{ConflictGate, Message, Request, Visibility, cache};
use std::sync::Arc;

pub struct Job {
    cancel: Cancellable,
    conflict_gate: Option<Arc<ConflictGate>>,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(gate) = &self.conflict_gate {
            gate.cancel();
        }
    }
}

pub fn start(request: Request, emit: impl Fn(Message) + Send + 'static) -> Result<Job, String> {
    let cancel = Cancellable::new();
    let conflict_gate = match &request {
        Request::Import { conflict_gate, .. } => Some(conflict_gate.clone()),
        _ => None,
    };
    let worker_cancel = cancel.clone();
    std::thread::Builder::new()
        .name("device-io".into())
        .spawn(move || {
            let context = glib::MainContext::new();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                context.with_thread_default(|| run(request, &worker_cancel, &emit))
            }));
            match result {
                Ok(Ok(Err(error))) if !worker_cancel.is_cancelled() => {
                    emit(Message::Error(error.to_string()))
                }
                Ok(Err(error)) => emit(Message::Error(error.to_string())),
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

fn run(request: Request, cancel: &Cancellable, emit: &impl Fn(Message)) -> gvfs::IoResult<()> {
    gvfs::check_cancelled(cancel)?;
    match request {
        Request::List(device) => {
            let root = if device.phone {
                iphone::resolve(&device, cancel)?
            } else {
                gvfs::resolve_volume(&device, cancel)?
            };
            let library = if device.phone {
                emit(Message::Status(
                    "Reading iPhone gallery privacy settings…".into(),
                ));
                Some(iphone::Library::read(&root, cancel)?)
            } else {
                None
            };
            let count = gvfs::list_media(&root, cancel, &|message| {
                let message = match message {
                    Message::Items(mut items) => {
                        if let Some(library) = &library {
                            for item in &mut items {
                                item.visibility = library.visibility(&File::for_uri(&item.uri));
                                item.metadata = library.metadata(&File::for_uri(&item.uri));
                            }
                        }
                        Message::Items(items)
                    }
                    other => other,
                };
                emit(message);
            })?;
            if count == 0 && device.phone {
                emit(Message::Warning(
                    "The iPhone exposed no photos. Keep it unlocked and allow photo access, then return to Devices and select it again. On Arch, install gvfs-afc for iPhone photo access."
                        .into(),
                ));
            }
            Ok(())
        }
        Request::Thumbnails(items) => {
            let cache_dir = cache::directory()?;
            for item in items {
                gvfs::check_cancelled(cancel)?;
                if item.visibility == Visibility::Unknown {
                    continue;
                }
                let path = gvfs::previews::thumbnail(&item, &cache_dir, cancel)
                    .ok()
                    .flatten();
                gvfs::check_cancelled(cancel)?;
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
            let path = gvfs::prepare_original(&item, &cache::directory()?, cancel, emit)?;
            gvfs::check_cancelled(cancel)?;
            emit(Message::Original(path));
            Ok(())
        }
        Request::Import {
            items,
            destination,
            subfolders,
            conflict_gate,
        } => {
            let summary = gvfs::import_items(
                &items,
                &destination,
                subfolders,
                &conflict_gate,
                cancel,
                emit,
            );
            emit(Message::ImportFinished(summary));
            Ok(())
        }
    }
}
