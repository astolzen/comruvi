use std::{collections::BTreeSet, path::{Path, PathBuf}};

use crate::Entry;

/// The grid selection is keyed by path so a filter or rescan cannot accidentally
/// pick a different file that happens to occupy an old index.
#[derive(Default)]
pub struct ThumbnailSelection {
    paths: BTreeSet<PathBuf>,
    anchor: Option<PathBuf>,
}

impl ThumbnailSelection {
    pub fn contains(&self, path: &Path) -> bool { self.paths.contains(path) }

    pub fn len(&self) -> usize { self.paths.len() }

    pub fn clear(&mut self) {
        self.paths.clear();
        self.anchor = None;
    }

    pub fn select_one(&mut self, path: &Path) {
        self.paths.clear();
        self.paths.insert(path.to_owned());
        self.anchor = Some(path.to_owned());
    }

    pub fn select_all(&mut self, entries: &[Entry], primary: usize) {
        self.paths = entries.iter().map(|entry| entry.path.clone()).collect();
        self.anchor = Some(entries[primary].path.clone());
    }

    pub fn first_index(&self, entries: &[Entry]) -> Option<usize> {
        if self.paths.is_empty() { return None; }
        entries.iter().position(|entry| self.contains(&entry.path))
    }

    /// Hidden/removed files are deselected, including for a future file move.
    pub fn retain_visible(&mut self, entries: &[Entry]) {
        if !self.paths.is_empty() {
            self.paths = entries.iter().filter(|entry| self.contains(&entry.path))
                .map(|entry| entry.path.clone()).collect();
        }
        if self.anchor.as_ref().is_some_and(|anchor| !entries.iter().any(|entry| &entry.path == anchor)) {
            self.anchor = None;
        }
    }

    /// Apply a grid click and return the primary index for the viewer/Info pane.
    pub fn click(&mut self, entries: &[Entry], index: usize, primary: Option<usize>, ctrl: bool, shift: bool) -> Option<usize> {
        let path = &entries[index].path;
        if shift {
            let start = self.anchor.as_ref()
                .and_then(|path| entries.iter().position(|entry| &entry.path == path))
                .or(primary).unwrap_or(index);
            self.anchor = Some(entries[start].path.clone());
            if !ctrl { self.paths.clear(); }
            self.paths.extend(entries[start.min(index)..=start.max(index)].iter().map(|entry| entry.path.clone()));
            Some(index)
        } else if ctrl {
            self.anchor = Some(path.clone());
            if self.paths.remove(path) {
                primary.filter(|&i| self.contains(&entries[i].path)).or_else(|| self.first_index(entries))
            } else {
                self.paths.insert(path.clone());
                Some(index)
            }
        } else {
            self.select_one(path);
            Some(index)
        }
    }

    /// Dragging an unselected item drags just that item; a selected item drags
    /// the visible group in display order. Never include a hidden path.
    pub fn drag_paths(&self, entries: &[Entry], index: usize) -> Vec<PathBuf> {
        let path = &entries[index].path;
        if self.paths.len() <= 1 || !self.contains(path) {
            return vec![path.clone()];
        }
        entries.iter().filter(|entry| self.contains(&entry.path)).map(|entry| entry.path.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(names: &[&str]) -> Vec<Entry> {
        names.iter().map(|name| Entry {
            path: (*name).into(), name: (*name).into(), modified: None, mtime: 0, size: 0,
        }).collect()
    }

    #[test]
    fn click_ctrl_and_shift_use_a_stable_anchor() {
        let entries = entries(&["a", "b", "c", "d", "e"]);
        let mut selection = ThumbnailSelection::default();
        assert_eq!(selection.click(&entries, 1, None, false, false), Some(1));
        assert_eq!(selection.click(&entries, 3, Some(1), false, true), Some(3));
        assert_eq!(selection.drag_paths(&entries, 3), [Path::new("b"), Path::new("c"), Path::new("d")]);
        selection.click(&entries, 0, Some(3), false, true);
        assert_eq!(selection.drag_paths(&entries, 0), [Path::new("a"), Path::new("b")]);
        selection.click(&entries, 4, Some(0), true, false);
        selection.click(&entries, 3, Some(4), true, true);
        assert_eq!(selection.drag_paths(&entries, 4), [Path::new("a"), Path::new("b"), Path::new("d"), Path::new("e")]);
        assert_eq!(selection.click(&entries, 3, Some(3), true, false), Some(0));
        assert_eq!(selection.drag_paths(&entries, 3), [Path::new("d")]);
        selection.select_one(Path::new("a"));
        assert_eq!(selection.click(&entries, 0, Some(0), true, false), None);
        assert_eq!(selection.len(), 0);
    }

    #[test]
    fn filtered_ranges_and_drags_exclude_hidden_paths_even_after_reordering() {
        let all = entries(&["a", "b", "c", "d", "e"]);
        let visible = entries(&["e", "b", "d"]);
        let mut selection = ThumbnailSelection::default();
        selection.select_all(&all, 0);
        assert_eq!(selection.drag_paths(&visible, 0), [Path::new("e"), Path::new("b"), Path::new("d")]);
        selection.retain_visible(&visible);
        assert_eq!(selection.len(), 3);
        assert!(!selection.contains(Path::new("a")));
        assert_eq!(selection.first_index(&visible), Some(0));
        // The old anchor disappeared. Shift starts from the new primary.
        selection.click(&visible, 2, Some(1), false, true);
        assert_eq!(selection.drag_paths(&visible, 2), [Path::new("b"), Path::new("d")]);
        selection.retain_visible(&all);
        assert!(!selection.contains(Path::new("a")));
        assert!(!selection.contains(Path::new("c")));
    }
}
