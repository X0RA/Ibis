use chrono::{Datelike, NaiveDate};
use std::path::PathBuf;

// UI dates use DD-MM-YYYY. ISO (YYYY-MM-DD) is retained internally for filtering and subfolders.
pub fn filter_date(text: &str) -> Result<String, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(String::new());
    }
    parse_display_date(text)
        .map(|date| date.format("%Y-%m-%d").to_string())
        .ok_or_else(|| "Enter dates as DD-MM-YYYY.".into())
}

pub fn parse_display_date(text: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(text, "%d-%m-%Y")
        .ok()
        .filter(|date| date.format("%d-%m-%Y").to_string() == text)
}

pub fn display_date(iso: &str) -> String {
    NaiveDate::parse_from_str(iso, "%Y-%m-%d")
        .map(|date| date.format("%d-%m-%Y").to_string())
        .unwrap_or_else(|_| "Unknown date".into())
}

pub fn month_label(month: i32, year: i32) -> String {
    NaiveDate::from_ymd_opt(year, month as u32, 1)
        .map(|date| date.format("%B %Y").to_string())
        .unwrap_or_default()
}

pub fn format_date(day: i32, month: i32, year: i32) -> String {
    NaiveDate::from_ymd_opt(year, month as u32, day as u32)
        .map(|date| date.format("%d-%m-%Y").to_string())
        .unwrap_or_default()
}

pub fn calendar_day(month: i32, year: i32, row: i32, column: i32) -> i32 {
    let Some(first) = NaiveDate::from_ymd_opt(year, month as u32, 1) else {
        return 0;
    };
    let day = row * 7 + column + 1 - first.weekday().num_days_from_monday() as i32;
    if NaiveDate::from_ymd_opt(year, month as u32, day as u32).is_some() {
        day
    } else {
        0
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SubfolderMode {
    #[default]
    Flat,
    Year,
    YearMonth,
    YearMonthFlat,
    Date,
    YearMonthDay,
}

impl SubfolderMode {
    pub fn from_index(index: i32) -> Self {
        match index {
            1 => Self::Year,
            2 => Self::YearMonth,
            3 => Self::YearMonthFlat,
            4 => Self::Date,
            5 => Self::YearMonthDay,
            _ => Self::Flat,
        }
    }

    pub fn index(self) -> i32 {
        match self {
            Self::Flat => 0,
            Self::Year => 1,
            Self::YearMonth => 2,
            Self::YearMonthFlat => 3,
            Self::Date => 4,
            Self::YearMonthDay => 5,
        }
    }

    /// Returns relative subfolder components for an item's ISO date (`YYYY-MM-DD`).
    pub fn relative_dir(self, iso_date: &str) -> PathBuf {
        if self == Self::Flat {
            return PathBuf::new();
        }
        let Some(date) = NaiveDate::parse_from_str(iso_date, "%Y-%m-%d").ok() else {
            return PathBuf::from("Unknown date");
        };
        let year = format!("{:04}", date.year());
        let month = format!("{:02}", date.month());
        let day = format!("{:02}", date.day());
        match self {
            Self::Flat => PathBuf::new(),
            Self::Year => PathBuf::from(year),
            Self::YearMonth => PathBuf::from(year).join(month),
            Self::YearMonthFlat => PathBuf::from(format!("{year}-{month}")),
            Self::Date => PathBuf::from(format!("{year}-{month}-{day}")),
            Self::YearMonthDay => PathBuf::from(year).join(month).join(day),
        }
    }

    pub fn example_path(self, base: &str, sample_name: &str) -> String {
        let base = if base.is_empty() { "Destination" } else { base };
        let mut path = PathBuf::from(base);
        let rel = self.relative_dir("2026-11-25");
        if !rel.as_os_str().is_empty() {
            path.push(rel);
        }
        path.push(sample_name);
        path.to_string_lossy().into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_dates_and_filter_bounds_use_different_formats() {
        assert_eq!(display_date("2026-09-16"), "16-09-2026");
        assert_eq!(filter_date("31-01-2026").unwrap(), "2026-01-31");
        assert!(filter_date("31-01-2026").unwrap() < filter_date("01-02-2026").unwrap());
        assert_eq!(filter_date("  ").unwrap(), "");
        assert_eq!(display_date(""), "Unknown date");
    }

    #[test]
    fn dates_validate_leap_years_and_require_padding() {
        assert!(filter_date("29-02-2024").is_ok());
        for invalid in ["29-02-2025", "31-04-2026", "1-2-2026", "2026-09-16"] {
            assert!(filter_date(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn calendar_grid_has_monday_first_and_leap_day() {
        assert_eq!(calendar_day(9, 2026, 0, 0), 0);
        assert_eq!(calendar_day(9, 2026, 0, 1), 1);
        assert_eq!(calendar_day(2, 2024, 4, 3), 29);
        assert_eq!(calendar_day(2, 2024, 4, 4), 0);
        assert_eq!(calendar_day(2, 2025, 4, 5), 0);
    }

    #[test]
    fn subfolder_modes_format_dates_and_fallback_cleanly() {
        assert_eq!(
            SubfolderMode::Flat.relative_dir("2026-09-16"),
            PathBuf::new()
        );
        assert_eq!(
            SubfolderMode::Year.relative_dir("2026-09-16"),
            PathBuf::from("2026")
        );
        assert_eq!(
            SubfolderMode::YearMonth.relative_dir("2026-09-16"),
            PathBuf::from("2026/09")
        );
        assert_eq!(
            SubfolderMode::YearMonthFlat.relative_dir("2026-09-16"),
            PathBuf::from("2026-09")
        );
        assert_eq!(
            SubfolderMode::Date.relative_dir("2026-09-16"),
            PathBuf::from("2026-09-16")
        );
        assert_eq!(
            SubfolderMode::YearMonthDay.relative_dir("2026-09-16"),
            PathBuf::from("2026/09/16")
        );
        assert_eq!(
            SubfolderMode::YearMonth.relative_dir(""),
            PathBuf::from("Unknown date")
        );
        assert_eq!(SubfolderMode::Flat.relative_dir(""), PathBuf::new());
    }
}
