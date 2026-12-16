//! Workspaces: named tabs, each owning a split-pane tree.
//!
//! A workspace is one independent split layout (`Node` tree over `Pane`s).
//! All workspaces keep running in the background, so the inbox menu can show
//! per-workspace status (alive panes, finished shells, last tool result).

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use crossbeam_channel::Sender;
use ratatui::layout::Rect;

use crate::envcfg::EnvOverlay;
use crate::layout::TreeLayout;
use crate::pty::Pane;

// File order (§7-module-map §3): §2 `SplitDir`/`Node`/`Workspace` types →
// §4 `new`/`split`/`remove_leaf` entry ops → §5 focus/resize/zoom → §7
// scoring/persistence helpers.

/// Process-wide pane id allocator. Pane ids used to be per-workspace
/// (`0, 1, ...` in every workspace), so any lookup by bare id
/// (`find_pane`, MCP/share maps) always hit the first workspace.
/// Allocating globally keeps every pane id unique across workspaces.
static NEXT_PANE_ID: AtomicUsize = AtomicUsize::new(0);

/// Allocate a pane id that is unique across all workspaces.
pub(crate) fn alloc_pane_id() -> usize {
    NEXT_PANE_ID.fetch_add(1, Ordering::Relaxed)
}

/// Horizontal = stacked top/bottom; Vertical = side-by-side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitDir {
    Horizontal,
    Vertical,
}

/// Focus/resize direction on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

/// Binary split tree. Leaves reference pane ids (unique within a workspace).
/// `ratio` is the first child's share of a split (0.1..=0.9).
#[derive(Debug, Clone)]
pub enum Node {
    Pane(usize),
    Split {
        dir: SplitDir,
        ratio: f32,
        first: Box<Node>,
        second: Box<Node>,
    },
}

impl Node {
    /// Leaf ids in visual order (iterative: explicit stack, so deep trees
    /// cannot overflow the call stack no matter how nested the layout is).
    pub fn leaves(&self, out: &mut Vec<usize>) {
        let mut stack = vec![self];
        while let Some(node) = stack.pop() {
            match node {
                Node::Pane(id) => out.push(*id),
                Node::Split { first, second, .. } => {
                    stack.push(second);
                    stack.push(first);
                }
            }
        }
    }

    /// Replace leaf `target` with `replacement`. True when replaced.
    /// No clone: `contains` steers `replacement` (by value) to the side
    /// that holds `target`, so the move happens exactly once.
    pub(crate) fn replace(&mut self, target: usize, replacement: Node) -> bool {
        match self {
            Node::Pane(id) if *id == target => {
                *self = replacement;
                true
            }
            Node::Pane(_) => false,
            Node::Split { first, second, .. } => {
                if contains(first, target) {
                    first.replace(target, replacement)
                } else {
                    second.replace(target, replacement)
                }
            }
        }
    }

    /// Remove leaf `target`; collapses the parent split onto the surviving
    /// side. Returns true when found. Caller checks `is_empty_opt` for the
    /// last-pane-removed case.
    pub(crate) fn remove(node: &mut Option<Node>, target: usize) -> bool {
        match node {
            None => false,
            Some(Node::Pane(id)) if *id == target => {
                *node = None;
                true
            }
            Some(Node::Pane(_)) => false,
            Some(Node::Split { .. }) => {
                let Some(Node::Split {
                    dir,
                    ratio,
                    first,
                    second,
                }) = node.take()
                else {
                    // Provably dead (outer arm matched `Split`), but a logic
                    // slip must degrade to "not found", never abort: the node
                    // was already taken, so leave it empty and report misses.
                    debug_assert!(false, "remove: split vanished under take");
                    return false;
                };
                let mut a = Some(*first);
                let mut b = Some(*second);
                let found = Node::remove(&mut a, target) || Node::remove(&mut b, target);
                if !found {
                    // `!found` means neither side was touched, so both are
                    // still `Some`; a slip here drops the split (logged)
                    // instead of aborting the UI thread.
                    match (a, b) {
                        (Some(x), Some(y)) => {
                            *node = Some(Node::Split {
                                dir,
                                ratio,
                                first: Box::new(x),
                                second: Box::new(y),
                            });
                        }
                        _ => {
                            log::error!("workspace: remove missed but lost a side; dropping split");
                            *node = None;
                        }
                    }
                    return false;
                }
                match (a, b) {
                    (Some(x), Some(y)) => {
                        *node = Some(Node::Split {
                            dir,
                            ratio,
                            first: Box::new(x),
                            second: Box::new(y),
                        })
                    }
                    (Some(x), None) => *node = Some(x),
                    (None, Some(y)) => *node = Some(y),
                    (None, None) => *node = None,
                }
                true
            }
        }
    }

