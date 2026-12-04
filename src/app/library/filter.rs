use super::{
    entry::{
        camera_label, codec_label, dimensions, display_height, display_width, file_size, has_gps,
        lens_label,
    },
    records::Edit,
};
use crate::media::{ImageEntry, decoder::is_raw};

#[derive(Default, Clone, PartialEq)]
pub struct Filter {
    pub show_photos: bool,
    pub show_videos: bool,
    pub show_raw: bool,
    pub search: String,
    pub exclude: String,
    pub rating: i32,
    /// 0 = at least (>=), 1 = exact (=), 2 = unrated
    pub rating_mode: i32,
    /// 0 = all, 1 = hide rejected, 2 = rejected only
    pub rejected_mode: i32,
    pub from: String,
    pub to: String,
    pub camera: String,
    pub lens: String,
    pub format: String,
    pub codec: String,
    pub size_min: Option<u64>,
    pub size_max: Option<u64>,
    /// 0 = exact (=), 1 = at most (<=), 2 = at least (>=)
    pub width_op: i32,
    pub width_px: Option<u32>,
    /// 0 = exact (=), 1 = at most (<=), 2 = at least (>=)
    pub height_op: i32,
    pub height_px: Option<u32>,
    /// 0 = any, 1 = landscape (w > h), 2 = portrait (h > w)
    pub orientation: i32,
    pub gps_only: bool,
    pub pair: bool,
}
/// Pre-normalized filter state compiled once per `project()` pass so filtering
/// avoids repeating needle lowercasing, date parsing, and search tokenization per entry.
pub struct CompiledFilter<'a> {
    filter: &'a Filter,
    camera_lower: Option<String>,
    lens_lower: Option<String>,
    format_trim: Option<&'a str>,
    codec_lower: Option<String>,
    from_date: Option<chrono::NaiveDate>,
    to_date: Option<chrono::NaiveDate>,
    pos_tokens: Vec<String>,
    neg_tokens: Vec<String>,
}

impl<'a> CompiledFilter<'a> {
    pub fn matches(&self, e: &ImageEntry, edit: &Edit) -> bool {
        let f = self.filter;
        let kind_ok = if !f.show_photos && !f.show_videos && !f.show_raw {
            true
        } else {
            (f.show_photos && !e.video)
                || (f.show_videos && e.video)
                || (f.show_raw && is_raw(&e.format))
        };
        if !kind_ok {
            return false;
        }

        let rejected_ok = match f.rejected_mode {
            1 => !edit.rejected,
            2 => edit.rejected,
            _ => true,
        };
        if !rejected_ok {
            return false;
        }

        let rating_ok = match f.rating_mode {
            2 => edit.rating == 0 && !edit.rejected,
            1 if (1..=5).contains(&f.rating) => edit.rating == f.rating,
            _ if (1..=5).contains(&f.rating) => edit.rating >= f.rating,
            _ => true,
        };
        if !rating_ok {
            return false;
        }

        if let Some(ref needle) = self.camera_lower
            && camera_label(e).to_lowercase() != *needle
        {
            return false;
        }

        if let Some(ref needle) = self.lens_lower
            && lens_label(e).to_lowercase() != *needle
        {
            return false;
        }

        if let Some(fmt) = self.format_trim
            && !e.format.eq_ignore_ascii_case(fmt)
        {
            return false;
        }

        if let Some(ref needle) = self.codec_lower
            && codec_label(e).to_lowercase() != *needle
        {
            return false;
        }

        if !f.from.is_empty() || !f.to.is_empty() {
            let Some(date) = e.date else {
                return false;
            };
            let local_day = date.with_timezone(&chrono::Local).date_naive();
            if let Some(from) = self.from_date {
                if local_day < from {
                    return false;
                }
            } else if !f.from.is_empty() {
                let d = local_day.format("%Y-%m-%d").to_string();
                if d.as_str() < f.from.as_str() {
                    return false;
                }
            }
            if let Some(to) = self.to_date {
                if local_day > to {
                    return false;
                }
            } else if !f.to.is_empty() {
                let d = local_day.format("%Y-%m-%d").to_string();
                if d.as_str() > f.to.as_str() {
                    return false;
                }
            }
        }

        if f.size_min.is_some() || f.size_max.is_some() {
            let Some(bytes) = file_size(e) else {
                return false;
            };
            if f.size_min.is_some_and(|min| bytes < min) {
                return false;
            }
            if f.size_max.is_some_and(|max| bytes > max) {
                return false;
            }
        }

        if let Some(target_w) = f.width_px {
            let Some(w) = display_width(e) else {
                return false;
            };
            if !matches_dim_axis(w, f.width_op, target_w) {
                return false;
            }
        }
        if let Some(target_h) = f.height_px {
            let Some(h) = display_height(e) else {
                return false;
            };
            if !matches_dim_axis(h, f.height_op, target_h) {
                return false;
            }
        }

        if f.orientation != 0 {
            let Some((w, h)) = dimensions(e) else {
                return false;
            };
            let orient_ok = match f.orientation {
                1 => w > h,
                2 => h > w,
                _ => true,
            };
            if !orient_ok {
                return false;
            }
        }

        if f.gps_only && !has_gps(e) {
            return false;
        }

        if !self.pos_tokens.is_empty() || !self.neg_tokens.is_empty() {
            let name = e
                .path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_lowercase();
            let ext = e
                .path
                .extension()
                .unwrap_or_default()
                .to_string_lossy()
                .to_lowercase();
            let cam = camera_label(e).to_lowercase();
            let lens = lens_label(e).to_lowercase();
            let fmt = e.format.to_lowercase();
            let codec = codec_label(e).to_lowercase();

            for tok in &self.pos_tokens {
                if !(name.contains(tok.as_str())
                    || cam.contains(tok.as_str())
                    || lens.contains(tok.as_str())
                    || fmt.contains(tok.as_str())
                    || codec.contains(tok.as_str()))
                {
                    return false;
                }
            }
            for neg in &self.neg_tokens {
                if entry_matches_exclude_term(neg, &name, &ext, &cam, &lens, &fmt, &codec) {
                    return false;
                }
            }
        }

        true
    }
}

