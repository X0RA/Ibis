use crate::app::{
    AppWindow, CalendarDate, CalendarLogic, DeviceInfo, ImportMediaItem, ImportMediaRow,
    SourceAppChoice, State as AppState,
};
use crate::devices::{
    self, ConflictGate, Item, Job, Message, Request, SubfolderMode, Visibility, dates,
    filter::Filter, source_apps,
};
use chrono::{Datelike, Local};
use slint::{ComponentHandle, Image, Model, ModelRc, VecModel};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
};

pub(super) const PAGE_SIZE: usize = 48;

#[derive(Clone, Copy)]
pub(super) enum Task {
    List,
    Thumbnails,
    Open,
    Import,
}

pub(super) struct Event {
    pub(super) task: Task,
    pub(super) generation: u64,
    pub(super) value: Message,
}

pub(super) fn launch(
    task: Task,
    generation: u64,
    request: Request,
    tx: Sender<Event>,
) -> Result<Job, String> {
    devices::start(request, move |value| {
        let _ = tx.send(Event {
            task,
            generation,
            value,
        });
    })
}

pub(super) struct BrowserState {
    pub(super) items: Vec<Item>,
    pub(super) visible: Vec<usize>,
    pub(super) selected: HashSet<String>,
    pub(super) selection_anchor: Option<String>,
    pub(super) previews: HashMap<String, Image>,
    pub(super) attempted: HashSet<String>,
    pub(super) filter: Filter,
    pub(super) page: usize,
    pub(super) generation: u64,
    pub(super) thumb_generation: u64,
    pub(super) open_generation: u64,
    pub(super) import_generation: u64,
    pub(super) listing: Option<Job>,
    pub(super) thumbnails: Option<Job>,
    pub(super) opening: Option<Job>,
    pub(super) opening_item: Option<(String, bool)>,
    pub(super) importing: Option<Job>,
    pub(super) conflict_gate: Option<Arc<ConflictGate>>,
    pub(super) last_summary_dest: Option<PathBuf>,
    pub(super) tx: Sender<Event>,
    pub(super) rx: Receiver<Event>,
    pub(super) list_done: bool,
}

impl BrowserState {
    pub(super) fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            items: Vec::new(),
            visible: Vec::new(),
            selected: HashSet::new(),
            selection_anchor: None,
            previews: HashMap::new(),
            attempted: HashSet::new(),
            filter: Filter::default(),
            page: 0,
            generation: 0,
            thumb_generation: 0,
            open_generation: 0,
            import_generation: 0,
            listing: None,
            thumbnails: None,
            opening: None,
            opening_item: None,
            importing: None,
            conflict_gate: None,
            last_summary_dest: None,
            tx,
            rx,
            list_done: false,
        }
    }

    pub(super) fn toggle_selection(&mut self, uri: &str, shift: bool) {
        if shift {
            if let Some(anchor_uri) = self.selection_anchor.as_deref()
                && let (Some(a), Some(b)) = (
                    self.visible
                        .iter()
                        .position(|&i| self.items[i].uri == anchor_uri),
                    self.visible.iter().position(|&i| self.items[i].uri == uri),
                )
            {
                let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                for &idx in &self.visible[lo..=hi] {
                    self.selected.insert(self.items[idx].uri.clone());
                }
                self.selection_anchor = Some(uri.to_string());
                return;
            }
            self.selected.insert(uri.to_string());
            self.selection_anchor = Some(uri.to_string());
            return;
        }
        if !self.selected.remove(uri) {
            self.selected.insert(uri.to_string());
        }
        self.selection_anchor = Some(uri.to_string());
    }

    pub(super) fn cancel_all(&mut self) {
        self.generation += 1;
        self.thumb_generation += 1;
        self.open_generation += 1;
        self.import_generation += 1;
        self.listing = None;
        self.thumbnails = None;
        self.opening = None;
        self.opening_item = None;
        if let Some(gate) = self.conflict_gate.take() {
            gate.cancel();
        }
        self.importing = None;
    }

    pub(super) fn refilter(&mut self) {
        self.visible = (0..self.items.len())
            .filter(|&i| self.filter.matches(&self.items[i]))
            .collect();
        let items = &self.items;
        let sort = self.filter.sort;
        self.visible.sort_by(|&a, &b| {
            let a = &items[a];
            let b = &items[b];
            match sort {
                1 => a.modified.cmp(&b.modified),
                2 => b.size.cmp(&a.size),
                3 => a.size.cmp(&b.size),
                4 => a.name.cmp(&b.name),
                _ => b.modified.cmp(&a.modified),
            }
            .then_with(|| a.uri.cmp(&b.uri))
        });
        self.page = self
            .page
            .min(self.visible.len().saturating_sub(1) / PAGE_SIZE);
    }

    pub(super) fn page_indices(&self) -> impl Iterator<Item = usize> + '_ {
        self.visible
            .iter()
            .skip(self.page * PAGE_SIZE)
            .take(PAGE_SIZE)
            .copied()
    }

    pub(super) fn unclassified_count(&self) -> usize {
        self.items
            .iter()
            .filter(|item| item.visibility == Visibility::Unknown)
            .count()
    }

    pub(super) fn gallery_total(&self) -> usize {
        self.items
            .iter()
            .filter(|item| self.filter.matches_gallery(item))
            .count()
    }

    pub(super) fn trim_previews(&mut self) {
        self.evict_previews_if_over(240);
    }

    pub(super) fn evict_previews_if_over(&mut self, max: usize) {
        if self.previews.len() <= max {
            return;
        }
        let keep: HashSet<String> = self
            .page_indices()
            .map(|index| self.items[index].uri.clone())
            .collect();
        let evicted: Vec<String> = self
            .previews
            .keys()
            .filter(|uri| !keep.contains(*uri))
            .cloned()
            .collect();
        for uri in evicted {
            self.previews.remove(&uri);
            // Clear `attempted` for evicted successful previews so revisiting their page reloads them.
            self.attempted.remove(&uri);
        }
    }

    pub(super) fn selected_items(&self) -> Vec<Item> {
        let mut selected: Vec<Item> = self
            .items
            .iter()
            .filter(|item| {
                self.selected.contains(&item.uri) && item.visibility != Visibility::Unknown
            })
            .cloned()
            .collect();
        // Preserve deterministic order matching current sort/date.
        selected.sort_by(|a, b| {
            a.modified
                .cmp(&b.modified)
                .then_with(|| a.name.cmp(&b.name))
        });
        selected
    }
}