    pub(crate) fn is_empty_opt(opt: &Option<Node>) -> bool {
        opt.is_none()
    }

    /// Persisted shape of this subtree (pane ids are dropped).
    pub fn tree_layout(&self) -> TreeLayout {
        match self {
            Node::Pane(_) => TreeLayout::Pane,
            Node::Split {
                dir,
                ratio,
                first,
                second,
            } => TreeLayout::split(*dir, *ratio, first.tree_layout(), second.tree_layout()),
        }
    }

    /// Rebuild a tree from its saved shape, spawning one pane per leaf with
    /// globally unique ids (see [`alloc_pane_id`]). `next_id` only tracks a
    /// high-water mark for compatibility; the id itself always comes from the
    /// global allocator so restores never collide across workspaces. Each leaf
    /// pumps on its own tokio blocking thread via `rt`. Leaves consume `dirs`
    /// in visual order (same order as [`Node::leaves`]): each pane starts in
    /// its saved directory, falling back to the process directory when the
    /// entry is missing or gone (`spawn_in` handles that).
    #[allow(clippy::too_many_arguments)] // recursive builder threading spawn context
    fn from_layout(
        layout: &TreeLayout,
        panes: &mut Vec<Pane>,
        next_id: &mut usize,
        dirs: &[std::path::PathBuf],
        dir_idx: &mut usize,
        shell: &str,
        scrollback: usize,
        rt: &tokio::runtime::Handle,
        wake: &Sender<()>,
        env: &EnvOverlay,
    ) -> Result<Node, String> {
        match layout {
            TreeLayout::Pane => {
                let id = alloc_pane_id();
                *next_id = (*next_id).max(id.wrapping_add(1));
                let cwd = dirs.get(*dir_idx).cloned().unwrap_or_else(|| {
                    std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
                });
                *dir_idx += 1;
                panes.push(Pane::spawn_in(id, shell, scrollback, rt, wake, &cwd, env)?);
                Ok(Node::Pane(id))
            }
            TreeLayout::Split { first, second, .. } => {
                let a =
                    Node::from_layout(first, panes, next_id, dirs, dir_idx, shell, scrollback, rt, wake, env)?;
                let b =
                    Node::from_layout(second, panes, next_id, dirs, dir_idx, shell, scrollback, rt, wake, env)?;
                Ok(Node::Split {
                    dir: layout.direction(),
                    ratio: layout.ratio(),
                    first: Box::new(a),
                    second: Box::new(b),
                })
            }
        }
    }
}

/// Maximum accepted nesting of a saved split tree. `Node::from_layout`
/// recurses once per level, so an unchecked file could overflow the stack;
/// 32 levels is far beyond any usable layout (each level halves a pane).
/// Remaining `Node` recursion (`from_layout`, `replace`, `remove`,
/// `tree_layout`) is therefore bounded by this cap at load plus one level
/// per interactive split at runtime (human-rate: not a stack risk).
pub(crate) const MAX_LAYOUT_DEPTH: usize = 32;

/// Nesting depth of a saved tree (`Pane` = 0, each `Split` adds one).
/// Iterative (explicit stack) so the validator itself cannot overflow.
pub(crate) fn layout_depth(layout: &TreeLayout) -> usize {
    let mut max = 0usize;
    let mut stack = vec![(layout, 0usize)];
    while let Some((node, depth)) = stack.pop() {
        max = max.max(depth);
        if let TreeLayout::Split { first, second, .. } = node {
            stack.push((first, depth + 1));
            stack.push((second, depth + 1));
        }
    }
    max
}

