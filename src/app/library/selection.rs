use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Default, Clone)]
pub struct SelectionState {
    pub active: bool,
    pub selected: HashSet<PathBuf>,
    pub anchor: Option<PathBuf>,
}

impl SelectionState {
    pub fn enter(&mut self) {
        self.active = true;
    }

    pub fn exit(&mut self) {
        self.active = false;
        self.selected.clear();
        self.anchor = None;
    }

    pub fn clear(&mut self) {
        self.selected.clear();
        self.anchor = None;
    }

    pub fn is_selected(&self, path: &Path) -> bool {
        self.selected.contains(path)
    }

    pub fn count(&self) -> usize {
        self.selected.len()
    }

    pub fn select_all(&mut self, visible: &[PathBuf]) {
        self.active = true;
        self.selected = visible.iter().cloned().collect();
        self.anchor = visible.last().cloned();
    }

    pub fn invert(&mut self, visible: &[PathBuf]) {
        self.active = true;
        for path in visible {
            if !self.selected.remove(path) {
                self.selected.insert(path.clone());
            }
        }
        self.anchor = None;
    }

    pub fn set_selected(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        self.selected = paths.into_iter().collect();
        self.anchor = None;
    }

    pub fn click(
        &mut self,
        visible: &[PathBuf],
        clicked_path: &Path,
        shift: bool,
        focused_path: Option<&Path>,
    ) {
        self.active = true;
        if shift {
            let anchor_idx = self
                .anchor
                .as_deref()
                .and_then(|anchor| visible.iter().position(|p| p.as_path() == anchor))
                .or_else(|| {
                    focused_path
                        .and_then(|focused| visible.iter().position(|p| p.as_path() == focused))
                });
            let clicked_idx = visible.iter().position(|p| p.as_path() == clicked_path);
            if let (Some(a), Some(b)) = (anchor_idx, clicked_idx) {
                let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
                for path in &visible[lo..=hi] {
                    self.selected.insert(path.clone());
                }
                self.anchor = Some(clicked_path.to_path_buf());
                return;
            }
            self.selected.insert(clicked_path.to_path_buf());
            self.anchor = Some(clicked_path.to_path_buf());
            return;
        }
        if !self.selected.remove(clicked_path) {
            self.selected.insert(clicked_path.to_path_buf());
        }
        self.anchor = Some(clicked_path.to_path_buf());
    }

    pub fn prune_to_visible(&mut self, visible: &[PathBuf]) -> bool {
        if self.selected.is_empty() && self.anchor.is_none() {
            return false;
        }
        let visible_set: HashSet<&Path> = visible.iter().map(PathBuf::as_path).collect();
        let before = self.selected.len();
        self.selected
            .retain(|path| visible_set.contains(path.as_path()));
        if let Some(anchor) = self.anchor.as_deref()
            && !visible_set.contains(anchor)
        {
            self.anchor = None;
        }
        self.selected.len() != before
    }

    pub fn ordered_selected(&self, visible: &[PathBuf]) -> Vec<PathBuf> {
        visible
            .iter()
            .filter(|path| self.selected.contains(path.as_path()))
            .cloned()
            .collect()
    }
}

