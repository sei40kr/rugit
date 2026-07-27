//! A pane = one buffer: a section tree plus cursor, viewport and fold state.
//! Navigation, scrolling and refresh-survival are shared by all buffer kinds.

use std::sync::Arc;

use crate::command::{FoldCmd, NavCmd};
use crate::git::todo::TodoEntry;
use crate::git::types::{DiffArea, FileDiff};
use crate::keymap::PaneKind;
use crate::ui::section::{flatten, FlatLine, Section, SectionId, SectionValue};

/// Editing state of a rebase-todo buffer: the entries plus the launch
/// context. `base` is the revision handed to `git rebase -i`; `None` means
/// the buffer edits the todo of an already-running rebase (`--edit-todo`).
#[derive(Debug, Clone)]
pub struct RebaseTodoState {
    pub entries: Vec<TodoEntry>,
    /// Switches collected in the rebase transient (e.g. `--autostash`).
    pub flags: Vec<String>,
    pub base: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Pane {
    pub kind: PaneKind,
    pub title: String,
    pub root: Section,
    pub flat: Vec<FlatLine>,
    /// Cursor as an index into `flat`.
    pub cursor: usize,
    /// First visible flat line.
    pub top: usize,
    /// Diffs backing the sections, looked up by (area, path) at dispatch
    /// time. Unstaged/staged are `Arc`-shared with the snapshot they came
    /// from; `committed` is owned by the revision pane that loaded it.
    pub unstaged: Arc<Vec<FileDiff>>,
    pub staged: Arc<Vec<FileDiff>>,
    /// Combined diffs of the conflicted paths (`Unmerged` area).
    pub conflicts: Arc<Vec<FileDiff>>,
    pub committed: Vec<FileDiff>,
    /// For a `Log` pane: the revision args that produced it, so `g` can re-run
    /// the same log.
    pub log_args: Option<Vec<String>>,
    /// For a `RebaseTodo` pane: the plan being edited.
    pub todo: Option<RebaseTodoState>,
    /// Memoized `find_matches` result for the query; dropped whenever `flat`
    /// is rebuilt.
    search_cache: Option<(String, Vec<usize>)>,
}

/// Where the cursor was, expressed in section identities so it can be
/// restored after the tree is rebuilt.
#[derive(Debug, Clone, Default)]
struct CursorMemo {
    /// Section id chain from the cursor's section up to (not including) root.
    id_chain: Vec<SectionId>,
    was_heading: bool,
    body_idx: Option<usize>,
    flat_idx: usize,
}

impl Pane {
    pub fn new(kind: PaneKind, title: String, root: Section) -> Self {
        let flat = flatten(&root);
        Self {
            kind,
            title,
            root,
            flat,
            cursor: 0,
            top: 0,
            unstaged: Arc::default(),
            staged: Arc::default(),
            conflicts: Arc::default(),
            committed: Vec::new(),
            log_args: None,
            todo: None,
            search_cache: None,
        }
    }

    pub fn line_count(&self) -> usize {
        self.flat.len()
    }

    pub fn current(&self) -> Option<&FlatLine> {
        self.flat.get(self.cursor)
    }

    /// The section under the cursor (root when on header lines).
    pub fn section_at_cursor(&self) -> Option<&Section> {
        self.root.at_path(&self.current()?.path)
    }

    pub fn value_at_cursor(&self) -> SectionValue {
        self.section_at_cursor()
            .map(|s| s.value.clone())
            .unwrap_or(SectionValue::Root)
    }

    pub fn find_file(&self, area: DiffArea, path: &str) -> Option<&FileDiff> {
        let list: &[FileDiff] = match area {
            DiffArea::Unstaged => &self.unstaged,
            DiffArea::Staged => &self.staged,
            DiffArea::Unmerged => &self.conflicts,
            DiffArea::Committed => &self.committed,
            DiffArea::Untracked => return None,
        };
        list.iter().find(|f| f.path == path)
    }

    // ---- navigation ------------------------------------------------------