/// One named tab: split tree + panes + status for the inbox.
pub struct Workspace {
    pub name: String,
    pub(crate) panes: Vec<Pane>,
    pub(crate) root: Option<Node>,
    pub focused: usize,
    /// High-water mark for pane ids (actual allocation is global via
    /// [`alloc_pane_id`]; this only tracks compatibility).
    pub(crate) next_id: usize,
    /// Last finished thing: tool result or exited shell. Shown in inbox.
    pub last_done: String,
    /// Total PTY bytes received (background activity indicator).
    pub activity: u64,
    /// Activity count last acknowledged (reset when workspace focused).
    pub(crate) seen: u64,
    /// Last drawn pane rects (pane id -> area), refreshed by ui every frame.
    /// Used for directional focus; empty until the first draw.
    /// While zoomed this holds only the maximized pane (what is on screen).
    pub(crate) rects: HashMap<usize, Rect>,
    /// Last fully-tiled pane rects, refreshed by ui every frame even while
    /// zoomed. Directional focus reads these so one keypress both restores
    /// a maximized pane and moves (zoomed draw rects alone have no neighbor
    /// geometry to work with).
    pub(crate) tiled: HashMap<usize, Rect>,
    /// Maximized pane id: when `Some`, that pane takes the whole workspace
    /// area and the split tree is hidden (but kept, so unzoom restores it).
    /// View state only: never persisted to the layout file.
    pub(crate) zoomed: Option<usize>,
    /// Monotonic focus clock + last-seen tick per pane. Directional focus
    /// is geometry-first, but ties (e.g. two stacked panes west of a full
    /// height pane) break toward the most recently focused candidate so
    /// Right-then-Left returns to where you came from.
    pub(crate) focus_seq: u64,
    pub(crate) last_seen: HashMap<usize, u64>,
    /// Nudges the UI thread whenever a pane delivers output.
    pub(crate) wake: Sender<()>,
}

impl Workspace {
    /// Boot workspace with a single pane (its reader gets a tokio thread).
    /// The pane id is globally unique (see [`alloc_pane_id`]) so lookups by
    /// bare id never collide with another workspace's pane `0`.
    pub fn new(
        name: String,
        shell: &str,
        scrollback: usize,
        rt: &tokio::runtime::Handle,
        wake: &Sender<()>,
        env: &EnvOverlay,
    ) -> Result<Self, String> {
        let id = alloc_pane_id();
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        let pane = Pane::spawn_in(id, shell, scrollback, rt, wake, &cwd, env)?;
        Ok(Self {
            name,
            panes: vec![pane],
            root: Some(Node::Pane(id)),
            focused: id,
            next_id: id.wrapping_add(1),
            last_done: String::from("shell started"),
            activity: 0,
            seen: 0,
            rects: HashMap::new(),
            tiled: HashMap::new(),
            zoomed: None,
            focus_seq: 1,
            last_seen: HashMap::from([(id, 1)]),
            wake: wake.clone(),
        })
    }