impl Filter {
    pub fn compile(&self) -> CompiledFilter<'_> {
        let camera_lower =
            (!self.camera.trim().is_empty()).then(|| self.camera.trim().to_lowercase());
        let lens_lower = (!self.lens.trim().is_empty()).then(|| self.lens.trim().to_lowercase());
        let format_trim = (!self.format.trim().is_empty()).then(|| self.format.trim());
        let codec_lower = (!self.codec.trim().is_empty()).then(|| self.codec.trim().to_lowercase());
        let from_date = (!self.from.is_empty())
            .then(|| chrono::NaiveDate::parse_from_str(&self.from, "%Y-%m-%d").ok())
            .flatten();
        let to_date = (!self.to.is_empty())
            .then(|| chrono::NaiveDate::parse_from_str(&self.to, "%Y-%m-%d").ok())
            .flatten();
        let mut pos_tokens = Vec::new();
        let mut neg_tokens = Vec::new();
        for token in self.search.split_whitespace() {
            if let Some(neg) = token.strip_prefix('-')
                && !neg.is_empty()
                && !neg.starts_with('-')
            {
                if neg != "." {
                    neg_tokens.push(neg.to_lowercase());
                }
                continue;
            }
            pos_tokens.push(token.to_lowercase());
        }
        for term in iter_exclude_terms(&self.exclude) {
            neg_tokens.push(term.to_lowercase());
        }
        CompiledFilter {
            filter: self,
            camera_lower,
            lens_lower,
            format_trim,
            codec_lower,
            from_date,
            to_date,
            pos_tokens,
            neg_tokens,
        }
    }

    pub fn matches(&self, e: &ImageEntry, edit: &Edit) -> bool {
        self.compile().matches(e, edit)
    }

    pub fn validate(&self) -> Result<(), String> {
        for date in [&self.from, &self.to] {
            if !date.is_empty() && chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").is_err() {
                return Err("Dates must use DD-MM-YYYY or YYYY-MM-DD".into());
            }
        }
        if !self.from.is_empty() && !self.to.is_empty() && self.from > self.to {
            return Err("Start date must precede end date".into());
        }
        if matches!((self.size_min, self.size_max), (Some(a), Some(b)) if a > b) {
            return Err("Minimum size must not exceed maximum size".into());
        }
        Ok(())
    }

    pub fn has_active_filters(&self) -> bool {
        self.show_photos
            || self.show_videos
            || self.show_raw
            || !self.search.trim().is_empty()
            || self.drawer_filter_count() > 0
    }

    pub fn drawer_filter_count(&self) -> i32 {
        let mut count = 0;
        if self.rating_mode == 2 || (1..=5).contains(&self.rating) {
            count += 1;
        }
        if self.rejected_mode != 0 {
            count += 1;
        }
        if !self.from.is_empty() || !self.to.is_empty() {
            count += 1;
        }
        if !self.camera.trim().is_empty() {
            count += 1;
        }
        if !self.lens.trim().is_empty() {
            count += 1;
        }
        if !self.format.trim().is_empty() {
            count += 1;
        }
        if !self.codec.trim().is_empty() {
            count += 1;
        }
        if self.size_min.is_some() || self.size_max.is_some() {
            count += 1;
        }
        if self.width_px.is_some() || self.height_px.is_some() {
            count += 1;
        }
        if self.orientation != 0 {
            count += 1;
        }
        if self.gps_only {
            count += 1;
        }
        if !parse_exclude_terms(&self.exclude).is_empty() {
            count += 1;
        }
        count
    }

    pub fn chips(&self, date_preset: i32) -> Vec<(String, String)> {
        let mut out = Vec::new();
        if self.show_photos {
            out.push(("photos".into(), "Photos".into()));
        }
        if self.show_videos {
            out.push(("videos".into(), "Videos".into()));
        }
        if self.show_raw {
            out.push(("raw".into(), "RAW".into()));
        }
        if !self.search.trim().is_empty() {
            out.push(("search".into(), format!("\"{}\"", self.search.trim())));
        }
        if self.rating_mode == 2 {
            out.push(("rating".into(), "Unrated".into()));
        } else if (1..=5).contains(&self.rating) {
            let prefix = if self.rating_mode == 1 { "=" } else { "≥" };
            out.push(("rating".into(), format!("{prefix} {}★", self.rating)));
        }
        if self.rejected_mode == 1 {
            out.push(("rejected".into(), "Hide rejected".into()));
        } else if self.rejected_mode == 2 {
            out.push(("rejected".into(), "Rejected only".into()));
        }
        if !self.from.is_empty() || !self.to.is_empty() {
            let label = match date_preset {
                1 => "Last 7d".into(),
                2 => "Last 30d".into(),
                3 => "This year".into(),
                _ => match (self.from.is_empty(), self.to.is_empty()) {
                    (false, false) => format!("{} → {}", self.from, self.to),
                    (false, true) => format!("From {}", self.from),
                    (true, false) => format!("Until {}", self.to),
                    (true, true) => String::new(),
                },
            };
            if !label.is_empty() {
                out.push(("date".into(), label));
            }
        }
        if !self.camera.trim().is_empty() {
            out.push(("camera".into(), self.camera.trim().into()));
        }
        if !self.lens.trim().is_empty() {
            out.push(("lens".into(), self.lens.trim().into()));
        }
        if !self.format.trim().is_empty() {
            out.push(("format".into(), self.format.trim().into()));
        }
        if !self.codec.trim().is_empty() {
            out.push(("codec".into(), self.codec.trim().into()));
        }
        if self.size_min.is_some() || self.size_max.is_some() {
            let label = match (self.size_min, self.size_max) {
                (Some(a), Some(b)) => {
                    format!("{} – {}", format_size_short(a), format_size_short(b))
                }
                (Some(a), None) => format!("≥ {}", format_size_short(a)),
                (None, Some(b)) => format!("≤ {}", format_size_short(b)),
                (None, None) => String::new(),
            };
            if !label.is_empty() {
                out.push(("size".into(), label));
            }
        }
        if self.width_px.is_some() || self.height_px.is_some() {
            let label = match (self.width_px, self.height_px) {
                (Some(w), Some(h)) if self.width_op == self.height_op => {
                    if self.width_op == 0 {
                        format!("{w} × {h}px")
                    } else {
                        format!("{} {w} × {h}px", dim_op_symbol(self.width_op))
                    }
                }
                (Some(w), Some(h)) => format!(
                    "W {} {w} × H {} {h}px",
                    dim_op_symbol(self.width_op),
                    dim_op_symbol(self.height_op)
                ),
                (Some(w), None) => format!("W {} {w}px", dim_op_symbol(self.width_op)),
                (None, Some(h)) => format!("H {} {h}px", dim_op_symbol(self.height_op)),
                (None, None) => String::new(),
            };
            if !label.is_empty() {
                out.push(("dimensions".into(), label));
            }
        }
        if self.orientation == 1 {
            out.push(("orientation".into(), "Landscape".into()));
        } else if self.orientation == 2 {
            out.push(("orientation".into(), "Portrait".into()));
        }
        if self.gps_only {
            out.push(("gps".into(), "Has GPS".into()));
        }
        for term in parse_exclude_terms(&self.exclude) {
            out.push((format!("exclude:{term}"), format!("Not {term}")));
        }
        out
    }
}

