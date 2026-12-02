//! Gallery-scoped source-app choices; identifiers remain separate from labels.
use super::item::{Item, Metadata};
use std::collections::BTreeMap;

pub fn key(metadata: &Metadata) -> String {
    if !metadata.source_bundle.trim().is_empty() {
        format!("bundle:{}", metadata.source_bundle.trim().to_lowercase())
    } else if !metadata.source_app.trim().is_empty() {
        format!("name:{}", metadata.source_app.trim().to_lowercase())
    } else {
        "unknown:".into()
    }
}

pub fn choices<'a>(
    items: impl Iterator<Item = &'a Item>,
    search: &str,
) -> Vec<(String, String, String)> {
    let mut apps = BTreeMap::<String, (String, String)>::new();
    for item in items {
        let meta = &item.metadata;
        let id = key(meta);
        let name = meta.source_app.trim();
        let bundle = meta.source_bundle.trim();
        let label = if !name.is_empty() {
            name
        } else if !bundle.is_empty() {
            bundle
        } else {
            "Unknown app"
        };
        apps.entry(id)
            .and_modify(|(old, _)| {
                // Prefer a recorded name over a bundle-only fallback, deterministically.
                if !name.is_empty() && (old == bundle || label < old.as_str()) {
                    *old = label.into();
                }
            })
            .or_insert((label.into(), bundle.into()));
    }
    let search = search.trim().to_lowercase();
    let mut choices: Vec<_> = apps
        .into_iter()
        .filter_map(|(id, (label, bundle))| {
            (label.to_lowercase().contains(&search) || bundle.to_lowercase().contains(&search))
                .then_some((id, label, bundle))
        })
        .collect();
    choices.sort_by(|a, b| {
        a.1.to_lowercase()
            .cmp(&b.1.to_lowercase())
            .then_with(|| a.0.cmp(&b.0))
    });
    choices
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::devices::{filter::Filter, item::Visibility};

    #[test]
    fn choices_are_unique_searchable_and_gallery_scoped() {
        let item = |name: &str, bundle: &str, visibility| Item {
            metadata: Metadata {
                source_app: name.into(),
                source_bundle: bundle.into(),
                ..Default::default()
            },
            visibility,
            uri: String::new(),
            name: String::new(),
            video: false,
            size: 0,
            modified: 0,
            date: String::new(),
        };
        let items = [
            item("", "test.editor", Visibility::Normal),
            item("Editor", "test.editor", Visibility::Normal),
            item("Editor", "test.editor.pro", Visibility::Normal),
            item("Secret", "test.secret", Visibility::Hidden),
            item("Unverified", "test.unverified", Visibility::Unknown),
            item("", "", Visibility::Normal),
        ];
        let filter = Filter::default();
        let result = choices(
            items.iter().filter(|item| filter.matches_gallery(item)),
            " EDITOR ",
        );
        assert_eq!(result.len(), 2);
        assert!(result.iter().all(|row| row.1 == "Editor"));
        assert_eq!(
            choices(
                items.iter().filter(|item| filter.matches_gallery(item)),
                "secret"
            )
            .len(),
            0
        );
        assert_eq!(choices(items.iter(), "TEST.EDITOR.PRO").len(), 1);
        assert_eq!(choices(items.iter(), "unknown")[0].0, "unknown:");
        let selected = Filter {
            source_app: "bundle:test.editor".into(),
            ..Default::default()
        };
        assert!(selected.matches(&items[0]));
        assert!(
            !selected.matches(&items[2]),
            "selection must be exact, not a bundle substring"
        );
    }
}