    /// Route a grouped navigation command. `height` sizes the page motions.
    pub fn navigate(&mut self, nav: NavCmd, height: usize) {
        let half = (height / 2) as isize;
        match nav {
            NavCmd::MoveDown => self.move_cursor(1),
            NavCmd::MoveUp => self.move_cursor(-1),
            NavCmd::HalfPageDown => self.move_cursor(half),
            NavCmd::HalfPageUp => self.move_cursor(-half),
            NavCmd::PageDown => self.move_cursor(height as isize),
            NavCmd::PageUp => self.move_cursor(-(height as isize)),
            NavCmd::GotoTop => self.goto_top(),
            NavCmd::GotoBottom => self.goto_bottom(),
            NavCmd::NextSection => self.next_section(),
            NavCmd::PrevSection => self.prev_section(),
            NavCmd::ParentSection => self.parent_section(),
        }
    }

    pub fn move_cursor(&mut self, delta: isize) {
        let max = self.flat.len().saturating_sub(1);
        self.cursor = self.cursor.saturating_add_signed(delta).min(max);
    }

    pub fn goto_top(&mut self) {
        self.cursor = 0;
    }

    pub fn goto_bottom(&mut self) {
        self.cursor = self.flat.len().saturating_sub(1);
    }

    /// Whether the flat line at `i` is a foldable section heading — leaf rows
    /// (commits, stashes, untracked files, conflicts) are headings too, but
    /// section jumps skip them and stop only on collapsible sections.
    fn is_foldable_heading(&self, i: usize) -> bool {
        let f = &self.flat[i];
        f.is_heading && self.root.at_path(&f.path).is_some_and(|s| s.is_foldable())
    }

    /// Jump to the next visible foldable section heading.
    pub fn next_section(&mut self) {
        if let Some(i) = (self.cursor + 1..self.flat.len()).find(|&i| self.is_foldable_heading(i)) {
            self.cursor = i;
        }
    }

    pub fn prev_section(&mut self) {
        if let Some(i) = (0..self.cursor)
            .rev()
            .find(|&i| self.is_foldable_heading(i))
        {
            self.cursor = i;
        }
    }

    /// Jump to the heading of the parent section (or own heading when inside
    /// a section's body).
    pub fn parent_section(&mut self) {
        let Some(cur) = self.current() else { return };
        let target: Vec<usize> = if cur.is_heading {
            if cur.path.is_empty() {
                return;
            }
            cur.path[..cur.path.len() - 1].to_vec()
        } else {
            cur.path.clone()
        };
        if target.is_empty() {
            self.cursor = 0;
            return;
        }
        if let Some(i) = self
            .flat
            .iter()
            .position(|f| f.is_heading && f.path == target)
        {
            self.cursor = i;
        }
    }

    // ---- folding ---------------------------------------------------------

    /// Route a grouped fold command (vim's `z` family).
    pub fn fold(&mut self, cmd: FoldCmd) {
        match cmd {
            FoldCmd::Toggle => self.toggle_at_cursor(),
            FoldCmd::ToggleRec => self.toggle_rec_at_cursor(),
            FoldCmd::Open => self.set_fold_at_cursor(false, false),
            FoldCmd::OpenRec => self.set_fold_at_cursor(false, true),
            FoldCmd::Close => self.close_at_cursor(),
            FoldCmd::CloseRec => self.set_fold_at_cursor(true, true),
            FoldCmd::OpenAll => self.fold_all(false),
            FoldCmd::CloseAll => self.fold_all(true),
            FoldCmd::OpenLevel => self.open_one_level(),
            FoldCmd::CloseLevel => self.close_one_level(),
        }
    }

    pub fn toggle_at_cursor(&mut self) {
        let Some(cur) = self.current() else { return };
        let path = cur.path.clone();
        let Some(sec) = self.root.at_path_mut(&path) else {
            return;
        };
        if !sec.is_foldable() {
            return;
        }
        sec.collapsed = !sec.collapsed;
        let id = sec.id;
        self.reflatten(Some(id));
    }