pub(super) fn wire_calendar(window: &AppWindow) {
    window
        .global::<CalendarLogic>()
        .on_month_label(|month, year| dates::month_label(month, year).into());
    window
        .global::<CalendarLogic>()
        .on_day_at(dates::calendar_day);
    window.global::<CalendarLogic>().on_parse_date(|text| {
        let date =
            dates::parse_display_date(text.as_str()).unwrap_or_else(|| Local::now().date_naive());
        CalendarDate {
            day: date.day() as i32,
            month: date.month() as i32,
            year: date.year(),
        }
    });
    window
        .global::<CalendarLogic>()
        .on_format_date(|day, month, year| dates::format_date(day, month, year).into());
}

pub(super) fn scan_devices(window: slint::Weak<AppWindow>, busy: Arc<AtomicBool>) {
    if !devices::is_supported() || busy.swap(true, Ordering::Relaxed) {
        return;
    }
    if let Some(w) = window.upgrade() {
        w.set_import_devices_scanning(true);
    }
    std::thread::spawn(move || {
        let result = devices::discover();
        let _ = window.upgrade_in_event_loop(move |w| {
            match result {
                Ok(found) => {
                    let rows: Vec<DeviceInfo> = found
                        .into_iter()
                        .map(|device| DeviceInfo {
                            locator: device.locator.into(),
                            name: device.name.into(),
                            kind: device.kind.into(),
                            phone: device.phone,
                        })
                        .collect();
                    w.set_import_devices(ModelRc::new(VecModel::from(rows)));
                    w.set_import_devices_error("".into());
                }
                Err(error) => w.set_import_devices_error(error.into()),
            }
            w.set_import_devices_scanning(false);
            busy.store(false, Ordering::Relaxed);
        });
    });
}

pub(super) fn read_filter(w: &AppWindow) -> Result<Filter, String> {
    let mut filter = Filter::new(
        if w.get_show_hidden_iphone_gallery() {
            w.get_import_gallery_filter()
        } else {
            0
        },
        w.get_import_kind_filter(),
        w.get_import_search().as_str(),
        w.get_import_date_from().as_str(),
        w.get_import_date_to().as_str(),
        w.get_import_size_min().as_str(),
        w.get_import_size_max().as_str(),
        w.get_import_sort_order(),
    )?;
    if w.get_import_phone_browser() {
        filter.capture = w.get_import_capture_filter();
        filter.origin = w.get_import_origin_filter();
        filter.camera = w.get_import_camera_filter().trim().to_lowercase();
        filter.source_app = w.get_import_source_app_filter().trim().to_lowercase();
    }
    Ok(filter)
}

pub(super) fn format_size(bytes: u64) -> String {
    if bytes >= 1_000_000_000 {
        format!("{:.2} GB", bytes as f64 / 1_000_000_000.0)
    } else if bytes >= 1_000_000 {
        format!("{:.1} MB", bytes as f64 / 1_000_000.0)
    } else if bytes >= 1_000 {
        format!("{:.0} KB", bytes as f64 / 1_000.0)
    } else {
        format!("{bytes} B")
    }
}