    /// Rebuild a workspace from a saved layout (fresh panes, each starting in
    /// its saved directory). `dirs` holds one directory per leaf in visual
    /// order; short/extra entries fall back to the process directory / are
    /// ignored, so old layout files without directories still load.
    #[allow(clippy::too_many_arguments)]
    pub fn from_layout(
        name: &str,
        layout: &TreeLayout,
        dirs: &[std::path::PathBuf],
        shell: &str,
        scrollback: usize,
        rt: &tokio::runtime::Handle,
        wake: &Sender<()>,
        env: &EnvOverlay,
    ) -> Result<Self, String> {
        let mut panes = Vec::new();
        let mut next_id = 0usize;
        let mut dir_idx = 0usize;
        let depth = layout_depth(layout);
        if depth > MAX_LAYOUT_DEPTH {
            return Err(format!(
                "layout nesting too deep ({depth} > {MAX_LAYOUT_DEPTH}); refusing to restore"
            ));
        }
        let root = Node::from_layout(
            layout, &mut panes, &mut next_id, dirs, &mut dir_idx, shell, scrollback, rt, wake, env,
        )?;
        if panes.is_empty() {
            return Err("layout had no panes".into());
        }
        let focused = panes[0].id;
        Ok(Self {
            name: name.to_string(),
            panes,
            root: Some(root),
            focused,
            next_id,
            last_done: String::from("restored layout"),
            activity: 0,
            seen: 0,
            rects: HashMap::new(),
            tiled: HashMap::new(),
            zoomed: None,
            focus_seq: 1,
            last_seen: HashMap::from([(focused, 1)]),
            wake: wake.clone(),
        })
    }

    /// Persisted shape of this workspace's split tree.
    pub fn tree_layout(&self) -> TreeLayout {
        self.root
            .as_ref()
            .map(Node::tree_layout)
            .unwrap_or(TreeLayout::Pane)
    }

    /// Saved directories, one per leaf in visual order (same order that
    /// [`Workspace::from_layout`] consumes). Uses each pane's last-known cwd,
    /// falling back to the process directory for missing panes.
    pub fn leaf_cwds(&self) -> Vec<std::path::PathBuf> {
        let fallback = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        self.leaf_ids()
            .iter()
            .map(|id| {
                self.pane(*id)
                    .map(|p| p.cwd().to_path_buf())
                    .unwrap_or_else(|| fallback.clone())
            })
            .collect()
    }

    /// Borrow tree root.
    pub fn root(&self) -> Option<&Node> {
        self.root.as_ref()
    }

    /// Mutable pane by id.
    pub fn pane_mut(&mut self, id: usize) -> Option<&mut Pane> {
        self.panes.iter_mut().find(|p| p.id == id)
    }

    /// Immutable pane by id.
    pub fn pane(&self, id: usize) -> Option<&Pane> {
        self.panes.iter().find(|p| p.id == id)
    }

    /// Kill every shell (test cleanup so shells never outlive the suite and
    /// pile up ConPTY pressure for later tests).
    #[cfg(test)]
    pub(crate) fn kill_all(&mut self) {
        for p in &mut self.panes {
            p.kill();
        }
    }

    /// Poll every pane; accumulate activity; note newly exited shells.
    /// Returns the ids of panes whose shell exited since the last poll.
    pub fn poll_panes(&mut self) -> Vec<usize> {
        let was_dead: Vec<usize> = self.panes.iter().filter(|p| p.dead).map(|p| p.id).collect();
        for p in &mut self.panes {
            self.activity += p.poll() as u64;
        }
        let mut died = Vec::new();
        for p in &self.panes {
            if p.dead && !was_dead.contains(&p.id) {
                self.last_done = format!("pane {}: shell exited", p.id);
                died.push(p.id);
            }
        }
        died
    }

    /// Push the resolved theme background into every pane so its capability
    /// replies (`OSC 11`, dark/light scheme) match what termrs draws.
    pub fn set_theme_bg(&mut self, bg: [u8; 3]) {
        for p in &mut self.panes {
            p.set_theme_bg(bg);
        }
    }

    /// Leaf ids in visual order.
    pub fn leaf_ids(&self) -> Vec<usize> {
        let mut out = Vec::new();
        if let Some(r) = &self.root {
            r.leaves(&mut out);
        }
        out
    }

    /// (alive panes, total panes).
    pub fn alive(&self) -> (usize, usize) {
        let total = self.leaf_ids().len();
        let alive = self
            .leaf_ids()
            .iter()
            .filter(|id| self.pane(**id).is_some_and(|p| !p.dead))
            .count();
        (alive, total)
    }

    /// True when background output arrived since last acknowledged.
    pub fn unread(&self) -> bool {
        self.activity != self.seen
    }