fn iter_exclude_terms(raw: &str) -> impl Iterator<Item = &str> {
    raw.split(|c: char| c.is_whitespace() || c == ',')
        .map(|part| part.trim().trim_start_matches('-'))
        .filter(|t| !t.is_empty() && *t != ".")
}

pub fn parse_exclude_terms(raw: &str) -> Vec<String> {
    let mut terms = Vec::new();
    for t in iter_exclude_terms(raw) {
        if !terms.iter().any(|x: &String| x.eq_ignore_ascii_case(t)) {
            terms.push(t.to_string());
        }
    }
    terms
}

pub fn remove_exclude_term(raw: &str, target: &str) -> String {
    parse_exclude_terms(raw)
        .into_iter()
        .filter(|t| !t.eq_ignore_ascii_case(target))
        .collect::<Vec<_>>()
        .join(", ")
}

fn entry_matches_exclude_term(
    term: &str,
    name: &str,
    ext: &str,
    cam: &str,
    lens: &str,
    fmt: &str,
    codec: &str,
) -> bool {
    if let Some(wanted_ext) = term.strip_prefix('.')
        && !wanted_ext.is_empty()
    {
        return ext == wanted_ext || fmt == wanted_ext;
    }
    name.contains(term)
        || cam.contains(term)
        || lens.contains(term)
        || fmt.contains(term)
        || codec.contains(term)
}