    /// `zA`: toggle the section at point, applying the new state to all of
    /// its descendants as well.
    fn toggle_rec_at_cursor(&mut self) {
        let Some(cur) = self.current() else { return };
        let path = cur.path.clone();
        let Some(sec) = self.root.at_path_mut(&path) else {
            return;
        };
        if !sec.is_foldable() {
            return;
        }
        let collapsed = !sec.collapsed;
        set_collapsed_rec(sec, collapsed);
        let id = sec.id;
        self.reflatten(Some(id));
    }

    /// `zo`/`zO`/`zC`: set the collapse state of the section at point
    /// (recursively for the capital variants). Closing parks the cursor on
    /// the section's heading.
    fn set_fold_at_cursor(&mut self, collapsed: bool, recursive: bool) {
        let Some(cur) = self.current() else { return };
        let path = cur.path.clone();
        let Some(sec) = self.root.at_path_mut(&path) else {
            return;
        };
        if !sec.is_foldable() {
            return;
        }
        if recursive {
            set_collapsed_rec(sec, collapsed);
        } else {
            sec.collapsed = collapsed;
        }
        let focus = collapsed.then_some(sec.id);
        self.reflatten(focus);
    }

    /// `zc`: close the nearest enclosing open section — the one at point,
    /// or its parent when point is already on a closed heading (vim's
    /// repeated-`zc` behavior).
    fn close_at_cursor(&mut self) {
        let Some(cur) = self.current() else { return };
        let mut path = cur.path.clone();
        while !path.is_empty() {
            let Some(sec) = self.root.at_path_mut(&path) else {
                return;
            };
            if sec.is_foldable() && !sec.collapsed {
                sec.collapsed = true;
                let id = sec.id;
                self.reflatten(Some(id));
                return;
            }
            path.pop();
        }
    }

    /// `zR`/`zM`: open or close every foldable section in the buffer.
    fn fold_all(&mut self, collapsed: bool) {
        for child in &mut self.root.children {
            set_collapsed_rec(child, collapsed);
        }
        self.reflatten(None);
    }

    /// `zr`: open every closed section at the shallowest depth that still
    /// has one visible.
    fn open_one_level(&mut self) {
        let Some(depth) = min_closed_depth(&self.root, 0) else {
            return;
        };
        set_collapsed_at_depth(&mut self.root, 0, depth, false);
        self.reflatten(None);
    }

    /// `zm`: close every section at the deepest depth that still has an
    /// open one visible.
    fn close_one_level(&mut self) {
        let depth = max_open_depth(&self.root, 0);
        if depth == 0 {
            return;
        }
        set_collapsed_at_depth(&mut self.root, 0, depth, true);
        self.reflatten(None);
    }

    /// Rebuild `flat` after collapse flags changed. With `focus`, park the
    /// cursor on that section's heading; otherwise restore it by identity
    /// (falling back to the nearest visible ancestor's heading).
    fn reflatten(&mut self, focus: Option<SectionId>) {
        let memo = self.memoize_cursor();
        self.flat = flatten(&self.root);
        self.search_cache = None;
        if let Some(id) = focus {
            if let Some(i) = self
                .flat
                .iter()
                .position(|f| f.is_heading && f.section_id == id)
            {
                self.cursor = i;
                return;
            }
        }
        self.restore_cursor(memo);
    }

    // ---- search ----------------------------------------------------------