    /// Acknowledge activity (called when workspace becomes current).
    pub fn mark_seen(&mut self) {
        self.seen = self.activity;
    }

    /// One-line inbox status: `2/2 alive · kalk 1+1 = 2`.
    pub fn status_line(&self) -> String {
        let (alive, total) = self.alive();
        let flag = if self.unread() { " •" } else { "" };
        format!("{alive}/{total} alive · {}{flag}", self.last_done)
    }

    /// Split focused leaf; returns new pane id (or error text). The new
    /// shell starts in the focused pane's directory. The id is globally
    /// unique (see [`alloc_pane_id`]) so it never collides with another
    /// workspace's pane.
    pub fn split(
        &mut self,
        dir: SplitDir,
        shell: &str,
        scrollback: usize,
        rt: &tokio::runtime::Handle,
        env: &EnvOverlay,
    ) -> Result<usize, String> {
        // A maximized pane hides the tree a split would extend: restore
        // first so the new pane is actually visible.
        self.zoomed = None;
        let id = alloc_pane_id();
        self.next_id = self.next_id.max(id.wrapping_add(1));
        // The new shell starts where the focused one is (last known cwd;
        // spawn falls back to the process directory when it is gone).
        let cwd = self
            .pane(self.focused)
            .map(|p| p.cwd().to_path_buf())
            .unwrap_or_else(|| {
                std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
            });
        log::debug!("split pane {id} in {}", cwd.display());
        let pane = Pane::spawn_in(id, shell, scrollback, rt, &self.wake.clone(), &cwd, env)?;
        self.panes.push(pane);
        let old = self.focused;
        let replacement = Node::Split {
            dir,
            ratio: 0.5,
            first: Box::new(Node::Pane(old)),
            second: Box::new(Node::Pane(id)),
        };
        if let Some(root) = &mut self.root {
            if old == root_single(root) {
                *root = replacement;
            } else {
                root.replace(old, replacement);
            }
        }
        self.focused = id;
        self.focus_seq = self.focus_seq.wrapping_add(1);
        self.last_seen.insert(id, self.focus_seq);
        Ok(id)
    }

    /// Remove any leaf by id (used for delayed close-fx removal).
    /// Returns true when the workspace is now empty. Missing ids are ignored.
    /// Focus moves to the first surviving leaf when it pointed at `id`.
    pub fn remove_leaf(&mut self, id: usize) -> bool {
        if !self.leaf_ids().contains(&id) {
            return self.leaf_ids().is_empty();
        }
        // Never maximize a pane that no longer exists.
        if self.zoomed == Some(id) {
            self.zoomed = None;
        }
        Node::remove(&mut self.root, id);
        if Node::is_empty_opt(&self.root) {
            self.panes.clear();
            return true;
        }
        self.panes.retain(|p| p.id != id);
        self.last_seen.remove(&id);
        if self.focused == id {
            let next = *self.leaf_ids().first().unwrap_or(&0);
            self.set_focused(next);
        }
        false
    }

    /// Cycle focus; returns newly focused pane id.
    pub fn cycle(&mut self, dir: i32) -> usize {
        let ids = self.leaf_ids();
        if ids.is_empty() {
            return self.focused;
        }
        let pos = ids.iter().position(|&i| i == self.focused).unwrap_or(0);
        let next = if dir >= 0 {
            (pos + 1) % ids.len()
        } else {
            (pos + ids.len() - 1) % ids.len()
        };
        let id = ids[next];
        self.set_focused(id);
        id
    }

    /// Maximized pane id, if the workspace is zoomed (ui gives it the whole
    /// area instead of tiling the split tree).
    pub fn zoomed(&self) -> Option<usize> {
        self.zoomed
    }

    /// Toggle maximize on the focused pane. Zooming a lone pane is a no-op
    /// (there is nothing to hide); otherwise the focused pane takes all the
    /// space until toggled again or focus moves. Returns the new state.
    pub fn toggle_zoom(&mut self) -> Option<usize> {
        if self.zoomed.is_some() {
            self.zoomed = None;
            return None;
        }
        if self.leaf_ids().len() < 2 {
            return None;
        }
        self.zoomed = Some(self.focused);
        self.zoomed
    }