fn dim_op_symbol(op: i32) -> &'static str {
    match op {
        1 => "≤",
        2 => "≥",
        _ => "=",
    }
}

fn matches_dim_axis(actual: u32, op: i32, target: u32) -> bool {
    match op {
        1 => actual <= target,
        2 => actual >= target,
        _ => actual == target,
    }
}

pub fn parse_px(input: &str, axis: &str) -> Result<Option<u32>, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let lower = trimmed.to_lowercase();
    let num = lower.strip_suffix("px").unwrap_or(&lower).trim();
    let value = num
        .parse::<u32>()
        .ok()
        .filter(|&v| v > 0)
        .ok_or_else(|| format!("{axis} must be a positive number of pixels"))?;
    Ok(Some(value))
}

pub fn normalize_date(input: &str) -> Result<String, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if let Ok(date) = chrono::NaiveDate::parse_from_str(trimmed, "%d-%m-%Y") {
        return Ok(date.format("%Y-%m-%d").to_string());
    }
    if let Ok(date) = chrono::NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
        return Ok(date.format("%Y-%m-%d").to_string());
    }
    Err("Dates must use DD-MM-YYYY or YYYY-MM-DD".into())
}

pub fn parse_size_bytes(input: &str) -> Result<Option<u64>, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let lower = trimmed.to_lowercase();
    let (num_str, multiplier) = if let Some(s) = lower.strip_suffix("gb") {
        (s, 1_000_000_000.0)
    } else if let Some(s) = lower.strip_suffix("mb") {
        (s, 1_000_000.0)
    } else if let Some(s) = lower.strip_suffix("kb") {
        (s, 1_000.0)
    } else if let Some(s) = lower.strip_suffix('b') {
        (s, 1.0)
    } else {
        (lower.as_str(), 1_000_000.0)
    };
    let value = num_str
        .trim()
        .parse::<f64>()
        .map_err(|_| "Enter a valid size (e.g. 10 or 500 KB)".to_string())?;
    if !value.is_finite() || value < 0.0 || value > u64::MAX as f64 / multiplier {
        return Err("Size must be a non-negative number".into());
    }
    Ok(Some((value * multiplier).round() as u64))
}

pub fn format_size_short(bytes: u64) -> String {
    if bytes >= 1_000_000_000 {
        let v = bytes as f64 / 1_000_000_000.0;
        if (v - v.round()).abs() < 0.05 {
            format!("{:.0} GB", v)
        } else {
            format!("{:.1} GB", v)
        }
    } else if bytes >= 1_000_000 {
        let v = bytes as f64 / 1_000_000.0;
        if (v - v.round()).abs() < 0.05 {
            format!("{:.0} MB", v)
        } else {
            format!("{:.1} MB", v)
        }
    } else if bytes >= 1_000 {
        format!("{} KB", (bytes as f64 / 1_000.0).round() as u64)
    } else {
        format!("{bytes} B")
    }
}

use super::{projection::project_with_selection, sorting};
use crate::app::{AppWindow, FilterChip, State, duplicates::ui::exit_duplicate_mode_in_state};
use slint::{Model, VecModel};
use std::{
    path::PathBuf,
    rc::Rc,
    sync::{Arc, Mutex},
    time::Duration,
};

pub(crate) fn sync_filter_badges(w: &AppWindow, s: &State) {
    w.set_drawer_filter_count(s.filter.drawer_filter_count());
    let chips: Vec<FilterChip> = s
        .filter
        .chips(w.get_date_preset())
        .into_iter()
        .map(|(key, label)| FilterChip {
            key: key.into(),
            label: label.into(),
        })
        .collect();
    w.set_active_filter_chips(Rc::new(VecModel::from(chips)).into());
}

