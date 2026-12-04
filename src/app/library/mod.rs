pub mod actions;
pub mod catalog_db;
pub mod entry;
pub mod filter;
pub mod projection;
pub mod records;
pub mod scan;
pub mod selection;
pub mod sorting;
pub mod thumbnails;
pub mod watcher;

pub mod catalog {
    pub use super::entry::*;
    pub use super::filter::{
        Filter, format_size_short, normalize_date, parse_px, parse_size_bytes,
    };
    pub use super::records::*;
}

pub use filter::refresh_filter_options;
pub use projection::{models, project, selection};
pub(crate) use scan::start_scan;

use crate::app::{AppWindow, State, convert, duplicates, organize, settings, viewer};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::{Arc, Mutex, atomic::AtomicBool},
};

pub(crate) struct LibraryCtx {
    pub(crate) state: Arc<Mutex<State>>,
    pub(crate) viewer: Rc<viewer::Viewer>,
    pub(crate) player: Option<Rc<viewer::video::Player>>,
    pub(crate) operation: Rc<Cell<bool>>,
    pub(crate) suppressor: Arc<Mutex<watcher::WatcherSuppressor>>,
    pub(crate) undo: Rc<RefCell<Vec<watcher::UndoAction>>>,
    pub(crate) clipboard: Rc<RefCell<Option<arboard::Clipboard>>>,
    pub(crate) organize_rt: Rc<RefCell<organize::ui::OrganizeRuntime>>,
    pub(crate) dup_cancel: Rc<RefCell<Arc<AtomicBool>>>,
}

pub struct Runtime {
    _timer: slint::Timer,
    _filter_timer: Rc<slint::Timer>,
}

pub(crate) fn install(
    w: &AppWindow,
    state: Arc<Mutex<State>>,
    viewer: Rc<viewer::Viewer>,
    player: Option<Rc<viewer::video::Player>>,
) -> Runtime {
    let operation = Rc::new(Cell::new(false));
    state.lock().unwrap().filter.pair = true;
    settings::wire(w, &state, &operation);

    let worker = thumbnails::Worker::new();
    state.lock().unwrap().thumb_requests = Some(worker.requests.clone());
    let filter_timer = Rc::new(slint::Timer::default());

    let ctx = LibraryCtx {
        state: state.clone(),
        viewer,
        player,
        operation: operation.clone(),
        suppressor: Arc::new(Mutex::new(watcher::WatcherSuppressor::default())),
        undo: Rc::new(RefCell::new(Vec::new())),
        clipboard: Rc::new(RefCell::new(None)),
        organize_rt: Rc::new(RefCell::new(organize::ui::OrganizeRuntime::default())),
        dup_cancel: Rc::new(RefCell::new(Arc::new(AtomicBool::new(false)))),
    };

    projection::wire_layout_and_thumbnails(w, &ctx.state);
    filter::wire_filters(w, &ctx.state, &filter_timer);
    actions::wire_actions(w, &ctx);
    selection::wire_selection(w, &ctx);
    organize::ui::wire(w, &ctx);
    convert::ui::wire(w, &ctx);
    duplicates::ui::wire(w, &ctx);

    watcher::start_runtime(w, state, operation, ctx.suppressor, worker, filter_timer)
}
