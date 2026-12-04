use super::{
    dates,
    item::{Capture, Item, Origin, Visibility},
    source_apps,
};

#[derive(Clone, Default)]
pub struct Filter {
    pub capture: i32,
    pub origin: i32,
    pub camera: String,
    pub source_app: String,
    pub gallery: i32,
    pub kind: i32,
    pub search: String,
    pub from: String,
    pub to: String,
    pub min: Option<u64>,
    pub max: Option<u64>,
    pub sort: i32,
}

impl Filter {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        gallery: i32,
        kind: i32,
        search: &str,
        from: &str,
        to: &str,
        size_min: &str,
        size_max: &str,
        sort: i32,
    ) -> Result<Self, String> {
        let from = dates::filter_date(from)?;
        let to = dates::filter_date(to)?;
        if !from.is_empty() && !to.is_empty() && from > to {
            return Err("The start date must be on or before the end date.".into());
        }
        let min = parse_size(size_min)?;
        let max = parse_size(size_max)?;
        if matches!((min, max), (Some(a), Some(b)) if a > b) {
            return Err("Minimum size must not exceed maximum size.".into());
        }
        Ok(Self {
            capture: 0,
            origin: 0,
            camera: String::new(),
            source_app: String::new(),
            gallery,
            kind,
            search: search.to_lowercase(),
            from,
            to,
            min,
            max,
            sort,
        })
    }

    pub fn matches(&self, item: &Item) -> bool {
        self.matches_gallery(item)
            && match self.capture {
                0 => true,
                1 => item.metadata.capture == Capture::Camera,
                2 => item.metadata.capture == Capture::Screenshot,
                3 => item.metadata.capture == Capture::ScreenRecording,
                4 => item.metadata.capture == Capture::Unknown,
                _ => false,
            }
            && match self.origin {
                0 => true,
                1 => item.metadata.origin == Origin::NativeCamera,
                2 => item.metadata.origin == Origin::Imported,
                3 => item.metadata.origin == Origin::Unknown,
                _ => false,
            }
            && (self.camera.is_empty()
                || format!(
                    "{} {}",
                    item.metadata.camera_make, item.metadata.camera_model
                )
                .to_lowercase()
                .contains(&self.camera))
            && (self.source_app.is_empty()
                || if self.source_app.starts_with("bundle:")
                    || self.source_app.starts_with("name:")
                    || self.source_app == "unknown:"
                {
                    source_apps::key(&item.metadata) == self.source_app
                } else {
                    format!(
                        "{} {}",
                        item.metadata.source_app, item.metadata.source_bundle
                    )
                    .to_lowercase()
                    .contains(&self.source_app)
                })
            && (self.kind == 0 || (self.kind == 1 && !item.video) || (self.kind == 2 && item.video))
            && (self.search.is_empty() || item.name.to_lowercase().contains(&self.search))
            && (self.from.is_empty() || (!item.date.is_empty() && item.date >= self.from))
            && (self.to.is_empty() || (!item.date.is_empty() && item.date <= self.to))
            && self.min.is_none_or(|min| item.size >= min)
            && self.max.is_none_or(|max| item.size <= max)
    }

    pub fn matches_gallery(&self, item: &Item) -> bool {
        matches!(
            (self.gallery, item.visibility),
            (0, Visibility::Normal) | (1, Visibility::Hidden)
        )
    }
}

fn parse_size(text: &str) -> Result<Option<u64>, String> {
    if text.trim().is_empty() {
        return Ok(None);
    }
    let value = text
        .trim()
        .parse::<f64>()
        .map_err(|_| "Enter a valid size in MB.")?;
    if !value.is_finite() || value < 0.0 || value > u64::MAX as f64 / 1_000_000.0 {
        return Err("Size must be a non-negative number in MB.".into());
    }
    Ok(Some((value * 1_000_000.0) as u64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::item::Metadata;

    fn item(video: bool, date: &str, size: u64) -> Item {
        Item {
            metadata: Default::default(),
            visibility: Visibility::Normal,
            uri: "test".into(),
            name: "DSCF0123.JPG".into(),
            video,
            size,
            modified: 0,
            date: date.into(),
        }
    }

    #[test]
    fn metadata_filters_combine_with_media_kind_and_privacy() {
        let mut photo = item(false, "2026-09-16", 100);
        photo.metadata = Metadata {
            capture: Capture::Camera,
            origin: Origin::Imported,
            camera_make: "FUJIFILM".into(),
            camera_model: "Synthetic X".into(),
            source_app: "Sample Importer".into(),
            source_bundle: "test.importer".into(),
        };
        let filter = Filter {
            capture: 1,
            origin: 2,
            camera: "fujifilm".into(),
            source_app: "test.importer".into(),
            ..Default::default()
        };
        assert!(filter.matches(&photo));
        photo.visibility = Visibility::Hidden;
        assert!(!filter.matches(&photo));
        photo.visibility = Visibility::Unknown;
        assert!(!filter.matches(&photo));
        photo.visibility = Visibility::Normal;
        photo.metadata.capture = Capture::Screenshot;
        assert!(!filter.matches(&photo));
        let screenshots = Filter {
            capture: 2,
            kind: 1,
            ..Default::default()
        };
        assert!(screenshots.matches(&photo));
        photo.video = true;
        assert!(!screenshots.matches(&photo));
        photo.metadata.capture = Capture::ScreenRecording;
        assert!(
            Filter {
                capture: 3,
                kind: 2,
                ..Default::default()
            }
            .matches(&photo)
        );
        photo.metadata = Default::default();
        assert!(!filter.matches(&photo));
        assert!(
            Filter {
                capture: 4,
                origin: 3,
                ..Default::default()
            }
            .matches(&photo)
        );
    }

    #[test]
    fn gallery_filters_never_mix_visibility() {
        let normal = item(false, "2026-09-16", 100);
        let hidden = Item {
            visibility: Visibility::Hidden,
            ..normal.clone()
        };
        let unknown = Item {
            visibility: Visibility::Unknown,
            ..normal.clone()
        };
        let library = Filter::default();
        assert!(library.matches(&normal));
        assert!(!library.matches(&hidden));
        assert!(!library.matches(&unknown));
        let hidden_gallery = Filter {
            gallery: 1,
            ..Default::default()
        };
        assert!(hidden_gallery.matches(&hidden));
        assert!(!hidden_gallery.matches(&normal));
        assert!(!hidden_gallery.matches(&unknown));
    }

    #[test]
    fn filters_combine_and_include_boundaries() {
        let filter = Filter::new(
            0,
            1,
            "dscf",
            "01-01-2026",
            "01-02-2026",
            "0.0001",
            "0.0002",
            0,
        )
        .unwrap();
        assert!(filter.matches(&item(false, "2026-01-01", 100)));
        assert!(filter.matches(&item(false, "2026-02-01", 200)));
        assert!(!filter.matches(&item(true, "2026-01-01", 100)));
        assert!(!filter.matches(&item(false, "", 100)));
        assert!(!filter.matches(&item(false, "2026-02-02", 100)));
        assert!(!filter.matches(&item(false, "2026-01-01", 201)));
    }
}