pub fn refresh_filter_options(w: &AppWindow, s: &mut State) {
    let (cameras, lenses, formats, codecs) = super::catalog::all_filter_options(&s.all);

    let cam_idx = if s.filter.camera.is_empty() {
        0
    } else {
        cameras
            .iter()
            .skip(1)
            .position(|c| c == &s.filter.camera)
            .map_or_else(
                || {
                    s.filter.camera.clear();
                    0
                },
                |i| i + 1,
            )
    };
    let lens_idx = if s.filter.lens.is_empty() {
        0
    } else {
        lenses
            .iter()
            .skip(1)
            .position(|l| l == &s.filter.lens)
            .map_or_else(
                || {
                    s.filter.lens.clear();
                    0
                },
                |i| i + 1,
            )
    };
    let fmt_idx = if s.filter.format.is_empty() {
        0
    } else {
        formats
            .iter()
            .skip(1)
            .position(|f| f == &s.filter.format)
            .map_or_else(
                || {
                    s.filter.format.clear();
                    0
                },
                |i| i + 1,
            )
    };
    let codec_idx = if s.filter.codec.is_empty() {
        0
    } else {
        codecs
            .iter()
            .skip(1)
            .position(|c| c == &s.filter.codec)
            .map_or_else(
                || {
                    s.filter.codec.clear();
                    0
                },
                |i| i + 1,
            )
    };

    w.set_camera_options(
        Rc::new(VecModel::from(
            cameras
                .into_iter()
                .map(slint::SharedString::from)
                .collect::<Vec<_>>(),
        ))
        .into(),
    );
    w.set_camera_index(cam_idx as i32);
    w.set_lens_options(
        Rc::new(VecModel::from(
            lenses
                .into_iter()
                .map(slint::SharedString::from)
                .collect::<Vec<_>>(),
        ))
        .into(),
    );
    w.set_lens_index(lens_idx as i32);
    w.set_format_options(
        Rc::new(VecModel::from(
            formats
                .into_iter()
                .map(slint::SharedString::from)
                .collect::<Vec<_>>(),
        ))
        .into(),
    );
    w.set_format_index(fmt_idx as i32);
    w.set_codec_options(
        Rc::new(VecModel::from(
            codecs
                .into_iter()
                .map(slint::SharedString::from)
                .collect::<Vec<_>>(),
        ))
        .into(),
    );
    w.set_codec_index(codec_idx as i32);
}

fn selected_option(model: slint::ModelRc<slint::SharedString>, index: i32) -> String {
    if index <= 0 {
        return String::new();
    }
    model
        .row_data(index as usize)
        .map(|s| s.to_string())
        .unwrap_or_default()
}

fn read_filter_from_ui(w: &AppWindow) -> Result<super::catalog::Filter, String> {
    let from = super::catalog::normalize_date(w.get_date_from().as_str())?;
    let to = super::catalog::normalize_date(w.get_date_to().as_str())?;
    let size_min = super::catalog::parse_size_bytes(w.get_size_min().as_str())?;
    let size_max = super::catalog::parse_size_bytes(w.get_size_max().as_str())?;
    let width_px = super::catalog::parse_px(w.get_dim_width().as_str(), "Width")?;
    let height_px = super::catalog::parse_px(w.get_dim_height().as_str(), "Height")?;
    let filter = super::catalog::Filter {
        show_photos: w.get_filter_photos(),
        show_videos: w.get_filter_videos(),
        show_raw: w.get_filter_raw(),
        search: w.get_search_filter().to_string(),
        exclude: w.get_exclude_filter().to_string(),
        rating: w.get_rating_filter(),
        rating_mode: w.get_rating_mode(),
        rejected_mode: w.get_rejected_filter(),
        width_op: w.get_dim_width_op(),
        width_px,
        height_op: w.get_dim_height_op(),
        height_px,
        from,
        to,
        camera: selected_option(w.get_camera_options(), w.get_camera_index()),
        lens: selected_option(w.get_lens_options(), w.get_lens_index()),
        format: selected_option(w.get_format_options(), w.get_format_index()),
        codec: selected_option(w.get_codec_options(), w.get_codec_index()),
        size_min,
        size_max,
        orientation: w.get_orientation_filter(),
        gps_only: w.get_gps_only(),
        pair: w.get_pair_files(),
    };
    filter.validate()?;
    Ok(filter)
}

pub(crate) fn apply_filter_now(w: &AppWindow, state: &Arc<Mutex<State>>) {
    apply_filter_with_selection(w, state, None);
}