    /// Restore the tiled layout. Returns true when a zoom was active.
    pub fn unzoom(&mut self) -> bool {
        if self.zoomed.is_some() {
            self.zoomed = None;
            true
        } else {
            false
        }
    }

    /// Set focus + record recency for directional tie-breaks.
    pub fn set_focused(&mut self, id: usize) {
        self.focused = id;
        self.focus_seq = self.focus_seq.wrapping_add(1);
        self.last_seen.insert(id, self.focus_seq);
    }

    /// Refresh cached pane rects (called by ui after every layout).
    pub fn set_rects(&mut self, rects: &[(usize, Rect)]) {
        self.rects.clear();
        self.rects.extend(rects.iter().copied());
    }

    /// Refresh cached fully-tiled rects (called by ui every frame alongside
    /// [`set_rects`], even while zoomed). Directional focus reads these when
    /// restoring a maximized pane, so one keypress both restores and moves.
    pub fn set_tiled_rects(&mut self, rects: &[(usize, Rect)]) {
        self.tiled.clear();
        self.tiled.extend(rects.iter().copied());
    }

    /// Cached draw rect of a pane, if it has been laid out.
    pub fn pane_rect(&self, id: usize) -> Option<Rect> {
        self.rects.get(&id).copied()
    }

    /// Pane whose rect contains the given cell, if any (mouse hit-testing).
    pub fn pane_at(&self, col: u16, row: u16) -> Option<usize> {
        self.rects
            .iter()
            .find(|(_, r)| {
                // Saturating: rect edges are `u16` and must never wrap
                // (release builds panic on overflow per the workspace
                // `[profile.*] overflow-checks` policy).
                col >= r.x
                    && col < r.x.saturating_add(r.width)
                    && row >= r.y
                    && row < r.y.saturating_add(r.height)
            })
            .map(|(id, _)| *id)
    }

    /// Focus the adjacent pane in `dir` (wezterm `ActivatePaneDirection`).
    /// Only an edge-adjacent pane with orthogonal overlap qualifies: far
    /// panes never qualify, there is no wrap. Ties break toward the most
    /// recently focused candidate (wezterm `Recency`), then smallest center
    /// offset. A focus key both restores a maximized pane and moves:
    /// geometry comes from the last tiled layout in that case, since the
    /// cached draw rects only hold the zoomed pane. Returns the new focus,
    /// or `None` when nothing lies that way (or rects are not known yet).
    pub fn focus_direction(&mut self, dir: Direction) -> Option<usize> {
        let from_zoom = self.unzoom();
        let map = if from_zoom { &self.tiled } else { &self.rects };
        let cur = *map.get(&self.focused)?;
        let mut best: Option<(usize, u64, i32)> = None;
        for id in self.leaf_ids() {
            if id == self.focused {
                continue;
            }
            let Some(r) = map.get(&id).copied() else {
                continue;
            };
            if !adjacent(cur, r, dir) {
                continue;
            }
            let seen = self.last_seen.get(&id).copied().unwrap_or(0);
            let offset = center_offset(cur, r, dir);
            let better = match best {
                None => true,
                Some((_, bseen, boff)) => seen > bseen || (seen == bseen && offset < boff),
            };
            if better {
                best = Some((id, seen, offset));
            }
        }
        let (best, _, _) = best?;
        self.set_focused(best);
        Some(best)
    }

    /// Focus the pane at visual index `idx` (wezterm `ActivatePaneByIndex`).
    /// Index order is the split-tree leaf order. Out-of-range indices are
    /// ignored (return `None`), matching wezterm.
    pub fn focus_by_index(&mut self, idx: usize) -> Option<usize> {
        let ids = self.leaf_ids();
        let id = *ids.get(idx)?;
        self.unzoom();
        self.set_focused(id);
        Some(id)
    }