pub(super) fn update_source_apps(w: &AppWindow, state: &BrowserState, query: &str) {
    let items = state
        .items
        .iter()
        .filter(|item| state.filter.matches_gallery(item));
    let rows: Vec<SourceAppChoice> = source_apps::choices(items, query)
        .into_iter()
        .map(|(id, label, bundle)| SourceAppChoice {
            id: id.into(),
            label: label.into(),
            bundle: bundle.into(),
        })
        .collect();
    w.set_import_source_app_options(ModelRc::new(VecModel::from(rows)));
}

/// Update a single tile's thumbnail in-place without rebuilding all page rows/widgets.
pub(super) fn update_thumbnail_cell(w: &AppWindow, state: &BrowserState, uri: &str) {
    let Some(pos) = state.page_indices().position(|i| state.items[i].uri == uri) else {
        return;
    };
    let columns = (w.get_import_columns() as usize).max(1);
    let r = pos / columns;
    let c = pos % columns;
    let rows_model = w.get_import_media_rows();
    let Some(row) = rows_model.row_data(r) else {
        return;
    };
    if let Some(mut cell) = row.items.row_data(c)
        && cell.id.as_str() == uri
    {
        let preview = state.previews.get(uri).cloned();
        let has_thumbnail = preview.is_some();
        cell.has_thumbnail = has_thumbnail;
        cell.preview_pending = !has_thumbnail && !state.attempted.contains(uri);
        cell.thumbnail = preview.unwrap_or_default();
        row.items.set_row_data(c, cell);
    }
}

pub(super) fn render_grid(w: &AppWindow, state: &BrowserState) {
    let columns = (w.get_import_columns() as usize).max(1);
    let tiles: Vec<ImportMediaItem> = state
        .page_indices()
        .map(|index| {
            let item = &state.items[index];
            let preview = state.previews.get(&item.uri).cloned();
            let has_thumbnail = preview.is_some();
            ImportMediaItem {
                id: item.uri.clone().into(),
                name: item.name.clone().into(),
                details: format!(
                    "{} · {}",
                    dates::display_date(&item.date),
                    format_size(item.size)
                )
                .into(),
                video: item.video,
                selected: state.selected.contains(&item.uri),
                has_thumbnail,
                preview_pending: !has_thumbnail && !state.attempted.contains(&item.uri),
                thumbnail: preview.unwrap_or_default(),
            }
        })
        .collect();
    let rows: Vec<ImportMediaRow> = tiles
        .chunks(columns)
        .map(|chunk| ImportMediaRow {
            items: ModelRc::new(VecModel::from(chunk.to_vec())),
        })
        .collect();
    let pages = state.visible.len().div_ceil(PAGE_SIZE).max(1);
    w.set_import_media_rows(ModelRc::new(VecModel::from(rows)));
    w.set_import_total_count(state.gallery_total() as i32);
    w.set_import_unclassified_count(state.unclassified_count() as i32);
    w.set_import_match_count(state.visible.len() as i32);
    w.set_import_selected_count(state.selected.len() as i32);
    w.set_import_page_number((state.page + 1) as i32);
    w.set_import_page_count(pages as i32);
}

pub(super) fn request_page_thumbnails(w: &AppWindow, state: &mut BrowserState) {
    if !state.list_done || state.importing.is_some() {
        return;
    }
    let missing: Vec<Item> = state
        .page_indices()
        .map(|i| state.items[i].clone())
        .filter(|item| {
            !state.previews.contains_key(&item.uri) && !state.attempted.contains(&item.uri)
        })
        .collect();
    state.thumb_generation += 1;
    state.thumbnails = None;
    if missing.is_empty() {
        return;
    }
    let generation = state.thumb_generation;
    match launch(
        Task::Thumbnails,
        generation,
        Request::Thumbnails(missing),
        state.tx.clone(),
    ) {
        Ok(job) => state.thumbnails = Some(job),
        Err(error) => w.set_import_media_error(error.into()),
    }
}

pub(super) fn update_example_path(w: &AppWindow, state: &BrowserState) {
    let dest = w.get_import_dest().to_string();
    let mode = SubfolderMode::from_index(w.get_import_subfolder_mode());
    let sample = state
        .selected_items()
        .first()
        .map(|item| item.name.as_str())
        .unwrap_or("IMG_0001.JPG")
        .to_owned();
    w.set_import_example_path(mode.example_path(&dest, &sample).into());
}