    /// Flat indices of lines containing `query`. Smart-case: an all-lowercase
    /// query matches case-insensitively, any uppercase makes it sensitive.
    pub fn find_matches(&self, query: &str) -> Vec<usize> {
        if query.is_empty() {
            return Vec::new();
        }
        let sensitive = query.chars().any(char::is_uppercase);
        let needle = if sensitive {
            query.to_string()
        } else {
            query.to_lowercase()
        };
        self.flat
            .iter()
            .enumerate()
            .filter(|(_, fl)| {
                let text = fl.line.to_string();
                if sensitive {
                    text.contains(&needle)
                } else {
                    text.to_lowercase().contains(&needle)
                }
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// `find_matches`, memoized on the query. The status bar asks for the
    /// match count on every redraw and incremental search re-runs on every
    /// keystroke; neither may rescan a large buffer when nothing changed.
    pub fn matches_cached(&mut self, query: &str) -> &[usize] {
        let stale = self.search_cache.as_ref().is_none_or(|(q, _)| q != query);
        if stale {
            self.search_cache = Some((query.to_string(), self.find_matches(query)));
        }
        &self.search_cache.as_ref().unwrap().1
    }

    // ---- viewport --------------------------------------------------------

    /// Clamp the viewport so the cursor stays visible with `scrolloff` margin.
    pub fn follow(&mut self, height: usize, scrolloff: usize) {
        if height == 0 {
            return;
        }
        let margin = scrolloff.min(height.saturating_sub(1) / 2);
        let low = self
            .cursor
            .saturating_add(margin + 1)
            .saturating_sub(height);
        let high = self.cursor.saturating_sub(margin);
        self.top = self
            .top
            .clamp(low.min(high), high)
            .min(self.flat.len().saturating_sub(height.min(self.flat.len())));
    }

    // ---- refresh ---------------------------------------------------------

    /// Replace the tree, preserving fold state and cursor position by
    /// section identity (falling back to ancestors, then the raw line index).
    pub fn replace_tree(&mut self, mut root: Section) {
        let memo = self.memoize_cursor();
        root.inherit_collapse(&self.root);
        self.root = root;
        self.flat = flatten(&self.root);
        self.search_cache = None;
        self.restore_cursor(memo);
    }

    fn memoize_cursor(&self) -> CursorMemo {
        let Some(cur) = self.current() else {
            return CursorMemo::default();
        };
        // Build the id chain from the cursor's section up through ancestors.
        let mut id_chain = Vec::new();
        let mut path = cur.path.clone();
        loop {
            if let Some(sec) = self.root.at_path(&path) {
                id_chain.push(sec.id);
            }
            if path.is_empty() {
                break;
            }
            path.pop();
        }
        CursorMemo {
            id_chain,
            was_heading: cur.is_heading,
            body_idx: cur.body_idx,
            flat_idx: self.cursor,
        }
    }

    fn restore_cursor(&mut self, memo: CursorMemo) {
        for (n, id) in memo.id_chain.iter().enumerate() {
            let exact = n == 0;
            // Prefer the same body line for an exact match, else the heading.
            if exact && !memo.was_heading {
                if let Some(i) = self.flat.iter().position(|f| {
                    f.section_id == *id && f.body_idx == memo.body_idx && !f.is_heading
                }) {
                    self.cursor = i;
                    return;
                }
            }
            if let Some(i) = self
                .flat
                .iter()
                .position(|f| f.section_id == *id && f.is_heading)
            {
                self.cursor = i;
                return;
            }
        }
        self.cursor = memo.flat_idx.min(self.flat.len().saturating_sub(1));
    }
}

/// Set the collapse state of `s` and every descendant (foldable ones only —
/// the flag is meaningless on leaves).
fn set_collapsed_rec(s: &mut Section, collapsed: bool) {
    if s.is_foldable() {
        s.collapsed = collapsed;
    }
    for c in &mut s.children {
        set_collapsed_rec(c, collapsed);
    }
}

/// Deepest depth (root children = 1) with an open foldable section that is
/// not hidden inside a collapsed ancestor. 0 when everything is folded.
fn max_open_depth(s: &Section, depth: usize) -> usize {
    let mut best = 0;
    for c in &s.children {
        if c.collapsed {
            continue;
        }
        if c.is_foldable() {
            best = best.max(depth + 1);
        }
        best = best.max(max_open_depth(c, depth + 1));
    }
    best
}

/// Shallowest depth with a closed section whose heading is visible (no
/// collapsed ancestor). `None` when every visible section is open.
fn min_closed_depth(s: &Section, depth: usize) -> Option<usize> {
    let mut best: Option<usize> = None;
    for c in &s.children {
        let d = if c.collapsed && c.is_foldable() {
            Some(depth + 1)
        } else if c.collapsed {
            None
        } else {
            min_closed_depth(c, depth + 1)
        };
        best = match (best, d) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
    }
    best
}

/// Set the collapse state of every foldable section at exactly `target`
/// depth (root children = 1), visible or not — matching how vim's
/// `foldlevel` applies uniformly across the buffer.
fn set_collapsed_at_depth(s: &mut Section, depth: usize, target: usize, collapsed: bool) {
    for c in &mut s.children {
        if depth + 1 == target {
            if c.is_foldable() {
                c.collapsed = collapsed;
            }
        } else {
            set_collapsed_at_depth(c, depth + 1, target, collapsed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::section::Group;

    fn root_with(names: &[(&str, usize)]) -> Section {
        let mut root = Section::root();
        for (name, body_lines) in names {
            let mut s = Section::new(
                0,
                &format!("s:{name}"),
                SectionValue::Group(Group::Unstaged),
                name.to_string().into(),
            );
            for i in 0..*body_lines {
                s.push_body(format!("{name}.{i}").into());
            }
            root.children.push(s);
        }
        root
    }

    #[test]
    fn cursor_survives_refresh_by_identity() {
        // flat: A A.0 A.1 <sp> B B.0
        let mut pane = Pane::new(
            PaneKind::Status,
            "t".into(),
            root_with(&[("A", 2), ("B", 1)]),
        );
        pane.cursor = 5; // B.0
        pane.replace_tree(root_with(&[("X", 3), ("A", 2), ("B", 1)]));
        let cur = pane.current().unwrap();
        assert!(!cur.is_heading);
        assert_eq!(cur.line.to_string(), "B.0");
    }

    #[test]
    fn cursor_falls_back_to_surviving_ancestor_or_index() {
        let mut pane = Pane::new(
            PaneKind::Status,
            "t".into(),
            root_with(&[("A", 1), ("B", 1)]),
        );
        pane.cursor = 3; // spacer after A... index 3 is "B" heading? flat: A A.0 <sp> B B.0
        pane.cursor = 4; // B.0
        pane.replace_tree(root_with(&[("A", 1)]));
        // "B" vanished; cursor clamps to a valid line.
        assert!(pane.cursor < pane.line_count());
    }

    #[test]
    fn follow_keeps_cursor_within_margin() {
        let mut pane = Pane::new(PaneKind::Status, "t".into(), root_with(&[("A", 30)]));
        pane.cursor = 25;
        pane.follow(10, 3);
        assert!(pane.top <= 25 - 3 && 25 < pane.top + 10);
        pane.cursor = 2;
        pane.follow(10, 3);
        assert_eq!(pane.top, 0);
    }

    #[test]
    fn toggle_moves_cursor_to_heading_and_back() {
        let mut pane = Pane::new(PaneKind::Status, "t".into(), root_with(&[("A", 3)]));
        pane.cursor = 2; // A.1
        pane.toggle_at_cursor();
        assert_eq!(pane.line_count(), 1);
        assert!(pane.current().unwrap().is_heading);
        pane.toggle_at_cursor();
        assert_eq!(pane.line_count(), 4);
    }

    /// root ── A (body a0) ── B (body b0, b1)
    ///      └── C (body c0)
    /// flat when fully open: A a0 B b0 b1 <sp> C c0
    fn nested_root() -> Section {
        let mut root = Section::root();
        let mut a = Section::new(0, "s:A", SectionValue::Group(Group::Unstaged), "A".into());
        a.push_body("a0".into());
        let mut b = Section::new(a.id, "s:B", SectionValue::Text, "B".into());
        b.push_body("b0".into());
        b.push_body("b1".into());
        a.children.push(b);
        root.children.push(a);
        let mut c = Section::new(0, "s:C", SectionValue::Group(Group::Staged), "C".into());
        c.push_body("c0".into());
        root.children.push(c);
        root
    }

    #[test]
    fn fold_close_walks_up_to_the_enclosing_open_section() {
        let mut pane = Pane::new(PaneKind::Status, "t".into(), nested_root());
        pane.cursor = 3; // b0
        pane.fold(FoldCmd::Close); // closes B, cursor on its heading
        assert_eq!(pane.current().unwrap().line.to_string(), "B");
        pane.fold(FoldCmd::Close); // B already closed → closes A
        assert_eq!(pane.current().unwrap().line.to_string(), "A");
        assert_eq!(pane.line_count(), 4); // A <sp> C c0
    }

    #[test]
    fn fold_open_is_shallow_and_open_rec_is_deep() {
        let mut pane = Pane::new(PaneKind::Status, "t".into(), nested_root());
        pane.fold(FoldCmd::CloseRec); // A and B closed
        assert_eq!(pane.line_count(), 4); // A <sp> C c0
        pane.fold(FoldCmd::Open); // reopens A only; B stays closed
        assert_eq!(pane.line_count(), 6); // A a0 B <sp> C c0
        pane.fold(FoldCmd::CloseRec);
        pane.fold(FoldCmd::OpenRec); // reopens A and B
        assert_eq!(pane.line_count(), 8);
    }

    #[test]
    fn fold_toggle_rec_round_trips() {
        let mut pane = Pane::new(PaneKind::Status, "t".into(), nested_root());
        pane.fold(FoldCmd::ToggleRec);
        assert_eq!(pane.line_count(), 4); // A <sp> C c0
        assert_eq!(pane.current().unwrap().line.to_string(), "A");
        pane.fold(FoldCmd::ToggleRec);
        assert_eq!(pane.line_count(), 8);
    }

    #[test]
    fn fold_close_all_parks_cursor_on_visible_ancestor() {
        let mut pane = Pane::new(PaneKind::Status, "t".into(), nested_root());
        pane.cursor = 4; // b1
        pane.fold(FoldCmd::CloseAll);
        assert_eq!(pane.line_count(), 3); // A <sp> C
        assert_eq!(pane.current().unwrap().line.to_string(), "A");
        pane.fold(FoldCmd::OpenAll);
        assert_eq!(pane.line_count(), 8);
    }

    #[test]
    fn fold_levels_step_one_depth_at_a_time() {
        let mut pane = Pane::new(PaneKind::Status, "t".into(), nested_root());
        pane.fold(FoldCmd::CloseLevel); // deepest open level: B (depth 2)
        assert_eq!(pane.line_count(), 6); // A a0 B <sp> C c0
        pane.fold(FoldCmd::CloseLevel); // depth 1: A and C
        assert_eq!(pane.line_count(), 3); // A <sp> C
        pane.fold(FoldCmd::CloseLevel); // nothing open — no-op
        assert_eq!(pane.line_count(), 3);
        pane.fold(FoldCmd::OpenLevel); // depth 1 reopens, B stays closed
        assert_eq!(pane.line_count(), 6);
        pane.fold(FoldCmd::OpenLevel); // depth 2: B
        assert_eq!(pane.line_count(), 8);
    }

    #[test]
    fn find_matches_is_smart_case() {
        let pane = Pane::new(PaneKind::Status, "t".into(), root_with(&[("Alpha", 2)]));
        // flat: "Alpha" "Alpha.0" "Alpha.1"
        assert_eq!(pane.find_matches("alpha"), vec![0, 1, 2]); // insensitive
        assert_eq!(pane.find_matches("Alpha"), vec![0, 1, 2]); // sensitive, matches
        assert_eq!(pane.find_matches("ALPHA"), Vec::<usize>::new()); // sensitive, no match
        assert_eq!(pane.find_matches(".1"), vec![2]);
        assert_eq!(pane.find_matches(""), Vec::<usize>::new());
    }

    #[test]
    fn section_navigation() {
        let mut pane = Pane::new(
            PaneKind::Status,
            "t".into(),
            root_with(&[("A", 2), ("Leaf", 0), ("B", 2)]),
        );
        // flat: A A.0 A.1 <sp> Leaf <sp> B B.0 B.1
        // "Leaf" has no body/children, so it is not foldable and section jumps
        // skip it (matching how commit/stash/untracked leaf rows are skipped).
        pane.next_section();
        assert_eq!(pane.current().unwrap().line.to_string(), "B");
        pane.prev_section();
        assert_eq!(pane.current().unwrap().line.to_string(), "A");
        pane.cursor = 2; // A.1
        pane.parent_section();
        assert_eq!(pane.current().unwrap().line.to_string(), "A");
    }
}