    /// Grow the focused pane toward `dir` by `delta` (0..1 of the split),
    /// adjusting the nearest ancestor split with matching orientation.
    /// Returns true when a split moved (caller saves the layout).
    pub fn resize_focused(&mut self, dir: Direction, delta: f32) -> bool {
        let Some(root) = &mut self.root else {
            return false;
        };
        resize_in(root, self.focused, dir, delta)
    }
}

/// Whether `r` is edge-adjacent to `cur` toward `dir` with orthogonal
/// overlap (wezterm `get_pane_direction`). Termrs tiles rects with no
/// divider cell (wezterm uses `+1`), so adjacency is a gap of 0; a gap of
/// 1 is tolerated for percentage-split rounding. Far panes never qualify.
fn adjacent(cur: Rect, r: Rect, dir: Direction) -> bool {
    let (cx, cy, cw, ch) = (cur.x as i32, cur.y as i32, cur.width as i32, cur.height as i32);
    let (x, y, w, h) = (r.x as i32, r.y as i32, r.width as i32, r.height as i32);
    match dir {
        Direction::Left => matches!(cx - (x + w), 0 | 1) && overlap(cy, ch, y, h),
        Direction::Right => matches!(x - (cx + cw), 0 | 1) && overlap(cy, ch, y, h),
        Direction::Up => matches!(cy - (y + h), 0 | 1) && overlap(cx, cw, x, w),
        Direction::Down => matches!(y - (cy + ch), 0 | 1) && overlap(cx, cw, x, w),
    }
}

/// True when 1D ranges `[a, a+len)` and `[b, b+len)` overlap.
fn overlap(a: i32, alen: i32, b: i32, blen: i32) -> bool {
    a.max(b) < (a + alen).min(b + blen)
}

/// Secondary tie-break: absolute center offset on the orthogonal axis.
/// Smaller wins; only used when recency ties.
fn center_offset(cur: Rect, r: Rect, dir: Direction) -> i32 {
    let (cx, cy, cw, ch) = (cur.x as i32, cur.y as i32, cur.width as i32, cur.height as i32);
    let (x, y, w, h) = (r.x as i32, r.y as i32, r.width as i32, r.height as i32);
    match dir {
        Direction::Left | Direction::Right => ((cy + ch / 2) - (y + h / 2)).abs(),
        Direction::Up | Direction::Down => ((cx + cw / 2) - (x + w / 2)).abs(),
    }
}

/// Whether `target` is a leaf of this subtree.
fn contains(node: &Node, target: usize) -> bool {
    match node {
        Node::Pane(id) => *id == target,
        Node::Split { first, second, .. } => contains(first, target) || contains(second, target),
    }
}

/// Move the deepest ancestor split with matching orientation, growing the
/// side that holds `target`. Left/Right match side-by-side (Vertical)
/// splits, Up/Down match stacked (Horizontal) ones.
fn resize_in(node: &mut Node, target: usize, dir: Direction, delta: f32) -> bool {
    let Node::Split {
        dir: split_dir,
        ratio,
        first,
        second,
    } = node
    else {
        return false;
    };
    if resize_in(first, target, dir, delta) || resize_in(second, target, dir, delta) {
        return true;
    }
    let vertical = matches!(split_dir, SplitDir::Vertical);
    if matches!(dir, Direction::Left | Direction::Right) != vertical {
        return false;
    }
    let in_first = contains(first, target);
    if !in_first && !contains(second, target) {
        return false;
    }
    // Border-move semantics: the shared border moves in `dir`.
    // Right/Down -> first grows (ratio+), Left/Up -> second grows (ratio-),
    // regardless of which side holds the focused pane. This makes
    // rightmost+Left and bottom+Up grow the focused pane.
    let grow_first = matches!(dir, Direction::Right | Direction::Down);
    *ratio = (*ratio + if grow_first { delta } else { -delta }).clamp(0.1, 0.9);
    true
}

/// Focused id when root is a single leaf, else `usize::MAX` sentinel.
fn root_single(root: &Node) -> usize {
    match root {
        Node::Pane(id) => *id,
        _ => usize::MAX,
    }
}