pub(crate) fn apply_filter_with_selection(
    w: &AppWindow,
    state: &Arc<Mutex<State>>,
    preferred_path: Option<PathBuf>,
) {
    w.set_library_filter_pending(false);
    match read_filter_from_ui(w) {
        Ok(filter) => {
            w.set_library_filter_error("".into());
            let mut s = state.lock().unwrap();
            s.filter = filter;
            super::projection::project_with_selection(w, &mut s, preferred_path, None);
        }
        Err(error) => {
            w.set_library_filter_error(error.into());
        }
    }
}

fn find_option_index(model: slint::ModelRc<slint::SharedString>, target: &str) -> Option<i32> {
    if target.is_empty() {
        return None;
    }
    for i in 1..model.row_count() {
        if model
            .row_data(i)
            .is_some_and(|v| v.as_str().eq_ignore_ascii_case(target))
        {
            return Some(i as i32);
        }
    }
    None
}

pub(super) fn wire_filters(
    w: &crate::app::AppWindow,
    state: &std::sync::Arc<std::sync::Mutex<crate::app::State>>,
    filter_timer: &std::rc::Rc<slint::Timer>,
) {
    use slint::ComponentHandle;
    {
        let weak = w.as_weak();
        let s = state.clone();
        let timer = filter_timer.clone();
        w.on_apply_filter(move || {
            timer.stop();
            if let Some(w) = weak.upgrade() {
                apply_filter_now(&w, &s);
            }
        });
    }
    {
        let weak = w.as_weak();
        let s = state.clone();
        let timer = filter_timer.clone();
        w.on_schedule_filter(move || {
            if let Some(w) = weak.upgrade() {
                w.set_library_filter_pending(true);
            }
            let weak_fire = weak.clone();
            let s_fire = s.clone();
            timer.start(
                slint::TimerMode::SingleShot,
                Duration::from_millis(120),
                move || {
                    if let Some(w) = weak_fire.upgrade() {
                        apply_filter_now(&w, &s_fire);
                    }
                },
            );
        });
    }
    {
        let weak = w.as_weak();
        let s = state.clone();
        let timer = filter_timer.clone();
        w.on_apply_date_preset(move |preset| {
            timer.stop();
            let Some(w) = weak.upgrade() else { return };
            let today = chrono::Local::now().date_naive();
            if let Some((from, to)) = date_preset_bounds(preset, today) {
                w.set_date_from(from.format("%d-%m-%Y").to_string().into());
                w.set_date_to(to.format("%d-%m-%Y").to_string().into());
                w.set_date_preset(preset);
            } else {
                w.set_date_from("".into());
                w.set_date_to("".into());
                w.set_date_preset(0);
            }
            apply_filter_now(&w, &s);
        });
    }
    {
        let weak = w.as_weak();
        let s = state.clone();
        let timer = filter_timer.clone();
        w.on_remove_filter_chip(move |key| {
            timer.stop();
            let Some(w) = weak.upgrade() else { return };
            match key.as_str() {
                "photos" => w.set_filter_photos(false),
                "videos" => w.set_filter_videos(false),
                "raw" => w.set_filter_raw(false),
                "search" => w.set_search_filter("".into()),
                "rating" => {
                    w.set_rating_filter(0);
                    w.set_rating_mode(0);
                }
                "rejected" => w.set_rejected_filter(0),
                "dimensions" => {
                    w.set_dim_width("".into());
                    w.set_dim_width_op(0);
                    w.set_dim_height("".into());
                    w.set_dim_height_op(0);
                }
                "date" => {
                    w.set_date_preset(0);
                    w.set_date_from("".into());
                    w.set_date_to("".into());
                }
                "camera" => w.set_camera_index(0),
                "lens" => w.set_lens_index(0),
                "format" => w.set_format_index(0),
                "codec" => w.set_codec_index(0),
                "size" => {
                    w.set_size_min("".into());
                    w.set_size_max("".into());
                }
                "orientation" => w.set_orientation_filter(0),
                "gps" => w.set_gps_only(false),
                other => {
                    if let Some(term) = other.strip_prefix("exclude:") {
                        let next = remove_exclude_term(w.get_exclude_filter().as_str(), term);
                        w.set_exclude_filter(next.into());
                    }
                }
            }
            apply_filter_now(&w, &s);
        });
    }
    {
        let weak = w.as_weak();
        let s = state.clone();
        let timer = filter_timer.clone();
        w.on_clear_filters(move || {
            timer.stop();
            let Some(w) = weak.upgrade() else { return };
            w.set_filter_photos(false);
            w.set_filter_videos(false);
            w.set_filter_raw(false);
            w.set_search_filter("".into());
            w.set_exclude_filter("".into());
            w.set_rating_filter(0);
            w.set_rating_mode(0);
            w.set_rejected_filter(0);
            w.set_dim_width("".into());
            w.set_dim_width_op(0);
            w.set_dim_height("".into());
            w.set_dim_height_op(0);
            w.set_date_preset(0);
            w.set_date_from("".into());
            w.set_date_to("".into());
            w.set_camera_index(0);
            w.set_lens_index(0);
            w.set_format_index(0);
            w.set_codec_index(0);
            w.set_size_min("".into());
            w.set_size_max("".into());
            w.set_orientation_filter(0);
            w.set_gps_only(false);
            apply_filter_now(&w, &s);
        });
    }
    {
        let weak = w.as_weak();
        let s = state.clone();
        let timer = filter_timer.clone();
        w.on_filter_by_dimensions(move |path| {
            timer.stop();
            let Some(w) = weak.upgrade() else { return };
            let target = {
                let s = s.lock().unwrap();
                crate::app::state::resolve_entry_by_path(&s, path.as_str())
                    .and_then(|e| super::catalog::dimensions(e).map(|dims| (e.path.clone(), dims)))
            };
            let Some((path, (width, height))) = target else {
                return;
            };
            w.set_dim_width(width.to_string().into());
            w.set_dim_width_op(0);
            w.set_dim_height(height.to_string().into());
            w.set_dim_height_op(0);
            w.set_filters_open(true);
            w.set_library_filter_pending(false);
            match read_filter_from_ui(&w) {
                Ok(filter) => {
                    w.set_library_filter_error("".into());
                    w.set_group_mode(0);
                    w.set_sort_column(sorting::Column::Resolution.index());
                    w.set_sort_descending(true);
                    let mut s = s.lock().unwrap();
                    if s.duplicate_mode {
                        exit_duplicate_mode_in_state(&w, &mut s, false);
                    }
                    s.sort_column = sorting::Column::Resolution;
                    s.descending = true;
                    s.filter = filter;
                    project_with_selection(&w, &mut s, Some(path), None);
                }
                Err(error) => {
                    w.set_library_filter_error(error.into());
                }
            }
        });
    }
    {
        let weak = w.as_weak();
        let s = state.clone();
        let timer = filter_timer.clone();
        w.on_filter_by_camera(move |path| {
            timer.stop();
            let Some(w) = weak.upgrade() else { return };
            let target = {
                let s = s.lock().unwrap();
                crate::app::state::resolve_entry_by_path(&s, path.as_str())
                    .map(|e| (e.path.clone(), super::catalog::camera_label(e)))
            };
            let Some((path, camera)) = target else { return };
            if let Some(opt_idx) = find_option_index(w.get_camera_options(), &camera) {
                {
                    let mut s = s.lock().unwrap();
                    if s.duplicate_mode {
                        exit_duplicate_mode_in_state(&w, &mut s, true);
                    }
                }
                w.set_camera_index(opt_idx);
                apply_filter_with_selection(&w, &s, Some(path));
            }
        });
    }
    {
        let weak = w.as_weak();
        let s = state.clone();
        let timer = filter_timer.clone();
        w.on_filter_by_format(move |path| {
            timer.stop();
            let Some(w) = weak.upgrade() else { return };
            let target = {
                let s = s.lock().unwrap();
                crate::app::state::resolve_entry_by_path(&s, path.as_str())
                    .map(|e| (e.path.clone(), e.format.trim().to_string()))
            };
            let Some((path, format)) = target else { return };
            if let Some(opt_idx) = find_option_index(w.get_format_options(), &format) {
                {
                    let mut s = s.lock().unwrap();
                    if s.duplicate_mode {
                        exit_duplicate_mode_in_state(&w, &mut s, true);
                    }
                }
                w.set_format_index(opt_idx);
                apply_filter_with_selection(&w, &s, Some(path));
            }
        });
    }
}