pub(super) fn wire_selection(w: &crate::app::AppWindow, ctx: &super::LibraryCtx) {
    use super::{actions::notice, projection::project_with_selection};
    use crate::app::State;
    use crate::media::ImageEntry;
    use slint::ComponentHandle;
    let state = &ctx.state;
    let undo = &ctx.undo;
    let operation = &ctx.operation;
    let suppressor = &ctx.suppressor;
    // Select mode callbacks
    {
        let weak = w.as_weak();
        let s = state.clone();
        w.on_toggle_select_mode(move || {
            let Some(w) = weak.upgrade() else { return };
            let mut s = s.lock().unwrap();
            if s.duplicate_mode {
                return;
            }
            if s.selection.active {
                s.selection.exit();
            } else {
                s.selection.enter();
            }
            super::projection::sync_selection_rows(&w, &s);
        });
    }
    {
        let weak = w.as_weak();
        let s = state.clone();
        w.on_exit_select_mode(move || {
            let Some(w) = weak.upgrade() else { return };
            let mut s = s.lock().unwrap();
            if s.duplicate_mode {
                s.selection.clear();
                s.duplicate_last_preset = None;
            } else {
                s.selection.exit();
            }
            super::projection::sync_selection_rows(&w, &s);
        });
    }
    {
        let weak = w.as_weak();
        let s = state.clone();
        w.on_toggle_item_selected(move |path, shift| {
            let Some(w) = weak.upgrade() else { return };
            let mut s = s.lock().unwrap();
            let clicked = std::path::Path::new(path.as_str());
            if !shift && s.selection.active {
                // Fast O(1) toggle without cloning all N visible paths or scanning all N rows.
                if !s.selection.selected.remove(clicked) {
                    s.selection.selected.insert(clicked.to_path_buf());
                }
                s.selection.anchor = Some(clicked.to_path_buf());
                if s.duplicate_mode {
                    s.duplicate_last_preset = None;
                }
                super::projection::sync_selection_single(&w, &s, clicked);
                return;
            }
            let visible: Vec<PathBuf> = s.entries.iter().map(|e| e.path.clone()).collect();
            let focused = usize::try_from(w.get_library_selection())
                .ok()
                .and_then(|i| s.entries.get(i))
                .map(|e| e.path.clone());
            s.selection
                .click(&visible, clicked, shift, focused.as_deref());
            if s.duplicate_mode {
                s.duplicate_last_preset = None;
            }
            super::projection::sync_selection_rows(&w, &s);
        });
    }
    {
        let weak = w.as_weak();
        let s = state.clone();
        w.on_select_all_visible(move || {
            let Some(w) = weak.upgrade() else { return };
            let mut s = s.lock().unwrap();
            if s.entries.is_empty() {
                return;
            }
            let visible: Vec<PathBuf> = s.entries.iter().map(|e| e.path.clone()).collect();
            s.selection.select_all(&visible);
            if s.duplicate_mode {
                s.duplicate_last_preset = None;
            }
            super::projection::sync_selection_rows(&w, &s);
        });
    }
    {
        let weak = w.as_weak();
        let s = state.clone();
        w.on_clear_selection(move || {
            let Some(w) = weak.upgrade() else { return };
            let mut s = s.lock().unwrap();
            s.selection.clear();
            if s.duplicate_mode {
                s.duplicate_last_preset = None;
            }
            super::projection::sync_selection_rows(&w, &s);
        });
    }
    {
        let weak = w.as_weak();
        let s = state.clone();
        w.on_invert_selection(move || {
            let Some(w) = weak.upgrade() else { return };
            let mut s = s.lock().unwrap();
            let visible: Vec<PathBuf> = s.entries.iter().map(|e| e.path.clone()).collect();
            s.selection.invert(&visible);
            if s.duplicate_mode {
                s.duplicate_last_preset = None;
            }
            super::projection::sync_selection_rows(&w, &s);
        });
    }
    {
        let weak = w.as_weak();
        let s = state.clone();
        let undo = undo.clone();
        let busy = operation.clone();
        let suppressor = suppressor.clone();
        w.on_trash_selected(move || {
            let Some(w) = weak.upgrade() else { return };
            if busy.get() || s.lock().unwrap().metadata_busy {
                w.set_action_status("File operation in progress…".into());
                return;
            }
            let (entries, prev_index, changed_in_dup, nuke_groups, nuke_files) = {
                let mut s = s.lock().unwrap();
                let visible: Vec<PathBuf> = s.entries.iter().map(|e| e.path.clone()).collect();
                let ordered = s.selection.ordered_selected(&visible);
                let changed_count = if s.duplicate_mode {
                    let State {
                        ref all,
                        ref mut duplicate_report,
                        ref mut duplicate_similar_index,
                        ..
                    } = *s;
                    if let Some(report) = duplicate_report {
                        let changed = report.find_changed_paths_in_affected_groups(&ordered);
                        if !changed.is_empty() {
                            let existing: std::collections::HashSet<&std::path::Path> =
                                all.iter().map(|e| e.path.as_path()).collect();
                            report.prune_stale_or_removed(&existing);
                            if let Some(idx) = duplicate_similar_index {
                                idx.invalidate_stale(&existing);
                            }
                            changed.len()
                        } else {
                            0
                        }
                    } else {
                        0
                    }
                } else {
                    0
                };
                if changed_count > 0 {
                    project_with_selection(&w, &mut s, None, None);
                    (Vec::new(), None, changed_count, 0, 0)
                } else {
                    let (nuke_groups, nuke_files) = if s.duplicate_mode {
                        s.duplicate_report
                            .as_ref()
                            .map_or((0, 0), |r| r.groups_losing_all_files(&s.selection.selected))
                    } else {
                        (0, 0)
                    };
                    let map: std::collections::HashMap<&std::path::Path, &ImageEntry> =
                        s.entries.iter().map(|e| (e.path.as_path(), e)).collect();
                    let entries: Vec<ImageEntry> = ordered
                        .iter()
                        .filter_map(|p| map.get(p.as_path()).map(|e| (*e).clone()))
                        .collect();
                    let first_idx = ordered
                        .first()
                        .and_then(|p| s.positions.get(p).copied())
                        .or_else(|| usize::try_from(w.get_library_selection()).ok());
                    if nuke_groups > 0 && !entries.is_empty() {
                        let affected_snaps = s
                            .duplicate_report
                            .as_ref()
                            .map(|r| r.affected_group_snapshots(&ordered))
                            .unwrap_or_default();
                        s.pending_dup_trash_confirm = Some(crate::app::state::PendingDupTrashConfirm {
                            entries: entries.clone(),
                            prev_index: first_idx,
                            affected_snapshots: affected_snaps,
                        });
                    }
                    (entries, first_idx, 0, nuke_groups, nuke_files)
                }
            };
            if changed_in_dup > 0 {
                notice(
                    &w,
                    Err(format!(
                        "{changed_in_dup} {} changed since duplicate scan — review updated groups before trashing",
                        if changed_in_dup == 1 { "file" } else { "files" }
                    )),
                );
                return;
            }
            if entries.is_empty() {
                return;
            }
            if nuke_groups > 0 {
                w.set_duplicate_trash_confirm_groups(nuke_groups as i32);
                w.set_duplicate_trash_confirm_files(nuke_files as i32);
                w.set_duplicate_trash_confirm_open(true);
                return;
            }
            super::actions::trash_entries(&w, &s, &undo, &busy, &suppressor, entries, prev_index);
        });
    }
    {
        let weak = w.as_weak();
        let s = state.clone();
        let undo = undo.clone();
        let busy = operation.clone();
        let suppressor = suppressor.clone();
        w.on_duplicate_trash_confirm(move || {
            let Some(w) = weak.upgrade() else { return };
            w.set_duplicate_trash_confirm_open(false);
            if busy.get() || s.lock().unwrap().metadata_busy {
                s.lock().unwrap().pending_dup_trash_confirm = None;
                w.set_action_status("File operation in progress…".into());
                return;
            }
            let (entries, prev_index, changed_in_dup) = {
                let mut s = s.lock().unwrap();
                let Some(crate::app::state::PendingDupTrashConfirm {
                    entries,
                    prev_index,
                    affected_snapshots: affected_snaps,
                }) = s.pending_dup_trash_confirm.take()
                else {
                    return;
                };
                let ordered: Vec<PathBuf> = entries.iter().map(|e| e.path.clone()).collect();
                let changed_count = if s.duplicate_mode {
                    // Revalidate EVERY path originally in any affected group (including
                    // unselected keepers that may have vanished while the modal was open,
                    // even if a watcher rescan pruned their group to a singleton).
                    let mut changed_paths: std::collections::HashSet<PathBuf> = affected_snaps
                        .iter()
                        .filter(|(p, (sz, mtime))| {
                            !crate::app::duplicates::DuplicateReport::path_matches_expected_snapshot(
                                p, *sz, *mtime,
                            )
                        })
                        .map(|(p, _)| p.clone())
                        .collect();
                    let State {
                        ref all,
                        ref mut duplicate_report,
                        ref mut duplicate_similar_index,
                        ..
                    } = *s;
                    if let Some(report) = duplicate_report {
                        for p in report.find_changed_paths_in_affected_groups(&ordered) {
                            changed_paths.insert(p);
                        }
                        if !changed_paths.is_empty() {
                            let existing: std::collections::HashSet<&std::path::Path> =
                                all.iter().map(|e| e.path.as_path()).collect();
                            report.prune_stale_or_removed(&existing);
                            if let Some(idx) = duplicate_similar_index {
                                idx.invalidate_stale(&existing);
                            }
                        }
                    }
                    changed_paths.len()
                } else {
                    0
                };
                if changed_count > 0 {
                    project_with_selection(&w, &mut s, None, None);
                    (Vec::new(), None, changed_count)
                } else {
                    (entries, prev_index, 0)
                }
            };
            if changed_in_dup > 0 {
                notice(
                    &w,
                    Err(format!(
                        "{changed_in_dup} {} changed since duplicate scan — review updated groups before trashing",
                        if changed_in_dup == 1 { "file" } else { "files" }
                    )),
                );
                return;
            }
            if entries.is_empty() {
                return;
            }
            super::actions::trash_entries(&w, &s, &undo, &busy, &suppressor, entries, prev_index);
        });
    }
    {
        let weak = w.as_weak();
        let s = state.clone();
        w.on_duplicate_trash_cancel(move || {
            s.lock().unwrap().pending_dup_trash_confirm = None;
            if let Some(w) = weak.upgrade() {
                w.set_duplicate_trash_confirm_open(false);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::SelectionState;
    use std::path::PathBuf;

    fn sample_visible(count: usize) -> Vec<PathBuf> {
        (0..count)
            .map(|i| PathBuf::from(format!("/photos/img_{i:02}.jpg")))
            .collect()
    }

    #[test]
    fn normal_click_toggles_and_keeps_anchor_on_deselect() {
        let visible = sample_visible(6);
        let mut state = SelectionState::default();

        state.click(&visible, &visible[1], false, None);
        assert!(state.active);
        assert!(state.is_selected(&visible[1]));
        assert_eq!(state.count(), 1);
        assert_eq!(state.anchor.as_deref(), Some(visible[1].as_path()));

        // Deselecting still keeps anchor on the clicked item.
        state.click(&visible, &visible[1], false, None);
        assert!(!state.is_selected(&visible[1]));
        assert_eq!(state.count(), 0);
        assert_eq!(state.anchor.as_deref(), Some(visible[1].as_path()));

        // A subsequent shift-click selects the inclusive range from that anchor.
        state.click(&visible, &visible[4], true, None);
        assert_eq!(state.ordered_selected(&visible), visible[1..=4].to_vec());
        assert_eq!(state.anchor.as_deref(), Some(visible[4].as_path()));
    }

    #[test]
    fn shift_click_from_normal_mode_uses_focused_fallback() {
        let visible = sample_visible(6);
        let mut state = SelectionState::default();
        assert!(!state.active);

        state.click(&visible, &visible[4], true, Some(&visible[1]));
        assert!(state.active);
        assert_eq!(state.ordered_selected(&visible), visible[1..=4].to_vec());
        assert_eq!(state.anchor.as_deref(), Some(visible[4].as_path()));
    }

    #[test]
    fn shift_click_without_anchor_or_focus_selects_single_item() {
        let visible = sample_visible(4);
        let mut state = SelectionState::default();

        state.click(&visible, &visible[2], true, None);
        assert!(state.active);
        assert_eq!(state.ordered_selected(&visible), vec![visible[2].clone()]);
        assert_eq!(state.anchor.as_deref(), Some(visible[2].as_path()));
    }

    #[test]
    fn shift_click_prefers_existing_anchor_over_focus() {
        let visible = sample_visible(6);
        let mut state = SelectionState::default();

        state.click(&visible, &visible[2], false, None);
        state.click(&visible, &visible[4], true, Some(&visible[0]));
        assert_eq!(state.ordered_selected(&visible), visible[2..=4].to_vec());
    }

    #[test]
    fn shift_click_forward_reverse_and_disjoint_ranges() {
        let visible = sample_visible(10);
        let mut state = SelectionState::default();

        // Forward range 1..=3
        state.click(&visible, &visible[1], false, None);
        state.click(&visible, &visible[3], true, None);
        assert_eq!(state.ordered_selected(&visible), visible[1..=3].to_vec());

        // Disjoint anchor at 8, then reverse shift range 8..=6
        state.click(&visible, &visible[8], false, None);
        state.click(&visible, &visible[6], true, None);
        let expected: Vec<PathBuf> = [1, 2, 3, 6, 7, 8]
            .into_iter()
            .map(|i| visible[i].clone())
            .collect();
        assert_eq!(state.ordered_selected(&visible), expected);
        assert_eq!(state.anchor.as_deref(), Some(visible[6].as_path()));
    }

    #[test]
    fn select_all_clear_and_set_selected() {
        let visible = sample_visible(5);
        let mut state = SelectionState::default();

        state.select_all(&visible);
        assert!(state.active);
        assert_eq!(state.count(), 5);
        assert_eq!(state.anchor.as_deref(), Some(visible[4].as_path()));

        state.clear();
        assert!(state.active);
        assert_eq!(state.count(), 0);
        assert!(state.anchor.is_none());

        state.set_selected([visible[0].clone(), visible[3].clone()]);
        assert!(state.active);
        assert_eq!(
            state.ordered_selected(&visible),
            vec![visible[0].clone(), visible[3].clone()]
        );
        assert!(state.anchor.is_none());

        // set_selected does not flip active when inactive
        let mut inactive = SelectionState::default();
        inactive.set_selected([visible[2].clone()]);
        assert!(!inactive.active);
        assert_eq!(inactive.count(), 1);
    }

    #[test]
    fn invert_toggles_visible_and_clears_anchor() {
        let visible = sample_visible(4);
        let mut state = SelectionState::default();
        state.click(&visible, &visible[0], false, None);
        state.click(&visible, &visible[2], false, None);
        assert!(state.anchor.is_some());

        state.invert(&visible);
        assert!(state.active);
        assert!(state.anchor.is_none());
        assert_eq!(
            state.ordered_selected(&visible),
            vec![visible[1].clone(), visible[3].clone()]
        );
    }

    #[test]
    fn prune_to_visible_removes_hidden_items_and_stale_anchor() {
        let visible = sample_visible(5);
        let mut state = SelectionState::default();
        state.click(&visible, &visible[1], false, None);
        state.click(&visible, &visible[3], false, None);

        // No change when everything is still visible
        assert!(!state.prune_to_visible(&visible));
        assert_eq!(state.count(), 2);
        assert_eq!(state.anchor.as_deref(), Some(visible[3].as_path()));

        // Narrow visible list so index 3 (both selected and anchor) disappears
        let narrowed = vec![visible[0].clone(), visible[1].clone(), visible[2].clone()];
        assert!(state.prune_to_visible(&narrowed));
        assert_eq!(state.ordered_selected(&narrowed), vec![visible[1].clone()]);
        assert!(state.anchor.is_none());

        // Pruning again reports no further changes
        assert!(!state.prune_to_visible(&narrowed));
    }

    #[test]
    fn ordered_selected_follows_visible_order() {
        let visible = sample_visible(4);
        let mut state = SelectionState::default();
        state.set_selected([visible[3].clone(), visible[0].clone(), visible[2].clone()]);

        let reversed = vec![
            visible[3].clone(),
            visible[2].clone(),
            visible[1].clone(),
            visible[0].clone(),
        ];
        assert_eq!(
            state.ordered_selected(&reversed),
            vec![visible[3].clone(), visible[2].clone(), visible[0].clone()]
        );
    }

    #[test]
    fn enter_and_exit_manage_lifecycle() {
        let visible = sample_visible(3);
        let mut state = SelectionState::default();

        state.enter();
        assert!(state.active);
        assert_eq!(state.count(), 0);

        state.click(&visible, &visible[0], false, None);
        assert_eq!(state.count(), 1);

        state.exit();
        assert!(!state.active);
        assert_eq!(state.count(), 0);
        assert!(state.anchor.is_none());
    }
}