pub(super) fn reset_browser_ui(w: &AppWindow, device_name: &str, phone: bool) {
    w.set_import_device_name(device_name.into());
    w.set_import_phone_browser(phone);
    w.set_import_loading(true);
    w.set_import_opening(false);
    w.set_import_scan_status("Connecting to device…".into());
    w.set_import_media_error("".into());
    w.set_import_filter_error("".into());
    w.set_import_open_status("".into());
    w.set_import_download_progress(0.0);
    w.set_import_download_total_known(false);
    w.set_import_download_details("".into());
    w.set_import_search("".into());
    w.set_import_date_from("".into());
    w.set_import_date_to("".into());
    w.set_import_size_min("".into());
    w.set_import_size_max("".into());
    w.set_import_kind_filter(0);
    w.set_import_sort_order(0);
    w.set_import_gallery_filter(0);
    w.set_import_capture_filter(0);
    w.set_import_origin_filter(0);
    w.set_import_camera_filter("".into());
    w.set_import_source_app_filter("".into());
    w.set_import_source_app_label("".into());
    w.set_import_source_app_options(ModelRc::new(VecModel::default()));
    w.set_import_show_filters(false);
    w.set_import_setup_open(false);
    w.set_import_running(false);
    w.set_import_conflict_open(false);
    w.set_import_summary_open(false);
}

pub(super) fn save_import_settings(
    app_state: &Arc<Mutex<AppState>>,
    dest: Option<&Path>,
    subfolder: i32,
) {
    let mut s = app_state.lock().unwrap();
    if s.settings_load_error {
        return;
    }
    if let Some(dest) = dest {
        s.settings.last_import_dir = Some(dest.to_string_lossy().into_owned());
    }
    s.settings.import_subfolder_mode = subfolder;
    let config_path = crate::paths::settings_path();
    let _ = s.settings.save(&config_path);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state_with_items(count: usize) -> BrowserState {
        let mut state = BrowserState::new();
        for i in 0..count {
            state.items.push(Item {
                metadata: Default::default(),
                visibility: Visibility::Normal,
                uri: format!("item://{i}"),
                name: format!("IMG_{i:04}.JPG"),
                video: false,
                size: 1000,
                modified: i as u64,
                date: "2026-12-01".into(),
            });
            state.visible.push(i);
        }
        state
    }

    #[test]
    fn shift_click_selects_range_when_holding_shift_for_both_clicks() {
        let mut state = state_with_items(8);
        state.toggle_selection("item://1", true);
        assert_eq!(state.selected.len(), 1);
        assert!(state.selected.contains("item://1"));

        state.toggle_selection("item://5", true);
        for i in 1..=5 {
            assert!(state.selected.contains(&format!("item://{i}")));
        }
        assert!(!state.selected.contains("item://0"));
        assert!(!state.selected.contains("item://6"));
    }

    #[test]
    fn shift_click_selects_forward_reverse_and_disjoint_ranges() {
        let mut state = state_with_items(10);
        // Normal click anchor then reverse Shift-click
        state.toggle_selection("item://4", false);
        state.toggle_selection("item://2", true);
        for i in 2..=4 {
            assert!(state.selected.contains(&format!("item://{i}")));
        }
        assert_eq!(state.selected.len(), 3);

        // Start a disjoint second range with normal click then Shift-click
        state.toggle_selection("item://7", false);
        state.toggle_selection("item://9", true);
        assert_eq!(state.selected.len(), 6);
        assert!(!state.selected.contains("item://5"));
        assert!(!state.selected.contains("item://6"));
        for i in 7..=9 {
            assert!(state.selected.contains(&format!("item://{i}")));
        }
    }

    #[test]
    fn normal_click_deselect_still_establishes_anchor_for_shift_range() {
        let mut state = state_with_items(8);
        // Simulate Select All (no anchor)
        for i in 0..8 {
            state.selected.insert(format!("item://{i}"));
        }
        state.selection_anchor = None;

        // Normal click on already-selected tile 2 deselects it and sets anchor = 2
        state.toggle_selection("item://2", false);
        assert!(!state.selected.contains("item://2"));

        // Shift-click tile 5 restores tile 2 and ensures 2..=5 are selected
        state.toggle_selection("item://5", true);
        for i in 2..=5 {
            assert!(state.selected.contains(&format!("item://{i}")));
        }

        // Establish anchor at tile 7, clear middle tiles, then normal-click already-selected tile 1
        state.selected.remove("item://3");
        state.selected.remove("item://4");
        state.selected.remove("item://6");
        state.toggle_selection("item://7", false); // deselects 7, anchor = 7
        state.toggle_selection("item://1", false); // deselects 1, moves anchor = 1
        state.toggle_selection("item://3", true); // range should be 1..=3, NOT 3..=7
        assert!(state.selected.contains("item://1"));
        assert!(state.selected.contains("item://2"));
        assert!(state.selected.contains("item://3"));
        assert!(!state.selected.contains("item://4"));
        assert!(!state.selected.contains("item://6"));
        assert!(!state.selected.contains("item://7"));
    }
}