fn date_preset_bounds(
    preset: i32,
    today: chrono::NaiveDate,
) -> Option<(chrono::NaiveDate, chrono::NaiveDate)> {
    use chrono::Datelike;
    match preset {
        1 => Some((today - chrono::Duration::days(6), today)),
        2 => Some((today - chrono::Duration::days(29), today)),
        3 => chrono::NaiveDate::from_ymd_opt(today.year(), 1, 1).map(|jan1| (jan1, today)),
        _ => None,
    }
}

#[cfg(test)]
mod filter_ui_tests {
    use super::date_preset_bounds;

    #[test]
    fn date_presets_cover_exact_inclusive_ranges_ending_today() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 12, 2).unwrap();
        assert_eq!(
            date_preset_bounds(1, today),
            Some((
                chrono::NaiveDate::from_ymd_opt(2026, 11, 26).unwrap(),
                today
            ))
        );
        assert_eq!(
            date_preset_bounds(2, today),
            Some((chrono::NaiveDate::from_ymd_opt(2026, 11, 3).unwrap(), today))
        );
        assert_eq!(
            date_preset_bounds(3, today),
            Some((chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(), today))
        );
        assert_eq!(date_preset_bounds(0, today), None);
    }

    #[test]
    fn exclude_terms_and_search_negation_filter_words_and_extensions() {
        use super::{Filter, parse_exclude_terms, remove_exclude_term};
        use crate::app::library::records::Edit;
        use crate::media::ImageEntry;
        use std::path::PathBuf;

        let make = |name: &str, format: &str, camera: &str| ImageEntry {
            path: PathBuf::from(format!("/photos/{name}")),
            format: format.into(),
            orientation: 1,
            video: false,
            date: None,
            metadata: std::sync::Arc::new(serde_json::json!({ "Model": camera })),
            source: "EXIF",
            file_size: None,
            mtime_ns: None,
        };

        let png_file = make("screenshot_01.png", "PNG", "");
        let png_named_jpg = make("png_export.jpg", "JPEG", "Sony A7IV");
        let holiday_jpg = make("holiday-01.jpg", "JPEG", "Sony A7IV");
        let clip_mov = make("holiday_clip.mov", "MOV", "iPhone");
        let edit = Edit::default();

        // Dot-prefixed extension exclusion only matches `.png` extension/format, not `png_export.jpg`.
        let ext_filter = Filter {
            exclude: ".png, .mov".into(),
            ..Filter::default()
        };
        assert!(!ext_filter.matches(&png_file, &edit));
        assert!(ext_filter.matches(&png_named_jpg, &edit));
        assert!(ext_filter.matches(&holiday_jpg, &edit));
        assert!(!ext_filter.matches(&clip_mov, &edit));
        assert_eq!(ext_filter.drawer_filter_count(), 1);
        assert_eq!(
            ext_filter.chips(0),
            vec![
                ("exclude:.png".into(), "Not .png".into()),
                ("exclude:.mov".into(), "Not .mov".into()),
            ]
        );
        assert_eq!(remove_exclude_term(".png, .mov", ".png"), ".mov");
        assert_eq!(
            parse_exclude_terms("  screenshot, .png  .PNG "),
            vec!["screenshot", ".png"]
        );

        // Inline `-word` and `-.ext` negation inside Search works alongside include terms and hyphenated names.
        let search_filter = Filter {
            search: "holiday -.mov".into(),
            ..Filter::default()
        };
        assert!(search_filter.matches(&holiday_jpg, &edit));
        assert!(!search_filter.matches(&clip_mov, &edit));
        assert!(!search_filter.matches(&png_file, &edit));

        let hyphen_search = Filter {
            search: "holiday-01".into(),
            ..Filter::default()
        };
        assert!(hyphen_search.matches(&holiday_jpg, &edit));

        // Incomplete `-.` while typing must not match or hide every file.
        let dot_neg_search = Filter {
            search: "-.".into(),
            ..Filter::default()
        };
        assert!(dot_neg_search.matches(&holiday_jpg, &edit));
        assert!(dot_neg_search.matches(&png_file, &edit));
        let dot_neg_exclude = Filter {
            exclude: "-.".into(),
            ..Filter::default()
        };
        assert!(dot_neg_exclude.matches(&holiday_jpg, &edit));
        assert_eq!(dot_neg_exclude.drawer_filter_count(), 0);

        // Positive dot-prefixed substring search still matches filenames containing `.draft`.
        let draft_jpg = make("portrait.draft.jpg", "JPEG", "Sony A7IV");
        let dot_positive = Filter {
            search: ".draft".into(),
            ..Filter::default()
        };
        assert!(dot_positive.matches(&draft_jpg, &edit));
        assert!(!dot_positive.matches(&holiday_jpg, &edit));

        // Leading dashes in Exclude deduplicate with bare terms into one clean chip.
        assert_eq!(
            parse_exclude_terms("png, -png, --.MOV, .mov"),
            vec!["png", ".MOV"]
        );
        let dedup_filter = Filter {
            exclude: "png, -png".into(),
            ..Filter::default()
        };
        assert_eq!(
            dedup_filter.chips(0),
            vec![("exclude:png".into(), "Not png".into())]
        );
    }
}
