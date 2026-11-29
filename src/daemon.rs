//! Daemon core: activation tracking, cycle selection, and the serve loop.
//!
//! The pure pieces are unit-tested without a compositor; [`run`] wires
//! them to the live session and the IPC socket, which is only provable on
//! real COSMIC hardware.

use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use crate::ipc::{self, Direction, IpcError};
use crate::settings::{self, ReadError, Reload, SettingsSource};
use crate::switcher::{
    self, Handle, Listing, OutputId, Scope, Snapshot, State, Toplevel, WindowScope, WorkspaceId,
};
use crate::ui::{Gesture, GestureInput, GestureOutput, PointerHover, PointerInput};
use crate::wayland;
use crate::workspace_mode::WorkspaceMode;

/// How long after the last activity the serve loop keeps polling fast.
const ACTIVITY_WINDOW: Duration = Duration::from_millis(250);

/// Poll cadence while commands or compositor events are flowing.
const FAST_POLL: Duration = Duration::from_millis(1);

/// Poll cadence once everything has gone quiet.
const IDLE_POLL: Duration = Duration::from_millis(20);

/// Tracks activation order across successive snapshots.
///
/// Each newly observed `Activated` flag earns a monotonically increasing
/// tick; `stamp` writes those ticks into a snapshot's toplevels so
/// [`crate::switcher::eligible`] can order by them. Windows that disappear
/// from the snapshot are forgotten, so a reused handle number never
/// inherits stale history.
#[derive(Debug, Default)]
pub struct Mru {
    ticks: HashMap<Handle, u64>,
    activated: HashSet<Handle>,
    counter: u64,
}

impl Mru {
    /// Records activation transitions from one snapshot.
    pub fn observe(&mut self, toplevels: &[Toplevel]) {
        let present: HashSet<Handle> = toplevels.iter().map(|t| t.handle).collect();
        self.ticks.retain(|handle, _| present.contains(handle));
        self.activated.retain(|handle| present.contains(handle));

        let now_activated: HashSet<Handle> = toplevels
            .iter()
            .filter(|t| t.state.contains(State::ACTIVATED))
            .map(|t| t.handle)
            .collect();
        // Clear lost activations first so a window that regains focus in a
        // later snapshot earns a fresh tick.
        self.activated
            .retain(|handle| now_activated.contains(handle));

        for toplevel in toplevels {
            if toplevel.state.contains(State::ACTIVATED)
                && !self.activated.contains(&toplevel.handle)
            {
                self.counter += 1;
                self.ticks.insert(toplevel.handle, self.counter);
                self.activated.insert(toplevel.handle);
            }
        }
    }

    /// Writes the tracked ticks into `toplevels`.
    pub fn stamp(&self, toplevels: &mut [Toplevel]) {
        for toplevel in toplevels {
            toplevel.last_activated = self.ticks.get(&toplevel.handle).copied().unwrap_or(0);
        }
    }
}

/// One open gesture session: the selection ring plus the workspace and
/// scope it was built for. Recording both lets a mid-gesture switch void
/// the session; the simpler correct behavior chosen in T8: re-filtering
/// would silently swap the list under the user's held Alt, so the session
/// is dismissed and the next press starts fresh against real state. The
/// frozen scope extends the same philosophy to settings: an edit landing
/// mid-gesture changes nothing until the next press.
/// The frozen session: the selection ring over a scope plus the settings
/// frozen at open. See [`session_step`] for how sessions are built.
///
/// For a grouped session, [`Self::visible`] and [`Self::viewport`] are
/// the one-sequence map: the exact strip the last model rendered (the
/// derived sequence, `inplace-strip`) beside the window it rendered it
/// under, so pointer rows map back to tree rows without handle guessing
/// and the sticky `…` follow carries on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Switch {
    ring: switcher::Ring,
    /// The workspace the session opened on: the invoking monitor's active
    /// workspace at open ([`Snapshot::primary_on`], display-workspace,
    /// 2026-11-29), the first visible workspace when no monitor is known.
    /// [`session_holds`] keeps the session while this workspace stays
    /// visible on any output: a switch on the invoking monitor voids the
    /// gesture, a change on the other monitor does not.
    workspace: WorkspaceId,
    /// The session's workspace label (workspace-label W4, 2026-11-09):
    /// the name (or "Workspace N") of the workspace shown on the invoking
    /// monitor, derived once at open beside the scope and frozen for the
    /// session's life; empty whenever `show_workspace` is off. Written by
    /// the serve loop the moment the session opens, exactly the
    /// `width_floor` pattern: `ring_step` never sees the settings.
    workspace_label: String,
    /// The listing this session froze at open: the workspace scope and
    /// the minimized flag (minimized-listing, 2026-11-15), resolved once
    /// from the same settings read and frozen beside the label: an edit
    /// landing mid-gesture changes nothing until the next press.
    /// Mid-gesture re-validation reads this, never the settings.
    listing: Listing,
    /// The workspace domain this session listed from, frozen at open
    /// (display-scope, 2026-11-29): the visible workspaces the ring and
    /// the tree were built on, narrowed to the invoking monitor once the
    /// open path says so, `snapshot.visible` otherwise. Every
    /// mid-gesture revalidation (commit target, grouped rows, the card's
    /// models) reads this, never the live visible list, so a change on
    /// the other monitor can neither re-admit nor drop a row.
    domain: Vec<WorkspaceId>,
    /// The app a same-app session lists windows of, or `None` for a plain
    /// Alt+Tab session. Chosen once at open and never re-derived: fresh
    /// snapshots are re-filtered by it, but a mid-gesture press never
    /// re-anchors.
    app: Option<String>,
    /// The card this session paints, resolved once at open beside the
    /// scope and frozen for the session's life: a theme edit landing
    /// mid-gesture never repaints under held Alt (the scope philosophy).
    palette: crate::ui::Palette,
    /// Windows the card keeps in view, resolved once at open from the
    /// `rows` setting, clamped to the density's 720-px fit
    /// (`ui::effective_rows`, one diagnostic when it binds), and frozen
    /// like the palette: a config edit landing mid-gesture never
    /// re-windows the open session.
    rows: usize,
    /// The card's shape: corner radius and row rhythm derived from the
    /// desktop's style and density at open, frozen like the palette and
    /// rows: a desktop settings flip landing mid-gesture never
    /// re-rhythms the open card; the next press applies it.
    profile: crate::ui::StyleProfile,
    /// The card's face: the Bitmap floor or the System stack in one
    /// resolved family, resolved once at open from the `font` key, the
    /// interface-font follow, and the zero-fonts floor, frozen like the
    /// palette: a font edit landing mid-gesture never repaints the open
    /// card; the next press applies it.
    text: crate::text::TextDecision,
    /// Whether this session groups its list by app, resolved once at
    /// open from the `grouping` setting and frozen like the rows: a
    /// config edit landing mid-gesture never regroups the open session.
    grouping: bool,
    /// Which way this session's card lays out, resolved once at open
    /// from the `layout` setting and frozen like the palette: a config
    /// edit landing mid-gesture never re-lays-out the open session.
    layout: crate::ui::LayoutSetting,
    /// The horizontal card's tile budget, resolved once at open from
    /// the `columns` setting and frozen with the layout. Binds
    /// `layout = "horizontal"` only; the vertical card never reads it.
    columns: crate::ui::ColumnsSetting,
    /// The `columns` setting resolved against the card's monitor's
    /// logical width, computed by the serve loop at open (the one place
    /// that sees the monitor) and frozen with everything else: the
    /// monitor is named once and the card cannot move, so no later
    /// change re-windows the open band.
    tiles: usize,
    /// The `width`/`min-width` settings collapsed to one floor against
    /// the card's monitor's logical width, resolved by the serve loop
    /// at open (a pixel count past the output clamps back to it, one
    /// diagnostic) and written onto the freshly built session right
    /// after `session_step` opens it; frozen with everything else.
    /// Never below [`crate::ui::CARD_FLOOR_W`] and never past the
    /// output, so a short title cannot shrink the card to its ink.
    /// `None` only on the session as constructed, before that write.
    width_floor: Option<u32>,
    /// The `max-width` setting resolved against the card's monitor at
    /// open, `None` for `Auto`: the card never grows past it, titles
    /// eliding to fit. A pixel count past the output clamps back to it,
    /// and the effective floor above wins when the ceiling is below it.
    /// Written by the serve loop beside the floor and frozen with it
    /// (max-width, 2026-11-29); `None` until that write, exactly the
    /// `width_floor` pattern.
    width_ceil: Option<u32>,
    /// Whether this session's card paints its Ctrl+N numbers
    /// (hint-toggle, 2026-11-29), resolved once at open from the
    /// `show_hint_numbers` setting and frozen like the width floor: a
    /// config edit landing mid-gesture never repaints the open card.
    /// Written by the serve loop the moment the session opens, exactly
    /// the `width_floor` pattern: `ring_step` never sees the settings.
    show_hint_numbers: bool,
    /// Whether this session's tall card paints the draggable bar
    /// (list-scroll, 2026-11-29), resolved once at open from the
    /// `scrollbar` setting and frozen like the hint numbers: a config
    /// edit landing mid-gesture never adds or removes the bar from the
    /// open card. Written by the serve loop the moment the session
    /// opens, exactly the `width_floor` pattern: `ring_step` never sees
    /// the settings.
    scrollbar: bool,
    /// The `glass` setting (cosmic-glass, 2026-11-29), frozen at open
    /// like the hint numbers: a config edit landing mid-gesture never
    /// adds or removes the frost from the open card. Written by the
    /// serve loop the moment the session opens, exactly the
    /// `width_floor` pattern: `ring_step` never sees the settings.
    glass: crate::ui::GlassSetting,
    /// Whether this session's card is frosted: the glass decision
    /// resolved once at open (cosmic-glass, 2026-11-29) and frozen like
    /// the palette it already colored, so a desktop toggle or a config
    /// edit landing mid-gesture never frosts or solids the open card.
    /// The overlay reads it to ask the compositor for the blur. Written
    /// by the serve loop the moment the session opens, exactly the
    /// `width_floor` pattern: `ring_step` never sees the decision.
    frosted: bool,
    /// The card's monitor's render scale, frozen at open with the
    /// width floor. The monitor is named once, at open, from the surface
    /// the compositor placed (or the first monitor when it names none);
    /// the card cannot move afterwards, so every repaint replays this
    /// value instead of re-deriving it (a second display with a
    /// different scale would otherwise repaint at the wrong density).
    scale: u32,
    /// The monitor the card opened on and how it was chosen, frozen at
    /// open beside the scale and the width floor. The serve loop writes
    /// it (like `width_floor`, `ring_step` never sees the surface); a
    /// surface the compositor drops mid-gesture is re-opened on this
    /// monitor, so one gesture never moves between monitors.
    display: Option<wayland::DisplayChoice>,
    /// The frozen tree a grouped plain session walks: the partition of
    /// the eligible list at open, kept so every grouped input (Tab's
    /// linear steps, →/←'s level walks, the card's rows) addresses one
    /// frozen window set. `None` for flat sessions and same-app sessions
    /// (the exemption, already app-scoped, rendered flat).
    tree: Option<switcher::Grouping>,
    /// The selected row of the frozen tree: a parent or leaf (level 1)
    /// or a child (level 2). The level is the row's kind; the selection
    /// is the tree index, stable for the session's life. Meaningless
    /// whenever `tree` is `None` (those sessions select through `ring`).
    tree_sel: usize,
    /// The type-to-filter query (`type-filter`). Born empty, dies with
    /// the session, never persisted. While non-empty,
    /// [`Self::filtered`] holds the narrowed selection ring and the
    /// card renders flat.
    query: String,
    /// The query-narrowed ring: the frozen window set filtered by
    /// [`switcher::matches`], re-derived on every query change. `Some`
    /// exactly while `query` is non-empty; `None` is the unfiltered
    /// session. Stepping, committing, and the card all read this first.
    filtered: Option<switcher::Ring>,
    /// The window set the session froze at open, in MRU order: the
    /// flat ring's own list, the grouped tree's eligible set, or the
    /// same-app view's. The query narrows exactly this list, never a
    /// re-derived one (the freeze philosophy).
    frozen: Vec<Handle>,
    /// The pointer's resting place (`close-window`'s × reveal): the row
    /// and its window as the last hover observation carried them:
    /// presence, not crossing intent, so the × reveals even on the
    /// seeding contact the crossing policy ignores. `None` on leave,
    /// gap, continuation rows, and after every close (the card
    /// recomposes; the pair is stale the moment rows shift). Paint-time
    /// validation against the freshly built rows keeps a stale index
    /// from ever offering a wrong window's close.
    hovered: Option<(usize, Handle)>,
    /// The tree rows the card is showing right now, recomputed on every
    /// show from the frozen tree, the expansion state, and liveness:
    /// the exact sequence the model rendered, so pointer rows map back
    /// to tree rows without handle guessing.
    visible: Vec<usize>,
    /// The window the card is showing over the session's list: derived
    /// state carried between rebuilds so the sticky rule can continue
    /// it, never persisted across gestures: sessions are built fresh
    /// with `None`, and every open starts top-aligned on the MRU head.
    /// A scroll's window lands here too, and the next rebuild without a
    /// scroll continues it by the sticky rule (list-scroll revision,
    /// 2026-11-30).
    viewport: Option<crate::ui::Viewport>,
    /// The window a scroll rolled to (list-scroll revision,
    /// 2026-11-30): `None` until a drag or a wheel names one, and again
    /// on the first rebuild after the selection it was made under
    /// moves. Never persisted across gestures: every open starts
    /// unrolled. Nothing clears it by hand; [`kept_roll`] decides
    /// whether a rebuild still honors it.
    scrolled: Option<Scrolled>,
}

impl Switch {
    /// The window the selection resolves to: the query-narrowed ring's
    /// while one stands, else the selected tree row's handle for a
    /// grouped session (a parent carries its app's MRU-front window,
    /// the entry's implied window), the ring's for every flat one.
    fn selected_handle(&self) -> Option<Handle> {
        if let Some(filtered) = &self.filtered {
            return filtered.selected();
        }
        match &self.tree {
            Some(tree) => tree.rows().get(self.tree_sel).map(|row| row.handle),
            None => self.ring.selected(),
        }
    }

    /// Whether the card already shows the window a scroll names
    /// (list-scroll revision, 2026-11-30): the roll is carried, anchored
    /// to the selection that still stands, at that start. The drain
    /// repaints nothing for a scroll that names the window it shows.
    fn shows_window(&self, start: usize) -> bool {
        selection_anchor(self)
            .is_some_and(|anchor| self.scrolled == Some(Scrolled { start, anchor }))
    }

    /// Selects `handle`'s row: the flow pointer clicks and number
    /// chords share. A querying session selects its narrowed ring;
    /// otherwise flat sessions select their ring; a grouped session
    /// selects the first visible row carrying the handle (a parent
    /// precedes its children, so an ambiguous handle, a group's front
    /// window, lands on the parent row). A handle not on the card
    /// selects nothing and leaves the session exactly as it was.
    fn select_handle(&mut self, handle: Handle) -> Option<Handle> {
        if let Some(filtered) = &mut self.filtered {
            return filtered.select(handle);
        }
        if let Some(tree) = &self.tree {
            let index = self
                .visible
                .iter()
                .copied()
                .find(|&index| tree.rows()[index].handle == handle)?;
            self.tree_sel = index;
            Some(handle)
        } else {
            self.ring.select(handle)
        }
    }

    /// The tree row a pointer crossing of model row `row` addresses.
    /// Content rows map through the stored visible sequence and the
    /// viewport the last model reported; continuation rows and rows
    /// past the window are `None`. The row index is exact where a
    /// handle alone is ambiguous: a group's front window is both its
    /// parent row and its first child, and hovering the child must
    /// select the child. A combined session's stored sequence is its
    /// derived strip (`inplace-strip`): the same map, one sequence.
    fn tree_row_at(&self, row: usize) -> Option<usize> {
        let viewport = self.viewport?;
        let top = viewport.top as usize;
        if row < top || row >= top + viewport.content {
            return None; // a continuation row or past the window
        }
        self.visible.get(viewport.start + row).copied()
    }

    /// Lands the selection on the card's first row: the restore rule's
    /// fallback when the kept window left the card. A grouped session
    /// takes the first visible tree row; a flat one the frozen list's
    /// MRU head. An empty card leaves the selection exactly where it
    /// was (the caller's rebuild decides what an empty card means).
    fn select_first(&mut self, snapshot: &Snapshot, expanded: &std::collections::HashSet<String>) {
        if self.is_combined() {
            if let Some(&first) = strip_level1(self, snapshot).first() {
                self.tree_sel = first;
            }
        } else if self.tree.is_some() {
            let visible = grouped_visible(self, snapshot, expanded);
            if let Some(&first) = visible.first() {
                self.tree_sel = first;
            }
        } else if let Some(&front) = self.frozen.first() {
            // The MRU head: a dead one simply fails to select, and the
            // rebuild's liveness filtering handles the rest of the card.
            self.ring.select(front);
        }
    }

    /// Applies a pointer hover crossing: flat sessions select by the
    /// event-time handle; grouped sessions by the event-time row: both
    /// captured against the model the user saw. Rev 5: every visible
    /// row selects, headers included; the divider rule is gone. A
    /// combined session selects through the same one-sequence map; the
    /// strip's shape follows the selection by derivation. Returns
    /// whether the selection moved.
    fn select_pointer_row(&mut self, row: usize, handle: Option<Handle>) -> bool {
        match &self.tree {
            Some(_) => {
                let Some(index) = self.tree_row_at(row) else {
                    return false;
                };
                self.tree_sel = index;
                true
            }
            None => handle.is_some_and(|handle| self.ring.select(handle).is_some()),
        }
    }

    /// Whether this session is the grouped-horizontal combination: the
    /// frozen tree plus a horizontal layout.
    fn is_combined(&self) -> bool {
        self.tree.is_some() && self.layout == crate::ui::LayoutSetting::Horizontal
    }
}

/// The tree rows a grouped session can address right now: [`Grouping`'s
/// visible sequence](switcher::Grouping::visible) under the daemon's
/// persistent expansion state, minus windows that left the eligible set
/// since the freeze: dead rows drop off the card instead of ghosting,
/// and a dead *selection* closes the session through `session_holds`
/// before this ever runs.
fn grouped_visible(
    session: &Switch,
    snapshot: &Snapshot,
    expanded: &std::collections::HashSet<String>,
) -> Vec<usize> {
    let Some(tree) = session.tree.as_ref() else {
        return Vec::new();
    };
    tree.visible(expanded)
        .into_iter()
        .filter(|&index| {
            switcher::switchable(
                snapshot,
                tree.rows()[index].handle,
                &session.domain,
                session.listing,
            )
        })
        .collect()
}

/// Whether an open session still matches reality: the workspace it was
/// built for is still visible on some output (the gesture can span
/// displays, so another output's active workspace keeps it visible), and
/// its selection is still switchable on the session's frozen domain
/// under its scope (not closed, minimized, or, for a CurrentWorkspace
/// session, moved or unstickied away).
pub fn session_holds(open: &Switch, snapshot: &Snapshot) -> bool {
    snapshot.visible.contains(&open.workspace)
        && open.selected_handle().is_some_and(|handle| {
            switcher::switchable(snapshot, handle, &open.domain, open.listing)
        })
}

/// The handle a commit should activate: the session's selection, but only
/// while it is still switchable in the current snapshot on the session's
/// frozen domain under its scope. A CurrentWorkspace selection that left
/// its workspace mid-gesture commits as a no-op instead of crossing
/// workspaces; an All session may legitimately activate a window on
/// another workspace. The frozen domain is what makes a selection the
/// narrowing would exclude a no-op too.
pub fn commit_target(open: &Switch, snapshot: &Snapshot) -> Option<Handle> {
    open.selected_handle()
        .filter(|&handle| switcher::switchable(snapshot, handle, &open.domain, open.listing))
}

/// The window a quick toggle should activate: the second window of
/// [`switcher::eligible`]'s order under `listing` (the same target one
/// quick Alt+Tab tap reaches), or `None` when fewer than two windows are
/// eligible, which makes the toggle a silent no-op. No session, no
/// overlay: the caller activates the target immediately or does nothing
/// at all.
pub fn quick_toggle_target(snapshot: &Snapshot, listing: impl Into<Listing>) -> Option<Handle> {
    if snapshot.visible.is_empty() {
        return None;
    }
    switcher::eligible(
        &snapshot.toplevels,
        &snapshot.workspaces,
        &snapshot.visible,
        listing,
    )
    .get(1)
    .copied()
}

/// Starts or advances the gesture session's selection by one step.
///
/// A session's first press builds it from the eligible front (the focused
/// window's row), so the opening Alt+Tab (Alt+Shift+Tab) is the first
/// step of the session's linear walk in grouped mode: one visible row
/// past the active window: the next app entry while the active group
/// stands collapsed (a quick tap activates the MRU-second app's front
/// window), the next window while it stands expanded (flat quick-tap
/// parity). Later
/// presses reuse the same frozen selection basis instead of rebuilding
/// it: walking three windows takes three presses, unlike T4's
/// per-press rebuild which toggled between the front two. `visible` is
/// the workspace domain the session freezes and lists from
/// (display-scope, 2026-11-29); `listing`, `palette`, `profile`,
/// `rows`, `grouping`,
/// `layout`, `columns`, and `text` are consumed only when the session
/// opens; an already-open session keeps the ones it was built with.
// Fourteen open-path parameters: the frozen-at-open values ride
// individually (see session_step's note).
#[expect(clippy::too_many_arguments)]
pub fn ring_step(
    open: &mut Option<Switch>,
    snapshot: &Snapshot,
    visible: &[WorkspaceId],
    direction: Direction,
    listing: impl Into<Listing>,
    palette: crate::ui::Palette,
    profile: crate::ui::StyleProfile,
    rows: usize,
    grouping: bool,
    text: crate::text::TextDecision,
    layout: crate::ui::LayoutSetting,
    columns: crate::ui::ColumnsSetting,
    tiles: usize,
    expanded: &mut std::collections::HashSet<String>,
) -> Option<Handle> {
    if open.is_none() {
        if visible.is_empty() {
            return None;
        }
        let listing = listing.into();
        // A grouped session opens on the frozen tree with its selection
        // on row 0 (the active window's entry, its app's parent when
        // the app is multi-window), and the opening press is the first
        // linear step past the active window's rows. Flat sessions keep
        // the eligible-list ring, no tree. The frozen window set (the
        // query's narrow domain) is the eligible list in both shapes.
        let eligible =
            switcher::eligible(&snapshot.toplevels, &snapshot.workspaces, visible, listing);
        let (handles, tree) = if grouping {
            (
                Vec::new(), // grouped selections live on the tree, not a ring
                Some(switcher::Grouping::new(
                    &snapshot.toplevels,
                    &snapshot.workspaces,
                    visible,
                    listing,
                )),
            )
        } else {
            (eligible.clone(), None)
        };
        *open = Some(Switch {
            ring: switcher::Ring::new(handles),
            // A placeholder: the serve loop writes the invoking
            // monitor's workspace here the moment this session opens
            // (see the field's note); ring_step never sees the monitor.
            workspace: snapshot.primary()?,
            // Filled in by the serve loop beside the width floor the
            // moment this session opens: see the field's note.
            workspace_label: String::new(),
            listing,
            domain: visible.to_vec(),
            app: None,
            palette,
            rows,
            profile,
            text,
            grouping,
            layout,
            columns,
            tiles,
            // Filled in by the serve loop the moment this session opens
            // (see the field's note); ring_step itself never sees the
            // monitor.
            width_floor: None,
            // Filled in by the serve loop beside the floor the moment
            // this session opens (see the field's note).
            width_ceil: None,
            // Filled in by the serve loop the moment this session opens
            // (see the field's note); ring_step itself never sees the
            // settings.
            show_hint_numbers: true,
            // Filled in by the serve loop the moment this session opens
            // (see the field's note); ring_step itself never sees the
            // settings.
            scrollbar: true,
            // Filled in by the serve loop the moment this session opens
            // (see the field's note); ring_step itself never sees the
            // settings.
            glass: crate::ui::GlassSetting::Auto,
            // Filled in by the serve loop the moment the session opens
            // (see the field's note); ring_step itself never sees the
            // decision.
            frosted: false,
            // Filled in by the serve loop the moment this session opens
            // (see the field's note): the monitor is named by the
            // compositor, and ring_step never sees the surface.
            display: None,
            // Same write, same reason: the open-time scale, floored at
            // the render floor until the monitor's own density lands.
            scale: wayland::RENDER_SCALE_FLOOR,
            tree,
            tree_sel: 0,
            query: String::new(),
            filtered: None,
            frozen: eligible,
            hovered: None,
            visible: Vec::new(),
            viewport: None,
            scrolled: None,
        });
        if open.as_ref().is_some_and(|session| session.tree.is_some()) {
            let session = open.as_mut()?;
            if session.is_combined() {
                // Combined: the opening press steps apps (lands on the
                // second app tile): Tab's behavior, the quick-tap
                // criterion.
                step_apps(session, snapshot, direction);
            } else {
                step_open(session, snapshot, expanded, direction);
            }
            return session.selected_handle();
        }
    }
    match direction {
        Direction::Next => open.as_mut()?.ring.step(1),
        Direction::Previous => open.as_mut()?.ring.previous(),
    }
}

/// One step of the gesture session, plain or same-app: [`ring_step`] over
/// the list the session was opened on.
///
/// A first `same_app` press anchors on the current application: the app_id
/// of the MRU-front eligible window; an empty app_id never anchors, and
/// opens the ring on that app's eligible windows alone. Fewer than two of
/// them makes the press a silent no-op: no session is stored, nothing is
/// selected, and the next press starts fresh. An already-open session steps
/// its frozen selection whatever key stepped it: a grouped session's ↓/↑
/// and wheel steps walk its visible rows ([`step_visible`]); a same-app
/// session re-filters the fresh snapshot by its frozen anchor (see
/// [`step_and_show`]), but the selection basis never rebuilds: the same
/// freeze philosophy as the scope and the palette, both consumed only when
/// the session opens.
// Fifteen open-path parameters: the frozen-at-open values (palette,
// profile, rows, grouping, layout, columns + its
// resolved tiles, text) each ride individually and the expansion state
// is daemon memory the open may write: no bundle introduced (the GR3
// note).
#[expect(clippy::too_many_arguments)]
pub fn session_step(
    open: &mut Option<Switch>,
    snapshot: &Snapshot,
    visible: &[WorkspaceId],
    direction: Direction,
    listing: impl Into<Listing>,
    same_app: bool,
    palette: crate::ui::Palette,
    profile: crate::ui::StyleProfile,
    rows: usize,
    grouping: bool,
    text: crate::text::TextDecision,
    layout: crate::ui::LayoutSetting,
    columns: crate::ui::ColumnsSetting,
    tiles: usize,
    expanded: &mut std::collections::HashSet<String>,
) -> Option<Handle> {
    // An open querying session steps its narrowed ring: every step key
    // is the one linear walk, whatever the session's unfiltered shape.
    if let Some(session) = open.as_mut()
        && let Some(filtered) = session.filtered.as_mut()
    {
        return match direction {
            Direction::Next => filtered.step(1),
            Direction::Previous => filtered.previous(),
        };
    }
    // An open grouped session steps its visible rows (Tab, ↓/↑, and
    // the wheel share the one linear walk); the snapshot, listing,
    // palette, rows, and grouping only matter when a session opens.
    // Plain opens go straight through. The combined card's step is
    // within-band, not the linear walk.
    if let Some(session) = open.as_mut()
        && session.tree.is_some()
    {
        if session.is_combined() {
            step_band(session, snapshot, direction);
        } else {
            step_visible(session, snapshot, expanded, direction);
        }
        return session.selected_handle();
    }
    let listing = listing.into();
    if open.is_some() || !same_app {
        return ring_step(
            open, snapshot, visible, direction, listing, palette, profile, rows, grouping, text,
            layout, columns, tiles, expanded,
        );
    }
    // A new same-app session: anchor, narrow, and hold the two-window
    // floor: one window of the app is nothing to cycle.
    if visible.is_empty() {
        return None;
    }
    let app = switcher::app_anchor(&snapshot.toplevels, &snapshot.workspaces, visible, listing)?;
    let view = switcher::app_view(snapshot, &app, visible, listing);
    if view.toplevels.len() < 2 {
        return None;
    }
    // The same-app exemption rides here: the session is already
    // app-scoped and renders flat, so it opens on the app's eligible
    // windows with no tree whatever the `grouping` setting says.
    let selected = ring_step(
        open, &view, visible, direction, listing, palette, profile, rows, false, text, layout,
        columns, tiles, expanded,
    );
    // ring_step stored the session on the filtered ring; freeze the anchor
    // into it so later steps re-filter by it.
    if let Some(session) = open.as_mut() {
        session.app = Some(app);
    }
    selected
}

/// The next/previous member of `order` after `current` (wrapping), or
/// `current` itself when `order` holds nothing else to move to.
fn step_in(order: &[usize], current: usize, direction: Direction) -> usize {
    let Some(position) = order.iter().position(|&index| index == current) else {
        return current;
    };
    let len = order.len();
    if len < 2 {
        return current;
    }
    let delta = match direction {
        Direction::Next => 1,
        Direction::Previous => len - 1,
    };
    order[(position + delta) % len]
}

/// The opening press of a grouped session: one step of the linear walk
/// past the active window's rows. The basis is the *last* visible row
/// carrying the active window (its app's header while the group stands
/// collapsed, its first child while expanded), so the opening Alt+Tab
/// lands one window past the active one (flat quick-tap parity) when
/// the group is expanded, and on the next app entry when it is
/// collapsed. A lone collapsed entry wraps onto itself: rev 5 never
/// descends into a collapsed group, so the press is a stay, never an
/// entry.
fn step_open(
    session: &mut Switch,
    snapshot: &Snapshot,
    expanded: &std::collections::HashSet<String>,
    direction: Direction,
) {
    let visible = grouped_visible(session, snapshot, expanded);
    let Some(tree) = session.tree.as_ref() else {
        return;
    };
    // The gesture's starting window: the frozen tree's MRU front (the
    // session opened on it).
    let Some(active) = tree.rows().first().map(|row| row.handle) else {
        return;
    };
    let basis = visible
        .iter()
        .rposition(|&index| tree.rows()[index].handle == active)
        .and_then(|position| visible.get(position).copied())
        .unwrap_or(session.tree_sel);
    session.tree_sel = step_in(&visible, basis, direction);
}

/// → : expand the
/// selected parent (the expansion persists across gestures), and land
/// on its enter target: the group's most recently used window, one past
/// the gesture's still-active window when that is the front (entering
/// your own app never lands you back on the window you just left; the
/// owner's Firefox trace). The W3C end-node rule keeps a leaf's enter a
/// no-op. Returns whether anything moved.
fn enter_group(
    session: &mut Switch,
    snapshot: &Snapshot,
    expanded: &mut std::collections::HashSet<String>,
    direction: Direction,
) -> bool {
    let Some(tree) = session.tree.as_ref() else {
        return false;
    };
    let parent = session.tree_sel;
    let Some(app) = tree.rows().get(parent).map(|row| row.app_id.clone()) else {
        return false;
    };
    if tree
        .rows()
        .get(parent)
        .is_none_or(|row| row.kind != switcher::RowKind::Parent)
    {
        return false; // a leaf's enter: the W3C no-op
    }
    // The group's frozen children, liveness-filtered, not the visible
    // list, which still shows the group collapsed: entering is what
    // expands it.
    let children: Vec<usize> = tree
        .children_of(parent)
        .into_iter()
        .filter(|index| {
            switcher::switchable(
                snapshot,
                tree.rows()[*index].handle,
                &session.domain,
                session.listing,
            )
        })
        .collect();
    let Some(front) = children.first().copied() else {
        return false; // every child died mid-gesture: nothing to enter
    };
    // Expanding is part of entering: the card shows what was walked
    // into, and the state persists for the next gesture.
    expanded.insert(app);
    // The gesture's starting window: the frozen tree's MRU front (the
    // session opened on it). Entering past it mirrors how the opening
    // Alt+Tab steps past the active window.
    let active = tree.rows()[0].handle;
    let target = match children
        .iter()
        .position(|&index| tree.rows()[index].handle == active)
    {
        None => match direction {
            Direction::Next => front,
            Direction::Previous => *children.last().unwrap_or(&front),
        },
        Some(position) => {
            let len = children.len();
            let delta = match direction {
                Direction::Next => 1,
                Direction::Previous => len - 1,
            };
            children[(position + delta) % len]
        }
    };
    session.tree_sel = target;
    true
}

/// ← : a child exits to its parent row (the group stays expanded: the
/// header holds the selection under rev 5); an expanded parent
/// collapses: the state persists across gestures; a collapsed
/// top-level row is the W3C root no-op. Returns whether the selection
/// or the visible list changed.
fn exit_group(session: &mut Switch, expanded: &mut std::collections::HashSet<String>) -> bool {
    let Some(tree) = session.tree.as_ref() else {
        return false;
    };
    let Some(row) = tree.rows().get(session.tree_sel) else {
        return false;
    };
    match row.kind {
        switcher::RowKind::Child => {
            let Some(parent) = tree.parent_of(session.tree_sel) else {
                return false;
            };
            session.tree_sel = parent;
            true
        }
        switcher::RowKind::Parent => {
            // Collapsing changes the card even though the selection
            // holds: the caller must refresh either way.
            expanded.remove(&row.app_id)
        }
        switcher::RowKind::Leaf => false,
    }
}

/// What a caret press changes in a grouped card (disclosure, 2026-11-30):
/// the tree row it toggles, the app whose expansion set it writes, and,
/// when it expands, the window start that reveals the first live child
/// under the session's budget and carried window.
#[derive(Debug)]
struct Disclosure {
    index: usize,
    app: String,
    expand: bool,
    /// The window start a disclosure expand names, `None` when the
    /// carried window already shows the first child (the sticky rule
    /// then keeps it).
    roll: Option<usize>,
}

/// The plan a caret press at card row `row` carries, or `None` when the
/// row is not a caret: a leaf, a child, a continuation, a horizontal
/// strip (`inplace-strip` derives its run from the selection; it never
/// writes the tree's expansion state), or a querying card (the query
/// flattens the tree, so no caret paints). The card row is exact where
/// a handle is ambiguous: an entry and its front child share one.
fn disclosure_for(
    session: &Switch,
    snapshot: &Snapshot,
    expanded: &std::collections::HashSet<String>,
    row: usize,
) -> Option<Disclosure> {
    if session.is_combined() || session.filtered.is_some() {
        return None;
    }
    let tree = session.tree.as_ref()?;
    let index = session.tree_row_at(row)?;
    let entry = tree.rows().get(index)?;
    if entry.kind != switcher::RowKind::Parent {
        return None;
    }
    let app = entry.app_id.clone();
    if expanded.contains(&app) {
        // Collapsing always works, and the entry keeps the selection: a
        // child that leaves the card can never hold it.
        return Some(Disclosure {
            index,
            app,
            expand: false,
            roll: None,
        });
    }
    // Opening needs one live child to show. A visible parent's own
    // front window keeps this reachable only when it died between the
    // card and the press.
    let first = tree.children_of(index).into_iter().find(|&child| {
        switcher::switchable(
            snapshot,
            tree.rows()[child].handle,
            &session.domain,
            session.listing,
        )
    })?;
    // The window the child lands in: the smallest move from the carried
    // window that keeps the entry and the child both on a content row.
    // The child, not the entry, is the reveal's anchor; the selection
    // stays on the entry.
    let mut next = expanded.clone();
    next.insert(app.clone());
    let visible = grouped_visible(session, snapshot, &next);
    let position = visible.iter().position(|&tree_row| tree_row == first)?;
    let reveal =
        crate::ui::visible_window(visible.len(), position, session.rows, session.viewport).start;
    let roll = session
        .viewport
        .is_none_or(|viewport| viewport.start != reveal)
        .then_some(reveal);
    Some(Disclosure {
        index,
        app,
        expand: true,
        roll,
    })
}

/// Applies a caret press: the pointer's twin of → and ← in a grouped
/// card, without the keyboard's walk. The entry keeps the selection (the
/// pointer stands on the caret, not on a row it walked into), and
/// expanding rolls the card just enough to show the first child, so the
/// click always has a visible result.
fn disclose_row(
    session: &mut wayland::Session,
    gesture: &mut Gesture,
    open: &mut Option<Switch>,
    snapshot: &Snapshot,
    expanded: &mut std::collections::HashSet<String>,
    icons: &mut crate::icons::Cache,
    row: usize,
) {
    let Some(plan) = open
        .as_ref()
        .and_then(|open| disclosure_for(open, snapshot, expanded, row))
    else {
        return;
    };
    if plan.expand {
        expanded.insert(plan.app);
    } else {
        expanded.remove(&plan.app);
    }
    if let Some(open) = open.as_mut() {
        open.tree_sel = plan.index;
    }
    show_selection_at(session, gesture, open, snapshot, expanded, icons, plan.roll);
}

/// Tab, ↓/↑, and the wheel: one row of the linear walk, everything
/// the card shows, headers and expanded children alike, crossing group
/// boundaries. It wraps, and a collapsed group's children are skipped
/// exactly as they are not shown (rev 5: nothing ever descends into a
/// collapsed group).
fn step_visible(
    session: &mut Switch,
    snapshot: &Snapshot,
    expanded: &std::collections::HashSet<String>,
    direction: Direction,
) {
    let visible = grouped_visible(session, snapshot, expanded);
    session.tree_sel = step_in(&visible, session.tree_sel, direction);
}

// --- grouped-horizontal: the derived strip (`inplace-strip`) ----------
//
// The strip's shape is a pure function of the tree selection, never
// carried state: a child selection opens its parent's run at the
// parent's slot, a level-1 selection closes every run. The ≥2 rule
// keeps a single-window app's tile whole: no run ever grows below it,
// so the same window never shows twice.

/// An app's live windows: a parent's liveness-filtered children in
/// frozen MRU order, a leaf's own single window. The shared domain of
/// the run derivation and ↓'s ≥2 rule: the frozen window set decides
/// liveness, as it always has.
fn strip_windows(
    tree: &switcher::Grouping,
    snapshot: &Snapshot,
    visible: &[WorkspaceId],
    listing: impl Into<Listing>,
    app: usize,
) -> Vec<usize> {
    let listing = listing.into();
    let indices = match tree.rows().get(app).map(|row| row.kind) {
        Some(switcher::RowKind::Parent) => tree.children_of(app),
        _ => vec![app],
    };
    indices
        .into_iter()
        .filter(|&index| {
            switcher::switchable(snapshot, tree.rows()[index].handle, visible, listing)
        })
        .collect()
}

/// The strip's closed shape: the level-1 tree rows (parents and
/// leaves), liveness-filtered: the plain app tiles every level-1
/// selection shows.
fn strip_level1(session: &Switch, snapshot: &Snapshot) -> Vec<usize> {
    let Some(tree) = session.tree.as_ref() else {
        return Vec::new();
    };
    tree.visible(&HashSet::new())
        .into_iter()
        .filter(|&index| {
            switcher::switchable(
                snapshot,
                tree.rows()[index].handle,
                &session.domain,
                session.listing,
            )
        })
        .collect()
}

/// The strip's visible sequence: the one derivation the
/// grouped-horizontal card renders and walks: a pure function of the
/// tree selection (tree indices, liveness-filtered). A child selection
/// opens its parent's run at the parent's slot: the app's windows
/// between the other apps' level-1 rows, the replaced tile gone; every
/// level-1 selection closes all runs: the plain level-1 rows. A parent
/// holding fewer than two live windows derives no run: the shrink
/// rule's derivation half ([`coerce_shrunk_run`] owns the selection
/// half), so a single-window app never shows the same handle twice.
fn strip_sequence(session: &Switch, snapshot: &Snapshot) -> Vec<usize> {
    let Some(tree) = session.tree.as_ref() else {
        return Vec::new();
    };
    let level1 = strip_level1(session, snapshot);
    // The open run: the selected child's parent's live windows, but
    // only while the ≥2 rule holds. Tree order is strip order, so the
    // run splices between the level-1 rows around the parent's slot:
    // the parent's own tile drops out (replaced in place), and a dead
    // parent tile still finds its slot between its neighbors.
    let run = tree
        .rows()
        .get(session.tree_sel)
        .filter(|row| row.kind == switcher::RowKind::Child)
        .and_then(|_| tree.parent_of(session.tree_sel))
        .and_then(|parent| {
            let windows = strip_windows(tree, snapshot, &session.domain, session.listing, parent);
            (windows.len() >= 2).then_some((parent, windows))
        });
    let Some((parent, windows)) = run else {
        return level1;
    };
    let mut sequence = Vec::with_capacity(level1.len() + windows.len());
    sequence.extend(level1.iter().copied().filter(|&index| index < parent));
    sequence.extend(windows);
    sequence.extend(level1.iter().copied().filter(|&index| index > parent));
    sequence
}

/// The shrink rule's selection half: a child selection whose parent
/// has fallen below two live windows moves to the parent row. The run
/// is closed by derivation either way; this keeps the selection on a
/// tile the card actually shows, never dangling inside a gone run.
/// Returns whether the selection moved.
fn coerce_shrunk_run(session: &mut Switch, snapshot: &Snapshot) -> bool {
    let Some(tree) = session.tree.as_ref() else {
        return false;
    };
    let Some(parent) = tree
        .rows()
        .get(session.tree_sel)
        .filter(|row| row.kind == switcher::RowKind::Child)
        .and_then(|_| tree.parent_of(session.tree_sel))
    else {
        return false;
    };
    if strip_windows(tree, snapshot, &session.domain, session.listing, parent).len() >= 2 {
        return false;
    }
    session.tree_sel = parent;
    true
}

/// ↓'s ≥2 rule: whether the app tile at `app` opens its run, true iff
/// the app holds at least two live windows. A leaf (a single-window
/// app) and a parent shrunk below two commit directly; the no-op below
/// their tiles is what kills the duplicate-tile bug.
fn opens_run(session: &Switch, snapshot: &Snapshot, app: usize) -> bool {
    let Some(tree) = session.tree.as_ref() else {
        return false;
    };
    strip_windows(tree, snapshot, &session.domain, session.listing, app).len() >= 2
}

/// The strip's render inputs: the derived sequence beside the width
/// frozen against both of the selection's shapes: the closed shape's
/// slots (the level-1 rows under the tile budget) and the open shape's
/// (the selection's app's run spliced in), whichever the card shows
/// now. ↓ and ↑ toggle between the two; the max never moves, so the
/// card never resizes on either key. A leaf or a shrunk parent opens
/// nothing: its open shape is the closed one.
fn strip_render(session: &Switch, snapshot: &Snapshot) -> (Vec<usize>, usize) {
    let Some(tree) = session.tree.as_ref() else {
        return (Vec::new(), 0);
    };
    let level1 = strip_level1(session, snapshot);
    let sequence = strip_sequence(session, snapshot);
    // The app whose run the freeze pins: the selection's parent when a
    // child holds it, the selection itself when a tile does. A dead
    // parent tile (its front window gone) still finds its slot, so the
    // splice length drops the tile only when the level-1 list holds it.
    let app = match tree.rows().get(session.tree_sel).map(|row| row.kind) {
        Some(switcher::RowKind::Child) => tree.parent_of(session.tree_sel),
        _ => Some(session.tree_sel),
    };
    let open_len = app.map_or(level1.len(), |app| {
        level1.len() + strip_windows(tree, snapshot, &session.domain, session.listing, app).len()
            - usize::from(level1.contains(&app))
    });
    let slots = level1
        .len()
        .min(session.tiles)
        .max(open_len.min(session.tiles));
    (sequence, slots)
}

// --- grouped-horizontal: the combined card's session walks -----------
//
// The walks address the derived strip: the sequence is a pure function
// of the selection, so every walk is "move the selection, let the
// shape follow." No band state, no collapse state: the ≥2 rule guards
// the only shape-changing key (↓), and every other movement closes or
// keeps runs by derivation alone.

/// The strip's linear walk (←/→, the wheel): one step along the
/// visible sequence, wrapping: windows and app tiles alike. Stepping
/// off a run onto a neighboring tile closes the run (derived); a
/// selection the sequence does not hold (a child under a shrunk
/// parent, pre-coercion) stays put until the rebuild settles it.
fn step_band(session: &mut Switch, snapshot: &Snapshot, direction: Direction) {
    if !session.is_combined() {
        return;
    }
    let sequence = strip_sequence(session, snapshot);
    session.tree_sel = step_in(&sequence, session.tree_sel, direction);
}

/// Tab / Shift+Tab: step the **app tiles**, but from inside an open
/// run, join the linear walk instead: the run's windows step one at a
/// time and the run stays open until the walk steps off its edge, the
/// strip's twin of the vertical Tab, which walks an expanded group's
/// children row by row and never slams the group shut (←/→'s sequence
/// walk, so every step key agrees inside a run).
fn step_apps(session: &mut Switch, snapshot: &Snapshot, direction: Direction) {
    if !session.is_combined() {
        return;
    }
    // Inside a run the selection is a child: step the visible tiles,
    // keeping the run open while the walk stays inside it.
    let in_run = session.tree.as_ref().is_some_and(|tree| {
        tree.rows()
            .get(session.tree_sel)
            .is_some_and(|row| row.kind == switcher::RowKind::Child)
    });
    if in_run {
        step_band(session, snapshot, direction);
        return;
    }
    let apps = strip_level1(session, snapshot);
    if apps.is_empty() {
        return;
    }
    session.tree_sel = step_in(&apps, session.tree_sel, direction);
}

/// ↓: open the selected app tile's run on its MRU-front window, under
/// the ≥2 rule. A tile whose app holds fewer than two live windows
/// opens nothing (a leaf commits directly, never growing a run below
/// itself), and a window tile is the deepest level: the W3C no-op.
fn enter_band(session: &mut Switch, snapshot: &Snapshot) -> bool {
    if !session.is_combined() {
        return false;
    }
    let Some(tree) = session.tree.as_ref() else {
        return false;
    };
    if tree
        .rows()
        .get(session.tree_sel)
        .is_some_and(|row| row.kind == switcher::RowKind::Child)
    {
        return false; // a window tile: the deepest level
    }
    if !opens_run(session, snapshot, session.tree_sel) {
        return false; // the ≥2 rule
    }
    let Some(&front) = strip_windows(
        tree,
        snapshot,
        &session.domain,
        session.listing,
        session.tree_sel,
    )
    .first() else {
        return false;
    };
    session.tree_sel = front;
    true
}

/// ↑: from a window tile, select its parent row (the run closes by
/// derivation); from a level-1 tile, the W3C root no-op.
fn exit_band(session: &mut Switch) -> bool {
    if !session.is_combined() {
        return false;
    }
    let Some(tree) = session.tree.as_ref() else {
        return false;
    };
    let Some(parent) = tree.parent_of(session.tree_sel) else {
        return false; // a level-1 selection: the root
    };
    session.tree_sel = parent;
    true
}

/// The key above Tab (`` ` ``) in a grouped card: the strip and the
/// vertical tree alike: the focused app's key. From the app's entry it
/// toggles the group; the expanded flag decides: a collapsed entry
/// opens the app's windows on the MRU-front window (Next) or the last
/// (Previous), an expanded one collapses in place, the entry keeping
/// the selection. The vertical tree's flag is the persistent expansion
/// set (`→`'s state, kept across gestures) and its press writes it;
/// the strip's run derives from the selection alone: its entries are
/// always closed, and a horizontal gesture must never write the state
/// a vertical card would read. From inside the group (a window row
/// or tile), the press cycles the app's windows, wrapping at both
/// ends, never crossing into another app (that walk is ←/→ and Tab);
/// the group stays open while it cycles. A one-window app holds no
/// dead end: entering from its tile selects it, cycling from it stays
/// put. A flat session never reaches here (the key types into its
/// query), and while a query stands anywhere the press types the key's
/// own char instead (the flatten-on-query rule): the backtick bare,
/// `~` shifted: the level lives here, keeping `key_input` pure.
/// Returns whether a session was touched.
fn toggle_or_cycle(
    open: &mut Option<Switch>,
    snapshot: &Snapshot,
    expanded: &mut std::collections::HashSet<String>,
    direction: Direction,
) -> bool {
    if open
        .as_ref()
        .is_some_and(|session| session.filtered.is_some())
    {
        // The char rides the direction: the shifted press (Previous)
        // types `~`, the bare one the backtick: the query keeps
        // receiving what the key prints, whichever keysym delivered it.
        let ch = match direction {
            Direction::Next => '`',
            Direction::Previous => '~',
        };
        return type_into(open, snapshot, ch);
    }
    let Some(session) = open.as_mut() else {
        return false;
    };
    // A tree is the grouped card this key lives in; a flat session
    // (plain or same-app) never sees the key mapped here.
    let Some(tree) = session.tree.as_ref() else {
        return false;
    };
    let on_window = tree
        .rows()
        .get(session.tree_sel)
        .is_some_and(|row| row.kind == switcher::RowKind::Child);
    // The focused app: the selection's parent when a window row holds
    // it, the selection itself when an app row does.
    let focused = if on_window {
        tree.parent_of(session.tree_sel).unwrap_or(session.tree_sel)
    } else {
        session.tree_sel
    };
    // The parent's app id when the selection sits on an entry: `None`
    // on a leaf (it never groups) and on out-of-range rows.
    let parent_app = tree
        .rows()
        .get(focused)
        .filter(|row| row.kind == switcher::RowKind::Parent)
        .map(|row| row.app_id.clone());
    let windows = strip_windows(tree, snapshot, &session.domain, session.listing, focused);
    if on_window {
        if windows.is_empty() {
            return false;
        }
        // Cycle within the app, wrapping (`step_in`'s len < 2 rule
        // holds a one-window set put): the group stays open.
        session.tree_sel = step_in(&windows, session.tree_sel, direction);
        return true;
    }
    // The entry press toggles: the flag decides. An expanded entry
    // collapses in place: the entry keeps the selection and its
    // children leave the card. The strip never writes the state.
    if !session.is_combined()
        && parent_app
            .as_deref()
            .is_some_and(|app| expanded.remove(app))
    {
        return true;
    }
    // Closed: open onto the MRU-front (Next) or the last (Previous)
    // live window. The vertical tree expands for it (the persistent
    // state → shares); the strip derives its run and never writes it.
    let target = match direction {
        Direction::Next => windows.first().copied(),
        Direction::Previous => windows.last().copied(),
    };
    let Some(target) = target else {
        return false;
    };
    if !session.is_combined()
        && let Some(app) = parent_app.as_deref()
    {
        expanded.insert(app.to_string());
    }
    session.tree_sel = target;
    true
}

/// One character into the session's query (`type-filter`): append (
/// the query caps at [`QUERY_MAX`], input past it ignored), then
/// re-derive the narrowed ring over the frozen set and reselect its
/// first match. Returns whether a session was touched (`false` with no
/// session: structurally unreachable while showing).
fn type_into(open: &mut Option<Switch>, snapshot: &Snapshot, ch: char) -> bool {
    let Some(session) = open.as_mut() else {
        return false;
    };
    if session.query.chars().count() < QUERY_MAX {
        session.query.push(ch);
    }
    refilter(session, snapshot);
    true
}

/// Backspace: erase the query's last character. An empty query is a
/// no-op: Backspace never dismisses. Erasing to empty restores the
/// unfiltered session (the shared restore rule).
fn erase_query(
    open: &mut Option<Switch>,
    snapshot: &Snapshot,
    expanded: &std::collections::HashSet<String>,
) -> bool {
    let Some(session) = open.as_mut() else {
        return false;
    };
    if session.query.pop().is_none() {
        return true; // nothing to erase; still a live session
    }
    if session.query.is_empty() {
        restore_unfiltered(session, snapshot, expanded);
    } else {
        refilter(session, snapshot);
    }
    true
}

/// Clears the query outright (Escape's first press). Returns whether a
/// session stood with a query to clear: `false` means no session or an
/// already-empty query, and the caller dismisses.
fn clear_query(
    open: &mut Option<Switch>,
    snapshot: &Snapshot,
    expanded: &std::collections::HashSet<String>,
) -> bool {
    let Some(session) = open.as_mut() else {
        return false;
    };
    if session.query.is_empty() {
        return false;
    }
    session.query.clear();
    restore_unfiltered(session, snapshot, expanded);
    true
}

/// The restore rule erase-to-empty and clear share: dissolve the
/// narrowed ring, keep the selected window when the unfiltered card
/// still holds it, else land on the first row.
fn restore_unfiltered(
    session: &mut Switch,
    snapshot: &Snapshot,
    expanded: &std::collections::HashSet<String>,
) {
    let selected = session.filtered.as_ref().and_then(switcher::Ring::selected);
    session.filtered = None;
    if selected.is_none_or(|handle| session.select_handle(handle).is_none()) {
        session.select_first(snapshot, expanded);
    }
}

/// Re-derives the narrowed ring from the standing query: the one
/// recompute every query change shares. The empty query dissolves the
/// ring (the unfiltered session); dead handles never match, and the
/// empty ring selects nothing.
fn refilter(session: &mut Switch, snapshot: &Snapshot) {
    if session.query.is_empty() {
        session.filtered = None;
    } else {
        let matched = switcher::matches(&snapshot.toplevels, &session.frozen, &session.query);
        session.filtered = Some(switcher::Ring::new(matched));
    }
}

/// The set a close resolves to (`group-close`, 2026-11-29): a window
/// row's press closes that one window; an app row's press closes every
/// live window of the app, its liveness-filtered children in frozen
/// MRU order (the rule [`strip_windows`] applies to the strip's runs).
/// The parent row is looked up by kind and handle, since a parent and
/// its front child share one handle and the press's flag is what says
/// which row was hit; an `app` flag that resolves no parent row falls
/// back to the one handle.
fn doomed_handles(
    tree: &switcher::Grouping,
    snapshot: &Snapshot,
    visible: &[WorkspaceId],
    listing: impl Into<Listing>,
    handle: Handle,
    app: bool,
) -> Vec<Handle> {
    if !app {
        return vec![handle];
    }
    let Some(parent) = tree
        .rows()
        .iter()
        .position(|row| row.kind == switcher::RowKind::Parent && row.handle == handle)
    else {
        return vec![handle];
    };
    strip_windows(tree, snapshot, visible, listing, parent)
        .into_iter()
        .map(|index| tree.rows()[index].handle)
        .collect()
}

/// The open card's doomed set for a press on `handle`: an app row's
/// windows, or the one window every other row closes. A card with no
/// tree (flat, or a querying session, whose rows are windows) has no
/// app rows, so the flag never reaches [`doomed_handles`] there.
fn doomed_for_open(
    open: &Option<Switch>,
    snapshot: &Snapshot,
    handle: Handle,
    app: bool,
) -> Vec<Handle> {
    let Some(session) = open.as_ref() else {
        return vec![handle];
    };
    let Some(tree) = session.tree.as_ref() else {
        return vec![handle];
    };
    doomed_handles(
        tree,
        snapshot,
        &session.domain,
        session.listing,
        handle,
        app,
    )
}

/// Advance-then-close (`close-window`): move the selection off the
/// doomed rows *before* the compositor request: `session_holds`
/// must never observe a dead selection, and the card recomposes around
/// a selection already past the closing rows. The next *live* row of
/// the card's current sequence (the querying ring, the tree's visible
/// rows, or the flat ring), wrapping, rows carrying a doomed window
/// excluded (a group's header and its front child are one window; an
/// app row's close dooms the whole group). Returns whether the session
/// holds anything left; the caller sends the close requests only for a
/// session that does, and dismisses one that does not.
fn advance_off_doomed(
    session: &mut Switch,
    snapshot: &Snapshot,
    expanded: &std::collections::HashSet<String>,
    doomed: &[Handle],
) -> bool {
    // A close that does not sit under the selection moves nothing: the
    // pointer path (the ×) closes any hovered row while the
    // keyboard's selection stays on its own. The key path always
    // passes the selection's own handle, so the rule changes nothing
    // there.
    if !session
        .selected_handle()
        .is_some_and(|handle| doomed.contains(&handle))
    {
        return true;
    }
    // The querying walk: the narrowed ring's handles.
    let sequence: Vec<Handle> = if let Some(filtered) = &session.filtered {
        filtered.handles().to_vec()
    } else if session.is_combined() {
        let tree = session
            .tree
            .as_ref()
            .expect("combined sessions carry a tree");
        strip_sequence(session, snapshot)
            .into_iter()
            .map(|index| tree.rows()[index].handle)
            .collect()
    } else if let Some(tree) = &session.tree {
        grouped_visible(session, snapshot, expanded)
            .into_iter()
            .map(|index| tree.rows()[index].handle)
            .collect()
    } else {
        session.ring.handles().to_vec()
    };
    // The doomed rows' own positions: the scan starts one past the
    // first of them and wraps, so the selection moves to the walk's
    // NEXT live row, not the list's first (repeated handles, a header
    // and its front child, sit before or on the position and never
    // resurface).
    let Some(position) = sequence.iter().position(|handle| doomed.contains(handle)) else {
        return session.selected_handle().is_some();
    };
    let len = sequence.len();
    for step in 1..=len {
        let handle = sequence[(position + step) % len];
        if !doomed.contains(&handle)
            && switcher::switchable(snapshot, handle, &session.domain, session.listing)
            && select_fresh(session, snapshot, expanded, handle)
        {
            return true;
        }
    }
    false // nothing eligible remains: the caller dismisses
}

/// Selects `handle` against freshly computed sequences: the advance
/// rule's twin of [`Switch::select_handle`], which addresses the stored
/// `visible` the last show built. The advance must not trust stale
/// geometry: it selects whatever the card would show now.
fn select_fresh(
    session: &mut Switch,
    snapshot: &Snapshot,
    expanded: &std::collections::HashSet<String>,
    handle: Handle,
) -> bool {
    if let Some(filtered) = &mut session.filtered {
        return filtered.select(handle).is_some();
    }
    if session.is_combined() {
        let tree = session
            .tree
            .as_ref()
            .expect("combined sessions carry a tree");
        let sequence = strip_sequence(session, snapshot);
        return sequence
            .iter()
            .position(|&index| tree.rows()[index].handle == handle)
            .is_some_and(|pos| {
                session.tree_sel = sequence[pos];
                true
            });
    }
    if let Some(tree) = &session.tree {
        let target = grouped_visible(session, snapshot, expanded)
            .into_iter()
            .find(|&index| tree.rows()[index].handle == handle);
        return target.is_some_and(|index| {
            session.tree_sel = index;
            true
        });
    }
    session.ring.select(handle).is_some()
}

/// What a roll was made under (list-scroll revision, 2026-11-30): the
/// selection itself, by the identity its session shape selects through.
/// A list change that shifts positions (a window closing above the
/// highlight) leaves it untouched, which is what lets a changed world
/// keep the roll; any input that moves the selection changes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Anchor {
    /// The selected window of a flat, same-app or querying session.
    Handle(Handle),
    /// The selected row of a grouped session: a parent and its front
    /// child share a handle, so only the tree row is exact.
    TreeRow(usize),
}

/// A roll's window (list-scroll revision, 2026-11-30): the start the
/// scroll named, as the last rebuild clamped it, and the selection it
/// was made under. The card keeps the window while that selection still
/// stands; the next rebuild without one runs the sticky rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Scrolled {
    start: usize,
    anchor: Anchor,
}

/// The selection a roll belongs to, `None` with nothing selected. A
/// standing query selects through its own ring on every session shape.
fn selection_anchor(session: &Switch) -> Option<Anchor> {
    if let Some(filtered) = &session.filtered {
        return filtered.selected().map(Anchor::Handle);
    }
    if session.tree.is_some() {
        return Some(Anchor::TreeRow(session.tree_sel));
    }
    session.ring.selected().map(Anchor::Handle)
}

/// The window a rebuild keeps (list-scroll revision, 2026-11-30): the
/// start a scroll just named (`roll`), else the carried roll's while the
/// selection it was made under still stands, else `None` (the sticky
/// rule). A roll with no selection to belong to is dropped: a card whose
/// selection left has nothing to roll.
fn kept_roll(
    carried: Option<Scrolled>,
    anchor: Option<Anchor>,
    roll: Option<usize>,
) -> Option<usize> {
    anchor?;
    roll.or_else(|| {
        carried
            .filter(|scrolled| Some(scrolled.anchor) == anchor)
            .map(|scrolled| scrolled.start)
    })
}

/// The scroll inputs of one run of a pointer batch, folded into the one
/// window they name (list-scroll revision, 2026-11-30). A touchpad flick
/// arrives as many clicks per frame and a drag as many motion events;
/// rebuilt once per input, the card would fall a step behind on each.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingRoll {
    /// The window the run names so far.
    target: Option<usize>,
    /// The window the card shows when the run is applied, where a
    /// relative roll counts from while nothing has named a window yet.
    live: Option<usize>,
}

impl PendingRoll {
    /// A fold over a card showing the window at `live` (`None` with no
    /// window drawn yet).
    fn over(live: Option<usize>) -> Self {
        Self { target: None, live }
    }

    /// Folds one scroll input into the target window. `true` when it was
    /// one; anything else folds nothing, and the drain never passes it
    /// here ([`cut_batch`] hands scroll inputs over on their own).
    fn feed(&mut self, input: &PointerInput) -> bool {
        match *input {
            PointerInput::Scroll { start } => self.target = Some(start),
            PointerInput::Roll { rows } => {
                self.target = self
                    .target
                    .or(self.live)
                    .map(|start| start.saturating_add_signed(rows));
            }
            _ => return false,
        }
        true
    }
}

/// One run of a pointer batch between two flush points (list-scroll
/// revision, 2026-11-30): the scroll inputs that fold into one window,
/// then what runs once that fold is applied, a non-scroll input or the
/// batch's end.
#[derive(Debug, PartialEq, Eq)]
struct Cut {
    scroll: Vec<PointerInput>,
    then: Option<PointerInput>,
}

/// Cuts a pointer batch where the drain must apply a fold (list-scroll
/// revision, 2026-11-30). Scroll inputs fold. Every other input runs only
/// once the fold ahead of it is applied, so it ends a cut; and a run of
/// scroll inputs that ends the batch is a cut of its own, so what it
/// folded is applied rather than dropped with the batch. That last rule
/// is the one the first build lacked: every wheel click and every drag
/// motion ends its batch, so none of them ever rolled the card.
fn cut_batch(inputs: &[PointerInput]) -> Vec<Cut> {
    let mut cuts = Vec::new();
    let mut scroll = Vec::new();
    for &input in inputs {
        if input.is_scroll() {
            scroll.push(input);
        } else {
            cuts.push(Cut {
                scroll: std::mem::take(&mut scroll),
                then: Some(input),
            });
        }
    }
    if !scroll.is_empty() {
        cuts.push(Cut { scroll, then: None });
    }
    cuts
}

/// The window the open card shows, `None` with no card up.
fn shown_window(open: &Option<Switch>) -> Option<usize> {
    open.as_ref()
        .and_then(|current| current.viewport)
        .map(|viewport| viewport.start)
}

/// Rolls the card to `named`, the window a run of scroll inputs folded
/// into (list-scroll revision, 2026-11-30): one rebuild for the whole
/// run, and none when it is the window already shown.
fn roll_to(
    session: &mut wayland::Session,
    gesture: &mut Gesture,
    open: &mut Option<Switch>,
    snapshot: &Snapshot,
    expanded: &std::collections::HashSet<String>,
    icons: &mut crate::icons::Cache,
    named: Option<usize>,
) {
    if let Some(start) = named
        && let Some(current) = open.as_ref()
        && !current.shows_window(start)
    {
        show_scrolled(session, gesture, open, snapshot, expanded, icons, start);
    }
}

/// The session-side half of a close (`close-window`), pure over the
/// open session: forget the pointer's hovered row (the card
/// recomposes; the × returns on the next motion), move the selection
/// off the doomed rows when it rests there, and report whether
/// anything eligible remains: the caller dismisses a card that does
/// not.
fn prepare_close(
    session: &mut Switch,
    snapshot: &Snapshot,
    expanded: &std::collections::HashSet<String>,
    doomed: &[Handle],
) -> bool {
    session.hovered = None;
    advance_off_doomed(session, snapshot, expanded, doomed)
}

/// Closes a set of windows of the open card (`close-window`'s shared
/// path: the Alt+minus key, the pointer's ×, and an app row's × with
/// every window of the app): prepare the session (advance off the
/// doomed selection, forget the hover), send one polite `close`
/// request per window, repaint what survives. The session survives for
/// repeated closes; a card with nothing left dismisses. A request the
/// compositor refuses costs only that window: the card keeps its row
/// and the walk continues.
fn close_set(
    session: &mut wayland::Session,
    gesture: &mut Gesture,
    open: &mut Option<Switch>,
    snapshot: &Snapshot,
    expanded: &std::collections::HashSet<String>,
    icons: &mut crate::icons::Cache,
    doomed: &[Handle],
) -> Result<(), RunError> {
    let holds = open
        .as_mut()
        .is_some_and(|current| prepare_close(current, snapshot, expanded, doomed));
    if !holds {
        session.overlay_hide("nothing left to close");
        gesture.close();
        *open = None;
    }
    // One request per doomed window, in the order the set was derived:
    // a failed request returns at once, the ones already sent standing.
    for &handle in doomed {
        session.close(handle).map_err(RunError::Session)?;
    }
    if holds {
        show_selection(session, gesture, open, snapshot, expanded, icons);
    }
    Ok(())
}

/// Closes one window of the open card: the one-handle form of
/// [`close_set`], shared by the Alt+minus key and a window row's ×.
fn close_window(
    session: &mut wayland::Session,
    gesture: &mut Gesture,
    open: &mut Option<Switch>,
    snapshot: &Snapshot,
    expanded: &std::collections::HashSet<String>,
    icons: &mut crate::icons::Cache,
    doomed: Handle,
) -> Result<(), RunError> {
    close_set(session, gesture, open, snapshot, expanded, icons, &[doomed])
}

/// Closes the selected row's window (`close-window`'s key path):
/// resolve the selection's handle and hand it to the shared
/// close.
fn close_selected(
    session: &mut wayland::Session,
    gesture: &mut Gesture,
    open: &mut Option<Switch>,
    snapshot: &Snapshot,
    expanded: &std::collections::HashSet<String>,
    icons: &mut crate::icons::Cache,
) -> Result<(), RunError> {
    let Some(doomed) = open.as_ref().and_then(Switch::selected_handle) else {
        return Ok(());
    };
    close_window(session, gesture, open, snapshot, expanded, icons, doomed)
}

/// The row a hover observation reveals the × on (`close-window`): the
/// pointer's pair (row, handle), confirmed against the rows the model
/// just built: a stale index (the card recomposed under a resting
/// pointer) never offers a wrong window's close.
fn hovered_row(
    model: &crate::ui::OverlayModel,
    observed: Option<(usize, Handle)>,
) -> Option<usize> {
    observed
        .filter(|&(row, handle)| {
            model
                .rows
                .get(row)
                .is_some_and(|row| row.handle == Some(handle))
        })
        .map(|(row, _)| row)
}

/// The type-to-filter query cap: input past it is ignored, so the
/// session's state stays bounded whatever holds the key down. The strip
/// shows the query's tail (TF3).
const QUERY_MAX: usize = 64;

/// One step request into [`step_and_show`]: the direction, whether a
/// *new* session should narrow to the current application, and the
/// scope a *new* session must open under regardless of the workspace
/// rules: `Some(Scope::All)` from the all-windows invoke, `None` from
/// every path that resolves the scope from settings (all-windows
/// A1.3, 2026-11-14). An already-open session replays its frozen scope
/// either way; the override is an open-time input only.
struct Step {
    direction: Direction,
    same_app: bool,
    scope_override: Option<Scope>,
}

/// The cycle invokes' [`Step`] (all-windows A1.3, 2026-11-14): the
/// direction rides the command, `CycleApp` alone narrows a fresh session
/// to the current application, and `CycleAll` alone forces a fresh
/// session's scope past the workspace rules: every other invoke leaves
/// the scope to `resolve_scope`. `QuickToggle` owns no step; its arm
/// never builds one.
fn invoke_step(command: ipc::Invoke) -> Option<Step> {
    match command {
        ipc::Invoke::Cycle(direction) => Some(Step {
            direction,
            same_app: false,
            scope_override: None,
        }),
        ipc::Invoke::CycleApp(direction) => Some(Step {
            direction,
            same_app: true,
            scope_override: None,
        }),
        ipc::Invoke::CycleAll(direction) => Some(Step {
            direction,
            same_app: false,
            scope_override: Some(Scope::All),
        }),
        ipc::Invoke::QuickToggle => None,
    }
}

/// Live settings state: the parsed rules plus the source that watches
/// them. Refreshed only at session open: one bounded read per
/// invocation, so nothing on the gesture path blocks on file reads.
struct LiveSettings {
    source: SettingsSource,
    settings: settings::Settings,
}

impl LiveSettings {
    /// Startup load: read once (missing file means defaults, silently;
    /// anything else diagnostic-worthy degrades to defaults too), then
    /// seed the change baseline so the first gesture does not re-read
    /// for nothing.
    fn load() -> Self {
        let mut source = SettingsSource::new();
        let settings = match source.read() {
            Ok(settings) => settings,
            Err(ReadError::Missing) => settings::Settings::default(),
            Err(error) => {
                eprintln!("airlock daemon: {error}");
                settings::Settings::default()
            }
        };
        let _ = source.check();
        Self { source, settings }
    }

    /// One-read reload check: adopt a changed file, fall back to defaults
    /// when it is gone, and keep last-good settings on a malformed read:
    /// settings can never break switching. An adoption says so once per
    /// edit with the two shape-determining keys, so a config that seems
    /// ignored can be traced in the journal: no line, no change seen.
    fn refresh(&mut self) {
        match self.source.check() {
            Reload::Unchanged => {}
            Reload::NotPresent => self.settings = settings::Settings::default(),
            Reload::Changed => match self.source.read() {
                Ok(fresh) => {
                    eprintln!(
                        "airlock daemon: config change adopted: layout={:?} grouping={}",
                        fresh.layout, fresh.grouping
                    );
                    self.settings = fresh;
                }
                Err(ReadError::Missing) => self.settings = settings::Settings::default(),
                Err(error) => {
                    eprintln!("airlock daemon: keeping last-good settings: {error}");
                }
            },
        }
    }
}

/// Listing for a session starting on this snapshot (minimized-listing,
/// 2026-11-15): the invoking monitor's active workspace's scope (name
/// and per-monitor position looked up in `settings`) beside the minimized
/// flag from the same settings read, so one call resolves what the
/// session freezes. Anything unresolvable (no visible workspace, an
/// unknown monitor, or a workspace missing from the list) keeps the v1
/// default scope.
fn resolve_scope(
    snapshot: &Snapshot,
    settings: &settings::Settings,
    display: Option<OutputId>,
) -> Listing {
    Listing {
        scope: snapshot
            .primary_on(display)
            .and_then(|active| settings::active_workspace(&snapshot.workspaces, active))
            .map_or(Scope::CurrentWorkspace, |active| {
                settings::scope_for(active, settings)
            }),
        minimized: settings.show_minimized,
        // The monitor the list narrows to is [`window_domain`]'s call:
        // scope and domain resolve from the same inputs, and the domain
        // writes the field.
        display: None,
    }
}

/// One gesture's window domain, resolved once at open (display-scope,
/// 2026-11-29): the visible workspaces the session lists from, the
/// monitor its listing freezes, and the words the open line appends.
/// All three come from the same inputs, so the line and the list cannot
/// disagree.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WindowDomain {
    /// The visible workspaces the ring, the tree and the card list from.
    workspaces: Vec<WorkspaceId>,
    /// The monitor the listing freezes (`Listing::display`): `Some`
    /// exactly when the list narrowed, so the sticky arm follows the
    /// same decision.
    display: Option<OutputId>,
    /// Which displays the list covers, as the open line names it.
    scope: WindowScope,
}

/// The gesture's window domain: narrowed to the invoking monitor exactly
/// when all three hold (display-scope, 2026-11-29): the desktop runs
/// "Displays have separate workspaces" (`OutputBound`), the listing's
/// scope is `CurrentWorkspace`, and the gesture knows its monitor.
///
/// Everything else keeps today's set: the spanning mode at any scope,
/// `Scope::All` (the `isolated = false` rules and the all-windows key),
/// and an open that names no monitor. `all displays` covers those, and
/// quick toggle never reaches here: it opens no card and names no
/// monitor.
fn window_domain(
    snapshot: &Snapshot,
    mode: WorkspaceMode,
    display: Option<OutputId>,
    listing: Listing,
) -> WindowDomain {
    let narrows = mode == WorkspaceMode::OutputBound
        && listing.scope == Scope::CurrentWorkspace
        && display.is_some();
    if !narrows {
        return WindowDomain {
            workspaces: snapshot.visible.clone(),
            display: None,
            scope: WindowScope::EveryDisplay,
        };
    }
    WindowDomain {
        workspaces: snapshot.visible_on(display),
        display,
        scope: WindowScope::ThisDisplay,
    }
}

/// The label's mark for numbered workspaces (workspace-label W7,
/// 2026-11-09): the `#` glyph: the one glyph vocabulary both text
/// faces already paint. The emoji it replaced demanded a color-emoji
/// face the desktop may not carry and read as tofu where it stood.
const WORKSPACE_MARK: &str = "# ";

/// The session's workspace label, derived once at open from the same
/// lookup the scope resolves by (workspace-label W4, 2026-11-09): the
/// compositor name of the workspace shown on the invoking monitor:
/// verbatim when it is real words, the synthesized "# Workspace N" when
/// the name is itself just digits (COSMIC's numeric default) or the
/// workspace is unnamed (N the 1-based position within the monitor's own
/// workspace list, which `index` rules count; display-workspace,
/// 2026-11-29). Empty whenever the setting is off or the workspace is
/// unresolvable: no label, the unchanged card.
fn workspace_label(
    snapshot: &Snapshot,
    settings: &settings::Settings,
    display: Option<OutputId>,
) -> String {
    if !settings.show_workspace {
        return String::new();
    }
    let Some(active) = snapshot
        .primary_on(display)
        .and_then(|active| settings::active_workspace(&snapshot.workspaces, active))
    else {
        return String::new();
    };
    match active.name.map(|name| (name, name.trim())) {
        // Just digits: the synthesized form carries them.
        Some((_, digits))
            if !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            format!("{WORKSPACE_MARK}Workspace {digits}")
        }
        // Real words are the user's own: verbatim.
        Some((name, _)) => name.to_owned(),
        None => format!("{WORKSPACE_MARK}Workspace {}", active.position),
    }
}

/// Whether the overlay should close itself right now.
///
/// The idle deadline backs up lost input (a grab that stopped delivering
/// events); while Alt is held it is suspended, since a user quietly holding
/// the modifier produces no events. The hard deadline always applies so a
/// lost Alt-release can never stick a grabbed overlay.
fn should_close(idle_expired: bool, hard_expired: bool, alt_held: bool) -> bool {
    hard_expired || (idle_expired && !alt_held)
}

/// How long the serve loop should sleep, given time since last activity.
pub fn poll_interval(since_activity: Duration) -> Duration {
    if since_activity < ACTIVITY_WINDOW {
        FAST_POLL
    } else {
        IDLE_POLL
    }
}

/// Why the daemon stopped.
#[derive(Debug)]
pub enum RunError {
    /// The compositor connection failed or died.
    Session(wayland::SessionError),
    /// The IPC environment is unusable.
    Ipc(IpcError),
    /// The IPC socket itself failed.
    Io(io::Error),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunError::Session(err) => write!(f, "{err}"),
            RunError::Ipc(err) => write!(f, "{err}"),
            RunError::Io(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for RunError {}

/// Runs the daemon in the foreground: settle the compositor state, own the
/// socket, then alternate between the compositor and IPC polls forever.
///
/// The socket is bound only after settling, so a successful connect from a
/// stub always implies a daemon with a complete snapshot behind it.
///
/// # Errors
///
/// Any error is fatal and exits loudly: a missing protocol at startup, a
/// dead compositor mid-run, or an unusable IPC path.
pub fn run() -> Result<(), RunError> {
    let mut session = wayland::Session::connect().map_err(RunError::Session)?;
    session
        .wait_until_settled(wayland::SETTLE_TIMEOUT)
        .map_err(RunError::Session)?;
    // The card's text backend (`typography`): the one font scan paid
    // here at daemon start: OQ 1 puts its tens-of-ms cost at login,
    // never on the first gesture. Fonts installed after startup stay
    // unseen until the daemon restarts (documented limitation).
    session.set_text_system(crate::text::TextSystem::scan_system());

    let path = ipc::socket_path().map_err(RunError::Ipc)?;
    let listener = match ipc::bind_exclusive(&path).map_err(RunError::Io)? {
        ipc::BindOutcome::Bound(listener) => listener,
        ipc::BindOutcome::AlreadyRunning => {
            eprintln!("airlock daemon: another daemon is already running");
            return Ok(());
        }
    };
    listener.set_nonblocking(true).map_err(RunError::Io)?;

    let mut mru = Mru::default();
    let mut snapshot = fresh_snapshot(&mut session, &mut mru);
    let mut settings = LiveSettings::load();
    // Desktop-entry enumeration once per daemon (tens of ms, off the
    // press path); rasterization happens per first-seen app.
    let mut icons = crate::icons::Cache::new();
    let mut pending: Vec<UnixStream> = Vec::new();
    let mut last_activity = Instant::now();

    // One gesture session at a time: the machine decides what each input
    // means, the session is the selection over the eligible list.
    let mut gesture = Gesture::default();
    let mut open: Option<Switch> = None;
    // Which grouped apps stand expanded: daemon memory, deliberately
    // not config: groups collapse by default at login, and every
    // expand/collapse a gesture makes persists into the next one.
    let mut expanded: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Hover-selection policy for the overlay's pointer inputs, reset
    // whenever no session is open (see the pointer drain).
    let mut hover = PointerHover::default();

    loop {
        let mut activity = session.poll().map_err(RunError::Session)?;
        // Refresh first so input processing in this iteration sees the
        // state the poll just delivered.
        let world_changed = session.is_dirty();
        if world_changed {
            snapshot = fresh_snapshot(&mut session, &mut mru);
            activity = true;
        }

        // Live-state hardening: an open session is voided the moment its
        // premise breaks: the workspace switched under it, or the
        // selection closed, moved, was minimized, or lost its sticky flag.
        // Dismiss, not re-filter: swapping the list under a held Alt would
        // change what the user is about to commit to.
        if let Some(current) = &open
            && !session_holds(current, &snapshot)
        {
            session.overlay_hide("session stale");
            gesture.close();
            open = None;
        }

        // A changed world recomposes the open card (`close-window`):
        // the poll that confirms a close drops the doomed row off the
        // card the moment the compositor reports it. Without this the
        // row ghosts until the next input repaints: the pointer's ×
        // path hides behind the motion that follows a click, but
        // Alt+minus sends no event after the request.
        if world_changed && open.is_some() {
            show_selection(
                &mut session,
                &mut gesture,
                &mut open,
                &snapshot,
                &expanded,
                &mut icons,
            );
        }

        // Keyboard input on the grabbed overlay, queued during dispatch.
        // Drained before IPC so a release committing the previous session
        // lands before any new press opens the next one.
        for input in session.take_gesture_inputs() {
            activity = true;
            session.overlay_touch();
            match gesture.feed(input) {
                GestureOutput::Step(direction) => {
                    // Keyboard steps only arrive while a session is open,
                    // so which ring a new session would open is moot here.
                    // Tab, ↓/↑ share this arm: rev 5's one linear walk.
                    step_and_show(
                        &mut session,
                        &mut gesture,
                        &mut open,
                        &snapshot,
                        Step {
                            direction,
                            same_app: false,
                            scope_override: None,
                        },
                        &mut settings,
                        &mut icons,
                        &mut expanded,
                    );
                }
                GestureOutput::EnterChild => {
                    // → expands the selected parent (persistently) and
                    // enters its children; on a leaf the W3C end-node
                    // rule makes it a no-op. ↓ in the combined card
                    // opens that app's run on its front window.
                    let entered = if open.as_ref().is_some_and(|session| session.is_combined()) {
                        open.as_mut()
                            .is_some_and(|session| enter_band(session, &snapshot))
                    } else {
                        open.as_mut().is_some_and(|session| {
                            enter_group(session, &snapshot, &mut expanded, Direction::Next)
                        })
                    };
                    if entered {
                        show_selection(
                            &mut session,
                            &mut gesture,
                            &mut open,
                            &snapshot,
                            &expanded,
                            &mut icons,
                        );
                    }
                }
                GestureOutput::ExitParent => {
                    // ← exits a child to its parent row; an expanded
                    // parent collapses; a collapsed top-level row is the
                    // W3C root no-op. ↑ in the combined card returns to
                    // parent row: the run closes by derivation.
                    let exited = if open.as_ref().is_some_and(|session| session.is_combined()) {
                        open.as_mut().is_some_and(exit_band)
                    } else {
                        open.as_mut()
                            .is_some_and(|session| exit_group(session, &mut expanded))
                    };
                    if exited {
                        show_selection(
                            &mut session,
                            &mut gesture,
                            &mut open,
                            &snapshot,
                            &expanded,
                            &mut icons,
                        );
                    }
                }
                GestureOutput::StepApp(direction) => {
                    // Tab in the combined card steps the app list from
                    // app tiles; inside an open run it joins the linear
                    // walk, keeping the run open while it walks.
                    if let Some(current) = open.as_mut()
                        && current.is_combined()
                    {
                        step_apps(current, &snapshot, direction);
                        show_selection(
                            &mut session,
                            &mut gesture,
                            &mut open,
                            &snapshot,
                            &expanded,
                            &mut icons,
                        );
                    }
                }
                GestureOutput::ToggleOrCycle(direction) => {
                    // The key above Tab: toggle the focused app's group
                    // from its entry, cycle its windows from inside,
                    // or the type-into fallthrough while a query stands
                    // (the key fn owns that decision).
                    if toggle_or_cycle(&mut open, &snapshot, &mut expanded, direction) {
                        show_selection(
                            &mut session,
                            &mut gesture,
                            &mut open,
                            &snapshot,
                            &expanded,
                            &mut icons,
                        );
                    }
                }
                GestureOutput::Type(ch) => {
                    // One character into the query: narrow the frozen
                    // set, reselect the first match, repaint. No open
                    // session, no query (structurally unreachable:
                    // keys only arrive while showing).
                    if type_into(&mut open, &snapshot, ch) {
                        show_selection(
                            &mut session,
                            &mut gesture,
                            &mut open,
                            &snapshot,
                            &expanded,
                            &mut icons,
                        );
                    }
                }
                GestureOutput::Erase => {
                    // Backspace edits the query; never dismisses.
                    if erase_query(&mut open, &snapshot, &expanded) {
                        show_selection(
                            &mut session,
                            &mut gesture,
                            &mut open,
                            &snapshot,
                            &expanded,
                            &mut icons,
                        );
                    }
                }
                GestureOutput::Escape => {
                    // A standing query clears first: the session, the
                    // gesture, and the card all keep going; only the
                    // empty query dismisses.
                    if clear_query(&mut open, &snapshot, &expanded) {
                        show_selection(
                            &mut session,
                            &mut gesture,
                            &mut open,
                            &snapshot,
                            &expanded,
                            &mut icons,
                        );
                    } else {
                        gesture.close();
                        session.overlay_hide("dismissed");
                        open = None;
                    }
                }
                GestureOutput::CloseSelected => {
                    // Alt+minus: the selection's window closes; the
                    // advance-then-close ordering keeps the session's
                    // premise alive and the session itself open for
                    // repeated closes.
                    close_selected(
                        &mut session,
                        &mut gesture,
                        &mut open,
                        &snapshot,
                        &expanded,
                        &mut icons,
                    )?;
                }
                GestureOutput::Commit => {
                    // The ring was built when the session opened; the
                    // window may have moved or closed since. Only a
                    // still-eligible selection is activated: anything else
                    // commits as a no-op rather than crossing workspaces.
                    commit_session(&mut session, &mut open, &snapshot)?;
                }
                GestureOutput::Dismiss => {
                    session.overlay_hide("dismissed");
                    open = None;
                }
                GestureOutput::Activate { handle } => {
                    // Ctrl+1..9 and clicks: select and commit
                    // in one motion, the same flow each shares:
                    // addressing the handle the boundary captured at the
                    // key press or click. A `None` handle (a continuation
                    // or out-of-range row) no-ops with the session and
                    // gesture untouched.
                    if let Some(handle) = handle {
                        activate_row(&mut session, &mut gesture, &mut open, &snapshot, handle)?;
                    }
                }
                GestureOutput::Nothing => {}
            }
        }

        // Pointer input on the overlay, queued during dispatch beside the
        // keyboard's. A click selects the clicked row and commits in one
        // motion; a hover crossing moves the selection; the wheel steps
        // it.
        //
        // Every overlay end (commit, dismiss, timeout, stale) funnels
        // through `open = None`, so one reset guard at the drain's top
        // covers all of them: each session's first pointer contact seeds
        // the hover baseline instead of selecting.
        if open.is_none() {
            hover.reset();
        }
        // The batch's scroll inputs fold into one window per run
        // (list-scroll revision, 2026-11-30): the fold is made when its
        // run is applied, so it counts from the window the card shows
        // then, including a run a hover or a click left behind.
        for cut in cut_batch(&session.take_pointer_inputs()) {
            for _ in &cut.scroll {
                activity = true;
                session.overlay_touch();
            }
            if !cut.scroll.is_empty() {
                let mut fold = PendingRoll::over(shown_window(&open));
                for input in &cut.scroll {
                    fold.feed(input);
                }
                roll_to(
                    &mut session,
                    &mut gesture,
                    &mut open,
                    &snapshot,
                    &expanded,
                    &mut icons,
                    fold.target,
                );
            }
            let Some(input) = cut.then else {
                continue;
            };
            activity = true;
            session.overlay_touch();
            match input {
                // The bar's drag (list-scroll revision, 2026-11-30):
                // the boundary carries the grab offset, the drag's motion
                // is a scroll input that folds ahead of this, and the
                // press and release themselves change nothing.
                PointerInput::DragStart | PointerInput::DragEnd => {}
                // Never reached: scroll inputs fold, and a cut never
                // places one after a fold.
                PointerInput::Scroll { .. } | PointerInput::Roll { .. } => {}
                PointerInput::Click { handle } => {
                    activate_row(&mut session, &mut gesture, &mut open, &snapshot, handle)?;
                }
                PointerInput::Close { handle, app } => {
                    // The × (`close-window`, `group-close`): the
                    // press-time capture closes the pressed row's
                    // windows through the shared close path: the one
                    // window for a window row, every window of the app
                    // for an app row. The selection and query stay
                    // wherever the gesture left them unless a doomed
                    // window sits under the selection.
                    let doomed = doomed_for_open(&open, &snapshot, handle, app);
                    close_set(
                        &mut session,
                        &mut gesture,
                        &mut open,
                        &snapshot,
                        &expanded,
                        &mut icons,
                        &doomed,
                    )?;
                }
                PointerInput::Disclose { row } => {
                    disclose_row(
                        &mut session,
                        &mut gesture,
                        &mut open,
                        &snapshot,
                        &mut expanded,
                        &mut icons,
                        row,
                    );
                }
                PointerInput::Hover { row, handle } => {
                    // Presence tracking (`close-window`): the pointer's
                    // pair rides the session beside the crossing policy:
                    // the × reveals wherever the pointer rests, even
                    // on the seeding contact the policy ignores, and
                    // hides the moment it leaves the row.
                    let hovered = row.zip(handle);
                    let revealed = open.as_ref().is_some_and(|open| open.hovered != hovered);
                    if let Some(open) = open.as_mut() {
                        open.hovered = hovered;
                    }
                    // A crossing selects by the event-time target (the
                    // row and handle captured against the model the user
                    // saw), and only a row the session still shows moves
                    // the selection (a window opened mid-gesture is not
                    // hoverable into the session). A continuation-row
                    // crossing (handle `None`) still counts as a row
                    // observation for the crossing policy and selects
                    // nothing; rows the session refuses leave the
                    // overlay untouched. Grouped sessions resolve the
                    // row through their stored visible sequence: the
                    // row index is exact where a handle alone is
                    // ambiguous (a group's front window is both its
                    // parent row and its first child).
                    if hover.observe(row).is_some()
                        && let Some(content_row) = row
                        && handle.is_some()
                        && open
                            .as_mut()
                            .is_some_and(|open| open.select_pointer_row(content_row, handle))
                    {
                        show_selection(
                            &mut session,
                            &mut gesture,
                            &mut open,
                            &snapshot,
                            &expanded,
                            &mut icons,
                        );
                    } else if revealed {
                        // The pointer moved rows without a selecting
                        // crossing (seeding contact, a gap, a header):
                        // the × moved, and the card says so.
                        show_selection(
                            &mut session,
                            &mut gesture,
                            &mut open,
                            &snapshot,
                            &expanded,
                            &mut icons,
                        );
                    }
                }
                PointerInput::Wheel(direction) => {
                    // One notch = one step of the open session's ring,
                    // exactly the keyboard arrow arm (a ±240 event
                    // arrives as two inputs, one per notch, from the
                    // wayland handler). Structurally wheel only arrives
                    // while the overlay is mapped; the guard keeps that
                    // honest if delivery ever changes.
                    if open.is_some() {
                        step_and_show(
                            &mut session,
                            &mut gesture,
                            &mut open,
                            &snapshot,
                            Step {
                                direction,
                                same_app: false,
                                scope_override: None,
                            },
                            &mut settings,
                            &mut icons,
                            &mut expanded,
                        );
                    }
                }
            }
        }

        if let Some((idle, hard)) = session.overlay_deadlines()
            && should_close(idle, hard, gesture.alt_held())
        {
            let reason = if hard { "hard timeout" } else { "timeout" };
            session.overlay_hide(reason);
            gesture.close();
            open = None;
        }

        // Accept whatever is queued; read one byte off each connection.
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    let _ = stream.set_nonblocking(true);
                    pending.push(stream);
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) => return Err(RunError::Io(err)),
            }
        }
        let mut unfinished = Vec::with_capacity(pending.len());
        for mut stream in pending.drain(..) {
            let mut byte = [0u8; 1];
            match stream.read(&mut byte) {
                // Stub closed without sending; drop the connection.
                Ok(0) => {}
                Ok(_) => {
                    activity = true;
                    if let Some(command) = ipc::parse_command(byte[0]) {
                        match command {
                            // A stub press is an Invoke: open (or continue)
                            // the gesture session and step the selection.
                            // Alt+Tab opens the full ring; Alt+grave
                            // (CycleApp) opens it narrowed to the current
                            // application, and once a session is open, any
                            // invoke steps its frozen ring. Activation waits
                            // for the Alt release, or Escape, focus loss,
                            // or the timeouts to end the session instead.
                            // CycleAll rides the same arm but forces the
                            // scope at open: Scope::All unconditionally,
                            // the workspace rules cannot veto it
                            // (all-windows spec, 2026-11-14).
                            ipc::Invoke::Cycle(_)
                            | ipc::Invoke::CycleApp(_)
                            | ipc::Invoke::CycleAll(_) => {
                                let step = invoke_step(command).expect("the cycle arms own a step");
                                if let GestureOutput::Step(_direction) =
                                    gesture.feed(GestureInput::Invoke(step.direction))
                                {
                                    step_and_show(
                                        &mut session,
                                        &mut gesture,
                                        &mut open,
                                        &snapshot,
                                        step,
                                        &mut settings,
                                        &mut icons,
                                        &mut expanded,
                                    );
                                }
                            }
                            ipc::Invoke::QuickToggle => {
                                // No session, no overlay: refresh settings
                                // like a session open would, then activate
                                // the MRU-second window, or nothing, when
                                // there is nothing to toggle to.
                                settings.refresh();
                                // Fresh per press, as scope is: a reload
                                // between presses changes the next toggle.
                                let listing = resolve_scope(&snapshot, &settings.settings, None);
                                if let Some(handle) = quick_toggle_target(&snapshot, listing) {
                                    session.activate(handle).map_err(RunError::Session)?;
                                }
                            }
                        }
                        // One ack byte cannot realistically hit a full
                        // send buffer; a dropped ack makes the stub retry.
                        let _ = stream.write_all(&[ipc::ACK]);
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => unfinished.push(stream),
                // Broken connection; drop it.
                Err(_) => {}
            }
        }
        pending = unfinished;

        if activity {
            last_activity = Instant::now();
        }
        std::thread::sleep(poll_interval(last_activity.elapsed()));
    }
}

/// Commits the open session: activate its selection, but only a target
/// still switchable in `snapshot`, so a window that moved or closed since
/// the ring was built commits as a no-op rather than crossing workspaces,
/// then unmap the overlay and end the session. The keyboard Commit arm
/// and the pointer click path share it.
fn commit_session(
    session: &mut wayland::Session,
    open: &mut Option<Switch>,
    snapshot: &Snapshot,
) -> Result<(), RunError> {
    if let Some(handle) = open.as_ref().and_then(|open| commit_target(open, snapshot)) {
        session.activate(handle).map_err(RunError::Session)?;
    }
    session.overlay_hide("commit");
    *open = None;
    Ok(())
}

/// Selects `handle`'s row and commits the session in one motion: the
/// flow a pointer click and the Ctrl+N / Alt+N chords share. The handle
/// was captured at event receipt against the model the user saw; the
/// frozen session must still hold it: a window opened mid-gesture is
/// not addressable into the session. Anything else leaves the session
/// and overlay exactly as they are. On success the gesture session is
/// closed explicitly: a click never reached the gesture machine, and a
/// chord deliberately left it open (an unaddressable row must not spend
/// it): either way a later Alt-release cannot re-commit and a Tab
/// cannot reopen the spent session.
fn activate_row(
    session: &mut wayland::Session,
    gesture: &mut Gesture,
    open: &mut Option<Switch>,
    snapshot: &Snapshot,
    handle: Handle,
) -> Result<(), RunError> {
    if open
        .as_mut()
        .is_some_and(|open| open.select_handle(handle).is_some())
    {
        commit_session(session, open, snapshot)?;
        gesture.close();
    }
    Ok(())
}

/// Applies one `Step`: advance the session ring and refresh the overlay.
///
/// `same_app` decides which ring a *new* session opens (see
/// [`session_step`]); `scope_override` (when set) decides its scope
/// outright, workspace rules aside. An already-open session is stepped
/// as-is whatever key stepped it.
///
/// The overlay lists what the session lists: a same-app session's frozen
/// anchor re-filters the fresh snapshot, a plain session lists every
/// eligible window. A session with nothing to show (empty workspace, or a
/// selection that is no longer eligible) is closed on the spot so the next
/// press starts fresh.
///
/// Session open is the only moment settings matter: the config is
/// stat-checked and re-resolved exactly when a session starts, and an
/// already-open session keeps the scope and palette it was built with: a
/// mid-gesture edit must not swap the list or the card under the user's
/// held Alt.
///
/// Icons are prepared in [`show_selection`], at the session's render
/// scale: every app already seen by the daemon is a cache hit, and a
/// first-seen app rasterizes once (~1 ms, benchmarked in `src/icons.rs`);
/// icon I/O never lands on the warm-press path twice for the same app.
// Nine parameters: the serve loop's own plumbing (settings, icons,
// expansion memory) beside the step: see session_step's note.
#[expect(clippy::too_many_arguments)]
fn step_and_show(
    session: &mut wayland::Session,
    gesture: &mut Gesture,
    open: &mut Option<Switch>,
    snapshot: &Snapshot,
    step: Step,
    settings: &mut LiveSettings,
    icons: &mut crate::icons::Cache,
    expanded: &mut std::collections::HashSet<String>,
) {
    // The card's width floor: an open session replays its frozen value
    // (rewritten below with the same one), a fresh open resolves it
    // beside the tiles from the monitor the card opened on. The render
    // scale and the monitor itself freeze by the same rule: the
    // compositor names the monitor once, at open, and the card cannot
    // move afterwards. The workspace label freezes the same way:
    // replayed frozen, derived fresh only at open. So do the hint
    // numbers (hint-toggle, 2026-11-29): read from the settings by the
    // open that starts a session, replayed as the same value after.
    let mut width_floor = open.as_ref().and_then(|session| session.width_floor);
    // The width ceiling replays and freezes by the floor's rule
    // (max-width, 2026-11-29).
    let mut width_ceil = open.as_ref().and_then(|session| session.width_ceil);
    let mut hint_numbers = open
        .as_ref()
        .is_none_or(|session| session.show_hint_numbers);
    // The bar's flag replays and freezes by the same rule (list-scroll,
    // 2026-11-29).
    let mut scrollbar = open.as_ref().is_none_or(|session| session.scrollbar);
    // The glass setting replays and freezes by the same rule
    // (cosmic-glass, 2026-11-29).
    let mut glass = open
        .as_ref()
        .map_or(crate::ui::GlassSetting::Auto, |session| session.glass);
    // The glass decision replays and freezes by the same rule
    // (cosmic-glass, 2026-11-29).
    let mut frosted = open.as_ref().is_none_or(|session| session.frosted);
    let mut scale = open
        .as_ref()
        .map_or(wayland::RENDER_SCALE_FLOOR, |session| session.scale);
    let mut label = match open {
        Some(open) => open.workspace_label.clone(),
        None => String::new(),
    };
    // The monitor the card opened on, replayed from the open session.
    let mut display = open.as_ref().and_then(|session| session.display);
    // The workspace the rules, the label and the session resolve against:
    // replayed frozen for an open session like the scale, derived from the
    // invoking monitor only at open (display-workspace, 2026-11-29).
    let mut workspace = open.as_ref().map(|session| session.workspace);
    // The workspace domain the session lists from: replayed frozen for an
    // open session; a fresh open resolves it below from the mode, the
    // monitor and the scope (display-scope, 2026-11-29).
    let mut domain = open
        .as_ref()
        .map_or_else(Vec::new, |session| session.domain.clone());
    let (listing, palette, profile, rows, grouping, layout, columns, tiles, text) = match open {
        Some(open) => {
            // A surface that is no longer mapped (the compositor dropped
            // it, or the seat arrived after the blind open) is re-opened
            // on the session's own monitor, never with no output: one
            // gesture never changes monitor.
            if let Some(choice) = display
                && session.overlay_output().is_none()
            {
                let chosen = session.display_output(choice);
                session.overlay_open(chosen.as_ref());
            }
            (
                open.listing,
                open.palette,
                open.profile,
                open.rows,
                open.grouping,
                open.layout,
                open.columns,
                open.tiles,
                open.text.clone(),
            )
        }
        None => {
            settings.refresh();
            hint_numbers = settings.settings.show_hint_numbers;
            scrollbar = settings.settings.scrollbar;
            glass = settings.settings.glass;
            // The surface comes first, bufferless, created with no output:
            // the compositor places it on the monitor the pointer is on and
            // names it on the first commit. Nothing draws until that name
            // is in, because scale and width resolve from it.
            session.overlay_open(None);
            let choice = session.await_display(wayland::ENTER_WAIT);
            display = Some(choice);
            let chosen = session.display_output(choice);
            // The invoking monitor: what the workspace rules, the label
            // and the session's workspace resolve against (display-workspace,
            // 2026-11-29).
            let invoking = display.and_then(wayland::DisplayChoice::output);
            // `auto` asks the system once per open (two small file reads
            // at most), and pinned values never touch the disk at all; a
            // present `card`/`text` pair pins the card over every
            // `theme` value, so it skips the read too (its polarity is
            // its own, the constructor's luminance rule). `None`
            // (unreadable preference) paints dark, never a broken
            // switch.
            let system_prefers_dark = (settings.settings.theme == crate::ui::ThemeSetting::Auto
                && settings.settings.pair.is_none())
            .then(crate::theme::system_prefers_dark)
            .flatten();
            // The desktop's two colors for the card's polarity, read
            // only when no pair pins the card (a present pair touches
            // no store file): at or above the contrast floor they paint
            // through the custom constructor, below it or on a miss the
            // card is the polarity's own, with one diagnostic naming
            // the measured ratio when a pair was rejected (a miss
            // carries the reader's own line).
            let followed = followed_pair(
                settings.settings.theme,
                system_prefers_dark,
                settings.settings.pair,
                crate::theme::container_base,
            );
            let (mut palette, rejected) = crate::ui::followed_palette(
                settings.settings.theme,
                system_prefers_dark,
                settings.settings.pair,
                followed,
            );
            if let Some(line) = rejected {
                eprintln!("airlock daemon: {line}");
            }
            // The card first, then its band: the accent side follows the
            // effective card's polarity (the resolved card's own
            // `is_dark`) through the store ladder, read only when the
            // band follows (`neutral` never touches the accent store).
            // A ladder miss is the neutral lift (with the one aggregated
            // diagnostic the reader prints), and the whole answer
            // freezes onto the session with everything else.
            let accent_base = (settings.settings.selection == crate::ui::SelectionSetting::Accent)
                .then(|| crate::theme::accent_base(palette.is_dark))
                .flatten();
            palette = palette.with_selection(settings.settings.selection, accent_base);
            // The frost resolves once the palette is final, at open,
            // and freezes with it (cosmic-glass, 2026-11-29): the
            // setting, the desktop's toggle, a custom pair and the
            // compositor's support decide it through one pure rule; the
            // two store reads run only where they can matter, and a
            // frosted card takes the desktop's own see-through level on
            // every fill. One journal line names the outcome and its
            // reason. Whatever the desktop says, no blur means solid.
            let (frost, word) = glass_decision(
                settings.settings.glass,
                settings.settings.pair.is_some(),
                palette.is_dark,
                session.glass_support(),
                crate::theme::frosted_system_interface,
                crate::theme::frosted_alpha,
            );
            if let Some(alpha) = frost {
                palette = palette.frosted(alpha);
            }
            frosted = frost.is_some();
            eprintln!(
                "airlock daemon: glass {}: {word}",
                if frost.is_some() { "on" } else { "off" }
            );
            // The shape follows, per open like the palette: the
            // desktop's style and density derive the card's radius and
            // rhythm (a store miss is the Round + Standard default,
            // with the reader's one aggregated diagnostic), and the
            // rows budget clamps to what that rhythm fits: the fit is
            // by construction, the diagnostic names density, setting,
            // and clamp when it binds, and the setting keeps its value.
            let style = crate::theme::style().unwrap_or_default();
            let density = crate::theme::density().unwrap_or_default();
            // The desktop's workspace mode, read once per gesture beside
            // the shape reads: it decides whether the window list narrows
            // to this monitor (display-scope, 2026-11-29). No cache and
            // no key of airlock's own.
            let workspace_mode = crate::workspace_mode::mode();
            let profile = crate::ui::StyleProfile::resolve(style, density)
                .with_text(crate::ui::TextProfile::new(settings.settings.font_size));
            let configured_rows = settings.settings.rows;
            let rows = crate::ui::effective_rows_rhythm(profile.rhythm, configured_rows);
            // The band's budget resolves once, here: `auto` reads the
            // chosen monitor's logical width (a 1080p fallback when it
            // has reported none) and freezes with the open.
            let output_width = session
                .output_logical_width_for(chosen.as_ref())
                .unwrap_or(crate::ui::FALLBACK_OUTPUT_WIDTH);
            let tiles = crate::ui::resolved_tiles(settings.settings.columns, output_width);
            // The overlay's density, resolved from the same monitor: the
            // one the compositor placed the surface on.
            scale = session.render_scale_for(chosen.as_ref());
            // The card's width floor resolves beside it, once (the pair
            // collapsing to one floor is `card_width_floor`'s, below).
            // The ceiling resolves against that effective floor, so a
            // value below it is raised rather than squeezing the card
            // under its minimum (max-width, 2026-11-29).
            let floor = card_width_floor(
                settings.settings.width,
                settings.settings.min_width,
                output_width,
            );
            width_floor = Some(floor);
            width_ceil = card_width_ceiling(settings.settings.max_width, floor, output_width);
            if rows < configured_rows {
                eprintln!(
                    "airlock daemon: {density:?} density at {} px text: rows {configured_rows} clamps to {rows} to keep the card inside {} px; the setting keeps its value",
                    profile.text.size_px,
                    crate::ui::CARD_FIT_PX
                );
            }
            // The face follows, per open like the palette: the `font`
            // key, the interface-font follow, and the zero-fonts floor
            // resolve to one decision, frozen onto the session with
            // everything else (an edit mid-gesture never repaints the
            // open card; the next press applies it).
            let text = resolve_text(session.text_system(), &settings.settings.font, || {
                crate::theme::interface_font(palette.is_dark)
            });
            // Derived from the same active-workspace lookup the scope
            // reads; frozen onto the session below like every
            // open-path value.
            label = workspace_label(snapshot, &settings.settings, invoking);
            let mut listing = resolve_scope(snapshot, &settings.settings, invoking);
            // The all-windows invoke bypasses the rules: its forced
            // scope stands, resolve_scope only answers for the paths
            // that consult it (all-windows A1.3, 2026-11-14). The
            // minimized flag rides from the settings either way: the
            // bypass widens the scope, not the listing.
            if let Some(scope) = step.scope_override {
                listing.scope = scope;
            }
            // The window domain resolves after the override, because the
            // override decides the scope and the scope decides whether
            // the list narrows. The open line prints the same answer the
            // ring and the card list from.
            let windows = window_domain(snapshot, workspace_mode, invoking, listing);
            listing.display = windows.display;
            domain = windows.workspaces;
            eprintln!(
                "airlock daemon: {}",
                choice.log_line(&snapshot.outputs, windows.scope)
            );
            // The invoking monitor's active workspace: rules and label
            // already resolved against it above; the session's own
            // workspace follows it for `session_holds`.
            workspace = snapshot.primary_on(invoking);
            (
                listing,
                palette,
                profile,
                rows,
                settings.settings.grouping,
                settings.settings.layout,
                settings.settings.columns,
                tiles,
                text,
            )
        }
    };
    session_step(
        open,
        snapshot,
        &domain,
        step.direction,
        listing,
        step.same_app,
        palette,
        profile,
        rows,
        grouping,
        text,
        layout,
        columns,
        tiles,
        expanded,
    );
    // The width floor freezes like the tiles: `ring_step` builds the
    // fresh session without it (it never sees the surface), so the serve
    // loop (the one place that does) writes the resolved floor onto it
    // here. A mid-gesture step replays the frozen value above and this
    // write is a no-op. The monitor, the render scale, the workspace
    // label and the session's workspace ride the same write (W4), and
    // so do the hint numbers (hint-toggle, 2026-11-29): named and
    // frozen at open, replayed as the same value every step after.
    if let Some(session) = open.as_mut() {
        session.width_floor = width_floor;
        session.width_ceil = width_ceil;
        session.show_hint_numbers = hint_numbers;
        session.scrollbar = scrollbar;
        session.glass = glass;
        session.frosted = frosted;
        session.scale = scale;
        session.display = display;
        session.workspace_label = label;
        if let Some(workspace) = workspace {
            session.workspace = workspace;
        }
    }
    show_selection(session, gesture, open, snapshot, expanded, icons);
}

/// One configured width key against the monitor: [`crate::ui::resolved_width`]'s
/// answer, with a pixel count past the output clamped back to it and
/// the key's own diagnostic. `None` is `Auto` (no configured width).
/// The one clamp both the floor pair and the ceiling share.
fn configured_width(key: &str, setting: crate::ui::WidthSetting, output_width: u32) -> Option<u32> {
    crate::ui::resolved_width(setting, output_width).map(|px| {
        if px > output_width {
            eprintln!(
                "airlock daemon: {key} {px} clamps to the card's monitor width {output_width}; the setting keeps its value"
            );
            output_width
        } else {
            px
        }
    })
}

/// The desktop's two colors for the card the keys do not pin, read
/// once at open through `read` for the polarity `setting` resolves
/// (today's rule: `auto` asks the desktop's mode and an unreadable
/// answer is the dark card) and only when no pair is present: a
/// `card`/`text` pair pins the card, polarity and all, and never
/// touches the store. The caller passes the container read as a
/// closure so it runs only on that path; tests inject their own
/// answer.
fn followed_pair(
    setting: crate::ui::ThemeSetting,
    system_prefers_dark: Option<bool>,
    pair: Option<(u32, u32)>,
    read: impl FnOnce(bool) -> Option<(u32, u32)>,
) -> Option<(u32, u32)> {
    pair.is_none()
        .then(|| read(crate::ui::Palette::resolve(setting, system_prefers_dark, None).is_dark))
        .flatten()
}

/// Whether one open's card is frosted, and the journal's reason
/// (cosmic-glass, 2026-11-29): one pure rule over the `glass` setting,
/// the desktop's flag, the pair and the compositor's support.
///
/// - `Off` is solid and never consults the flag: "the setting".
/// - A custom `card`/`text` pair is always solid: "a custom
///   `card`/`text` pair".
/// - `Auto` follows the flag, an unreadable one (`None`) being off:
///   "the desktop". `On` skips the flag.
/// - The support must be whole, each missing part named in turn: "no
///   blur protocol", "no corner protocol", "no blur capability".
///
/// What is left is frosted: "the desktop's system interface is frosted"
/// under `Auto`, "forced by `glass`" under `On`.
fn resolve_glass(
    glass: crate::ui::GlassSetting,
    flag: Option<bool>,
    pair_present: bool,
    support: wayland::GlassSupport,
) -> (bool, &'static str) {
    use crate::ui::GlassSetting;
    if glass == GlassSetting::Off {
        return (false, "the setting");
    }
    if pair_present {
        return (false, "a custom `card`/`text` pair");
    }
    let on_word = if glass == GlassSetting::On {
        "forced by `glass`"
    } else if flag == Some(true) {
        "the desktop's system interface is frosted"
    } else {
        return (false, "the desktop");
    };
    if !support.blur {
        return (false, "no blur protocol");
    }
    if !support.corners {
        return (false, "no corner protocol");
    }
    if !support.capability {
        return (false, "no blur capability");
    }
    (true, on_word)
}

/// The glass decision of one open over its two store reads, each
/// through a closure so it runs only where it can matter: the flag is
/// read under `Auto` without a pair, for the resolved card's polarity
/// (`dark`); the alpha only once [`resolve_glass`] says frosted, a miss
/// being the desktop's default level ([`crate::theme::FROSTED_ALPHA_DEFAULT`]).
/// `Some(alpha)` is the byte the card frosts at, `None` the solid
/// card; the second item is the journal's word. The caller passes the
/// reads as closures; tests inject their own answer.
fn glass_decision(
    glass: crate::ui::GlassSetting,
    pair_present: bool,
    dark: bool,
    support: wayland::GlassSupport,
    read_flag: impl FnOnce(bool) -> Option<bool>,
    read_alpha: impl FnOnce(bool) -> Option<u8>,
) -> (Option<u8>, &'static str) {
    let flag = (glass == crate::ui::GlassSetting::Auto && !pair_present)
        .then(|| read_flag(dark))
        .flatten();
    let (frosted, word) = resolve_glass(glass, flag, pair_present, support);
    let alpha = frosted
        .then(|| read_alpha(dark))
        .flatten()
        .unwrap_or(crate::theme::FROSTED_ALPHA_DEFAULT);
    (frosted.then_some(alpha), word)
}

/// The session's card width floor: the `width`/`min-width` pair
/// resolved against the chosen monitor's logical width, a pixel count
/// past the output clamped back to it, one diagnostic naming the key,
/// the pair collapsing to the wider floor, then the structural
/// [`crate::ui::CARD_FLOOR_W`] folded in and clamped to the output.
/// The floor only ever widens: the builders keep their own content
/// widths above it.
fn card_width_floor(
    width: crate::ui::WidthSetting,
    min_width: crate::ui::WidthSetting,
    output_width: u32,
) -> u32 {
    let configured = configured_width("width", width, output_width).max(configured_width(
        "min-width",
        min_width,
        output_width,
    ));
    // A configured floor below the structural minimum is a no-op; the
    // final clamp keeps the card whole on an output narrower than it.
    configured
        .unwrap_or(0)
        .max(crate::ui::CARD_FLOOR_W)
        .min(output_width)
}

/// The session's card width ceiling, the floor's mirror: the `max-width`
/// setting resolved against the chosen monitor's logical width, a pixel
/// count past the output clamped back to it with the same diagnostic
/// (`None` for `Auto`). The minimum wins: a ceiling below the effective
/// floor `card_width_floor` returned is raised to it with one line
/// naming both, so nothing ever shrinks below what the card must show
/// (max-width, 2026-11-29).
fn card_width_ceiling(
    setting: crate::ui::WidthSetting,
    floor: u32,
    output_width: u32,
) -> Option<u32> {
    let ceiling = configured_width("max-width", setting, output_width)?;
    if ceiling < floor {
        eprintln!(
            "airlock daemon: `max-width` {ceiling} is below the card's floor {floor}; the floor wins"
        );
        Some(floor)
    } else {
        Some(ceiling)
    }
}

/// The session's text decision, resolved once at open: the zero-fonts
/// floor first (no loadable faces paints the bitmap card: SC 5), then
/// the `font` key (a configured family the database knows, or a
/// diagnostic naming the key and `follow`'s answer when it does not),
/// and `Default` is `follow` itself. The caller passes the interface-
/// font follow as a closure so it is read only on the paths that need
/// it (a configured, installed family never touches the store); tests
/// inject their own answer. Never a broken switch: every miss lands on
/// a paintable answer.
fn resolve_text(
    system: &mut crate::text::TextSystem,
    setting: &crate::text::FontSetting,
    follow: impl FnOnce() -> String,
) -> crate::text::TextDecision {
    if system.face_count() == 0 {
        eprintln!("airlock daemon: no loadable fonts; the card paints the built-in bitmap face");
        return crate::text::TextDecision::Bitmap;
    }
    match setting {
        crate::text::FontSetting::Family(name) => {
            if system.knows_family(name) {
                crate::text::TextDecision::System {
                    family: name.clone(),
                }
            } else {
                eprintln!(
                    "airlock daemon: font family \"{name}\" is not installed (font key); painting the desktop's interface font instead"
                );
                crate::text::TextDecision::System { family: follow() }
            }
        }
        crate::text::FontSetting::Default => crate::text::TextDecision::System { family: follow() },
    }
}

/// Builds and shows the overlay for the open session's current selection
/// or closes the session when there is nothing eligible left to show.
///
/// Shared by [`step_and_show`] (after a step moved the selection) and the
/// pointer / tree-key arms (which move it without stepping): a same-app
/// session re-filters the fresh snapshot by its frozen anchor, a plain
/// flat one lists every eligible window, and a grouped one paints its
/// frozen tree cut to the current expansion. Icons are already cached,
/// so this is a rebuild-and-repaint, never new I/O.
///
/// A roll already made is kept while the selection it was made under
/// still stands ([`kept_roll`]): this is every rebuild but a scroll's.
fn show_selection(
    session: &mut wayland::Session,
    gesture: &mut Gesture,
    open: &mut Option<Switch>,
    snapshot: &Snapshot,
    expanded: &std::collections::HashSet<String>,
    icons: &mut crate::icons::Cache,
) {
    show_selection_at(session, gesture, open, snapshot, expanded, icons, None);
}

/// [`show_selection`] for a scroll that names the window at `start`
/// (list-scroll revision, 2026-11-30): the card is built on that window
/// wherever the selection sits, and the selection is not touched.
fn show_scrolled(
    session: &mut wayland::Session,
    gesture: &mut Gesture,
    open: &mut Option<Switch>,
    snapshot: &Snapshot,
    expanded: &std::collections::HashSet<String>,
    icons: &mut crate::icons::Cache,
    start: usize,
) {
    show_selection_at(
        session,
        gesture,
        open,
        snapshot,
        expanded,
        icons,
        Some(start),
    );
}

/// The one funnel behind [`show_selection`] and [`show_scrolled`]:
/// `roll` is the window start a scroll names, `None` for every other
/// rebuild.
fn show_selection_at(
    session: &mut wayland::Session,
    gesture: &mut Gesture,
    open: &mut Option<Switch>,
    snapshot: &Snapshot,
    expanded: &std::collections::HashSet<String>,
    icons: &mut crate::icons::Cache,
    roll: Option<usize>,
) {
    // The card this session paints: the palette frozen at open. A closed
    // session has nothing to paint: dark is the never-drawn default the
    // icon prepare below runs under.
    let palette = open
        .as_ref()
        .map_or_else(crate::ui::Palette::dark, |session| session.palette);
    // The density the card was opened at: frozen with the palette. A
    // closed session never paints, so the render floor stands in for the
    // monitor it never had.
    let scale = open
        .as_ref()
        .map_or(wayland::RENDER_SCALE_FLOOR, |session| session.scale);
    // Icons rasterize at the side the shown card paints: the row's own
    // 32 for every vertical card, the tile's 48 for any horizontal card
    // (flat band or the grouped strip: both are tiles).
    let horizontal = open
        .as_ref()
        .is_some_and(|current| current.layout == crate::ui::LayoutSetting::Horizontal);
    let icon_side = if horizontal {
        crate::ui::TILE_ICON
    } else {
        crate::ui::ICON
    };
    icons.prepare(
        snapshot
            .toplevels
            .iter()
            .map(|toplevel| toplevel.app_id.as_str()),
        icon_side,
        scale,
        &palette,
    );
    // A grouped session stores the visible sequence its card renders (
    // the exact list the pointer's row indexes address) beside the
    // model that rendered it. The combined session's list is its
    // derived strip, stored in its own branch below.
    if let Some(current) = open.as_mut()
        && !current.is_combined()
    {
        current.visible = grouped_visible(current, snapshot, expanded);
    }
    // The roll this rebuild keeps (list-scroll revision, 2026-11-30):
    // the window a scroll just named, else the carried one while the
    // selection it was made under still stands.
    let anchor = open.as_ref().and_then(selection_anchor);
    let scroll = kept_roll(
        open.as_ref().and_then(|current| current.scrolled),
        anchor,
        roll,
    );
    let model = open.as_mut().and_then(|current| {
        // The window the last rebuild drew: the sticky rule continues
        // it from `prev`, unless a scroll names another in `scroll`.
        let prev = current.viewport;
        let windowing = crate::ui::Windowing {
            rows: current.rows,
            width_floor: current.width_floor,
            width_ceil: current.width_ceil,
            prev,
            hint_numbers: current.show_hint_numbers,
            scrollbar: current.scrollbar,
            scroll,
        };
        // The frozen decision builds what the frozen decision paints:
        // compose and render share one backend for the session's life.
        let text = current.text.clone();
        // A querying session (`type-filter`) renders flat over its
        // narrowed set: the grouped tree, headers, and chevrons are
        // bypassed while the query stands (the same-app exemption's
        // precedent), and an empty match set keeps the card with the
        // inert no-matches row instead of closing the session.
        if let Some(filtered) = &current.filtered {
            if filtered.handles().is_empty() {
                return crate::ui::no_matches_model(
                    &current.query,
                    current.profile,
                    current.width_floor,
                    current.width_ceil,
                );
            }
            let matched = filtered.handles().to_vec();
            let pruned = Snapshot {
                toplevels: matched
                    .iter()
                    .filter_map(|handle| {
                        snapshot
                            .toplevels
                            .iter()
                            .find(|t| t.handle == *handle)
                            .cloned()
                    })
                    .collect(),
                workspaces: snapshot.workspaces.clone(),
                outputs: snapshot.outputs.clone(),
                visible: current.domain.clone(),
            };
            // A matched selection is presence-guaranteed by refilter;
            // a dead one (closed between keystroke and rebuild) falls
            // through to None and the session closes through the
            // existing stale rule.
            return filtered
                .selected()
                .and_then(|handle| {
                    if current.layout == crate::ui::LayoutSetting::Horizontal {
                        crate::ui::overlay_model_horizontal(
                            &pruned,
                            &current.domain,
                            handle,
                            current.listing,
                            icons,
                            scale,
                            &palette,
                            current.profile,
                            crate::ui::Banding {
                                tiles: current.tiles,
                                width_floor: current.width_floor,
                                width_ceil: current.width_ceil,
                                prev,
                                hint_numbers: current.show_hint_numbers,
                            },
                            crate::ui::text_backend(&text, session.text_system()),
                        )
                    } else {
                        crate::ui::overlay_model(
                            &pruned,
                            &current.domain,
                            handle,
                            current.listing,
                            icons,
                            scale,
                            &palette,
                            current.profile,
                            windowing,
                            crate::ui::text_backend(&text, session.text_system()),
                        )
                    }
                })
                .map(|model| crate::ui::with_query(model, &current.query.clone()));
        }
        // The combined session renders the derived strip
        // (`inplace-strip`): settled before the shared match, which
        // borrows the tree immutably while this branch must mutate the
        // session: settle the shrink rule, derive the sequence and its
        // frozen width, render one band. The stored `visible` becomes
        // the strip's sequence: the pointer's one-sequence map.
        if current.is_combined() {
            coerce_shrunk_run(current, snapshot);
            let (sequence, width_slots) = strip_render(current, snapshot);
            current.visible = sequence.clone();
            let tree = current
                .tree
                .as_ref()
                .expect("combined sessions carry a tree");
            return crate::ui::overlay_model_grouped_horizontal(
                tree,
                &sequence,
                current.tree_sel,
                width_slots,
                snapshot,
                icons,
                scale,
                &palette,
                current.profile,
                crate::ui::Banding {
                    tiles: current.tiles,
                    width_floor: current.width_floor,
                    width_ceil: current.width_ceil,
                    prev,
                    hint_numbers: current.show_hint_numbers,
                },
                crate::ui::text_backend(&text, session.text_system()),
            );
        }
        match (&current.tree, current.app.as_deref()) {
            // Grouped plain session: the frozen tree cut to the stored
            // visible sequence, selection by tree row.
            (Some(tree), None) => crate::ui::overlay_model_grouped(
                tree,
                &current.visible,
                current.tree_sel,
                snapshot,
                icons,
                scale,
                &palette,
                current.profile,
                windowing,
                crate::ui::text_backend(&text, session.text_system()),
            ),
            // Flat and same-app sessions (the exemption): the flat
            // card over the (possibly re-filtered) snapshot, selection
            // by ring: the horizontal band for a horizontal session
            // (the grouped tree above stays vertical whatever the
            // layout says; the combination is the grouped-horizontal
            // module's, not this card's).
            _ => {
                let list = match current.app.as_deref() {
                    Some(app) => {
                        switcher::app_view(snapshot, app, &current.domain, current.listing)
                    }
                    None => snapshot.clone(),
                };
                current.ring.selected().and_then(|handle| {
                    if current.layout == crate::ui::LayoutSetting::Horizontal {
                        crate::ui::overlay_model_horizontal(
                            &list,
                            &current.domain,
                            handle,
                            current.listing,
                            icons,
                            scale,
                            &palette,
                            current.profile,
                            crate::ui::Banding {
                                tiles: current.tiles,
                                width_floor: current.width_floor,
                                width_ceil: current.width_ceil,
                                prev,
                                hint_numbers: current.show_hint_numbers,
                            },
                            crate::ui::text_backend(&text, session.text_system()),
                        )
                    } else {
                        crate::ui::overlay_model(
                            &list,
                            &current.domain,
                            handle,
                            current.listing,
                            icons,
                            scale,
                            &palette,
                            current.profile,
                            windowing,
                            crate::ui::text_backend(&text, session.text_system()),
                        )
                    }
                })
            }
        }
    });
    match model {
        Some(model) => {
            // Carry the window this model computed into the next rebuild:
            // every path through this funnel (step, hover, same-app)
            // continues the sticky rule for free.
            if let Some(session) = open.as_mut() {
                session.viewport = Some(model.viewport);
                // The roll this rebuild kept goes with it, at the start
                // the model drew (a start past the last window has been
                // clamped there) and anchored to the selection it stands
                // under.
                session.scrolled = anchor.zip(scroll).map(|(anchor, _)| Scrolled {
                    start: model.viewport.start,
                    anchor,
                });
            }
            // The × reveal (`close-window`): the pointer's presence
            // paints the close glyph on the hovered row: the pair the
            // last hover observation carried, validated against the
            // rows this model just built, so a stale index reveals
            // nothing.
            let observed = open.as_ref().and_then(|session| session.hovered);
            let mut model = model;
            model.hovered = hovered_row(&model, observed);
            // The workspace label rides the shown card from the frozen
            // string (workspace-label W4): applied once here (the
            // builders hand back fresh models every rebuild), through
            // the same backend decision that shaped the card.
            if let Some(current) = open.as_ref()
                && !current.workspace_label.is_empty()
            {
                let text = current.text.clone();
                model = crate::ui::with_workspace(
                    model,
                    &current.workspace_label,
                    &mut crate::ui::text_backend(&text, session.text_system()),
                    scale,
                );
            }
            // The key map rides the shown card: flat, vertical grouped,
            // or the grouped-horizontal combination (tree × horizontal).
            // The text decision rides it too: the overlay freezes what
            // it draws under.
            let open_session = open.as_ref();
            let mode = match open_session {
                Some(session) if session.tree.is_some() => {
                    if session.layout == crate::ui::LayoutSetting::Horizontal {
                        crate::ui::KeyMode::GroupedHorizontal
                    } else {
                        crate::ui::KeyMode::Grouped
                    }
                }
                _ => crate::ui::KeyMode::Flat,
            };
            let text = open_session.map_or_else(
                || crate::text::TextDecision::Bitmap,
                |session| session.text.clone(),
            );
            session.overlay_show(
                model,
                palette,
                text,
                mode,
                scale,
                open_session.is_some_and(|session| session.frosted),
            )
        }
        None => {
            session.overlay_hide("nothing eligible");
            gesture.close();
            *open = None;
        }
    }
}

/// Rebuilds the snapshot with MRU ticks stamped in.
fn fresh_snapshot(session: &mut wayland::Session, mru: &mut Mru) -> Snapshot {
    let mut snapshot = session.snapshot();
    mru.observe(&snapshot.toplevels);
    mru.stamp(&mut snapshot.toplevels);
    snapshot
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::switcher::WorkspaceId;
    use crate::ui::{DEFAULT_ROWS, GestureKey, OverlayModel, Palette, RowModel, StyleProfile};
    use std::collections::HashSet;

    /// The tile budget tests open sessions with: `auto` resolved at
    /// the 1080p fallback width (1920 → ⅔ × 1920 / 160 = 8).
    const TILES: usize = 8;

    fn toplevel(handle: u64, workspaces: &[u64], state: State, last_activated: u64) -> Toplevel {
        Toplevel {
            handle: Handle(handle),
            title: format!("toplevel {handle}"),
            app_id: format!("app.{handle}"),
            state,
            workspaces: workspaces.iter().copied().map(WorkspaceId).collect(),
            outputs: HashSet::new(),
            last_activated,
        }
    }

    fn snapshot(toplevels: Vec<Toplevel>, workspace: Option<u64>) -> Snapshot {
        Snapshot {
            toplevels,
            workspaces: Vec::new(),
            outputs: Vec::new(),
            visible: workspace.map(WorkspaceId).into_iter().collect(),
        }
    }

    /// An overlay model whose rows carry `handles` in order: titles and
    /// geometry are default; only the row→window addressing matters at
    /// this seam.
    fn overlay_model(handles: &[u64]) -> OverlayModel {
        OverlayModel {
            workspace: String::new(),
            rows: handles
                .iter()
                .map(|&handle| RowModel {
                    handle: Some(Handle(handle)),
                    ..RowModel::default()
                })
                .collect(),
            ..OverlayModel::default()
        }
    }

    #[test]
    fn first_observe_gives_the_focused_window_the_only_tick() {
        let mut mru = Mru::default();
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 0),
                toplevel(2, &[1], State::default(), 0),
            ],
            Some(1),
        );
        mru.observe(&snap.toplevels);
        let mut stamped = snap.toplevels.clone();
        mru.stamp(&mut stamped);
        assert_eq!(stamped[0].last_activated, 1);
        assert_eq!(stamped[1].last_activated, 0);
    }

    #[test]
    fn a_newly_activated_window_moves_to_the_front() {
        let mut mru = Mru::default();
        let first = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 0),
                toplevel(2, &[1], State::default(), 0),
            ],
            Some(1),
        );
        mru.observe(&first.toplevels);

        // Focus moved to window 2.
        let second = snapshot(
            vec![
                toplevel(1, &[1], State::default(), 0),
                toplevel(2, &[1], State::ACTIVATED, 0),
            ],
            Some(1),
        );
        mru.observe(&second.toplevels);
        let mut stamped = second.toplevels.clone();
        mru.stamp(&mut stamped);
        assert!(stamped[1].last_activated > stamped[0].last_activated);

        // And the MRU order follows: window 2 sorts first.
        let handles = switcher::eligible(&stamped, &[], &[WorkspaceId(1)], Scope::CurrentWorkspace);
        assert_eq!(handles, vec![Handle(2), Handle(1)]);
    }

    #[test]
    fn deactivation_and_reactivation_earns_a_fresh_tick() {
        let mut mru = Mru::default();
        let activated = vec![toplevel(1, &[1], State::ACTIVATED, 0)];
        mru.observe(&activated);
        let first_tick = tick_of(&mru, Handle(1));

        // Window 1 loses focus, then regains it.
        let deactivated = vec![toplevel(1, &[1], State::default(), 0)];
        mru.observe(&deactivated);
        mru.observe(&activated);
        let second_tick = tick_of(&mru, Handle(1));

        assert!(second_tick > first_tick);
    }

    #[test]
    fn closed_windows_are_forgotten() {
        let mut mru = Mru::default();
        mru.observe(&[toplevel(1, &[1], State::ACTIVATED, 0)]);
        assert_eq!(tick_of(&mru, Handle(1)), 1);

        // Window 1 closes; a later window reusing its handle number starts
        // from a clean slate.
        mru.observe(&[]);
        mru.observe(&[toplevel(1, &[1], State::default(), 0)]);
        assert_eq!(tick_of(&mru, Handle(1)), 0);
    }

    #[test]
    fn simultaneous_activations_follow_snapshot_order() {
        let mut mru = Mru::default();
        // Two windows report Activated in the same batch (a transient
        // compositor state): the later one is treated as more recent.
        mru.observe(&[
            toplevel(1, &[1], State::ACTIVATED, 0),
            toplevel(2, &[1], State::ACTIVATED, 0),
        ]);
        assert!(tick_of(&mru, Handle(2)) > tick_of(&mru, Handle(1)));
    }

    /// Test-only view of a single window's tick.
    fn tick_of(mru: &Mru, handle: Handle) -> u64 {
        let mut toplevel = toplevel(handle.0, &[1], State::default(), 0);
        mru.stamp(std::slice::from_mut(&mut toplevel));
        toplevel.last_activated
    }

    #[test]
    fn poll_interval_is_fast_while_active_and_slow_when_idle() {
        assert_eq!(poll_interval(Duration::from_millis(0)), FAST_POLL);
        assert_eq!(
            poll_interval(ACTIVITY_WINDOW - Duration::from_millis(1)),
            FAST_POLL
        );
        assert_eq!(poll_interval(ACTIVITY_WINDOW), IDLE_POLL);
    }

    #[test]
    fn first_press_targets_the_second_most_recent_window() {
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::default(), 20),
                toplevel(3, &[1], State::default(), 10),
            ],
            Some(1),
        );
        let mut open = None;
        assert_eq!(
            ring_step(
                &mut open,
                &snap,
                &snap.visible,
                Direction::Next,
                Scope::CurrentWorkspace,
                Palette::dark(),
                StyleProfile::default(),
                DEFAULT_ROWS,
                false,
                crate::text::TextDecision::Bitmap,
                crate::ui::LayoutSetting::Vertical,
                crate::ui::ColumnsSetting::Auto,
                TILES,
                &mut HashSet::new()
            ),
            Some(Handle(2))
        );
    }

    #[test]
    fn first_reverse_press_wraps_to_the_least_recent_window() {
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::default(), 20),
                toplevel(3, &[1], State::default(), 10),
            ],
            Some(1),
        );
        let mut open = None;
        assert_eq!(
            ring_step(
                &mut open,
                &snap,
                &snap.visible,
                Direction::Previous,
                Scope::CurrentWorkspace,
                Palette::dark(),
                StyleProfile::default(),
                DEFAULT_ROWS,
                false,
                crate::text::TextDecision::Bitmap,
                crate::ui::LayoutSetting::Vertical,
                crate::ui::ColumnsSetting::Auto,
                TILES,
                &mut HashSet::new()
            ),
            Some(Handle(3))
        );
    }

    #[test]
    fn consecutive_presses_walk_one_ring_without_rebuilding() {
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::default(), 20),
                toplevel(3, &[1], State::default(), 10),
            ],
            Some(1),
        );
        let mut open = None;
        assert_eq!(
            ring_step(
                &mut open,
                &snap,
                &snap.visible,
                Direction::Next,
                Scope::CurrentWorkspace,
                Palette::dark(),
                StyleProfile::default(),
                DEFAULT_ROWS,
                false,
                crate::text::TextDecision::Bitmap,
                crate::ui::LayoutSetting::Vertical,
                crate::ui::ColumnsSetting::Auto,
                TILES,
                &mut HashSet::new()
            ),
            Some(Handle(2))
        );
        assert_eq!(
            ring_step(
                &mut open,
                &snap,
                &snap.visible,
                Direction::Next,
                Scope::CurrentWorkspace,
                Palette::dark(),
                StyleProfile::default(),
                DEFAULT_ROWS,
                false,
                crate::text::TextDecision::Bitmap,
                crate::ui::LayoutSetting::Vertical,
                crate::ui::ColumnsSetting::Auto,
                TILES,
                &mut HashSet::new()
            ),
            Some(Handle(3))
        );
        assert_eq!(
            ring_step(
                &mut open,
                &snap,
                &snap.visible,
                Direction::Next,
                Scope::CurrentWorkspace,
                Palette::dark(),
                StyleProfile::default(),
                DEFAULT_ROWS,
                false,
                crate::text::TextDecision::Bitmap,
                crate::ui::LayoutSetting::Vertical,
                crate::ui::ColumnsSetting::Auto,
                TILES,
                &mut HashSet::new()
            ),
            Some(Handle(1))
        );
        assert_eq!(
            ring_step(
                &mut open,
                &snap,
                &snap.visible,
                Direction::Previous,
                Scope::CurrentWorkspace,
                Palette::dark(),
                StyleProfile::default(),
                DEFAULT_ROWS,
                false,
                crate::text::TextDecision::Bitmap,
                crate::ui::LayoutSetting::Vertical,
                crate::ui::ColumnsSetting::Auto,
                TILES,
                &mut HashSet::new()
            ),
            Some(Handle(3))
        );
    }

    #[test]
    fn ring_step_skips_minimized_and_other_workspace_windows() {
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                // Minimized on this workspace: skipped.
                toplevel(2, &[1], State::MINIMIZED, 25),
                // Live, but parked on workspace 2: skipped.
                toplevel(3, &[2], State::default(), 20),
                toplevel(4, &[1], State::default(), 10),
            ],
            Some(1),
        );
        let mut open = None;
        assert_eq!(
            ring_step(
                &mut open,
                &snap,
                &snap.visible,
                Direction::Next,
                Scope::CurrentWorkspace,
                Palette::dark(),
                StyleProfile::default(),
                DEFAULT_ROWS,
                false,
                crate::text::TextDecision::Bitmap,
                crate::ui::LayoutSetting::Vertical,
                crate::ui::ColumnsSetting::Auto,
                TILES,
                &mut HashSet::new()
            ),
            Some(Handle(4))
        );
    }

    #[test]
    fn ring_step_on_an_empty_workspace_selects_nothing() {
        let snap = snapshot(vec![toplevel(1, &[2], State::ACTIVATED, 30)], Some(1));
        let mut open = None;
        assert_eq!(
            ring_step(
                &mut open,
                &snap,
                &snap.visible,
                Direction::Next,
                Scope::CurrentWorkspace,
                Palette::dark(),
                StyleProfile::default(),
                DEFAULT_ROWS,
                false,
                crate::text::TextDecision::Bitmap,
                crate::ui::LayoutSetting::Vertical,
                crate::ui::ColumnsSetting::Auto,
                TILES,
                &mut HashSet::new()
            ),
            None
        );
        assert_eq!(
            ring_step(
                &mut open,
                &snap,
                &snap.visible,
                Direction::Previous,
                Scope::CurrentWorkspace,
                Palette::dark(),
                StyleProfile::default(),
                DEFAULT_ROWS,
                false,
                crate::text::TextDecision::Bitmap,
                crate::ui::LayoutSetting::Vertical,
                crate::ui::ColumnsSetting::Auto,
                TILES,
                &mut HashSet::new()
            ),
            None
        );
    }

    #[test]
    fn ring_step_without_an_active_workspace_selects_nothing() {
        let snap = snapshot(vec![toplevel(1, &[1], State::ACTIVATED, 30)], None);
        let mut open = None;
        assert_eq!(
            ring_step(
                &mut open,
                &snap,
                &snap.visible,
                Direction::Next,
                Scope::CurrentWorkspace,
                Palette::dark(),
                StyleProfile::default(),
                DEFAULT_ROWS,
                false,
                crate::text::TextDecision::Bitmap,
                crate::ui::LayoutSetting::Vertical,
                crate::ui::ColumnsSetting::Auto,
                TILES,
                &mut HashSet::new()
            ),
            None
        );
        // No ring was cached, so a later snapshot with an active workspace
        // can still open one.
        let snap = snapshot(vec![toplevel(1, &[1], State::ACTIVATED, 30)], Some(1));
        assert_eq!(
            ring_step(
                &mut open,
                &snap,
                &snap.visible,
                Direction::Next,
                Scope::CurrentWorkspace,
                Palette::dark(),
                StyleProfile::default(),
                DEFAULT_ROWS,
                false,
                crate::text::TextDecision::Bitmap,
                crate::ui::LayoutSetting::Vertical,
                crate::ui::ColumnsSetting::Auto,
                TILES,
                &mut HashSet::new()
            ),
            Some(Handle(1))
        );
    }

    #[test]
    fn session_holds_while_workspace_and_selection_stay_valid() {
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::default(), 20),
            ],
            Some(1),
        );
        let mut open = None;
        ring_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        let open = open.expect("session opened");
        assert!(session_holds(&open, &snap));
    }

    #[test]
    fn session_ends_when_the_workspace_switches_mid_gesture() {
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::STICKY, 20),
            ],
            Some(1),
        );
        let mut open = None;
        ring_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        let open = open.expect("session opened");

        // Even a sticky selection (still switchable everywhere) is voided
        // by the switch: the list it came from is no longer the right one.
        let switched = snapshot(
            vec![
                toplevel(1, &[1], State::default(), 30),
                toplevel(2, &[1], State::STICKY, 20),
            ],
            Some(2),
        );
        assert!(!session_holds(&open, &switched));
    }

    #[test]
    fn session_ends_when_the_selected_window_closes() {
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::default(), 20),
            ],
            Some(1),
        );
        let mut open = None;
        ring_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        let open = open.expect("session opened");

        let closed = snapshot(vec![toplevel(1, &[1], State::default(), 30)], Some(1));
        assert!(!session_holds(&open, &closed));
    }

    #[test]
    fn session_ends_when_the_selected_window_moves_away() {
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::default(), 20),
            ],
            Some(1),
        );
        let mut open = None;
        ring_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        let open = open.expect("session opened");

        let moved = snapshot(
            vec![
                toplevel(1, &[1], State::default(), 30),
                toplevel(2, &[2], State::default(), 20),
            ],
            Some(1),
        );
        assert!(!session_holds(&open, &moved));
    }

    #[test]
    fn session_ends_when_the_selected_window_is_minimized() {
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::default(), 20),
            ],
            Some(1),
        );
        let mut open = None;
        ring_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        let open = open.expect("session opened");

        let minimized = snapshot(
            vec![
                toplevel(1, &[1], State::default(), 30),
                toplevel(2, &[1], State::MINIMIZED, 20),
            ],
            Some(1),
        );
        assert!(!session_holds(&open, &minimized));
    }

    #[test]
    fn session_holds_when_the_selection_parks_under_a_minimized_listing() {
        // The flag-on twin of the void pin above (minimized-listing
        // M2.1): a session whose frozen listing admits parked windows
        // holds when its selection parks mid-gesture (still there,
        // still listed), and commits to it.
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::default(), 20),
            ],
            Some(1),
        );
        let mut open = None;
        ring_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Listing {
                scope: Scope::CurrentWorkspace,
                minimized: true,
                display: None,
            },
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        let open = open.expect("session opened");
        assert_eq!(open.selected_handle(), Some(Handle(2)));

        let parked = snapshot(
            vec![
                toplevel(1, &[1], State::default(), 30),
                toplevel(2, &[1], State::MINIMIZED, 20),
            ],
            Some(1),
        );
        assert!(session_holds(&open, &parked));
        assert_eq!(commit_target(&open, &parked), Some(Handle(2)));
    }

    #[test]
    fn an_open_session_keeps_its_frozen_listing_across_a_settings_reload() {
        // Open with the flag off: the parked window is not on the card.
        // A mid-gesture "reload" hands the next step a flag-on listing:
        // an already-open session keeps the one it froze at open (the
        // scope philosophy), and the next open picks the new value up.
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::MINIMIZED, 20),
            ],
            Some(1),
        );
        let mut open = None;
        ring_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        assert_eq!(
            open.as_ref().expect("session opened").frozen,
            vec![Handle(1)]
        );
        // The reload lands; the open session ignores the new listing.
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Listing {
                scope: Scope::CurrentWorkspace,
                minimized: true,
                display: None,
            },
            false,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        assert_eq!(
            open.as_ref().expect("session still open").frozen,
            vec![Handle(1)]
        );
        // The next gesture opens fresh and picks the new value up: the
        // parked window lists after the live one.
        open = None;
        ring_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Previous,
            Listing {
                scope: Scope::CurrentWorkspace,
                minimized: true,
                display: None,
            },
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        assert_eq!(
            open.as_ref().expect("session reopened").frozen,
            vec![Handle(1), Handle(2)]
        );
    }

    #[test]
    fn session_ends_when_sticky_is_taken_off_the_selection() {
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                // Sticky, parked on workspace 2: eligible on 1 via sticky.
                toplevel(2, &[2], State::STICKY, 20),
            ],
            Some(1),
        );
        let mut open = None;
        ring_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        let open = open.expect("session opened");

        let unstickied = snapshot(
            vec![
                toplevel(1, &[1], State::default(), 30),
                toplevel(2, &[2], State::default(), 20),
            ],
            Some(1),
        );
        assert!(!session_holds(&open, &unstickied));
    }

    #[test]
    fn commit_targets_the_selection_while_it_stays_eligible() {
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::default(), 20),
            ],
            Some(1),
        );
        let mut open = None;
        ring_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        let open = open.expect("session opened");
        assert_eq!(commit_target(&open, &snap), Some(Handle(2)));
    }

    #[test]
    fn commit_skips_a_selection_that_left_the_workspace() {
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::default(), 20),
            ],
            Some(1),
        );
        let mut open = None;
        ring_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        let open = open.expect("session opened");

        let moved = snapshot(
            vec![
                toplevel(1, &[1], State::default(), 30),
                toplevel(2, &[2], State::default(), 20),
            ],
            Some(1),
        );
        assert_eq!(commit_target(&open, &moved), None);
    }

    #[test]
    fn a_click_selects_then_commits_the_clicked_row() {
        // The pure seam the pointer Click arm composes: the boundary's
        // captured handle → Ring::select, commit_target. Clicking the
        // last row commits that window, not the selection the keyboard
        // left.
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::default(), 20),
                toplevel(3, &[1], State::default(), 10),
            ],
            Some(1),
        );
        let mut open = None;
        ring_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        let mut open = open.expect("session opened");
        assert_eq!(open.ring.selected(), Some(Handle(2)));
        assert_eq!(open.ring.select(Handle(3)), Some(Handle(3)));
        assert_eq!(commit_target(&open, &snap), Some(Handle(3)));
    }

    #[test]
    fn a_click_on_a_window_the_ring_never_held_selects_nothing() {
        // The frozen ring is the session's truth: a handle it never held
        // (a window opened mid-gesture) cannot be clicked into the
        // session, and the flow stops at select: the prior selection is
        // never committed and the overlay stays.
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::default(), 20),
            ],
            Some(1),
        );
        let mut open = None;
        ring_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        let mut open = open.expect("session opened");
        assert_eq!(open.ring.select(Handle(4)), None);
        assert_eq!(open.ring.selected(), Some(Handle(2)));
    }

    #[test]
    fn a_click_on_a_window_that_died_after_render_commits_a_no_op_activation() {
        // Keyboard parity via commit_target: the frozen ring still holds
        // the handle, live state no longer does, so the commit activates
        // nothing (the daemon still hides the overlay and ends the
        // session).
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::default(), 20),
            ],
            Some(1),
        );
        let mut open = None;
        ring_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        let mut open = open.expect("session opened");
        assert_eq!(open.ring.select(Handle(2)), Some(Handle(2)));
        let closed = snapshot(vec![toplevel(1, &[1], State::default(), 30)], Some(1));
        assert_eq!(commit_target(&open, &closed), None);
    }

    #[test]
    fn a_click_captured_on_model_a_activates_as_window_across_a_same_batch_model_swap() {
        // The /ship NO-GO race, pinned at this seam. The press arrives
        // while the overlay shows model A; an input drained earlier in
        // the same batch (a Tab, a wheel notch) rebuilds the card as
        // model B (the same eligible list, shifted one row), before the
        // click drains. The user clicked A's row 0, Handle(1); whatever
        // the model has become by drain time, Handle(1) is the window
        // that must activate. (Run red against the row-addressed drain:
        // resolving row 0 against B selected Handle(9).)
        let snap = snapshot(
            vec![
                toplevel(9, &[1], State::default(), 40),
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::default(), 20),
                toplevel(3, &[1], State::default(), 10),
            ],
            Some(1),
        );
        let mut open = None;
        ring_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        let mut open = open.expect("session opened");

        // Event receipt against model A: the boundary resolves the press
        // to A's row 0 and captures its handle (Click { handle }), the
        // target fixed against the model the user saw.
        let model_a = overlay_model(&[1, 2, 3]);
        let click = model_a
            .rows
            .first()
            .and_then(|row| row.handle)
            .expect("content row");
        assert_eq!(click, Handle(1));

        // The same-batch swap happened: B's row 0 is Handle(9), the
        // window the user never chose. The captured handle crosses the
        // queue untouched (the drain never consults the model), and the
        // ring takes Handle(1) wherever B put it.
        let model_b = overlay_model(&[9, 1, 2]);
        assert_eq!(
            model_b.rows.first().and_then(|row| row.handle),
            Some(Handle(9))
        );
        assert_eq!(
            open.ring.select(click),
            Some(Handle(1)),
            "the click's target is fixed at event receipt; a same-batch model shift must not retarget it"
        );
        assert_eq!(commit_target(&open, &snap), Some(Handle(1)));
    }

    #[test]
    fn a_hover_crossing_captured_before_a_model_shift_selects_the_pre_shift_window() {
        // The hover door of the same race: the crossing is observed
        // while the overlay shows model A, an earlier-drained input has
        // already shifted the model to B, and a later Alt release
        // commits. The selection target is the handle captured at the
        // observation (A's row), never B's row under the cursor.
        let snap = snapshot(
            vec![
                toplevel(9, &[1], State::default(), 40),
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::default(), 20),
                toplevel(3, &[1], State::default(), 10),
            ],
            Some(1),
        );
        let mut open = None;
        ring_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        let mut open = open.expect("session opened");

        let model_a = overlay_model(&[1, 2, 3]);
        let model_b = overlay_model(&[9, 1, 2]);
        let mut hover = PointerHover::default();
        // Map-time contact seeds on A's row 2 without selecting; the
        // crossing onto A's row 0 captures Handle(1): the event-time
        // input, exactly as the boundary queues it.
        assert_eq!(hover.observe(Some(2)), None, "map-time contact seeds");
        let PointerInput::Hover { row, handle } = (PointerInput::Hover {
            row: Some(0),
            handle: model_a.rows.first().and_then(|row| row.handle),
        }) else {
            unreachable!("constructed as a Hover")
        };
        // Drain after the shift: the crossing fires, and the selection
        // follows the captured handle: B's row 0 (Handle(9)) is
        // irrelevant.
        assert_eq!(
            model_b.rows.first().and_then(|row| row.handle),
            Some(Handle(9))
        );
        assert_eq!(
            hover.observe(row),
            Some(0),
            "crossing onto A's row 0 fires the policy"
        );
        let handle = handle.expect("a content row captures its handle");
        assert_eq!(open.ring.select(handle), Some(Handle(1)));
        assert_eq!(commit_target(&open, &snap), Some(Handle(1)));
    }

    #[test]
    fn a_hover_crossing_onto_a_continuation_row_observes_but_selects_nothing() {
        // A continuation row (handle `None`) is a real row for the
        // crossing policy (last_row moves, so a later crossing onto a
        // content row still selects), but it never selects itself.
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(3, &[1], State::default(), 10),
            ],
            Some(1),
        );
        let mut open = None;
        ring_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        let mut open = open.expect("session opened");
        assert_eq!(open.ring.selected(), Some(Handle(3)));

        // Rows [h1, …, h3]: the middle slot is a continuation affordance.
        let model = OverlayModel {
            workspace: String::new(),
            rows: vec![
                RowModel {
                    handle: Some(Handle(1)),
                    ..RowModel::default()
                },
                RowModel::default(),
                RowModel {
                    handle: Some(Handle(3)),
                    ..RowModel::default()
                },
            ],
            ..OverlayModel::default()
        };
        let mut hover = PointerHover::default();
        assert_eq!(hover.observe(Some(2)), None, "map-time contact seeds");
        // The crossing onto the continuation row is observed (the
        // policy registers the row), but its missing handle selects
        // nothing, exactly as the drain's guard runs.
        let PointerInput::Hover { row, handle } = (PointerInput::Hover {
            row: Some(1),
            handle: model.rows.get(1).and_then(|row| row.handle),
        }) else {
            unreachable!("constructed as a Hover")
        };
        assert_eq!(hover.observe(row), Some(1), "crossing is observed");
        assert!(handle.is_none(), "continuation rows carry no handle");
        assert_eq!(
            open.ring.selected(),
            Some(Handle(3)),
            "selection stands where the keyboard left it"
        );
        // The observation counted: crossing back onto a content row
        // selects it.
        let PointerInput::Hover { row, handle } = (PointerInput::Hover {
            row: Some(0),
            handle: model.rows.first().and_then(|row| row.handle),
        }) else {
            unreachable!("constructed as a Hover")
        };
        assert_eq!(hover.observe(row), Some(0));
        assert_eq!(
            open.ring.select(handle.expect("content row")),
            Some(Handle(1))
        );
        assert_eq!(commit_target(&open, &snap), Some(Handle(1)));
    }

    #[test]
    fn a_number_selection_captured_on_model_a_activates_as_window_across_a_same_batch_model_swap() {
        // The keyboard twin of the click race, pinned at this seam. The
        // digit press arrives while the overlay shows model A; a wheel
        // notch drained earlier in the same batch rebuilds the card as
        // model B before the key press drains. The user addressed A's
        // row 2 (Handle(3)); whatever the model has become by drain
        // time, Handle(3) is the window that must activate. (Run red
        // against the row-addressed drain: resolving row 2 against B
        // selected Handle(2).)
        let snap = snapshot(
            vec![
                toplevel(9, &[1], State::default(), 40),
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::default(), 20),
                toplevel(3, &[1], State::default(), 10),
            ],
            Some(1),
        );
        let mut open = None;
        ring_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        let mut open = open.expect("session opened");

        // Event receipt against model A: the boundary resolves the
        // digit's row to A's row 2 and captures its handle (the
        // SelectHandle twin), the target fixed against the model the
        // user saw.
        let model_a = overlay_model(&[1, 2, 3]);
        let captured = model_a.rows.get(2).and_then(|row| row.handle);
        assert_eq!(captured, Some(Handle(3)));
        let mut gesture = Gesture::default();
        gesture.feed(GestureInput::Invoke(Direction::Next));
        assert_eq!(
            gesture.feed(GestureInput::Press {
                key: GestureKey::SelectHandle(captured),
                shift: false
            }),
            GestureOutput::Activate {
                handle: Some(Handle(3))
            }
        );

        // The same-batch swap happened: B's row 2 is Handle(2), the
        // window the user never chose. The captured handle crosses the
        // machine and the queue untouched (the drain never consults
        // the model), and the ring takes Handle(3) wherever B put it.
        let model_b = overlay_model(&[9, 1, 2]);
        assert_eq!(
            model_b.rows.get(2).and_then(|row| row.handle),
            Some(Handle(2))
        );
        assert_eq!(
            open.ring.select(captured.expect("content row")),
            Some(Handle(3)),
            "the Ctrl+N target is fixed at event receipt; a same-batch model shift must not retarget it"
        );
        assert_eq!(commit_target(&open, &snap), Some(Handle(3)));
    }

    #[test]
    fn a_number_activation_commits_that_row_and_spends_the_session() {
        // The seam the Ctrl+N `Activate` arm composes through the same
        // flow a pointer click takes: the boundary resolved row 2 to
        // Handle(3) at the press, the machine yields the handle,
        // Ring::select takes it, commit_target honors it, and the
        // daemon-side close() leaves a later Alt-release and Tab inert.
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::default(), 20),
                toplevel(3, &[1], State::default(), 10),
            ],
            Some(1),
        );
        let mut open = None;
        ring_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        let mut open = open.expect("session opened");

        let mut gesture = Gesture::default();
        gesture.feed(GestureInput::Invoke(Direction::Next));
        assert_eq!(
            gesture.feed(GestureInput::Press {
                key: GestureKey::SelectHandle(Some(Handle(3))),
                shift: false
            }),
            GestureOutput::Activate {
                handle: Some(Handle(3))
            }
        );
        // Daemon side: the captured handle selects, then commits.
        assert_eq!(open.ring.select(Handle(3)), Some(Handle(3)));
        assert_eq!(commit_target(&open, &snap), Some(Handle(3)));
        gesture.close();
        assert_eq!(
            gesture.feed(GestureInput::Modifiers { alt: false }),
            GestureOutput::Nothing,
            "a later Alt-release cannot re-commit"
        );
        assert_eq!(
            gesture.feed(GestureInput::Press {
                key: GestureKey::Tab,
                shift: false
            }),
            GestureOutput::Nothing,
            "a later Tab cannot reopen the spent session"
        );
    }

    #[test]
    fn an_out_of_range_number_activation_leaves_the_session_steppable() {
        // Ctrl+7 with two rows on screen: the boundary's event-time
        // resolution yields no handle (row 6 is past the model's end),
        // so the output's `None` no-ops at the daemon exactly as an
        // off-model click stops: the selection and the session are
        // untouched, and a following Tab still steps.
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::default(), 20),
            ],
            Some(1),
        );
        let mut open = None;
        ring_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        let open = open.expect("session opened");
        assert_eq!(open.ring.selected(), Some(Handle(2)));

        let mut gesture = Gesture::default();
        gesture.feed(GestureInput::Invoke(Direction::Next));
        assert_eq!(
            gesture.feed(GestureInput::Press {
                key: GestureKey::SelectHandle(None),
                shift: false
            }),
            GestureOutput::Activate { handle: None }
        );
        // No handle means nothing was selected: the frozen selection
        // stands and the session is still open for a Tab.
        assert_eq!(open.ring.selected(), Some(Handle(2)));
        assert_eq!(
            gesture.feed(GestureInput::Press {
                key: GestureKey::Tab,
                shift: false
            }),
            GestureOutput::Step(Direction::Next)
        );
    }

    #[test]
    fn a_number_activation_on_a_continuation_row_no_ops_with_the_session_intact() {
        // A continuation row exists on screen but carries no handle:
        // not addressable by any input. The digit addressing it resolves
        // to `None` at the boundary, the `None` flows through the
        // machine, and the daemon's guard leaves the session and the
        // selection exactly as they were.
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(3, &[1], State::default(), 10),
            ],
            Some(1),
        );
        let mut open = None;
        ring_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        let open = open.expect("session opened");
        assert_eq!(open.ring.selected(), Some(Handle(3)));

        // Rows [h1, …, h3]: the middle slot is a continuation affordance.
        let model = OverlayModel {
            workspace: String::new(),
            rows: vec![
                RowModel {
                    handle: Some(Handle(1)),
                    ..RowModel::default()
                },
                RowModel::default(),
                RowModel {
                    handle: Some(Handle(3)),
                    ..RowModel::default()
                },
            ],
            ..OverlayModel::default()
        };
        let mut gesture = Gesture::default();
        gesture.feed(GestureInput::Invoke(Direction::Next));
        assert_eq!(
            gesture.feed(GestureInput::Press {
                key: GestureKey::SelectHandle(model.rows.get(1).and_then(|row| row.handle)),
                shift: false
            }),
            GestureOutput::Activate { handle: None }
        );
        assert_eq!(
            open.ring.selected(),
            Some(Handle(3)),
            "the selection stands where the keyboard left it"
        );
        assert!(
            gesture.showing(),
            "the session survives the unaddressable row"
        );
    }

    #[test]
    fn a_number_activation_on_a_row_the_ring_never_held_selects_nothing() {
        // A window opened mid-gesture can render onto the model but
        // never enters the frozen ring: Ctrl+N addressing its row stops
        // at Ring::select: the prior selection is never committed and
        // the overlay stays (the session-freeze philosophy, shared with
        // the click path).
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::default(), 20),
            ],
            Some(1),
        );
        let mut open = None;
        ring_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        let mut open = open.expect("session opened");
        assert_eq!(open.ring.select(Handle(4)), None);
        assert_eq!(open.ring.selected(), Some(Handle(2)));
    }

    #[test]
    fn a_hover_crossing_moves_the_selection_to_the_hovered_row() {
        // The pure seam the pointer Hover arm composes: crossing →
        // Ring::select. The cursor seeds on row 2 at map (no steal of
        // the MRU step target), crosses to row 3, and the selection
        // follows: a later commit targets the hovered window.
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::default(), 20),
                toplevel(3, &[1], State::default(), 10),
            ],
            Some(1),
        );
        let mut open = None;
        ring_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        let mut open = open.expect("session opened");
        let mut hover = PointerHover::default();
        assert_eq!(hover.observe(Some(2)), None, "map-time contact seeds");
        assert_eq!(hover.observe(Some(3)), Some(3));
        assert_eq!(open.ring.select(Handle(3)), Some(Handle(3)));
        assert_eq!(commit_target(&open, &snap), Some(Handle(3)));
    }

    #[test]
    fn a_hover_on_a_window_the_ring_never_held_moves_nothing() {
        // The crossing is observed, but the frozen ring is the session's
        // truth: a window opened mid-gesture is not hoverable into it,
        // and the selection stays where the keyboard left it.
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::default(), 20),
            ],
            Some(1),
        );
        let mut open = None;
        ring_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        let mut open = open.expect("session opened");
        let mut hover = PointerHover::default();
        assert_eq!(hover.observe(Some(2)), None, "map-time contact seeds");
        assert_eq!(
            hover.observe(Some(4)),
            Some(4),
            "crossing onto the new window"
        );
        assert_eq!(open.ring.select(Handle(4)), None);
        assert_eq!(open.ring.selected(), Some(Handle(2)));
    }

    #[test]
    fn quick_toggle_targets_the_mru_second_window() {
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::default(), 20),
                toplevel(3, &[1], State::default(), 10),
            ],
            Some(1),
        );
        assert_eq!(
            quick_toggle_target(&snap, Scope::CurrentWorkspace),
            Some(Handle(2))
        );
    }

    #[test]
    fn quick_toggle_with_fewer_than_two_eligible_windows_targets_nothing() {
        let one = snapshot(vec![toplevel(1, &[1], State::ACTIVATED, 30)], Some(1));
        assert_eq!(quick_toggle_target(&one, Scope::CurrentWorkspace), None);
        let none = snapshot(vec![], Some(1));
        assert_eq!(quick_toggle_target(&none, Scope::CurrentWorkspace), None);
    }

    #[test]
    fn quick_toggle_respects_the_workspace_scope() {
        // Handle 2 lives on workspace 2: outside the CurrentWorkspace
        // list, and under All it follows the invoking workspace's group
        // (workspace-order, 2026-11-14): with two windows on workspace 1
        // the toggle target is that workspace's MRU-second (3), not the
        // globally more recent 2.
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[2], State::default(), 20),
                toplevel(3, &[1], State::default(), 10),
            ],
            Some(1),
        );
        assert_eq!(quick_toggle_target(&snap, Scope::All), Some(Handle(3)));
        assert_eq!(
            quick_toggle_target(&snap, Scope::CurrentWorkspace),
            Some(Handle(3))
        );
        // One window on the invoking workspace: under All the target
        // crosses to the other workspace's front; under
        // CurrentWorkspace there is nothing to toggle to.
        let lone = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[2], State::default(), 20),
            ],
            Some(1),
        );
        assert_eq!(quick_toggle_target(&lone, Scope::All), Some(Handle(2)));
        assert_eq!(quick_toggle_target(&lone, Scope::CurrentWorkspace), None);
    }

    #[test]
    fn quick_toggle_skips_minimized_windows() {
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                // The MRU-second, but minimized: not a toggle target.
                toplevel(2, &[1], State::MINIMIZED, 20),
                toplevel(3, &[1], State::default(), 10),
            ],
            Some(1),
        );
        assert_eq!(
            quick_toggle_target(&snap, Scope::CurrentWorkspace),
            Some(Handle(3))
        );
    }

    #[test]
    fn quick_toggle_targets_a_parked_window_when_the_listing_admits_it() {
        // The flag-on twin of the skip pin above (minimized-listing
        // M2.1): with one live window the parked MRU-second is the
        // toggle target, and with a live second window the parked one
        // never jumps the live run, whatever its recency.
        let lone_live = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::MINIMIZED, 20),
            ],
            Some(1),
        );
        assert_eq!(
            quick_toggle_target(
                &lone_live,
                Listing {
                    scope: Scope::CurrentWorkspace,
                    minimized: true,
                    display: None,
                }
            ),
            Some(Handle(2))
        );
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::MINIMIZED, 20),
                toplevel(3, &[1], State::default(), 10),
            ],
            Some(1),
        );
        assert_eq!(
            quick_toggle_target(
                &snap,
                Listing {
                    scope: Scope::CurrentWorkspace,
                    minimized: true,
                    display: None,
                }
            ),
            Some(Handle(3))
        );
    }

    #[test]
    fn quick_toggle_without_an_active_workspace_targets_nothing() {
        let snap = snapshot(vec![toplevel(1, &[1], State::ACTIVATED, 30)], None);
        assert_eq!(quick_toggle_target(&snap, Scope::CurrentWorkspace), None);
    }

    /// Like [`toplevel`], with the app under test's choosing.
    fn app_toplevel(
        handle: u64,
        app: &str,
        workspaces: &[u64],
        state: State,
        last_activated: u64,
    ) -> Toplevel {
        Toplevel {
            app_id: app.to_string(),
            ..toplevel(handle, workspaces, state, last_activated)
        }
    }

    /// Editor windows 1, 3, 4 with a browser interleaved by MRU: a same-app
    /// session on "editor" must never let the browser surface.
    fn same_app_snapshot() -> Snapshot {
        snapshot(
            vec![
                app_toplevel(1, "editor", &[1], State::ACTIVATED, 40),
                app_toplevel(2, "browser", &[1], State::default(), 35),
                app_toplevel(3, "editor", &[1], State::default(), 30),
                app_toplevel(4, "editor", &[1], State::default(), 20),
            ],
            Some(1),
        )
    }

    #[test]
    fn same_app_first_press_selects_the_apps_mru_second_window() {
        let snap = same_app_snapshot();
        let mut open = None;
        assert_eq!(
            session_step(
                &mut open,
                &snap,
                &snap.visible,
                Direction::Next,
                Scope::CurrentWorkspace,
                true,
                Palette::dark(),
                StyleProfile::default(),
                DEFAULT_ROWS,
                false,
                crate::text::TextDecision::Bitmap,
                crate::ui::LayoutSetting::Vertical,
                crate::ui::ColumnsSetting::Auto,
                TILES,
                &mut HashSet::new()
            ),
            Some(Handle(3)),
            "the browser never enters the ring; the app's own MRU-second lands first"
        );
        let session = open.expect("same-app session opened");
        assert_eq!(session.app.as_deref(), Some("editor"));
        assert_eq!(session.listing.scope, Scope::CurrentWorkspace);
    }

    #[test]
    fn same_app_first_previous_press_wraps_to_the_apps_least_recent_window() {
        let snap = same_app_snapshot();
        let mut open = None;
        assert_eq!(
            session_step(
                &mut open,
                &snap,
                &snap.visible,
                Direction::Previous,
                Scope::CurrentWorkspace,
                true,
                Palette::dark(),
                StyleProfile::default(),
                DEFAULT_ROWS,
                false,
                crate::text::TextDecision::Bitmap,
                crate::ui::LayoutSetting::Vertical,
                crate::ui::ColumnsSetting::Auto,
                TILES,
                &mut HashSet::new()
            ),
            Some(Handle(4))
        );
    }

    #[test]
    fn same_app_presses_walk_only_the_apps_windows() {
        let snap = same_app_snapshot();
        let mut open = None;
        let steps = [
            (Direction::Next, Some(Handle(3))),
            (Direction::Next, Some(Handle(4))),
            (Direction::Next, Some(Handle(1))),
            (Direction::Previous, Some(Handle(4))),
        ];
        for (direction, expected) in steps {
            assert_eq!(
                session_step(
                    &mut open,
                    &snap,
                    &snap.visible,
                    direction,
                    Scope::CurrentWorkspace,
                    true,
                    Palette::dark(),
                    StyleProfile::default(),
                    DEFAULT_ROWS,
                    false,
                    crate::text::TextDecision::Bitmap,
                    crate::ui::LayoutSetting::Vertical,
                    crate::ui::ColumnsSetting::Auto,
                    TILES,
                    &mut HashSet::new()
                ),
                expected
            );
        }
    }

    // --- The all-windows bypass (all-windows A1.3, 2026-11-14) -----------

    /// The bypass fixture: workspace 1 ("code") active and isolated by
    /// config, holding two windows, with two more on workspace 2 the
    /// rules would hide.
    fn isolated_snapshot() -> Snapshot {
        Snapshot {
            workspaces: vec![
                switcher::Workspace {
                    id: WorkspaceId(1),
                    name: "code".to_owned(),
                    coordinates: vec![1],
                    outputs: HashSet::new(),
                },
                switcher::Workspace {
                    id: WorkspaceId(2),
                    name: "web".to_owned(),
                    coordinates: vec![2],
                    outputs: HashSet::new(),
                },
            ],
            ..snapshot(
                vec![
                    toplevel(1, &[1], State::ACTIVATED, 40),
                    toplevel(2, &[1], State::default(), 30),
                    toplevel(3, &[2], State::default(), 20),
                    toplevel(4, &[2], State::default(), 10),
                ],
                Some(1),
            )
        }
    }

    /// A three-workspace snapshot whose recency interleaves the
    /// workspaces: invoked from "code" (the coordinates-middle one:
    /// "chat" sorts first, "web" last) with a workspace-less window more
    /// recent than every non-invoking window, so flat MRU order
    /// (1, 7, 2, 3, 4, 5, 6) and the grouped order disagree.
    fn grouped_all_snapshot() -> Snapshot {
        Snapshot {
            workspaces: vec![
                switcher::Workspace {
                    id: WorkspaceId(1),
                    name: "code".to_owned(),
                    coordinates: vec![1],
                    outputs: HashSet::new(),
                },
                switcher::Workspace {
                    id: WorkspaceId(2),
                    name: "web".to_owned(),
                    coordinates: vec![2],
                    outputs: HashSet::new(),
                },
                switcher::Workspace {
                    id: WorkspaceId(3),
                    name: "chat".to_owned(),
                    coordinates: vec![0],
                    outputs: HashSet::new(),
                },
            ],
            ..snapshot(
                vec![
                    toplevel(1, &[1], State::ACTIVATED, 40),
                    toplevel(3, &[1], State::default(), 30),
                    toplevel(6, &[1], State::default(), 15),
                    toplevel(4, &[3], State::default(), 25),
                    toplevel(2, &[2], State::default(), 35),
                    toplevel(5, &[2], State::default(), 20),
                    toplevel(7, &[], State::default(), 38),
                ],
                Some(1),
            )
        }
    }

    /// Config that isolates workspace "code".
    fn isolated_settings() -> crate::settings::Settings {
        crate::settings::Settings {
            workspaces: vec![crate::settings::WorkspaceRule {
                reference: crate::settings::WorkspaceRef::Name("code".to_owned()),
                isolated: true,
            }],
            ..crate::settings::Settings::default()
        }
    }

    #[test]
    fn resolve_scope_reads_the_minimized_flag_from_settings() {
        // The flag resolves beside the scope from the same settings read
        // (minimized-listing M2.1) and rides the session with it: off by
        // default, on only when the setting says so.
        let snap = isolated_snapshot();
        let mut settings = isolated_settings();
        assert_eq!(
            resolve_scope(&snap, &settings, None),
            Listing::from(Scope::CurrentWorkspace)
        );
        settings.show_minimized = true;
        assert_eq!(
            resolve_scope(&snap, &settings, None),
            Listing {
                scope: Scope::CurrentWorkspace,
                minimized: true,
                display: None,
            }
        );
    }

    #[test]
    fn all_windows_open_lists_workspace_major() {
        let snap = isolated_snapshot();
        // The isolation is on record and resolve_scope obeys it: the
        // rules the bypass ignores. The all-windows invoke forces
        // Scope::All into the open, so the ring widens anyway. On this
        // fixture recency and the grouped order agree ([1, 2, 3, 4]).
        assert_eq!(
            resolve_scope(&snap, &isolated_settings(), None).scope,
            Scope::CurrentWorkspace
        );
        let mut open = None;
        assert_eq!(
            session_step(
                &mut open,
                &snap,
                &snap.visible,
                Direction::Next,
                Scope::All,
                false,
                Palette::dark(),
                StyleProfile::default(),
                DEFAULT_ROWS,
                false,
                crate::text::TextDecision::Bitmap,
                crate::ui::LayoutSetting::Vertical,
                crate::ui::ColumnsSetting::Auto,
                TILES,
                &mut HashSet::new()
            ),
            Some(Handle(2)),
            "the opening press lands on the MRU-second window, cross-workspace"
        );
        let session = open.expect("all-windows session opened");
        assert_eq!(session.listing.scope, Scope::All);
        assert_eq!(
            session.ring.handles().to_vec(),
            vec![Handle(1), Handle(2), Handle(3), Handle(4)]
        );

        // Where the two orders disagree, the open builds the grouped one
        // (workspace-order, 2026-11-14): "code"'s windows first (MRU
        // within), then "chat" and "web" in coordinates order (MRU
        // within each), the workspace-less window last despite being
        // globally second-most-recent. The flat MRU run
        // (1, 7, 2, 3, 4, 5, 6) is what dies here.
        let grouped = grouped_all_snapshot();
        let mut open = None;
        assert_eq!(
            session_step(
                &mut open,
                &grouped,
                &grouped.visible,
                Direction::Next,
                Scope::All,
                false,
                Palette::dark(),
                StyleProfile::default(),
                DEFAULT_ROWS,
                false,
                crate::text::TextDecision::Bitmap,
                crate::ui::LayoutSetting::Vertical,
                crate::ui::ColumnsSetting::Auto,
                TILES,
                &mut HashSet::new()
            ),
            Some(Handle(3)),
            "the opening press lands on the invoking workspace's MRU-second"
        );
        let session = open.expect("all-windows session opened");
        assert_eq!(session.listing.scope, Scope::All);
        assert_eq!(
            session.ring.handles().to_vec(),
            vec![
                Handle(1),
                Handle(3),
                Handle(6),
                Handle(4),
                Handle(2),
                Handle(5),
                Handle(7)
            ],
            "invoking workspace MRU, then chat (coordinates-first) and web, workspace-less last"
        );
    }

    #[test]
    fn grouped_open_under_all_builds_the_tree_on_the_grouped_order() {
        // The grouped open path must thread the snapshot's workspace list
        // into Grouping::new, not only the flat ring's eligible call: on
        // the interleaved fixture the tree's rows list in the grouped
        // order (every window its own app here, app.{handle}, so all
        // rows are leaves).
        let snap = grouped_all_snapshot();
        let mut open = None;
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::All,
            false,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            true,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        let session = open.expect("grouped all-windows session opened");
        let rows: Vec<Handle> = session
            .tree
            .expect("grouped session carries a tree")
            .rows()
            .iter()
            .map(|row| row.handle)
            .collect();
        assert_eq!(
            rows,
            vec![
                Handle(1),
                Handle(3),
                Handle(6),
                Handle(4),
                Handle(2),
                Handle(5),
                Handle(7)
            ]
        );
    }

    #[test]
    fn quick_toggle_matches_the_all_open_press_on_a_grouped_snapshot() {
        // Quick-tap parity rides the shared ordering by construction: the
        // toggle's target is the eligible list's second entry and the
        // opening press lands on the frozen ring's second entry: the
        // same list, so they agree wherever the orders disagree. The pin
        // keeps that true.
        let snap = grouped_all_snapshot();
        let mut open = None;
        let press = session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::All,
            false,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        assert_eq!(press, Some(Handle(3)));
        assert_eq!(quick_toggle_target(&snap, Scope::All), press);
    }

    #[test]
    fn plain_cycle_open_on_the_isolated_workspace_stays_workspace_scoped() {
        let snap = isolated_snapshot();
        let settings = isolated_settings();
        // The regression pin: the plain Alt+Tab path consults
        // resolve_scope, and on the isolated workspace it stays narrow:
        // the bypass widens only itself.
        let scope = resolve_scope(&snap, &settings, None);
        assert_eq!(scope.scope, Scope::CurrentWorkspace);
        let mut open = None;
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            scope,
            false,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        let session = open.expect("plain session opened");
        assert_eq!(session.listing.scope, Scope::CurrentWorkspace);
        assert_eq!(
            session.ring.handles().to_vec(),
            vec![Handle(1), Handle(2)],
            "workspace 2's windows never enter the plain ring"
        );
    }

    #[test]
    fn commit_target_under_an_all_session_selects_a_cross_workspace_window() {
        let snap = isolated_snapshot();
        let mut open = None;
        // Previous wraps to the MRU-last window: workspace 2's least
        // recent. Committing it needs nothing new: switchable under
        // Scope::All already crosses workspaces.
        assert_eq!(
            session_step(
                &mut open,
                &snap,
                &snap.visible,
                Direction::Previous,
                Scope::All,
                false,
                Palette::dark(),
                StyleProfile::default(),
                DEFAULT_ROWS,
                false,
                crate::text::TextDecision::Bitmap,
                crate::ui::LayoutSetting::Vertical,
                crate::ui::ColumnsSetting::Auto,
                TILES,
                &mut HashSet::new()
            ),
            Some(Handle(4))
        );
        let session = open.expect("all-windows session opened");
        assert_eq!(commit_target(&session, &snap), Some(Handle(4)));
    }

    #[test]
    fn invoke_step_pins_each_invoke_to_its_step() {
        // The serve loop's own decision, extracted so it can be pinned
        // (the loop itself needs a live Wayland session and stays
        // VM-gated): the direction rides the command, only CycleApp
        // narrows a fresh session to the current app, and only CycleAll
        // forces a fresh session's scope past the workspace rules: the
        // plain cycles leave the scope to resolve_scope, and QuickToggle
        // owns no step at all.
        for (command, direction, same_app, scope_override) in [
            (
                ipc::Invoke::Cycle(Direction::Next),
                Direction::Next,
                false,
                None,
            ),
            (
                ipc::Invoke::Cycle(Direction::Previous),
                Direction::Previous,
                false,
                None,
            ),
            (
                ipc::Invoke::CycleApp(Direction::Next),
                Direction::Next,
                true,
                None,
            ),
            (
                ipc::Invoke::CycleAll(Direction::Next),
                Direction::Next,
                false,
                Some(Scope::All),
            ),
            (
                ipc::Invoke::CycleAll(Direction::Previous),
                Direction::Previous,
                false,
                Some(Scope::All),
            ),
        ] {
            let step = invoke_step(command).expect("a cycle invoke owns a step");
            assert_eq!(step.direction, direction, "{command:?}");
            assert_eq!(step.same_app, same_app, "{command:?}");
            assert_eq!(step.scope_override, scope_override, "{command:?}");
        }
        assert!(invoke_step(ipc::Invoke::QuickToggle).is_none());
    }

    #[test]
    fn same_app_with_fewer_than_two_app_windows_is_a_silent_no_op() {
        let snap = snapshot(
            vec![
                app_toplevel(1, "editor", &[1], State::ACTIVATED, 30),
                app_toplevel(2, "browser", &[1], State::default(), 20),
            ],
            Some(1),
        );
        let mut open = None;
        assert_eq!(
            session_step(
                &mut open,
                &snap,
                &snap.visible,
                Direction::Next,
                Scope::CurrentWorkspace,
                true,
                Palette::dark(),
                StyleProfile::default(),
                DEFAULT_ROWS,
                false,
                crate::text::TextDecision::Bitmap,
                crate::ui::LayoutSetting::Vertical,
                crate::ui::ColumnsSetting::Auto,
                TILES,
                &mut HashSet::new()
            ),
            None
        );
        assert!(open.is_none(), "no session, no overlay");
    }

    #[test]
    fn same_app_without_an_anchorable_window_opens_nothing() {
        let snap = snapshot(
            vec![
                app_toplevel(1, "", &[1], State::ACTIVATED, 30),
                app_toplevel(2, "", &[1], State::default(), 20),
            ],
            Some(1),
        );
        let mut open = None;
        assert_eq!(
            session_step(
                &mut open,
                &snap,
                &snap.visible,
                Direction::Next,
                Scope::CurrentWorkspace,
                true,
                Palette::dark(),
                StyleProfile::default(),
                DEFAULT_ROWS,
                false,
                crate::text::TextDecision::Bitmap,
                crate::ui::LayoutSetting::Vertical,
                crate::ui::ColumnsSetting::Auto,
                TILES,
                &mut HashSet::new()
            ),
            None
        );
        assert!(open.is_none());
    }

    #[test]
    fn same_app_session_keeps_its_frozen_anchor_when_reinvoked() {
        let snap = same_app_snapshot();
        let mut open = None;
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            true,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );

        // Mid-gesture, focus moves to the browser: the next press must
        // step the frozen editor ring, never re-anchor on the browser.
        let refocused = snapshot(
            vec![
                app_toplevel(2, "browser", &[1], State::ACTIVATED, 50),
                app_toplevel(1, "editor", &[1], State::default(), 40),
                app_toplevel(3, "editor", &[1], State::default(), 30),
                app_toplevel(4, "editor", &[1], State::default(), 20),
            ],
            Some(1),
        );
        assert_eq!(
            session_step(
                &mut open,
                &refocused,
                &refocused.visible,
                Direction::Next,
                Scope::CurrentWorkspace,
                true,
                Palette::dark(),
                StyleProfile::default(),
                DEFAULT_ROWS,
                false,
                crate::text::TextDecision::Bitmap,
                crate::ui::LayoutSetting::Vertical,
                crate::ui::ColumnsSetting::Auto,
                TILES,
                &mut HashSet::new()
            ),
            Some(Handle(4))
        );
        assert_eq!(
            open.as_ref().expect("session survives").app.as_deref(),
            Some("editor")
        );
    }

    #[test]
    fn plain_presses_step_an_open_same_app_ring() {
        // Once the same-app session is open, any invoke steps its frozen
        // ring, including a plain Alt+Tab press.
        let snap = same_app_snapshot();
        let mut open = None;
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            true,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        assert_eq!(
            session_step(
                &mut open,
                &snap,
                &snap.visible,
                Direction::Next,
                Scope::CurrentWorkspace,
                false,
                Palette::dark(),
                StyleProfile::default(),
                DEFAULT_ROWS,
                false,
                crate::text::TextDecision::Bitmap,
                crate::ui::LayoutSetting::Vertical,
                crate::ui::ColumnsSetting::Auto,
                TILES,
                &mut HashSet::new()
            ),
            Some(Handle(4))
        );
    }

    #[test]
    fn same_app_presses_step_an_open_plain_ring() {
        // And the mirror image: a same-app press during a plain session
        // steps that session's ring instead of re-anchoring.
        let snap = same_app_snapshot();
        let mut open = None;
        assert_eq!(
            session_step(
                &mut open,
                &snap,
                &snap.visible,
                Direction::Next,
                Scope::CurrentWorkspace,
                false,
                Palette::dark(),
                StyleProfile::default(),
                DEFAULT_ROWS,
                false,
                crate::text::TextDecision::Bitmap,
                crate::ui::LayoutSetting::Vertical,
                crate::ui::ColumnsSetting::Auto,
                TILES,
                &mut HashSet::new()
            ),
            Some(Handle(2)),
            "a plain session steps the full ring: the global MRU-second"
        );
        assert_eq!(
            session_step(
                &mut open,
                &snap,
                &snap.visible,
                Direction::Next,
                Scope::CurrentWorkspace,
                true,
                Palette::dark(),
                StyleProfile::default(),
                DEFAULT_ROWS,
                false,
                crate::text::TextDecision::Bitmap,
                crate::ui::LayoutSetting::Vertical,
                crate::ui::ColumnsSetting::Auto,
                TILES,
                &mut HashSet::new()
            ),
            Some(Handle(3)),
            "the frozen plain ring keeps walking; the anchor never applies"
        );
        assert_eq!(open.as_ref().expect("session survives").app, None);
    }

    #[test]
    fn same_app_commit_validates_against_the_full_snapshot() {
        // The session ring is filtered; commit validation is not. Under
        // All, a cross-workspace window of the anchored app commits.
        let snap = snapshot(
            vec![
                app_toplevel(1, "editor", &[1], State::ACTIVATED, 30),
                app_toplevel(2, "editor", &[2], State::default(), 20),
                app_toplevel(3, "browser", &[1], State::default(), 10),
            ],
            Some(1),
        );
        let mut open = None;
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::All,
            true,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        let open = open.expect("same-app session opened");
        assert_eq!(commit_target(&open, &snap), Some(Handle(2)));
    }

    #[test]
    fn same_app_session_voids_when_its_selection_minimizes() {
        // Session validity runs against the full snapshot under the
        // session's scope, exactly like a plain session.
        let snap = same_app_snapshot();
        let mut open = None;
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            true,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        let open = open.expect("same-app session opened");

        let minimized = snapshot(
            vec![
                app_toplevel(1, "editor", &[1], State::default(), 40),
                app_toplevel(2, "browser", &[1], State::default(), 35),
                app_toplevel(3, "editor", &[1], State::MINIMIZED, 30),
                app_toplevel(4, "editor", &[1], State::default(), 20),
            ],
            Some(1),
        );
        assert!(!session_holds(&open, &minimized));
    }

    #[test]
    fn idle_deadline_closes_only_when_alt_is_not_held() {
        assert!(should_close(true, false, false));
        assert!(!should_close(true, false, true));
        assert!(!should_close(false, false, false));
    }

    #[test]
    fn hard_deadline_closes_even_while_alt_is_held() {
        assert!(should_close(true, true, true));
        assert!(should_close(false, true, true));
    }

    #[test]
    fn ring_step_under_all_lists_workspace_major() {
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 40),
                // On workspace 2: excluded by CurrentWorkspace, and under
                // All it waits behind the invoking workspace's group even
                // though it is globally more recent than handle 3
                // (workspace-order, 2026-11-14).
                toplevel(2, &[2], State::default(), 30),
                toplevel(3, &[1], State::default(), 20),
            ],
            Some(1),
        );
        let mut open = None;
        assert_eq!(
            ring_step(
                &mut open,
                &snap,
                &snap.visible,
                Direction::Next,
                Scope::All,
                Palette::dark(),
                StyleProfile::default(),
                DEFAULT_ROWS,
                false,
                crate::text::TextDecision::Bitmap,
                crate::ui::LayoutSetting::Vertical,
                crate::ui::ColumnsSetting::Auto,
                TILES,
                &mut HashSet::new()
            ),
            Some(Handle(3))
        );
        assert_eq!(
            ring_step(
                &mut open,
                &snap,
                &snap.visible,
                Direction::Next,
                Scope::All,
                Palette::dark(),
                StyleProfile::default(),
                DEFAULT_ROWS,
                false,
                crate::text::TextDecision::Bitmap,
                crate::ui::LayoutSetting::Vertical,
                crate::ui::ColumnsSetting::Auto,
                TILES,
                &mut HashSet::new()
            ),
            Some(Handle(2))
        );
        assert_eq!(
            ring_step(
                &mut open,
                &snap,
                &snap.visible,
                Direction::Next,
                Scope::All,
                Palette::dark(),
                StyleProfile::default(),
                DEFAULT_ROWS,
                false,
                crate::text::TextDecision::Bitmap,
                crate::ui::LayoutSetting::Vertical,
                crate::ui::ColumnsSetting::Auto,
                TILES,
                &mut HashSet::new()
            ),
            Some(Handle(1))
        );
    }

    #[test]
    fn commit_of_a_cross_workspace_selection_validates_under_all_only() {
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[2], State::default(), 20),
            ],
            Some(1),
        );
        let mut open = None;
        ring_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::All,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        let open = open.expect("session opened");
        // The selection lives on workspace 2; under All that is commitable.
        assert_eq!(commit_target(&open, &snap), Some(Handle(2)));

        // The same selection under the v1 scope is not switchable, and a
        // CurrentWorkspace session could never hold it in the first place.
        let confined = Switch {
            ring: open.ring.clone(),
            workspace: WorkspaceId(1),
            workspace_label: String::new(),
            listing: Listing::from(Scope::CurrentWorkspace),
            domain: vec![WorkspaceId(1)],
            app: None,
            palette: Palette::dark(),
            rows: DEFAULT_ROWS,
            grouping: false,
            layout: crate::ui::LayoutSetting::Vertical,
            columns: crate::ui::ColumnsSetting::Auto,
            tiles: TILES,
            width_floor: None,
            width_ceil: None,
            show_hint_numbers: true,
            scrollbar: true,
            glass: crate::ui::GlassSetting::Auto,
            frosted: false,
            scale: crate::wayland::RENDER_SCALE_FLOOR,
            display: None,
            tree: None,
            tree_sel: 0,
            query: String::new(),
            filtered: None,
            frozen: Vec::new(),
            hovered: None,
            visible: Vec::new(),
            profile: StyleProfile::default(),
            text: crate::text::TextDecision::Bitmap,
            viewport: None,
            scrolled: None,
        };
        assert_eq!(commit_target(&confined, &snap), None);
    }

    #[test]
    fn a_session_opens_with_no_carried_window() {
        // The sticky window is gesture-scoped state: sessions are built
        // fresh with `viewport: None`, so every gesture opens
        // top-aligned on the MRU head and never inherits the previous
        // gesture's window.
        let snap = snapshot(
            (1..=15)
                .map(|handle| toplevel(handle, &[1], State::default(), 16 - handle))
                .collect(),
            Some(1),
        );
        let mut open = None;
        ring_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::All,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        assert!(
            open.as_ref().is_some_and(|open| open.viewport.is_none()),
            "a fresh session must open unwindowed"
        );
    }

    #[test]
    fn session_voids_on_a_workspace_switch_under_both_scopes() {
        // A sticky window stays switchable everywhere, so only the premise
        // break (the workspace switch) can end these sessions.
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::STICKY, 20),
            ],
            Some(1),
        );
        let switched = snapshot(
            vec![
                toplevel(1, &[1], State::default(), 30),
                toplevel(2, &[1], State::STICKY, 20),
            ],
            Some(2),
        );
        for scope in [Scope::CurrentWorkspace, Scope::All] {
            let mut open = None;
            ring_step(
                &mut open,
                &snap,
                &snap.visible,
                Direction::Next,
                scope,
                Palette::dark(),
                StyleProfile::default(),
                DEFAULT_ROWS,
                false,
                crate::text::TextDecision::Bitmap,
                crate::ui::LayoutSetting::Vertical,
                crate::ui::ColumnsSetting::Auto,
                TILES,
                &mut HashSet::new(),
            );
            let open = open.expect("session opened");
            assert!(session_holds(&open, &snap), "holds under {scope:?}");
            assert!(!session_holds(&open, &switched), "voids under {scope:?}");
        }
    }

    #[test]
    fn a_session_survives_another_workspace_becoming_visible() {
        // One active workspace per output: a gesture opened while the
        // keyboard sat on workspace 1 must not void when the compositor
        // reports workspace 2 as another output's active workspace.
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::default(), 20),
            ],
            Some(1),
        );
        let mut two_displays = snap.clone();
        two_displays.visible = vec![WorkspaceId(2), WorkspaceId(1)];
        let mut open = None;
        ring_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        let open = open.expect("session opened");
        assert!(!snap.visible.contains(&WorkspaceId(2)));
        assert!(session_holds(&open, &two_displays));
    }

    #[test]
    fn a_session_commits_a_window_on_any_visible_workspace() {
        // The keyboard sits on workspace 1, but workspace 2 is the other
        // display's active workspace: its window is on the card and a
        // commit reaches it.
        let mut snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[2], State::default(), 20),
            ],
            Some(1),
        );
        snap.visible = vec![WorkspaceId(1), WorkspaceId(2)];
        let mut open = None;
        let selected = ring_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        let open = open.expect("session opened");
        assert_eq!(selected, Some(Handle(2)));
        assert_eq!(commit_target(&open, &snap), Some(Handle(2)));
    }

    #[test]
    fn resolve_scope_applies_settings_for_the_active_workspace() {
        let snap = Snapshot {
            toplevels: Vec::new(),
            workspaces: vec![crate::switcher::Workspace {
                id: WorkspaceId(1),
                name: "browse".to_owned(),
                coordinates: vec![0, 0],
                outputs: HashSet::new(),
            }],
            outputs: Vec::new(),
            visible: vec![WorkspaceId(1)],
        };
        let not_isolated = crate::settings::Settings {
            workspaces: vec![crate::settings::WorkspaceRule {
                reference: crate::settings::WorkspaceRef::Name("browse".to_owned()),
                isolated: false,
            }],
            ..crate::settings::Settings::default()
        };
        assert_eq!(resolve_scope(&snap, &not_isolated, None).scope, Scope::All);
        // No settings, no rule, or an unknown workspace: v1 default.
        assert_eq!(
            resolve_scope(&snap, &crate::settings::Settings::default(), None).scope,
            Scope::CurrentWorkspace
        );
        let unknown = Snapshot {
            toplevels: Vec::new(),
            workspaces: Vec::new(),
            outputs: Vec::new(),
            visible: vec![WorkspaceId(9)],
        };
        assert_eq!(
            resolve_scope(&unknown, &not_isolated, None).scope,
            Scope::CurrentWorkspace
        );
    }

    // --- The workspace label's derivation (workspace-label W4) -----------

    /// Two workspaces in coordinates order: the named first, the
    /// unnamed second: the label's whole vocabulary in one snapshot.
    fn labeled_snapshot() -> Snapshot {
        Snapshot {
            toplevels: Vec::new(),
            workspaces: vec![
                crate::switcher::Workspace {
                    id: WorkspaceId(1),
                    name: "code".to_owned(),
                    coordinates: vec![0, 0],
                    outputs: HashSet::new(),
                },
                crate::switcher::Workspace {
                    id: WorkspaceId(2),
                    name: String::new(),
                    coordinates: vec![0, 1],
                    outputs: HashSet::new(),
                },
            ],
            outputs: Vec::new(),
            visible: vec![WorkspaceId(2)],
        }
    }

    #[test]
    fn the_workspace_label_names_the_active_workspace() {
        let mut snap = labeled_snapshot();
        snap.visible = vec![WorkspaceId(1)];
        let settings = crate::settings::Settings {
            show_workspace: true,
            ..crate::settings::Settings::default()
        };
        // A real name passes through verbatim.
        assert_eq!(workspace_label(&snap, &settings, None), "code");
    }

    #[test]
    fn the_workspace_label_formats_a_numeric_name() {
        // COSMIC's numeric default name: the digits carry into the
        // synthesized form: the `#` mark, the one glyph vocabulary
        // both faces already paint.
        let mut snap = labeled_snapshot();
        snap.workspaces[0].name = "3".to_owned();
        snap.visible = vec![WorkspaceId(1)];
        let settings = crate::settings::Settings {
            show_workspace: true,
            ..crate::settings::Settings::default()
        };
        assert_eq!(workspace_label(&snap, &settings, None), "# Workspace 3");
    }

    #[test]
    fn the_workspace_label_synthesizes_the_position_for_an_unnamed_workspace() {
        let settings = crate::settings::Settings {
            show_workspace: true,
            ..crate::settings::Settings::default()
        };
        // The unnamed second workspace in coordinates order: the same
        // 1-based position `index` rules count.
        assert_eq!(
            workspace_label(&labeled_snapshot(), &settings, None),
            "# Workspace 2"
        );
    }

    #[test]
    fn the_workspace_label_stays_empty_when_the_setting_is_off() {
        assert_eq!(
            workspace_label(
                &labeled_snapshot(),
                &crate::settings::Settings::default(),
                None
            ),
            ""
        );
    }

    #[test]
    fn the_workspace_label_is_empty_without_an_active_workspace() {
        let mut snap = labeled_snapshot();
        snap.visible.clear();
        let settings = crate::settings::Settings {
            show_workspace: true,
            ..crate::settings::Settings::default()
        };
        assert_eq!(workspace_label(&snap, &settings, None), "");
    }

    // --- Workspace resolution per monitor (display-workspace W2) --------

    /// Two monitors with one active workspace each: monitor 1 shows the
    /// named "code", monitor 2 the named "web". The visible order puts
    /// monitor 2's workspace first, so the first-visible fallback stays
    /// distinguishable from a per-monitor pick.
    fn two_monitor_snapshot() -> Snapshot {
        Snapshot {
            toplevels: Vec::new(),
            workspaces: vec![
                crate::switcher::Workspace {
                    id: WorkspaceId(1),
                    name: "code".to_owned(),
                    coordinates: vec![0, 0],
                    outputs: HashSet::from([OutputId(1)]),
                },
                crate::switcher::Workspace {
                    id: WorkspaceId(2),
                    name: "web".to_owned(),
                    coordinates: vec![1, 0],
                    outputs: HashSet::from([OutputId(2)]),
                },
            ],
            outputs: Vec::new(),
            visible: vec![WorkspaceId(2), WorkspaceId(1)],
        }
    }

    /// A settings carrying one non-isolated name rule: the workspace it
    /// names lists every window, anything else keeps the v1 scope.
    fn follows(name: &str) -> crate::settings::Settings {
        crate::settings::Settings {
            workspaces: vec![crate::settings::WorkspaceRule {
                reference: crate::settings::WorkspaceRef::Name(name.to_owned()),
                isolated: false,
            }],
            ..crate::settings::Settings::default()
        }
    }

    #[test]
    fn resolve_scope_applies_the_invoking_monitors_workspace_rule() {
        let snap = two_monitor_snapshot();
        // "web" is monitor 2's workspace: its rule applies there, not on
        // monitor 1, and the reverse for "code".
        assert_eq!(
            resolve_scope(&snap, &follows("web"), Some(OutputId(2))).scope,
            Scope::All
        );
        assert_eq!(
            resolve_scope(&snap, &follows("web"), Some(OutputId(1))).scope,
            Scope::CurrentWorkspace
        );
        assert_eq!(
            resolve_scope(&snap, &follows("code"), Some(OutputId(1))).scope,
            Scope::All
        );
        assert_eq!(
            resolve_scope(&snap, &follows("code"), Some(OutputId(2))).scope,
            Scope::CurrentWorkspace
        );
    }

    #[test]
    fn resolve_scope_without_a_monitor_keeps_the_first_visible_workspace() {
        // QuickToggle opens no card, so it names no monitor: today's rule,
        // the first visible workspace ("web"), answers. An unknown monitor
        // falls back to the same workspace.
        let snap = two_monitor_snapshot();
        assert_eq!(
            resolve_scope(&snap, &follows("web"), None).scope,
            Scope::All
        );
        assert_eq!(
            resolve_scope(&snap, &follows("web"), Some(OutputId(9))).scope,
            Scope::All
        );
    }

    // --- The gesture's window domain (display-scope S3, 2026-11-29) -----

    use crate::workspace_mode::WorkspaceMode;

    fn two_monitor_windows() -> Snapshot {
        let mut snap = two_monitor_snapshot();
        snap.toplevels = vec![
            // Monitor 1's workspace.
            toplevel(1, &[1], State::ACTIVATED, 30),
            // Monitor 2's workspace, the more recent of the two.
            toplevel(2, &[2], State::default(), 40),
        ];
        snap
    }

    #[test]
    fn window_domain_narrows_to_the_invoking_monitor_under_output_bound() {
        let snap = two_monitor_windows();
        let windows = window_domain(
            &snap,
            WorkspaceMode::OutputBound,
            Some(OutputId(1)),
            Listing::from(Scope::CurrentWorkspace),
        );
        assert_eq!(windows.workspaces, vec![WorkspaceId(1)]);
        assert_eq!(windows.display, Some(OutputId(1)));
        assert_eq!(windows.scope, WindowScope::ThisDisplay);
        let other = window_domain(
            &snap,
            WorkspaceMode::OutputBound,
            Some(OutputId(2)),
            Listing::from(Scope::CurrentWorkspace),
        );
        assert_eq!(other.workspaces, vec![WorkspaceId(2)]);
        assert_eq!(other.display, Some(OutputId(2)));
        assert_eq!(other.scope, WindowScope::ThisDisplay);
    }

    #[test]
    fn window_domain_keeps_the_global_set_under_the_spanning_mode() {
        let snap = two_monitor_windows();
        let windows = window_domain(
            &snap,
            WorkspaceMode::Global,
            Some(OutputId(1)),
            Listing::from(Scope::CurrentWorkspace),
        );
        assert_eq!(windows.workspaces, snap.visible);
        assert_eq!(windows.display, None, "the sticky arm never narrows");
        assert_eq!(windows.scope, WindowScope::EveryDisplay);
    }

    #[test]
    fn window_domain_keeps_the_global_set_for_an_all_scope_listing() {
        // The isolated = false rules and the all-windows key are the
        // explicit every-window escape hatch.
        let snap = two_monitor_windows();
        for mode in [WorkspaceMode::OutputBound, WorkspaceMode::Global] {
            let windows = window_domain(&snap, mode, Some(OutputId(1)), Listing::from(Scope::All));
            assert_eq!(windows.workspaces, snap.visible, "under {mode:?}");
            assert_eq!(windows.display, None, "under {mode:?}");
            assert_eq!(windows.scope, WindowScope::EveryDisplay, "under {mode:?}");
        }
    }

    #[test]
    fn window_domain_keeps_the_global_set_without_a_monitor() {
        let snap = two_monitor_windows();
        let windows = window_domain(
            &snap,
            WorkspaceMode::OutputBound,
            None,
            Listing::from(Scope::CurrentWorkspace),
        );
        assert_eq!(windows.workspaces, snap.visible);
        assert_eq!(windows.display, None);
        assert_eq!(windows.scope, WindowScope::EveryDisplay);
    }

    #[test]
    fn window_domain_with_an_unknown_monitor_narrows_to_the_first_visible_set() {
        // The monitor the compositor named is not in the snapshot: the
        // domain falls back to the first visible workspace's set, the
        // primary_on rule, and still freezes that monitor on the listing.
        let snap = two_monitor_windows();
        let windows = window_domain(
            &snap,
            WorkspaceMode::OutputBound,
            Some(OutputId(9)),
            Listing::from(Scope::CurrentWorkspace),
        );
        assert_eq!(windows.workspaces, vec![WorkspaceId(2)]);
        assert_eq!(windows.display, Some(OutputId(9)));
        assert_eq!(windows.scope, WindowScope::ThisDisplay);
    }

    #[test]
    fn an_output_bound_session_lists_only_the_invoking_monitors_windows() {
        // Criterion 3 through the real chain: the pure core's domain
        // feeds `eligible`, with the listing the core freezes. Sticky
        // joins only where it sits; a straddling sticky joins both.
        let mut snap = two_monitor_windows();
        let mut on_one = toplevel(3, &[], State::STICKY, 20);
        on_one.outputs = HashSet::from([OutputId(1)]);
        let mut on_both = toplevel(4, &[], State::STICKY, 10);
        on_both.outputs = HashSet::from([OutputId(1), OutputId(2)]);
        snap.toplevels.extend([on_one, on_both]);
        let listing = Listing::from(Scope::CurrentWorkspace);
        let windows = window_domain(
            &snap,
            WorkspaceMode::OutputBound,
            Some(OutputId(2)),
            listing,
        );
        let frozen = Listing {
            display: windows.display,
            ..listing
        };
        let handles = switcher::eligible(
            &snap.toplevels,
            &snap.workspaces,
            &windows.workspaces,
            frozen,
        );
        // Monitor 2's window (40) and the straddling sticky (10); monitor
        // 1's window and its own sticky stay out.
        assert_eq!(handles, vec![Handle(2), Handle(4)]);
    }

    #[test]
    fn a_frozen_domain_cannot_readmit_the_other_monitors_window() {
        let snap = two_monitor_windows();
        let listing = Listing::from(Scope::CurrentWorkspace);
        let windows = window_domain(
            &snap,
            WorkspaceMode::OutputBound,
            Some(OutputId(2)),
            listing,
        );
        let frozen = Listing {
            display: windows.display,
            ..listing
        };
        let mut open = None;
        ring_step(
            &mut open,
            &snap,
            &windows.workspaces,
            Direction::Next,
            frozen,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        let mut open = open.expect("session opened");
        assert_eq!(open.domain, vec![WorkspaceId(2)]);
        // Monitor 1's window is not on the frozen card: the model, the
        // pointer and the chords all address the frozen set.
        assert_eq!(open.select_handle(Handle(1)), None);
        assert_eq!(commit_target(&open, &snap), Some(Handle(2)));
        // A switch on the other monitor neither voids the gesture nor
        // re-admits its window.
        let mut other_switched = snap.clone();
        other_switched.visible = vec![WorkspaceId(3), WorkspaceId(2)];
        assert!(session_holds(&open, &other_switched));
        assert_eq!(commit_target(&open, &other_switched), Some(Handle(2)));
        assert_eq!(open.select_handle(Handle(1)), None);
    }

    #[test]
    fn quick_toggle_keeps_the_global_list_across_monitors() {
        // Decision 4: quick toggle opens no card and names no monitor, so
        // it keeps today's global list and first-visible rule.
        let snap = two_monitor_windows();
        assert_eq!(
            quick_toggle_target(&snap, Scope::CurrentWorkspace),
            Some(Handle(1)),
            "monitor 1's window is the MRU second, so the toggle crosses displays as today"
        );
    }

    #[test]
    fn the_workspace_label_follows_the_invoking_monitor() {
        let snap = two_monitor_snapshot();
        let settings = crate::settings::Settings {
            show_workspace: true,
            ..crate::settings::Settings::default()
        };
        assert_eq!(workspace_label(&snap, &settings, Some(OutputId(1))), "code");
        assert_eq!(workspace_label(&snap, &settings, Some(OutputId(2))), "web");
        // No monitor: the first visible workspace, today's rule.
        assert_eq!(workspace_label(&snap, &settings, None), "web");
    }

    #[test]
    fn the_workspace_label_counts_within_the_invoking_monitors_list() {
        // Monitor 2's workspace is unnamed and second globally, but first
        // in its own monitor's list: the synthesized number is 1.
        let mut snap = two_monitor_snapshot();
        snap.workspaces[1].name = String::new();
        let settings = crate::settings::Settings {
            show_workspace: true,
            ..crate::settings::Settings::default()
        };
        assert_eq!(
            workspace_label(&snap, &settings, Some(OutputId(2))),
            "# Workspace 1"
        );
    }

    #[test]
    fn a_session_holds_the_invoking_monitors_workspace() {
        // Monitor 1 shows workspace 1, monitor 2 workspace 2; the session
        // opened on monitor 2's workspace (the serve loop's open-time
        // write). An All scope keeps the selection switchable throughout,
        // so only the session's workspace can void it.
        let mut snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[2], State::default(), 20),
            ],
            Some(1),
        );
        snap.visible = vec![WorkspaceId(1), WorkspaceId(2)];
        let mut open = None;
        ring_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::All,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        let mut open = open.expect("session opened");
        open.workspace = WorkspaceId(2);
        // The other monitor switches workspace: the gesture holds.
        let mut other_switched = snap.clone();
        other_switched.visible = vec![WorkspaceId(3), WorkspaceId(2)];
        assert!(
            session_holds(&open, &other_switched),
            "a change on the other monitor keeps the session"
        );
        // The invoking monitor switches away: the gesture voids.
        let mut own_switched = snap.clone();
        own_switched.visible = vec![WorkspaceId(1), WorkspaceId(3)];
        assert!(
            !session_holds(&open, &own_switched),
            "the invoking monitor's workspace leaving voids the session"
        );
    }

    /// Unique disposable directory (no tempfile dependency).
    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "airlock-daemon-{tag}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            TempDir(path)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn live_at(path: std::path::PathBuf) -> LiveSettings {
        LiveSettings {
            source: crate::settings::SettingsSource::at(path),
            settings: crate::settings::Settings::default(),
        }
    }

    #[test]
    fn refresh_adopts_a_changed_config_file() {
        let dir = TempDir::new("adopt");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, b"[[workspace]]\nname = \"code\"\nisolated = false\n")
            .expect("write");
        let mut live = live_at(path);
        live.refresh();
        assert_eq!(live.settings.workspaces.len(), 1);
        // Unchanged file: same settings, no churn.
        live.refresh();
        assert_eq!(live.settings.workspaces.len(), 1);
    }

    #[test]
    fn refresh_keeps_last_good_settings_when_the_file_turns_malformed() {
        let dir = TempDir::new("last-good");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, b"[[workspace]]\nname = \"code\"\nisolated = false\n")
            .expect("write");
        let mut live = live_at(path.clone());
        live.refresh();
        assert_eq!(live.settings.workspaces.len(), 1);

        std::fs::write(&path, b"[[[[broken").expect("break");
        live.refresh();
        assert_eq!(
            live.settings.workspaces.len(),
            1,
            "last-good settings survive a malformed edit"
        );
    }

    #[test]
    fn refresh_without_a_config_file_falls_back_to_defaults() {
        let dir = TempDir::new("absent");
        let mut live = live_at(dir.path().join("config.toml"));
        live.settings.workspaces = vec![crate::settings::WorkspaceRule {
            reference: crate::settings::WorkspaceRef::Name("stale".to_owned()),
            isolated: false,
        }];
        live.refresh();
        assert_eq!(live.settings, crate::settings::Settings::default());
    }

    #[test]
    fn refresh_adopts_a_theme_change() {
        // Live apply: editing `theme` takes effect on the refresh a next
        // invocation performs: no daemon restart.
        let dir = TempDir::new("theme-flip");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, b"theme = \"dark\"\n").expect("write");
        let mut live = live_at(path.clone());
        live.refresh();
        assert_eq!(live.settings.theme, crate::ui::ThemeSetting::Dark);

        std::fs::write(&path, b"theme = \"light\"\n").expect("rewrite");
        live.refresh();
        assert_eq!(live.settings.theme, crate::ui::ThemeSetting::Light);
    }

    #[test]
    fn refresh_adopts_a_pair_change_with_last_good() {
        // The custom-palette twin of the theme flip: a present pair
        // lands on the refresh a next invocation performs (no daemon
        // restart), and a below-floor rewrite keeps the last-good pair
        // (the floor rejects the whole file).
        let dir = TempDir::new("pair-flip");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, b"card = \"#2A1E30\"\ntext = \"#E8E6E0\"\n").expect("write");
        let mut live = live_at(path.clone());
        live.refresh();
        assert_eq!(live.settings.pair, Some((0x00_2A_1E_30, 0x00_E8_E6_E0)));

        std::fs::write(&path, b"card = \"#FFFFFF\"\ntext = \"#ADADAD\"\n").expect("rewrite bad");
        live.refresh();
        assert_eq!(
            live.settings.pair,
            Some((0x00_2A_1E_30, 0x00_E8_E6_E0)),
            "a below-floor pair must not apply"
        );
    }

    #[test]
    fn refresh_adopts_a_selection_change_with_last_good() {
        // The selection twin of the theme flip: `neutral` lands on the
        // refresh a next invocation performs, and an unknown value
        // keeps the last-good selection (the whole file fails).
        let dir = TempDir::new("selection-flip");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, b"selection = \"neutral\"\n").expect("write");
        let mut live = live_at(path.clone());
        live.refresh();
        assert_eq!(
            live.settings.selection,
            crate::ui::SelectionSetting::Neutral
        );

        std::fs::write(&path, b"selection = \"blue\"\n").expect("rewrite bad");
        live.refresh();
        assert_eq!(
            live.settings.selection,
            crate::ui::SelectionSetting::Neutral,
            "an unknown selection value must not apply"
        );
    }

    #[test]
    fn refresh_adopts_a_rows_change() {
        // Live apply, the rows twin: editing `rows` takes effect on the
        // refresh a next invocation performs: no daemon restart.
        let dir = TempDir::new("rows-edit");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, b"rows = 5\n").expect("write");
        let mut live = live_at(path.clone());
        live.refresh();
        assert_eq!(live.settings.rows, 5);

        std::fs::write(&path, b"rows = 9\n").expect("rewrite");
        live.refresh();
        assert_eq!(live.settings.rows, 9);

        // A bad edit keeps the last-good value, like every setting.
        std::fs::write(&path, b"rows = 42\n").expect("rewrite bad");
        live.refresh();
        assert_eq!(live.settings.rows, 9, "an out-of-range rows must not apply");
    }

    #[test]
    fn refresh_adopts_a_grouping_change() {
        // Live apply, the grouping twin: editing `grouping` takes effect
        // on the refresh a next invocation performs: no daemon restart.
        let dir = TempDir::new("grouping-edit");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, b"grouping = false\n").expect("write");
        let mut live = live_at(path.clone());
        live.refresh();
        assert!(!live.settings.grouping);

        std::fs::write(&path, b"grouping = true\n").expect("rewrite");
        live.refresh();
        assert!(live.settings.grouping);

        // A non-bool edit keeps the last-good value, like every setting.
        std::fs::write(&path, b"grouping = \"yes\"\n").expect("rewrite bad");
        live.refresh();
        assert!(live.settings.grouping, "a non-bool grouping must not apply");
    }

    #[test]
    fn refresh_adopts_a_show_hint_numbers_change() {
        // Live apply, the show_hint_numbers twin: editing the key takes
        // effect on the refresh a next invocation performs: no daemon
        // restart. A non-bool edit keeps the last-good value, like every
        // setting.
        let dir = TempDir::new("hint-numbers-edit");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, b"show_hint_numbers = false\n").expect("write");
        let mut live = live_at(path.clone());
        live.refresh();
        assert!(!live.settings.show_hint_numbers);

        std::fs::write(&path, b"show_hint_numbers = true\n").expect("rewrite");
        live.refresh();
        assert!(live.settings.show_hint_numbers);

        std::fs::write(&path, b"show_hint_numbers = \"yes\"\n").expect("rewrite bad");
        live.refresh();
        assert!(
            live.settings.show_hint_numbers,
            "a non-bool show_hint_numbers must not apply"
        );
    }

    /// The palette twin of the frozen-scope seam: the card is resolved
    /// once at session open and frozen for the session's life: a theme
    /// edit landing mid-gesture (here: the palette the next invocation
    /// would resolve) changes nothing until the session closes and the
    /// next press starts fresh.
    #[test]
    fn an_open_session_keeps_its_frozen_palette_across_a_theme_edit() {
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::default(), 20),
            ],
            Some(1),
        );
        let mut open = None;
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            crate::ui::Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        assert_eq!(
            open.as_ref().expect("session opened").palette,
            crate::ui::Palette::dark()
        );

        // The config flips to light between presses; the open session
        // still paints the card it was opened with.
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            crate::ui::Palette::light(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        assert_eq!(
            open.as_ref().expect("session still open").palette,
            crate::ui::Palette::dark(),
            "a mid-gesture theme edit must not repaint the open session"
        );

        // The next press after the session ends starts fresh: light.
        open = None;
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            crate::ui::Palette::light(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        assert_eq!(
            open.as_ref().expect("fresh session opened").palette,
            crate::ui::Palette::light()
        );
    }

    /// The followed pair's read, hermetic: `read` stands in for the
    /// container read and records the polarity it was asked for.
    #[test]
    fn the_followed_pair_is_read_for_the_polarity_the_theme_resolves() {
        let seen = std::cell::Cell::new(None);
        let read = |dark: bool| {
            seen.set(Some(dark));
            Some((0x2B_2E_34, 0xC8_D5_E8))
        };
        let followed = Some((0x2B_2E_34, 0xC8_D5_E8));
        // `auto` asks the desktop's mode; an unreadable answer is the
        // dark card, today's rule.
        assert_eq!(
            followed_pair(crate::ui::ThemeSetting::Auto, Some(false), None, read),
            followed
        );
        assert_eq!(seen.get(), Some(false), "auto reads the light container");
        assert_eq!(
            followed_pair(crate::ui::ThemeSetting::Auto, None, None, read),
            followed
        );
        assert_eq!(seen.get(), Some(true), "an unreadable mode reads dark");
        // `dark` and `light` name their polarity whatever the mode says.
        assert_eq!(
            followed_pair(crate::ui::ThemeSetting::Dark, Some(false), None, read),
            followed
        );
        assert_eq!(seen.get(), Some(true), "a pinned dark theme reads dark");
        assert_eq!(
            followed_pair(crate::ui::ThemeSetting::Light, Some(true), None, read),
            followed
        );
        assert_eq!(seen.get(), Some(false), "a pinned light theme reads light");
        // A miss passes straight through: the caller's fallback.
        assert_eq!(
            followed_pair(crate::ui::ThemeSetting::Dark, None, None, |_| None),
            None
        );
    }

    #[test]
    fn a_present_pair_performs_no_read() {
        // The user's pair pins the card, polarity and all: the store is
        // never asked, under every theme value.
        let seen = std::cell::Cell::new(None);
        let read = |dark: bool| {
            seen.set(Some(dark));
            Some((0x2B_2E_34, 0xC8_D5_E8))
        };
        for setting in [
            crate::ui::ThemeSetting::Auto,
            crate::ui::ThemeSetting::Dark,
            crate::ui::ThemeSetting::Light,
        ] {
            assert_eq!(
                followed_pair(setting, Some(true), Some((0x2A_1E_30, 0xE8_E6_E0)), read),
                None
            );
        }
        assert_eq!(seen.get(), None, "the reader never ran");
    }

    /// The followed pair's freeze: the desktop's colors are read once
    /// at open and baked into the palette the session freezes, so a
    /// theme edit landing mid-gesture (here: the pair the next press
    /// would read) repaints nothing until the session closes.
    #[test]
    fn an_open_session_keeps_its_frozen_followed_palette_across_a_theme_edit() {
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::default(), 20),
            ],
            Some(1),
        );
        let (first, _) = crate::ui::followed_palette(
            crate::ui::ThemeSetting::Dark,
            None,
            None,
            Some((0x2B_2E_34, 0xC8_D5_E8)),
        );
        let (later, _) = crate::ui::followed_palette(
            crate::ui::ThemeSetting::Light,
            None,
            None,
            Some((0xD7_D7_D7, 0x06_06_06)),
        );
        let mut open = None;
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            first,
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        assert_eq!(open.as_ref().expect("session opened").palette, first);

        // The desktop flips to light between presses; the open session
        // still paints the card it was opened with.
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            later,
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        assert_eq!(
            open.as_ref().expect("session still open").palette,
            first,
            "a mid-gesture theme edit must not repaint the open session"
        );

        // The next press after the session ends starts fresh.
        open = None;
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            later,
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        assert_eq!(open.as_ref().expect("fresh session opened").palette, later);
    }

    /// The rows twin of the frozen-palette seam: the budget is resolved
    /// once at session open and frozen for the session's life: a `rows`
    /// edit landing mid-gesture (here: the value the next invocation
    /// would read) changes nothing until the session closes and the next
    /// press starts fresh.
    #[test]
    fn an_open_session_keeps_its_frozen_rows_across_a_config_edit() {
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::default(), 20),
            ],
            Some(1),
        );
        let mut open = None;
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            Palette::dark(),
            StyleProfile::default(),
            5,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        assert_eq!(open.as_ref().expect("session opened").rows, 5);

        // The config moves to nine between presses; the open session
        // still windows to the budget it was opened with.
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            Palette::dark(),
            StyleProfile::default(),
            9,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        assert_eq!(
            open.as_ref().expect("session still open").rows,
            5,
            "a mid-gesture rows edit must not re-window the open session"
        );

        // The next press after the session ends starts fresh: nine.
        open = None;
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            Palette::dark(),
            StyleProfile::default(),
            9,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        assert_eq!(open.as_ref().expect("fresh session opened").rows, 9);
    }

    /// The layout twin of the frozen-palette seam: the card's axis is
    /// resolved once at session open and frozen for the session's life:
    /// a `layout` edit landing mid-gesture (here: the value the next
    /// invocation would read) never re-lays-out the open card; the next
    /// press starts fresh against it.
    #[test]
    fn an_open_session_keeps_its_frozen_layout_across_a_config_edit() {
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::default(), 20),
            ],
            Some(1),
        );
        let mut open = None;
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Horizontal,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        assert_eq!(
            open.as_ref().expect("session opened").layout,
            crate::ui::LayoutSetting::Horizontal
        );

        // The config moves back to vertical between presses; the open
        // session still lays out the way it was opened with.
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        assert_eq!(
            open.as_ref().expect("session still open").layout,
            crate::ui::LayoutSetting::Horizontal,
            "a mid-gesture layout edit must not re-lay-out the open session"
        );

        // The next press after the session ends starts fresh: vertical.
        open = None;
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        assert_eq!(
            open.as_ref().expect("fresh session opened").layout,
            crate::ui::LayoutSetting::Vertical
        );
    }

    /// The columns twin of the frozen-palette seam: the horizontal
    /// card's tile budget is resolved once at session open and frozen
    /// for the session's life: a `columns` edit landing mid-gesture
    /// (here: the value the next invocation would read) never re-windows
    /// the open band; the next press starts fresh against it.
    #[test]
    fn an_open_session_keeps_its_frozen_columns_across_a_config_edit() {
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::default(), 20),
            ],
            Some(1),
        );
        let mut open = None;
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Horizontal,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        assert_eq!(
            open.as_ref().expect("session opened").columns,
            crate::ui::ColumnsSetting::Auto
        );

        // The config pins five between presses; the open session keeps
        // the budget it was opened with.
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Horizontal,
            crate::ui::ColumnsSetting::Pinned(5),
            TILES,
            &mut HashSet::new(),
        );
        assert_eq!(
            open.as_ref().expect("session still open").columns,
            crate::ui::ColumnsSetting::Auto,
            "a mid-gesture columns edit must not re-window the open band"
        );

        // The next press after the session ends starts fresh: pinned.
        open = None;
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Horizontal,
            crate::ui::ColumnsSetting::Pinned(5),
            TILES,
            &mut HashSet::new(),
        );
        assert_eq!(
            open.as_ref().expect("fresh session opened").columns,
            crate::ui::ColumnsSetting::Pinned(5)
        );
    }

    /// The tiles twin of the frozen-palette seam: the resolved budget
    /// is computed by the serve loop at open (the `columns` setting
    /// against the card's monitor's logical width) and frozen for the
    /// session's life: an output change landing mid-gesture (here:
    /// the budget the next invocation would resolve) never re-windows
    /// the open band; the next press starts fresh against it.
    #[test]
    fn an_open_session_keeps_its_frozen_tiles_across_an_output_change() {
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::default(), 20),
            ],
            Some(1),
        );
        let mut open = None;
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Horizontal,
            crate::ui::ColumnsSetting::Auto,
            8,
            &mut HashSet::new(),
        );
        assert_eq!(open.as_ref().expect("session opened").tiles, 8);

        // The output widens between presses (auto would resolve 12);
        // the open session keeps the band it was opened with.
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Horizontal,
            crate::ui::ColumnsSetting::Auto,
            12,
            &mut HashSet::new(),
        );
        assert_eq!(
            open.as_ref().expect("session still open").tiles,
            8,
            "a mid-gesture output change must not re-window the open band"
        );

        // The next press after the session ends starts fresh: twelve.
        open = None;
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Horizontal,
            crate::ui::ColumnsSetting::Auto,
            12,
            &mut HashSet::new(),
        );
        assert_eq!(open.as_ref().expect("fresh session opened").tiles, 12);
    }

    #[test]
    fn refresh_adopts_a_layout_change() {
        // Live apply, the layout twin: editing `layout` takes effect on
        // the refresh a next invocation performs: no daemon restart.
        let dir = TempDir::new("layout-edit");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, b"layout = \"vertical\"\n").expect("write");
        let mut live = live_at(path.clone());
        live.refresh();
        assert_eq!(live.settings.layout, crate::ui::LayoutSetting::Vertical);

        std::fs::write(&path, b"layout = \"horizontal\"\n").expect("rewrite");
        live.refresh();
        assert_eq!(live.settings.layout, crate::ui::LayoutSetting::Horizontal);

        // A bad edit keeps the last-good value, like every setting.
        std::fs::write(&path, b"layout = \"sideways\"\n").expect("rewrite bad");
        live.refresh();
        assert_eq!(
            live.settings.layout,
            crate::ui::LayoutSetting::Horizontal,
            "an unknown layout value must not apply"
        );
    }

    #[test]
    fn refresh_adopts_a_columns_change() {
        // Live apply, the columns twin: editing `columns` takes effect
        // on the refresh a next invocation performs: no daemon restart.
        let dir = TempDir::new("columns-edit");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, b"columns = \"auto\"\n").expect("write");
        let mut live = live_at(path.clone());
        live.refresh();
        assert_eq!(live.settings.columns, crate::ui::ColumnsSetting::Auto);

        std::fs::write(&path, b"columns = 5\n").expect("rewrite");
        live.refresh();
        assert_eq!(live.settings.columns, crate::ui::ColumnsSetting::Pinned(5));

        // A bad edit keeps the last-good value, like every setting.
        std::fs::write(&path, b"columns = 42\n").expect("rewrite bad");
        live.refresh();
        assert_eq!(
            live.settings.columns,
            crate::ui::ColumnsSetting::Pinned(5),
            "an out-of-range columns must not apply"
        );
    }

    /// The geometry twin of the frozen-palette seam: the style profile
    /// is resolved once at session open and frozen for the session's
    /// life: a density (or style) flip landing mid-gesture (here: the
    /// profile the next invocation would resolve) never re-rhythms the
    /// open card; the next press starts fresh against it.
    #[test]
    fn an_open_session_keeps_its_frozen_profile_across_a_density_flip() {
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::default(), 20),
            ],
            Some(1),
        );
        let spacious = crate::ui::StyleProfile::resolve(
            crate::theme::Style::Round,
            crate::theme::Density::Spacious,
        );
        let compact = crate::ui::StyleProfile::resolve(
            crate::theme::Style::Square,
            crate::theme::Density::Compact,
        );
        let mut open = None;
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            Palette::dark(),
            spacious,
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        assert_eq!(open.as_ref().expect("session opened").profile, spacious);

        // The desktop flips Square + Compact between presses; the open
        // session still shapes the card it was opened with.
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            Palette::dark(),
            compact,
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        assert_eq!(
            open.as_ref().expect("session still open").profile,
            spacious,
            "a mid-gesture density flip must not re-rhythm the open session"
        );

        // The next press after the session ends starts fresh: compact.
        open = None;
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            Palette::dark(),
            compact,
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        assert_eq!(
            open.as_ref().expect("fresh session opened").profile,
            compact
        );
    }

    /// The grouping twin of the frozen-rows seam: the mode is resolved
    /// once at session open and frozen for the session's life: a
    /// `grouping` edit landing mid-gesture (here: the value the next
    /// invocation would read) changes nothing until the session closes
    /// and the next press starts fresh.
    #[test]
    fn an_open_session_keeps_its_frozen_grouping_across_a_config_edit() {
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::default(), 20),
            ],
            Some(1),
        );
        let mut open = None;
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        assert!(!open.as_ref().expect("session opened").grouping);

        // The config flips to grouped between presses; the open session
        // still steps the flat list it was opened with.
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            true,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        assert!(
            !open.as_ref().expect("session still open").grouping,
            "a mid-gesture grouping edit must not regroup the open session"
        );

        // The next press after the session ends starts fresh: grouped.
        open = None;
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            true,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        assert!(open.as_ref().expect("fresh session opened").grouping);
    }

    // --- Grouped sessions --------------------------------------------------

    /// Two two-window apps, MRU a1, a2, b1, b2. The frozen tree reads
    /// [P-a1, C-a1, C-a2, P-b1, C-b1, C-b2]: the last-active app
    /// fronts the list, each parent fronting its own group with its
    /// whole window set as children (front window first).
    fn grouped_two_apps() -> Snapshot {
        snapshot(
            vec![
                app_toplevel(1, "app.a", &[1], State::ACTIVATED, 40),
                app_toplevel(2, "app.a", &[1], State::default(), 30),
                app_toplevel(3, "app.b", &[1], State::default(), 20),
                app_toplevel(4, "app.b", &[1], State::default(), 10),
            ],
            Some(1),
        )
    }

    /// One multi-window app beside one single-window app: MRU a1, a2,
    /// c1. Tree: [P-a1, C-a1, C-a2, L-c1]: the lone-parent shape that
    /// dead-keyed the first grouped Tab.
    fn grouped_lone_parent() -> Snapshot {
        snapshot(
            vec![
                app_toplevel(1, "app.a", &[1], State::ACTIVATED, 40),
                app_toplevel(2, "app.a", &[1], State::default(), 30),
                app_toplevel(3, "app.c", &[1], State::default(), 20),
            ],
            Some(1),
        )
    }

    /// Opens a flat session on `snap` (one opening Alt+Tab) and
    /// returns it with empty expansion state: the `type-filter` pins'
    /// base.
    fn flat_session(snap: &Snapshot) -> (Option<Switch>, HashSet<String>) {
        let mut open = None;
        let mut expanded = HashSet::new();
        session_step(
            &mut open,
            snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut expanded,
        );
        (open, expanded)
    }

    /// Opens a grouped session on `snap` (one opening Alt+Tab) and
    /// returns it with its expansion state.
    fn grouped_session(snap: &Snapshot) -> (Option<Switch>, HashSet<String>) {
        let mut open = None;
        let mut expanded = HashSet::new();
        session_step(
            &mut open,
            snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            true,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut expanded,
        );
        (open, expanded)
    }

    /// The app_id of tree row `index`: the key the expansion state and
    /// the grave walk address an app by.
    fn tree_app(open: &Option<Switch>, index: usize) -> &str {
        open.as_ref()
            .expect("open")
            .tree
            .as_ref()
            .expect("tree")
            .rows()[index]
            .app_id
            .as_str()
    }

    #[test]
    fn rev5_opening_press_steps_past_the_active_window() {
        // The active app's group stood expanded (the state persists), so
        // the header and its first child both carry the active window
        // a1: the opening press steps past *both* rows and lands on
        // a2 (flat quick-tap parity), never resting on the window the
        // gesture started from.
        let snap = grouped_two_apps();
        let mut expanded = HashSet::new();
        expanded.insert("app.a".to_string());
        let mut open = None;
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            true,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut expanded,
        );
        assert_eq!(
            open.as_ref().expect("opened").tree_sel,
            2,
            "one past the active a1, onto a2"
        );
        assert_eq!(
            open.as_ref().expect("opened").selected_handle(),
            Some(Handle(2))
        );
    }

    #[test]
    fn rev5_collapsed_tab_steps_the_entries_linearly() {
        // Nothing expanded: the visible sequence is exactly the
        // level-1 entries, and Tab steps them linearly, wrapping.
        let snap = grouped_two_apps();
        let (mut open, expanded) = grouped_session(&snap);
        assert_eq!(
            open.as_ref().expect("open").tree_sel,
            3,
            "the opening press steps to b's entry"
        );
        step_visible(
            open.as_mut().expect("open"),
            &snap,
            &expanded,
            Direction::Next,
        );
        assert_eq!(open.as_ref().expect("open").tree_sel, 0);
        step_visible(
            open.as_mut().expect("open"),
            &snap,
            &expanded,
            Direction::Previous,
        );
        assert_eq!(
            open.as_ref().expect("open").tree_sel,
            3,
            "Previous returns to b's entry"
        );
    }

    #[test]
    fn rev5_linear_steps_stop_on_expanded_headers() {
        // Rev 5: headers are normal rows: the walk from a's last child
        // stops on b's entry, then its children, and the wrap from b's
        // last child lands on a's entry. Nothing is skipped, nothing is
        // unrestable.
        let snap = grouped_two_apps();
        let (mut open, mut expanded) = grouped_session(&snap);
        expanded.insert("app.a".to_string());
        expanded.insert("app.b".to_string());
        open.as_mut().expect("open").tree_sel = 2; // a's last child
        step_visible(
            open.as_mut().expect("open"),
            &snap,
            &expanded,
            Direction::Next,
        );
        assert_eq!(
            open.as_ref().expect("open").tree_sel,
            3,
            "b's entry is a stop"
        );
        step_visible(
            open.as_mut().expect("open"),
            &snap,
            &expanded,
            Direction::Next,
        );
        assert_eq!(
            open.as_ref().expect("open").tree_sel,
            4,
            "then its first child"
        );
        open.as_mut().expect("open").tree_sel = 5; // b's last child
        step_visible(
            open.as_mut().expect("open"),
            &snap,
            &expanded,
            Direction::Next,
        );
        assert_eq!(
            open.as_ref().expect("open").tree_sel,
            0,
            "wraps onto a's entry"
        );
    }

    #[test]
    fn rev5_a_lone_collapsed_group_is_never_entered() {
        // Rev 5: nothing descends into a collapsed group: a lone entry
        // keeps the selection, and the press is a stay, never an entry.
        let snap = snapshot(
            vec![
                app_toplevel(1, "app.a", &[1], State::ACTIVATED, 40),
                app_toplevel(2, "app.a", &[1], State::default(), 30),
            ],
            Some(1),
        );
        let (mut open, expanded) = grouped_session(&snap);
        assert_eq!(
            open.as_ref().expect("opened").tree_sel,
            0,
            "the entry holds the selection"
        );
        assert_eq!(
            open.as_ref().expect("opened").selected_handle(),
            Some(Handle(1)),
            "committing it activates the app's front window"
        );
        step_visible(
            open.as_mut().expect("open"),
            &snap,
            &expanded,
            Direction::Next,
        );
        assert_eq!(
            open.as_ref().expect("open").tree_sel,
            0,
            "a lone row wraps onto itself"
        );
        assert!(expanded.is_empty(), "nothing expanded the group");
    }

    #[test]
    fn rev5_left_on_a_child_exits_without_collapsing() {
        // Rev 5: the header can hold the selection, so ←'s exit no
        // longer merges with a collapse: the group stays expanded.
        let snap = grouped_two_apps();
        let (mut open, mut expanded) = grouped_session(&snap);
        expanded.insert("app.a".to_string());
        open.as_mut().expect("open").tree_sel = 2; // a's second child
        assert!(exit_group(open.as_mut().expect("open"), &mut expanded));
        assert_eq!(
            open.as_ref().expect("open").tree_sel,
            0,
            "lands on a's entry"
        );
        assert!(expanded.contains("app.a"), "the group stays expanded");
    }

    #[test]
    fn rev5_the_pointer_selects_an_expanded_header() {
        // Rev 5: the divider rule is gone: hovering the expanded
        // entry selects that row itself, exactly like any other row.
        let snap = grouped_two_apps();
        let (mut open, mut expanded) = grouped_session(&snap);
        expanded.insert("app.a".to_string());
        let session = open.as_mut().expect("open");
        session.visible = grouped_visible(session, &snap, &expanded);
        session.viewport = Some(crate::ui::Viewport {
            start: 0,
            content: 4, // P-a1, C-a1, C-a2, P-b1: b collapsed
            top: false,
            bottom: false,
        });
        assert!(
            open.as_mut()
                .expect("open")
                .select_pointer_row(0, Some(Handle(1))),
            "the expanded header selects"
        );
        assert_eq!(
            open.as_ref().expect("open").tree_sel,
            0,
            "the header row holds the selection"
        );
    }

    /// Primes a grouped session's pointer map (`visible` + the window
    /// the card shows) so `tree_row_at` resolves card rows the way the
    /// live overlay does. `start` is the window's first slot; the
    /// content fills to the list's end.
    fn prime_caret(
        open: &mut Option<Switch>,
        snap: &Snapshot,
        expanded: &HashSet<String>,
        start: usize,
    ) {
        let session = open.as_mut().expect("open");
        session.visible = grouped_visible(session, snap, expanded);
        let len = session.visible.len();
        let top = start > 0;
        session.viewport = Some(crate::ui::Viewport {
            start,
            content: len.saturating_sub(start + top as usize),
            top,
            bottom: false,
        });
    }

    #[test]
    fn a_caret_press_toggles_the_group_with_the_entry_selected() {
        // Disclosure (2026-11-30): the pointer's caret is the toggle
        // →/← share, but the entry keeps the selection (the pointer
        // stands on the caret, not on a row it walked into), and a
        // second press collapses it.
        let snap = grouped_two_apps();
        let (mut open, mut expanded) = grouped_session(&snap);
        prime_caret(&mut open, &snap, &expanded, 0);
        // Card row 0 is a's entry; b's entry is row 1.
        let plan = disclosure_for(open.as_ref().expect("open"), &snap, &expanded, 0)
            .expect("a parent carries a caret");
        assert_eq!(plan.index, 0);
        assert_eq!(plan.app, "app.a");
        assert!(plan.expand);
        assert_eq!(plan.roll, None, "the card fits; nothing rolls");
        expanded.insert(plan.app);
        open.as_mut().expect("open").tree_sel = plan.index;
        assert!(expanded.contains("app.a"), "the caret expands the group");
        assert_eq!(
            open.as_ref().expect("open").tree_sel,
            0,
            "the entry holds the selection"
        );
        // The next press on the same entry collapses it, selection
        // holding.
        prime_caret(&mut open, &snap, &expanded, 0);
        let plan = disclosure_for(open.as_ref().expect("open"), &snap, &expanded, 0)
            .expect("the expanded entry still carries a caret");
        assert!(!plan.expand);
        assert_eq!(plan.app, "app.a");
        assert_eq!(plan.index, 0);
    }

    #[test]
    fn a_caret_press_on_a_leaf_or_child_is_inert() {
        // The W3C end-node rule, pointer-side: only a parent row has a
        // caret, and the card row is exact where handles collide (an
        // entry and its front child share one).
        let snap = grouped_lone_parent();
        let (mut open, mut expanded) = grouped_session(&snap);
        prime_caret(&mut open, &snap, &expanded, 0);
        // Collapsed rows: [P-a, L-c]; row 1 is the leaf.
        assert!(
            disclosure_for(open.as_ref().expect("open"), &snap, &expanded, 1).is_none(),
            "a leaf carries no caret"
        );
        // Expanded rows: [P-a, C-a1, C-a2, L-c]; row 1 is a child.
        expanded.insert("app.a".to_string());
        prime_caret(&mut open, &snap, &expanded, 0);
        assert!(
            disclosure_for(open.as_ref().expect("open"), &snap, &expanded, 1).is_none(),
            "a child carries no caret"
        );
        // A flat session has no tree, so no caret at all.
        let (mut flat, flat_expanded) = flat_session(&snap);
        prime_caret(&mut flat, &snap, &flat_expanded, 0);
        assert!(
            disclosure_for(flat.as_ref().expect("open"), &snap, &flat_expanded, 0).is_none(),
            "a flat card carries no caret"
        );
    }

    /// Nine single-window apps, then a three-window app at the MRU
    /// tail: the long tail whose entry sits at the bottom of a small
    /// window, the shape a disclosure expand must roll to reveal.
    fn grouped_tail() -> Snapshot {
        let mut windows = Vec::new();
        for handle in 1..=9 {
            windows.push(app_toplevel(
                handle,
                &format!("app.n{handle}"),
                &[1],
                State::default(),
                100 - handle,
            ));
        }
        for (handle, last) in [(10u64, 8u64), (11, 7), (12, 6)] {
            windows.push(app_toplevel(handle, "app.z", &[1], State::default(), last));
        }
        snapshot(windows, Some(1))
    }

    #[test]
    fn a_caret_press_rolls_the_card_to_reveal_the_first_child() {
        // Disclosure (2026-11-30): expanding keeps the entry selected,
        // so a tail group would open below the fold. The press names
        // the smallest window that shows the first child and keeps the
        // entry on a content row.
        let snap = grouped_tail();
        let (mut open, expanded) = grouped_session(&snap);
        let session = open.as_mut().expect("open");
        session.rows = 4;
        prime_caret(&mut open, &snap, &expanded, 4);
        let session = open.as_ref().expect("open");
        assert_eq!(session.visible.len(), 10, "nine leaves plus z's entry");
        assert_eq!(session.visible[9], 9, "z's entry is the tail");
        // The window is [4..10): one top `…`, five content rows: the
        // entry is card row 5.
        let plan = disclosure_for(session, &snap, &expanded, 5).expect("z's entry carries a caret");
        assert!(plan.expand);
        let roll = plan.roll.expect("the child was below the fold");
        let viewport = crate::ui::scrolled_window(13, 4, roll);
        let first = viewport.start + viewport.top as usize;
        assert!(
            (first..first + viewport.content).contains(&9),
            "the entry stays on a content row"
        );
        assert!(
            (first..first + viewport.content).contains(&10),
            "the first child shows"
        );
    }

    /// Like [`app_toplevel`], with the title under test's choosing.
    fn titled(handle: u64, title: &str, app: &str, last: u64) -> Toplevel {
        Toplevel {
            title: title.to_string(),
            app_id: app.to_string(),
            ..toplevel(handle, &[1], State::default(), last)
        }
    }

    #[test]
    fn typing_narrows_a_flat_session_and_selects_the_first_match() {
        // "fir" matches both Firefox windows in MRU order; the first
        // (most recent) is selected, and stepping stays inside the
        // narrowed set: the editor never surfaces until the query
        // clears.
        let snap = snapshot(
            vec![
                titled(1, "invoice.xlsx", "office", 40),
                titled(2, "firefox — docs", "firefox", 30),
                titled(3, "firefox — mail", "firefox", 20),
                titled(4, "editor", "code", 10),
            ],
            Some(1),
        );
        let (mut open, mut expanded) = flat_session(&snap);
        assert!(type_into(&mut open, &snap, 'f'));
        assert!(type_into(&mut open, &snap, 'i'));
        assert!(type_into(&mut open, &snap, 'r'));
        let session = open.as_ref().expect("open");
        assert_eq!(session.selected_handle(), Some(Handle(2)), "first match");
        // One step lands on the second match, never the editor.
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut expanded,
        );
        assert_eq!(
            open.as_ref().expect("open").selected_handle(),
            Some(Handle(3))
        );
    }

    #[test]
    fn typing_flattens_a_grouped_session() {
        // The querying grouped card is the flat narrowed list: the tree,
        // headers, and expansion state are bypassed while the query
        // stands: a window inside a collapsed group matches all the
        // same.
        let snap = snapshot(
            vec![
                titled(1, "shell 1", "term", 40),
                titled(2, "shell 2", "term", 30),
                titled(3, "report.pdf", "office", 20),
            ],
            Some(1),
        );
        let (mut open, expanded) = grouped_session(&snap);
        assert!(expanded.is_empty(), "collapsed by default");
        assert!(type_into(&mut open, &snap, 's'));
        assert!(type_into(&mut open, &snap, 'h'));
        let session = open.as_ref().expect("open");
        assert_eq!(session.query, "sh");
        assert_eq!(
            session.filtered.as_ref().expect("narrowed").handles(),
            &[Handle(1), Handle(2)]
        );
        assert_eq!(session.selected_handle(), Some(Handle(1)));
    }

    #[test]
    fn erasing_to_empty_restores_the_kept_selection() {
        // Type, step onto the second match, backspace it all away: the
        // unfiltered session returns with the same window still
        // selected: the kept-window restore rule.
        let snap = snapshot(
            vec![
                titled(1, "invoice.xlsx", "office", 40),
                titled(2, "firefox — docs", "firefox", 30),
                titled(3, "editor", "code", 20),
            ],
            Some(1),
        );
        let (mut open, expanded) = flat_session(&snap);
        assert!(type_into(&mut open, &snap, 'f'));
        if let Some(filtered) = open.as_mut().expect("open").filtered.as_mut() {
            filtered.select(Handle(2));
        }
        assert!(erase_query(&mut open, &snap, &expanded));
        assert!(erase_query(&mut open, &snap, &expanded));
        let session = open.as_ref().expect("open");
        assert!(session.query.is_empty());
        assert!(session.filtered.is_none(), "the narrowed ring dissolved");
        assert_eq!(
            session.selected_handle(),
            Some(Handle(2)),
            "the kept window"
        );
    }

    #[test]
    fn backspace_on_an_empty_query_changes_nothing() {
        let snap = snapshot(vec![titled(1, "solo", "app", 1)], Some(1));
        let (mut open, expanded) = flat_session(&snap);
        assert!(erase_query(&mut open, &snap, &expanded));
        let session = open.as_ref().expect("still open");
        assert!(session.query.is_empty());
        assert_eq!(session.selected_handle(), Some(Handle(1)));
    }

    #[test]
    fn the_query_caps_at_sixty_four_characters() {
        let snap = snapshot(vec![titled(1, "a", "app", 1)], Some(1));
        let (mut open, _) = flat_session(&snap);
        for _ in 0..80 {
            assert!(type_into(&mut open, &snap, 'a'));
        }
        assert_eq!(open.as_ref().expect("open").query.chars().count(), 64);
    }

    #[test]
    fn no_match_holds_the_session_with_nothing_selected() {
        // Nothing matches: the narrowed ring is empty, the selection is
        // None (committing is a no-op), and the session stands: the
        // card's no-matches row is the render's business.
        let snap = snapshot(vec![titled(1, "editor", "code", 1)], Some(1));
        let (mut open, _) = flat_session(&snap);
        assert!(type_into(&mut open, &snap, 'z'));
        let session = open.as_ref().expect("open");
        assert_eq!(session.selected_handle(), None);
        assert_eq!(
            commit_target(session, &snap),
            None,
            "a no-match commit no-ops"
        );
    }

    #[test]
    fn clearing_the_query_reports_whether_it_cleared() {
        // Escape's decision rule: a standing query clears (true), an
        // empty one reports false: the caller dismisses.
        let snap = snapshot(vec![titled(1, "editor", "code", 1)], Some(1));
        let (mut open, expanded) = flat_session(&snap);
        assert!(
            !clear_query(&mut open, &snap, &expanded),
            "empty query: dismiss"
        );
        assert!(type_into(&mut open, &snap, 'e'));
        assert!(
            clear_query(&mut open, &snap, &expanded),
            "standing query: clear"
        );
        assert!(open.as_ref().expect("open").query.is_empty());
    }

    #[test]
    fn closing_advances_to_the_next_live_row() {
        // Flat session over a, b, c (MRU): closing the selected b moves
        // the selection to c (the walk's next live row, the doomed one
        // excluded), and closing the last row wraps to the front.
        let snap = snapshot(
            vec![
                titled(1, "a", "app.a", 30),
                titled(2, "b", "app.b", 20),
                titled(3, "c", "app.c", 10),
            ],
            Some(1),
        );
        let (mut open, expanded) = flat_session(&snap);
        open.as_mut().expect("open").ring.select(Handle(2));
        assert!(advance_off_doomed(
            open.as_mut().expect("open"),
            &snap,
            &expanded,
            &[Handle(2)]
        ));
        assert_eq!(
            open.as_ref().expect("open").selected_handle(),
            Some(Handle(3))
        );
        // The wrap: closing c (now selected) falls to a.
        assert!(advance_off_doomed(
            open.as_mut().expect("open"),
            &snap,
            &expanded,
            &[Handle(3)]
        ));
        assert_eq!(
            open.as_ref().expect("open").selected_handle(),
            Some(Handle(1))
        );
    }

    #[test]
    fn closing_the_sole_window_reports_nothing_left() {
        let snap = snapshot(vec![titled(1, "solo", "app", 1)], Some(1));
        let (mut open, expanded) = flat_session(&snap);
        assert!(!advance_off_doomed(
            open.as_mut().expect("open"),
            &snap,
            &expanded,
            &[Handle(1)]
        ));
    }

    #[test]
    fn closing_a_group_header_advances_past_its_whole_window() {
        // The header and its front child are one window: closing the
        // selected header advances to the *other* app's entry, never
        // onto the front child that carries the same doomed handle.
        let snap = grouped_two_apps();
        let (mut open, expanded) = grouped_session(&snap);
        // The opening press left the selection on b's entry (row 3);
        // walk home to a's header first.
        open.as_mut().expect("open").tree_sel = 0;
        assert!(advance_off_doomed(
            open.as_mut().expect("open"),
            &snap,
            &expanded,
            &[Handle(1)]
        ));
        assert_eq!(
            open.as_ref().expect("open").selected_handle(),
            Some(Handle(3)),
            "lands on b's entry — a's own child a2 is not next in sequence"
        );
    }

    /// Three windows of one app beside a single-window app: MRU a1,
    /// a2, a3, b1. Tree: [P-a1, C-a1, C-a2, C-a3, L-b1].
    fn grouped_three_windows() -> Snapshot {
        snapshot(
            vec![
                app_toplevel(1, "app.a", &[1], State::ACTIVATED, 40),
                app_toplevel(2, "app.a", &[1], State::default(), 30),
                app_toplevel(3, "app.a", &[1], State::default(), 20),
                app_toplevel(4, "app.b", &[1], State::default(), 10),
            ],
            Some(1),
        )
    }

    #[test]
    fn an_app_row_closes_every_live_window_in_mru_order() {
        // The app row's × (group-close): its doomed set is the app's
        // liveness-filtered children in frozen MRU order, the same
        // reading order the strip's runs apply.
        let snap = grouped_three_windows();
        let (open, _) = grouped_session(&snap);
        let session = open.as_ref().expect("open");
        let tree = session.tree.as_ref().expect("tree");
        assert_eq!(
            doomed_handles(
                tree,
                &snap,
                &session.domain,
                session.listing,
                Handle(1),
                true
            ),
            vec![Handle(1), Handle(2), Handle(3)]
        );
    }

    #[test]
    fn an_app_row_leaves_out_parked_and_off_listing_windows() {
        // The doomed set is re-validated against live state at the
        // press: a parked window the minimized listing admits, and a
        // window off the narrowed workspace domain, are not closed by
        // the app row's ×.
        let snap = snapshot(
            vec![
                app_toplevel(1, "app.a", &[1], State::ACTIVATED, 40),
                app_toplevel(2, "app.a", &[2], State::default(), 30),
                app_toplevel(3, "app.a", &[1], State::MINIMIZED, 20),
            ],
            Some(1),
        );
        let tree = switcher::Grouping::new(
            &snap.toplevels,
            &snap.workspaces,
            &snap.visible,
            Listing {
                scope: Scope::All,
                minimized: true,
                display: None,
            },
        );
        assert_eq!(tree.rows().len(), 4, "the parent and all three windows");
        assert_eq!(
            doomed_handles(
                &tree,
                &snap,
                &snap.visible,
                Scope::CurrentWorkspace,
                Handle(1),
                true
            ),
            vec![Handle(1)],
            "the parked and the off-workspace windows are left open"
        );
    }

    #[test]
    fn a_one_window_press_gives_the_one_handle() {
        // A window row's press (a leaf, a child, anything the app
        // lookup does not resolve) closes that one window: the app
        // flag alone picks the set.
        let snap = grouped_two_apps();
        let (open, _) = grouped_session(&snap);
        let session = open.as_ref().expect("open");
        let tree = session.tree.as_ref().expect("tree");
        let one = |handle: Handle, app: bool| {
            doomed_handles(tree, &snap, &session.domain, session.listing, handle, app)
        };
        assert_eq!(one(Handle(2), false), vec![Handle(2)], "a child row");
        assert_eq!(
            one(Handle(99), false),
            vec![Handle(99)],
            "an unknown handle"
        );

        let snap = grouped_lone_parent();
        let (open, _) = grouped_session(&snap);
        let session = open.as_ref().expect("open");
        let tree = session.tree.as_ref().expect("tree");
        assert_eq!(
            doomed_handles(
                tree,
                &snap,
                &session.domain,
                session.listing,
                Handle(3),
                true
            ),
            vec![Handle(3)],
            "a leaf, flagged app: no parent row resolves"
        );
        assert_eq!(
            doomed_handles(
                tree,
                &snap,
                &session.domain,
                session.listing,
                Handle(99),
                true
            ),
            vec![Handle(99)],
            "an app flag that resolves no parent row"
        );
    }

    #[test]
    fn closing_an_app_row_advances_past_the_whole_group() {
        // The selection on the app row moves to the walk's next live
        // row past the whole group, never onto a doomed child.
        let snap = grouped_three_windows();
        let (mut open, expanded) = grouped_session(&snap);
        open.as_mut().expect("open").tree_sel = 0;
        assert!(prepare_close(
            open.as_mut().expect("open"),
            &snap,
            &expanded,
            &[Handle(1), Handle(2), Handle(3)]
        ));
        let session = open.as_ref().expect("open");
        assert_eq!(session.selected_handle(), Some(Handle(4)));
        assert_eq!(session.tree_sel, 4, "b's leaf row, past a's children");
    }

    #[test]
    fn a_group_close_leaves_a_selection_elsewhere_alone() {
        // The pointer path's rule holds for a set: a close that does
        // not sit under the selection moves nothing.
        let snap = grouped_three_windows();
        let (mut open, expanded) = grouped_session(&snap);
        open.as_mut().expect("open").tree_sel = 4;
        assert!(prepare_close(
            open.as_mut().expect("open"),
            &snap,
            &expanded,
            &[Handle(1), Handle(2), Handle(3)]
        ));
        let session = open.as_ref().expect("open");
        assert_eq!(session.selected_handle(), Some(Handle(4)));
        assert_eq!(session.tree_sel, 4);
    }

    #[test]
    fn the_query_finds_parked_windows_in_the_frozen_list() {
        // Flag-on (minimized-listing M2.2): the query narrows the
        // frozen list, never re-derives it, and the frozen list
        // carries the parked window, so typing its title selects it.
        let snap = snapshot(
            vec![
                titled(1, "editor", "code", 40),
                Toplevel {
                    title: "firefox — docs".to_string(),
                    app_id: "firefox".to_string(),
                    ..toplevel(2, &[1], State::MINIMIZED, 30)
                },
            ],
            Some(1),
        );
        let mut open = None;
        let mut expanded = HashSet::new();
        ring_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Listing {
                scope: Scope::CurrentWorkspace,
                minimized: true,
                display: None,
            },
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut expanded,
        );
        assert_eq!(
            open.as_ref().expect("session opened").frozen,
            vec![Handle(1), Handle(2)],
            "the frozen list carries the parked window"
        );
        assert!(type_into(&mut open, &snap, 'f'));
        assert_eq!(
            open.as_ref().expect("open").selected_handle(),
            Some(Handle(2)),
            "the query finds the parked window"
        );
    }

    #[test]
    fn closing_within_a_query_stays_inside_the_matches() {
        // A querying session closes in its narrowed sequence: the
        // doomed match's successor is another match, not the unfiltered
        // list's next row.
        let snap = snapshot(
            vec![
                titled(1, "firefox — docs", "firefox", 40),
                titled(2, "editor", "code", 30),
                titled(3, "firefox — mail", "firefox", 20),
            ],
            Some(1),
        );
        let (mut open, expanded) = flat_session(&snap);
        assert!(type_into(&mut open, &snap, 'f'));
        assert!(advance_off_doomed(
            open.as_mut().expect("open"),
            &snap,
            &expanded,
            &[Handle(1)]
        ));
        assert_eq!(
            open.as_ref().expect("open").selected_handle(),
            Some(Handle(3)),
            "the second match, never the editor"
        );
    }

    #[test]
    fn closing_a_window_the_selection_is_not_on_moves_nothing() {
        // The pointer path: the × closes the hovered row's window while
        // the keyboard's selection rests elsewhere: a close that does
        // not sit under the selection never moves it.
        let snap = snapshot(
            vec![
                titled(1, "a", "app.a", 30),
                titled(2, "b", "app.b", 20),
                titled(3, "c", "app.c", 10),
            ],
            Some(1),
        );
        let (mut open, expanded) = flat_session(&snap);
        open.as_mut().expect("open").ring.select(Handle(3));
        assert!(prepare_close(
            open.as_mut().expect("open"),
            &snap,
            &expanded,
            &[Handle(1)]
        ));
        assert_eq!(
            open.as_ref().expect("open").selected_handle(),
            Some(Handle(3)),
            "the selection stays on its own window"
        );
    }

    #[test]
    fn a_close_forgets_the_pointer_s_hovered_row() {
        // The card recomposes around a close, so the pointer's resting
        // row is stale the moment rows shift: the hover is forgotten,
        // and the × returns only when the pointer moves again.
        let snap = snapshot(
            vec![titled(1, "a", "app.a", 30), titled(2, "b", "app.b", 20)],
            Some(1),
        );
        let (mut open, expanded) = flat_session(&snap);
        open.as_mut().expect("open").hovered = Some((1, Handle(2)));
        assert!(prepare_close(
            open.as_mut().expect("open"),
            &snap,
            &expanded,
            &[Handle(2)]
        ));
        assert_eq!(
            open.as_ref().expect("open").hovered,
            None,
            "the recomposed card reveals no × until the pointer moves"
        );
    }

    #[test]
    fn hovered_row_validates_against_the_built_model() {
        // The × paints only where the pointer's pair (row, handle)
        // still matches the rows the card just built: a row past the
        // end, or a row whose window is no longer there, reveals
        // nothing: a stale index never offers a wrong window's close.
        let model = OverlayModel {
            workspace: String::new(),
            rows: vec![RowModel {
                handle: Some(Handle(1)),
                ..RowModel::default()
            }],
            ..OverlayModel::default()
        };
        assert_eq!(hovered_row(&model, Some((0, Handle(1)))), Some(0));
        assert_eq!(
            hovered_row(&model, Some((1, Handle(1)))),
            None,
            "a row past the model's end"
        );
        assert_eq!(
            hovered_row(&model, Some((0, Handle(2)))),
            None,
            "the row no longer carries that window"
        );
        assert_eq!(hovered_row(&model, None), None);
    }

    #[test]
    fn a_grouped_quick_tap_selects_the_second_apps_front_window() {
        // The opening Alt+Tab steps to the next *app entry* (level 1,
        // never descending), so a quick tap activates the MRU-second
        // app's front window: here b1 (the implied [alt]+1 of the b
        // entry), where the flat ring would step to a2.
        let snap = grouped_two_apps();
        let (open, _) = grouped_session(&snap);
        assert_eq!(
            open.as_ref().expect("opened").selected_handle(),
            Some(Handle(3)),
            "quick-tap lands on b's front window"
        );

        let mut flat = None;
        let flat_target = session_step(
            &mut flat,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        assert_eq!(flat_target, Some(Handle(2)), "flat keeps the MRU-second");
    }

    #[test]
    fn the_last_active_app_fronts_its_group_as_the_top_parent_row() {
        // The owner's stated contract: the most recently active app
        // sits at the top of the list as its group's parent: a pure
        // layer entry whose implied window is the app's own most
        // recently active window, its first child.
        let snap = grouped_two_apps();
        let (open, expanded) = grouped_session(&snap);
        let session = open.as_ref().expect("opened");
        let tree = session.tree.as_ref().expect("grouped session");
        assert_eq!(tree.rows()[0].kind, switcher::RowKind::Parent);
        assert_eq!(tree.rows()[0].app_id, "app.a");
        assert_eq!(
            tree.rows()[0].handle,
            Handle(1),
            "the entry carries its app's front window"
        );
        // Expanded, the first child is that same window: [alt]+1.
        let mut expanded = expanded;
        expanded.insert("app.a".to_string());
        let visible = grouped_visible(session, &snap, &expanded);
        assert_eq!(tree.rows()[1].kind, switcher::RowKind::Child);
        assert_eq!(tree.rows()[1].handle, Handle(1));
        assert!(visible.contains(&1), "expansion shows the front child");
    }

    #[test]
    fn collapsed_tab_steps_entries_and_wraps() {
        // Collapsed, the visible sequence is the entries (parents and
        // leaves alike), and Tab steps it linearly, wrapping; a child
        // is never visible, so never landed on, while collapsed.
        let snap = grouped_lone_parent();
        let (mut open, expanded) = grouped_session(&snap);
        assert_eq!(
            open.as_ref().expect("open").selected_handle(),
            Some(Handle(3)),
            "opening press: a's entry → c's leaf"
        );
        step_visible(
            open.as_mut().expect("open"),
            &snap,
            &expanded,
            Direction::Next,
        );
        assert_eq!(
            open.as_ref().expect("open").selected_handle(),
            Some(Handle(1)),
            "wraps back to a's entry"
        );
        step_visible(
            open.as_mut().expect("open"),
            &snap,
            &expanded,
            Direction::Previous,
        );
        assert_eq!(
            open.as_ref().expect("open").selected_handle(),
            Some(Handle(3)),
            "Previous returns to c's leaf"
        );
    }

    #[test]
    fn visible_steps_walk_the_shown_rows_linearly() {
        // ↓/↑ and the wheel walk the *visible* sequence: collapsed, the
        // children are skipped exactly as they are not shown; expanded,
        // the walk threads through them and across group boundaries.
        let snap = grouped_lone_parent();
        let (mut open, expanded) = grouped_session(&snap);
        // Collapsed: [P-a1, L-c1]: the step from c1 wraps to a1.
        step_visible(
            open.as_mut().expect("open"),
            &snap,
            &expanded,
            Direction::Previous,
        );
        assert_eq!(open.as_ref().expect("open").tree_sel, 0);
        // Expanded: [P-a1, C-a1, C-a2, L-c1]: the walk threads the
        // children, one row per step.
        let mut expanded = expanded;
        expanded.insert("app.a".to_string());
        step_visible(
            open.as_mut().expect("open"),
            &snap,
            &expanded,
            Direction::Next,
        );
        assert_eq!(open.as_ref().expect("open").tree_sel, 1);
        step_visible(
            open.as_mut().expect("open"),
            &snap,
            &expanded,
            Direction::Next,
        );
        assert_eq!(open.as_ref().expect("open").tree_sel, 2);
        step_visible(
            open.as_mut().expect("open"),
            &snap,
            &expanded,
            Direction::Next,
        );
        assert_eq!(
            open.as_ref().expect("open").tree_sel,
            3,
            "crosses to the leaf"
        );
    }

    #[test]
    fn entering_owns_group_skips_the_active_window() {
        // The owner's Firefox trace: entering your own app's group
        // never lands on the window the gesture started from: the
        // selection steps one past it (a2), exactly as the opening
        // Alt+Tab steps past the active window.
        let snap = grouped_two_apps();
        let (mut open, mut expanded) = grouped_session(&snap);
        // The opening press moved the selection to b; walk back to a's
        // entry and enter it.
        open.as_mut().expect("open").tree_sel = 0; // a's entry; active = a1
        assert!(enter_group(
            open.as_mut().expect("open"),
            &snap,
            &mut expanded,
            Direction::Next
        ));
        assert_eq!(
            open.as_ref().expect("open").tree_sel,
            2,
            "enters past the active a1 onto a2"
        );
        assert!(
            expanded.contains("app.a"),
            "entering expands the group, persistently"
        );
    }

    #[test]
    fn entering_another_group_lands_on_its_front_window() {
        // Any other app's group: → lands on its most recently used
        // window (the implied [alt]+1), and expands it too.
        let snap = grouped_two_apps();
        let (mut open, mut expanded) = grouped_session(&snap);
        // The opening press left the selection on b's entry.
        assert!(enter_group(
            open.as_mut().expect("open"),
            &snap,
            &mut expanded,
            Direction::Next
        ));
        assert_eq!(
            open.as_ref().expect("open").tree_sel,
            4,
            "b's front child ([alt]+1)"
        );
        assert!(expanded.contains("app.b"));
    }

    #[test]
    fn entering_a_leaf_is_the_w3c_no_op() {
        // The end-node rule: a single-window app has no children to
        // enter, and nothing expands.
        let snap = grouped_lone_parent();
        let (mut open, mut expanded) = grouped_session(&snap);
        // The opening press left the selection on c's leaf.
        assert!(!enter_group(
            open.as_mut().expect("open"),
            &snap,
            &mut expanded,
            Direction::Next
        ));
        assert_eq!(open.as_ref().expect("open").tree_sel, 3);
        assert!(expanded.is_empty());
    }

    #[test]
    fn left_arrow_exits_a_child_and_collapses_a_parent() {
        // ← on a child returns to its parent row; on an expanded
        // parent it collapses the group (the state persists); on a
        // collapsed entry and on a leaf it is the W3C root no-op.
        let snap = grouped_two_apps();
        let (mut open, expanded) = grouped_session(&snap);
        let session = open.as_mut().expect("open");
        session.tree_sel = 2; // a's second child
        let mut expanded = expanded;
        assert!(exit_group(open.as_mut().expect("open"), &mut expanded));
        assert_eq!(
            open.as_ref().expect("open").tree_sel,
            0,
            "exits to a's entry"
        );
        // A collapsed entry's exit moves nothing.
        assert!(!exit_group(open.as_mut().expect("open"), &mut expanded));
        // Expanded entry: the exit collapses it, selection holding.
        expanded.insert("app.a".to_string());
        assert!(exit_group(open.as_mut().expect("open"), &mut expanded));
        assert_eq!(open.as_ref().expect("open").tree_sel, 0);
        assert!(!expanded.contains("app.a"), "collapsed, persistently");
        // A leaf's exit moves nothing either.
        open.as_mut().expect("open").tree_sel = 3; // b's entry, collapsed
        let _ = &mut expanded;
        open.as_mut().expect("open").tree_sel = 5; // b's second child
        assert!(exit_group(open.as_mut().expect("open"), &mut expanded));
        open.as_mut().expect("open").tree_sel = 4;
    }

    #[test]
    fn expansion_state_persists_across_gestures() {
        // Collapsed by default at the first gesture; whatever the
        // gesture expanded, the next gesture's card shows expanded.
        let snap = grouped_two_apps();
        let (mut open, mut expanded) = grouped_session(&snap);
        enter_group(
            open.as_mut().expect("open"),
            &snap,
            &mut expanded,
            Direction::Next,
        );
        let second = grouped_visible(open.as_ref().expect("open"), &snap, &expanded);
        assert!(
            second.contains(&4) && second.contains(&5),
            "b's children show"
        );
        // A fresh session over the same expansion state starts
        // expanded where the last one left it.
        open = None;
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            true,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut expanded,
        );
        let visible = grouped_visible(open.as_ref().expect("reopened"), &snap, &expanded);
        assert!(
            visible.contains(&4),
            "the next gesture inherits the expansion"
        );
    }

    #[test]
    fn the_grouped_tree_freezes_at_open() {
        // A window of a new app activating mid-gesture changes nothing:
        // the frozen tree has no row for it, so it is neither visible
        // on the card nor addressable into the session: regrouping
        // waits for the next session.
        let snap = grouped_two_apps();
        let (mut open, expanded) = grouped_session(&snap);
        let mut drifted = grouped_two_apps();
        drifted
            .toplevels
            .push(app_toplevel(5, "app.c", &[1], State::ACTIVATED, 99));
        let visible = grouped_visible(open.as_ref().expect("open"), &drifted, &expanded);
        assert!(
            !visible.iter().any(|&index| index > 5),
            "app.c never joined the card"
        );
        assert_eq!(
            open.as_mut()
                .expect("open")
                .select_handle(Handle(5))
                .map(|_| ()),
            None,
            "a window opened mid-gesture cannot be selected into the session"
        );
    }

    #[test]
    fn a_group_front_window_selects_its_parent_row() {
        // The parent and its first child carry the same window; a
        // handle-only selection (a click, a Ctrl+N commit) resolves to
        // the parent row (the entry), and commits the same window
        // either way.
        let snap = grouped_two_apps();
        let (mut open, expanded) = grouped_session(&snap);
        let session = open.as_mut().expect("open");
        session.visible = grouped_visible(session, &snap, &expanded);
        assert!(
            open.as_mut()
                .expect("open")
                .select_handle(Handle(1))
                .is_some()
        );
        assert_eq!(
            open.as_ref().expect("open").tree_sel,
            0,
            "the ambiguous front window selects the entry row"
        );
    }

    #[test]
    fn pointer_rows_map_through_the_stored_visible_sequence() {
        // A hover crossing addresses its model row exactly: content
        // rows map through visible + viewport; continuation rows are
        // inert. The row index is what disambiguates a group's front
        // window from its entry.
        let snap = grouped_two_apps();
        let (mut open, expanded) = grouped_session(&snap);
        let mut expanded = expanded;
        expanded.insert("app.a".to_string());
        expanded.insert("app.b".to_string());
        let session = open.as_mut().expect("open");
        session.visible = grouped_visible(session, &snap, &expanded);
        // A synthetic viewport: rows 1..3 of the 6-row visible list,
        // the bottom slot a continuation row.
        session.viewport = Some(crate::ui::Viewport {
            start: 1,
            content: 2,
            top: false,
            bottom: true,
        });
        let session = open.as_ref().expect("open");
        assert_eq!(session.tree_row_at(0), Some(1));
        assert_eq!(session.tree_row_at(1), Some(2));
        assert_eq!(session.tree_row_at(2), None, "the bottom `…` row is inert");
    }

    #[test]
    fn same_app_sessions_stay_flat_under_grouping() {
        // The exemption: a same-app session is already app-scoped, so
        // grouping never re-partitions it: no tree, the flat app ring.
        let snap = same_app_snapshot();
        let mut open = None;
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            true,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            true,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        let session = open.as_ref().expect("session opened");
        assert!(session.tree.is_none(), "same-app sessions carry no tree");
        assert_eq!(session.ring.selected(), Some(Handle(3)));
    }

    // --- the text decision (typography TY4) --------------------------------

    /// The committed fixture's text system (see `res/test-fonts`).
    fn fixture_text_system() -> crate::text::TextSystem {
        crate::text::TextSystem::from_dir(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("res/test-fonts"),
        )
    }

    #[test]
    fn resolve_text_paints_the_bitmap_floor_when_no_fonts_load() {
        // SC 5: an injected empty fontdb paints the font8x8 card.
        let mut empty = crate::text::TextSystem::empty();
        assert_eq!(empty.face_count(), 0);
        assert_eq!(
            resolve_text(&mut empty, &crate::text::FontSetting::Default, || {
                "Follow Face".to_owned()
            }),
            crate::text::TextDecision::Bitmap
        );
        // Even a configured family cannot reach the System stack
        // against an empty database: the floor is the floor.
        assert_eq!(
            resolve_text(
                &mut empty,
                &crate::text::FontSetting::Family("Open Sans".to_owned()),
                || "Follow Face".to_owned()
            ),
            crate::text::TextDecision::Bitmap
        );
    }

    #[test]
    fn resolve_text_keeps_a_configured_family_the_database_knows() {
        let mut system = fixture_text_system();
        assert_eq!(
            resolve_text(
                &mut system,
                &crate::text::FontSetting::Family("Open Sans".to_owned()),
                || unreachable!("an installed family never reads the follow store")
            ),
            crate::text::TextDecision::System {
                family: "Open Sans".to_owned()
            }
        );
    }

    #[test]
    fn resolve_text_falls_back_to_the_follow_for_unknown_and_default() {
        let mut system = fixture_text_system();
        // A configured-but-missing family: the diagnostic names the key
        // (stderr) and the follow's answer paints.
        assert_eq!(
            resolve_text(
                &mut system,
                &crate::text::FontSetting::Family("Not Installed".to_owned()),
                || "Follow Face".to_owned()
            ),
            crate::text::TextDecision::System {
                family: "Follow Face".to_owned()
            }
        );
        // Default: the follow's answer, nothing else consulted.
        assert_eq!(
            resolve_text(&mut system, &crate::text::FontSetting::Default, || {
                "Follow Face".to_owned()
            }),
            crate::text::TextDecision::System {
                family: "Follow Face".to_owned()
            }
        );
    }

    /// The text twin of the frozen-palette seam: the decision resolves
    /// once at open and freezes for the session's life: a font edit
    /// landing mid-gesture (here: the decision the next invocation
    /// would resolve) changes nothing until the session closes and the
    /// next press starts fresh.
    #[test]
    fn an_open_session_keeps_its_frozen_text_across_a_font_edit() {
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::default(), 20),
            ],
            Some(1),
        );
        let mut open = None;
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::System {
                family: "Open Sans".to_owned(),
            },
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        assert_eq!(
            open.as_ref().expect("session opened").text,
            crate::text::TextDecision::System {
                family: "Open Sans".to_owned()
            }
        );

        // The config flips fonts between presses; the open session
        // still paints the face it was opened with.
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        assert_eq!(
            open.as_ref().expect("session still open").text,
            crate::text::TextDecision::System {
                family: "Open Sans".to_owned()
            },
            "a mid-gesture font edit must not repaint the open session"
        );

        // The next press after the session ends starts fresh: the new
        // decision applies.
        open = None;
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        assert_eq!(
            open.as_ref().expect("fresh session opened").text,
            crate::text::TextDecision::Bitmap
        );
    }

    // --- grouped-horizontal: the combined session (GH1) -------------------

    /// Opens a combined (grouped-horizontal) session on `snap` with one
    /// opening Alt+Tab: the grouped twin with a horizontal layout.
    fn combined_session(snap: &Snapshot) -> (Option<Switch>, HashSet<String>) {
        combined_session_listing(snap, Scope::CurrentWorkspace)
    }

    /// [`combined_session`] under a caller-chosen listing: the flag-on
    /// strip pins (minimized-listing M2.2) open through it.
    fn combined_session_listing(
        snap: &Snapshot,
        listing: impl Into<Listing>,
    ) -> (Option<Switch>, HashSet<String>) {
        let mut open = None;
        let mut expanded = HashSet::new();
        session_step(
            &mut open,
            snap,
            &snap.visible,
            Direction::Next,
            listing,
            false,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            true,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Horizontal,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut expanded,
        );
        (open, expanded)
    }

    /// Three two-window apps, MRU a1, a2, b1, b2, c1, c2. The frozen
    /// tree reads [P-a1, C-a1, C-a2, P-b1, C-b1, C-b2, P-c1, C-c1,
    /// C-c2]: apps at tree indices 0, 3, 6.
    fn combined_three_apps() -> Snapshot {
        snapshot(
            vec![
                app_toplevel(1, "app.a", &[1], State::ACTIVATED, 60),
                app_toplevel(2, "app.a", &[1], State::default(), 50),
                app_toplevel(3, "app.b", &[1], State::default(), 40),
                app_toplevel(4, "app.b", &[1], State::default(), 30),
                app_toplevel(5, "app.c", &[1], State::default(), 20),
                app_toplevel(6, "app.c", &[1], State::default(), 10),
            ],
            Some(1),
        )
    }

    /// The three-apps fixture with b's second window gone mid-gesture:
    /// the frozen tree keeps both of b's children, the live set keeps
    /// one: the shape the shrink rule and the ≥2 rule decide over.
    fn combined_three_apps_b_shrunk() -> Snapshot {
        snapshot(
            vec![
                app_toplevel(1, "app.a", &[1], State::ACTIVATED, 60),
                app_toplevel(2, "app.a", &[1], State::default(), 50),
                app_toplevel(3, "app.b", &[1], State::default(), 40),
                app_toplevel(5, "app.c", &[1], State::default(), 20),
                app_toplevel(6, "app.c", &[1], State::default(), 10),
            ],
            Some(1),
        )
    }

    #[test]
    fn combined_opening_press_lands_on_the_second_app_tile() {
        // The quick-tap criterion: the opening press steps the app band
        // once (the second app tile), and release activates that app's
        // MRU-front window.
        let snap = grouped_two_apps();
        let (open, _expanded) = combined_session(&snap);
        let session = open.as_ref().expect("session opened");
        assert_eq!(session.tree_sel, 3, "b's parent tile");
        assert_eq!(session.selected_handle(), Some(Handle(3)));
    }

    #[test]
    fn combined_tab_walks_the_run_before_stepping_apps() {
        // Tab steps the app tiles from an app tile; from inside an open
        // run it joins the linear walk: the run's windows step one at
        // a time and the run stays open until the walk steps off its
        // edge (the vertical Tab's row-by-row walk through an expanded
        // group, the run closing by derivation only when the selection
        // leaves it). Shift+Tab mirrors at the run's front edge.
        let snap = grouped_two_apps();
        let (mut open, _expanded) = combined_session(&snap);
        let session = open.as_mut().expect("open");
        session.tree_sel = 1; // a's front child, inside the run
        step_apps(session, &snap, Direction::Next);
        assert_eq!(session.tree_sel, 2, "the run's second window, run open");
        step_apps(session, &snap, Direction::Next);
        assert_eq!(session.tree_sel, 3, "off the edge onto b's tile");
        step_apps(session, &snap, Direction::Next);
        assert_eq!(session.tree_sel, 0, "app tiles step and wrap as before");
        step_apps(session, &snap, Direction::Previous);
        assert_eq!(session.tree_sel, 3, "wraps back");
        // Shift+Tab from the run's front edge lands on the app tile
        // before the run's parent.
        session.tree_sel = 1; // a's front child again
        step_apps(session, &snap, Direction::Previous);
        assert_eq!(session.tree_sel, 3, "off the front edge onto b's tile");
    }

    #[test]
    fn combined_arrows_step_the_visible_sequence() {
        // ←/→ step the visible strip sequence linearly, wrapping:
        // windows and app tiles alike. Stepping off a run onto a
        // neighboring tile closes the run (the shape follows the
        // selection by derivation).
        let snap = grouped_two_apps();
        let (mut open, _expanded) = combined_session(&snap);
        // The closed strip: b's tile (3) → wraps to a's (0).
        let session = open.as_mut().expect("open");
        session.tree_sel = 3;
        step_band(session, &snap, Direction::Next);
        assert_eq!(session.tree_sel, 0, "the closed strip wraps");
        // a's run: the front child (1) → the second (2) → steps off
        // onto b's tile; ← off the run's front wraps onto b's tile too.
        session.tree_sel = 1;
        step_band(session, &snap, Direction::Next);
        assert_eq!(session.tree_sel, 2);
        step_band(session, &snap, Direction::Next);
        assert_eq!(session.tree_sel, 3, "steps off the run onto b's tile");
        assert_eq!(
            strip_sequence(open.as_ref().expect("open"), &snap),
            vec![0, 3],
            "the run closed by derivation"
        );
        open.as_mut().expect("open").tree_sel = 1;
        step_band(open.as_mut().expect("open"), &snap, Direction::Previous);
        assert_eq!(
            open.as_ref().expect("open").tree_sel,
            3,
            "backwards off the run wraps onto b's tile"
        );
    }

    #[test]
    fn combined_down_opens_the_run_and_up_exits() {
        // ↓ from an app tile opens its run on the MRU-front window; ↑
        // from a window tile selects its parent row: the run closes by
        // derivation, the strip's two shapes one key apart.
        let snap = grouped_two_apps();
        let (mut open, _expanded) = combined_session(&snap);
        let session = open.as_mut().expect("open");
        session.tree_sel = 0; // a's parent
        assert!(enter_band(session, &snap));
        assert_eq!(session.tree_sel, 1, "a's front child");
        assert!(exit_band(session));
        assert_eq!(session.tree_sel, 0, "back on a's tile");
    }

    #[test]
    fn combined_level_keys_no_op_at_their_edges() {
        // The W3C no-ops: ↓ from a window tile (deepest level) and ↑
        // from a level-1 tile (root): parent and leaf kinds alike, the
        // selection never moves. (↓'s ≥2 floor is
        // `combined_down_holds_the_two_window_floor` below.)
        let two = grouped_two_apps();
        let (mut open, _expanded) = combined_session(&two);
        let session = open.as_mut().expect("open");
        session.tree_sel = 1; // a's child, inside the run
        assert!(!enter_band(session, &two), "↓ on a window tile");
        assert_eq!(session.tree_sel, 1);
        session.tree_sel = 0; // a's parent
        assert!(!exit_band(session), "↑ on a parent tile");
        assert_eq!(session.tree_sel, 0);
        let lone = grouped_lone_parent();
        let (mut lone_open, _) = combined_session(&lone);
        let session = lone_open.as_mut().expect("open");
        session.tree_sel = 3; // c's leaf
        assert!(!exit_band(session), "↑ on a leaf tile");
        assert_eq!(session.tree_sel, 3);
    }

    #[test]
    fn combined_down_enters_each_of_three_apps_children() {
        // No collapse state anywhere: ↓ from *each* app tile enters that
        // app's children in one press (the walk over three apps), and
        // the expansion set stays empty throughout (the combined card
        // never touches it).
        let snap = combined_three_apps();
        let (mut open, expanded) = combined_session(&snap);
        for (parent, first_child) in [(0usize, 1usize), (3, 4), (6, 7)] {
            let session = open.as_mut().expect("open");
            session.tree_sel = parent;
            assert!(enter_band(session, &snap), "enters from tree row {parent}");
            assert_eq!(session.tree_sel, first_child, "the app's MRU-front window");
            assert!(
                !session.tree.as_ref().expect("tree").rows()[first_child]
                    .app_id
                    .is_empty()
            );
        }
        assert!(expanded.is_empty(), "no collapse state exists");
    }

    #[test]
    fn combined_grave_opens_the_apps_windows_from_its_tile() {
        // The key above Tab from an app tile: open that app's windows (
        // Next on the MRU-front window (↓'s twin), Shift on the last),
        // across all three apps. The strip derives its run from the
        // selection alone: the press never writes expansion state.
        let snap = combined_three_apps();
        let (mut open, mut expanded) = combined_session(&snap);
        for (parent, front, last) in [(0usize, 1usize, 2usize), (3, 4, 5), (6, 7, 8)] {
            let session = open.as_mut().expect("open");
            session.tree_sel = parent;
            assert!(toggle_or_cycle(
                &mut open,
                &snap,
                &mut expanded,
                Direction::Next
            ));
            assert_eq!(
                open.as_ref().expect("open").tree_sel,
                front,
                "the MRU-front window"
            );
            open.as_mut().expect("open").tree_sel = parent;
            assert!(toggle_or_cycle(
                &mut open,
                &snap,
                &mut expanded,
                Direction::Previous
            ));
            assert_eq!(
                open.as_ref().expect("open").tree_sel,
                last,
                "Shift opens on the last"
            );
        }
        assert!(expanded.is_empty(), "the strip never expands");
    }

    #[test]
    fn combined_grave_cycles_within_the_app_and_wraps() {
        // From a window tile the key cycles the focused app's windows,
        // wrapping at both ends, never onto another app's rows (that
        // walk is ←/→ and Tab), and the run stays open while it
        // cycles: only a tile press (↓'s twin, the toggle half) opens
        // or closes it.
        let snap = grouped_two_apps();
        let (mut open, mut expanded) = combined_session(&snap);
        open.as_mut().expect("open").tree_sel = 1; // a's front child
        assert!(toggle_or_cycle(
            &mut open,
            &snap,
            &mut expanded,
            Direction::Next
        ));
        assert_eq!(open.as_ref().expect("open").tree_sel, 2, "a's second");
        assert!(toggle_or_cycle(
            &mut open,
            &snap,
            &mut expanded,
            Direction::Next
        ));
        assert_eq!(
            open.as_ref().expect("open").tree_sel,
            1,
            "wraps to the front"
        );
        assert!(toggle_or_cycle(
            &mut open,
            &snap,
            &mut expanded,
            Direction::Previous
        ));
        assert_eq!(open.as_ref().expect("open").tree_sel, 2, "Shift wraps back");
        for _ in 0..4 {
            assert!(toggle_or_cycle(
                &mut open,
                &snap,
                &mut expanded,
                Direction::Next
            ));
            let session = open.as_ref().expect("open");
            assert!(
                session.tree_sel == 1 || session.tree_sel == 2,
                "never crosses into b's rows (at {})",
                session.tree_sel
            );
        }
        assert!(
            expanded.is_empty(),
            "the strip never writes expansion state"
        );
    }

    #[test]
    fn combined_grave_falls_through_to_the_query() {
        // While a query stands the session is flat (flatten-on-query),
        // so the press types the key's own char instead of walking:
        // the backtick bare, `~` shifted (the keysym Alt+Shift+` really
        // delivers): the level lives in the daemon, key_input stays
        // pure.
        let snap = grouped_two_apps();
        let (mut open, mut expanded) = combined_session(&snap);
        open.as_mut().expect("open").tree_sel = 1;
        assert!(type_into(&mut open, &snap, 'b'));
        assert!(toggle_or_cycle(
            &mut open,
            &snap,
            &mut expanded,
            Direction::Next
        ));
        let session = open.as_ref().expect("open");
        assert_eq!(session.query, "b`", "the backtick appended");
        assert!(session.filtered.is_some(), "still a querying session");
        assert_eq!(session.tree_sel, 1, "the walk never ran");
        assert!(toggle_or_cycle(
            &mut open,
            &snap,
            &mut expanded,
            Direction::Previous
        ));
        assert_eq!(
            open.as_ref().expect("open").query,
            "b`~",
            "the tilde appended"
        );
    }

    #[test]
    fn combined_grave_holds_a_one_window_app_without_dead_ends() {
        // A single-window app: from its tile the key selects its one
        // window; from the window itself it stays put: no dead end in
        // either direction.
        let lone = grouped_lone_parent();
        let (mut open, mut expanded) = combined_session(&lone);
        open.as_mut().expect("open").tree_sel = 3; // c's leaf tile
        assert!(toggle_or_cycle(
            &mut open,
            &lone,
            &mut expanded,
            Direction::Next
        ));
        assert_eq!(
            open.as_ref().expect("open").tree_sel,
            3,
            "selects its one window"
        );
        assert!(toggle_or_cycle(
            &mut open,
            &lone,
            &mut expanded,
            Direction::Next
        ));
        assert_eq!(
            open.as_ref().expect("open").tree_sel,
            3,
            "stays put from the window"
        );
        assert!(toggle_or_cycle(
            &mut open,
            &lone,
            &mut expanded,
            Direction::Previous
        ));
        assert_eq!(
            open.as_ref().expect("open").tree_sel,
            3,
            "stays put backwards too"
        );
    }

    #[test]
    fn vertical_grave_opens_the_apps_windows_from_its_entry() {
        // From a collapsed app entry the press opens that app's windows
        // (Next on the MRU-front window, Shift on the last), and the
        // group expands for it, the state → shares, persisting past the
        // gesture. Pressing again collapses: the flag decides.
        let snap = grouped_two_apps();
        let (mut open, mut expanded) = grouped_session(&snap);
        for (parent, front, last) in [(0usize, 1usize, 2usize), (3, 4, 5)] {
            expanded.clear();
            open.as_mut().expect("open").tree_sel = parent;
            assert!(!expanded.contains(tree_app(&open, parent)));
            assert!(toggle_or_cycle(
                &mut open,
                &snap,
                &mut expanded,
                Direction::Next
            ));
            assert_eq!(
                open.as_ref().expect("open").tree_sel,
                front,
                "the MRU-front window"
            );
            assert!(
                expanded.contains(tree_app(&open, parent)),
                "the group opened"
            );
            // The same entry press, now expanded, collapses in place.
            open.as_mut().expect("open").tree_sel = parent;
            assert!(toggle_or_cycle(
                &mut open,
                &snap,
                &mut expanded,
                Direction::Next
            ));
            assert_eq!(
                open.as_ref().expect("open").tree_sel,
                parent,
                "the entry holds the selection"
            );
            assert!(expanded.is_empty(), "the group collapsed");
            // Reopened backwards onto the last window.
            assert!(toggle_or_cycle(
                &mut open,
                &snap,
                &mut expanded,
                Direction::Previous
            ));
            assert_eq!(
                open.as_ref().expect("open").tree_sel,
                last,
                "Shift opens on the last"
            );
            assert!(expanded.contains(tree_app(&open, parent)));
        }
    }

    #[test]
    fn vertical_grave_cycles_within_the_app_and_wraps() {
        // From a window row the key cycles the app's windows, wrapping
        // at both ends, never onto another app's rows (that walk is
        // ←/→ and the linear Tab), and the group stays expanded while
        // it cycles: collapsing is the entry press's half of the key,
        // and ← keeps it from a child too.
        let snap = grouped_two_apps();
        let (mut open, mut expanded) = grouped_session(&snap);
        open.as_mut().expect("open").tree_sel = 1; // a's front child
        expanded.insert(tree_app(&open, 1).to_string());
        assert!(toggle_or_cycle(
            &mut open,
            &snap,
            &mut expanded,
            Direction::Next
        ));
        assert_eq!(open.as_ref().expect("open").tree_sel, 2, "a's second");
        assert!(toggle_or_cycle(
            &mut open,
            &snap,
            &mut expanded,
            Direction::Next
        ));
        assert_eq!(
            open.as_ref().expect("open").tree_sel,
            1,
            "wraps to the front"
        );
        assert!(toggle_or_cycle(
            &mut open,
            &snap,
            &mut expanded,
            Direction::Previous
        ));
        assert_eq!(open.as_ref().expect("open").tree_sel, 2, "Shift wraps back");
        for _ in 0..4 {
            assert!(toggle_or_cycle(
                &mut open,
                &snap,
                &mut expanded,
                Direction::Next
            ));
            let session = open.as_ref().expect("open");
            assert!(
                session.tree_sel == 1 || session.tree_sel == 2,
                "never crosses into b's rows (at {})",
                session.tree_sel
            );
        }
        assert!(
            expanded.contains(tree_app(&open, 0)),
            "the group stays expanded while cycling"
        );
    }

    #[test]
    fn vertical_grave_falls_through_to_the_query() {
        // A standing query types the key's own char in the vertical tree
        // exactly as in the strip: the flatten-on-query rule, the level
        // in the daemon.
        let snap = grouped_two_apps();
        let (mut open, mut expanded) = grouped_session(&snap);
        open.as_mut().expect("open").tree_sel = 1;
        assert!(type_into(&mut open, &snap, 'b'));
        assert!(toggle_or_cycle(
            &mut open,
            &snap,
            &mut expanded,
            Direction::Next
        ));
        let session = open.as_ref().expect("open");
        assert_eq!(session.query, "b`", "the backtick appended");
        assert!(session.filtered.is_some(), "still a querying session");
        assert_eq!(session.tree_sel, 1, "the walk never ran");
        assert!(toggle_or_cycle(
            &mut open,
            &snap,
            &mut expanded,
            Direction::Previous
        ));
        assert_eq!(
            open.as_ref().expect("open").query,
            "b`~",
            "the tilde appended"
        );
    }

    #[test]
    fn vertical_grave_holds_a_one_window_app_without_dead_ends() {
        // A single-window app: from its leaf row the key selects its one
        // window without inventing expansion state; from a multi-window
        // app's entry the ≥2-floor holds the no-dead-end guarantee.
        let lone = grouped_lone_parent();
        let (mut open, mut expanded) = grouped_session(&lone);
        open.as_mut().expect("open").tree_sel = 3; // c's leaf row
        assert!(toggle_or_cycle(
            &mut open,
            &lone,
            &mut expanded,
            Direction::Next
        ));
        assert_eq!(
            open.as_ref().expect("open").tree_sel,
            3,
            "selects its one window"
        );
        assert!(toggle_or_cycle(
            &mut open,
            &lone,
            &mut expanded,
            Direction::Previous
        ));
        assert_eq!(
            open.as_ref().expect("open").tree_sel,
            3,
            "stays put backwards too"
        );
        assert!(expanded.is_empty(), "a leaf never expands");
    }

    #[test]
    fn combined_steps_flow_through_session_step() {
        // The Step arm (Tab-alias arrows, wheel) routes through
        // session_step into the strip's linear walk, not the vertical
        // linear walk: from a's front child inside the run, one step
        // lands on a's second window: never on b's rows.
        let snap = grouped_two_apps();
        let (mut open, mut expanded) = combined_session(&snap);
        open.as_mut().expect("open").tree_sel = 1;
        let selected = session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            true,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Horizontal,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut expanded,
        );
        assert_eq!(selected, Some(Handle(2)), "stays inside the run");
        assert_eq!(open.as_ref().expect("open").tree_sel, 2);
    }

    #[test]
    fn combined_pointer_rows_map_through_the_strip_sequence() {
        // A pointer crossing maps through the one-sequence map: the
        // stored strip (visible + viewport) addresses the exact tree
        // row, so hovering a window tile inside a run selects that
        // window even though its handle is also its app's parent row,
        // and the shape follows the selection by derivation.
        let snap = grouped_two_apps();
        let (mut open, _expanded) = combined_session(&snap);
        let session = open.as_mut().expect("open");
        // a's run open at a's slot, b's tile after it.
        session.visible = vec![1, 2, 3];
        session.viewport = Some(crate::ui::Viewport {
            start: 0,
            content: 3,
            top: false,
            bottom: false,
        });
        assert!(session.select_pointer_row(1, Some(Handle(3))));
        assert_eq!(session.tree_sel, 2, "a's second window, not its parent");
        assert!(session.select_pointer_row(0, Some(Handle(1))));
        assert_eq!(session.tree_sel, 1, "the window tile, not its parent row");
        assert!(session.select_pointer_row(2, Some(Handle(3))));
        assert_eq!(session.tree_sel, 3, "b's app tile closes the run (derived)");
        assert!(
            !session.select_pointer_row(3, Some(Handle(3))),
            "past the window addresses nothing"
        );
    }

    #[test]
    fn combined_close_advances_the_strip_reading_order() {
        // Advance-then-close walks the strip's own reading order (the
        // derived sequence), skipping rows carrying the doomed window
        // (a parent tile and its front child are one window); the
        // session survives for repeated closes.
        let snap = grouped_two_apps();
        let (mut open, expanded) = combined_session(&snap);
        let session = open.as_mut().expect("open");
        session.tree_sel = 1; // a's front child, the run open
        assert!(prepare_close(session, &snap, &expanded, &[Handle(1)]));
        assert_eq!(session.tree_sel, 2, "the run's own next: a's second window");
        // Closing a's second window instead advances onto b's tile.
        let session = open.as_mut().expect("open");
        session.tree_sel = 2; // a's second child
        assert!(prepare_close(session, &snap, &expanded, &[Handle(2)]));
        assert_eq!(session.tree_sel, 3, "b's tile, the sequence's next");
    }

    #[test]
    fn the_strip_app_tile_closes_the_apps_live_windows() {
        // `group-close` on the strip: an app tile's × dooms every live
        // window of the app (the same derivation the tall tree uses),
        // and the selection on the tile advances past the whole group
        // to the next live tile. A window tile's × still dooms one.
        let snap = grouped_two_apps();
        let (mut open, expanded) = combined_session(&snap);
        let session = open.as_mut().expect("open");
        let doomed = doomed_handles(
            session.tree.as_ref().expect("tree"),
            &snap,
            &session.domain,
            session.listing,
            Handle(1),
            true,
        );
        assert_eq!(doomed, vec![Handle(1), Handle(2)], "a's two windows");
        session.tree_sel = 0; // a's app tile
        assert!(prepare_close(session, &snap, &expanded, &doomed));
        assert_eq!(session.tree_sel, 3, "b's app tile, past a's windows");
        assert_eq!(session.selected_handle(), Some(Handle(3)));
    }

    #[test]
    fn combined_sessions_ignore_the_expansion_state() {
        // The strip has no collapse state: a pre-populated expansion
        // set (a leftover from vertical grouped gestures) changes
        // nothing: the derivation never reads it, open or closed.
        let snap = grouped_two_apps();
        let mut expanded = HashSet::new();
        expanded.insert("app.a".to_string());
        let mut open = None;
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            true,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Horizontal,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut expanded,
        );
        let session = open.as_ref().expect("open");
        assert_eq!(session.tree_sel, 3, "the opening press stepped to b");
        assert_eq!(
            strip_sequence(session, &snap),
            vec![0, 3],
            "the closed strip, expansion ignored"
        );
        open.as_mut().expect("open").tree_sel = 4; // b's front child
        assert_eq!(
            strip_sequence(open.as_ref().expect("open"), &snap),
            vec![0, 4, 5],
            "the run opens by derivation, expansion ignored"
        );
        assert_eq!(
            expanded,
            HashSet::from(["app.a".to_string()]),
            "the derivation never touches the expansion set"
        );
    }

    // --- grouped-horizontal: the derived strip (`inplace-strip`) --------

    #[test]
    fn combined_pointer_dots_and_past_the_window_address_nothing() {
        // The one-sequence map behind a truncating viewport: content
        // rows map, the `…` tile and rows past the window address
        // nothing: the affordance never holds a selection.
        let snap = grouped_two_apps();
        let (mut open, _expanded) = combined_session(&snap);
        let session = open.as_mut().expect("open");
        // a's run open, windowed to two content tiles plus the dots.
        session.visible = vec![1, 2, 3];
        session.viewport = Some(crate::ui::Viewport {
            start: 0,
            content: 2,
            top: false,
            bottom: true,
        });
        assert_eq!(session.tree_row_at(0), Some(1), "the first content tile");
        assert_eq!(session.tree_row_at(1), Some(2), "the second content tile");
        assert_eq!(session.tree_row_at(2), None, "the dots tile");
        assert_eq!(session.tree_row_at(5), None, "past the window");
    }

    #[test]
    fn combined_hover_follows_the_derived_shape() {
        // Hovering selects the addressed tree row; the shape follows
        // the selection by derivation: a window tile inside the run
        // keeps the run open, an app tile closes it.
        let snap = grouped_two_apps();
        let (mut open, _expanded) = combined_session(&snap);
        let session = open.as_mut().expect("open");
        session.visible = vec![1, 2, 3]; // a's run open at a's slot
        session.viewport = Some(crate::ui::Viewport {
            start: 0,
            content: 3,
            top: false,
            bottom: false,
        });
        {
            let session = open.as_mut().expect("open");
            assert!(session.select_pointer_row(1, Some(Handle(3))));
            assert_eq!(session.tree_sel, 2, "a's second window");
        }
        assert_eq!(
            strip_sequence(open.as_ref().expect("open"), &snap),
            vec![1, 2, 3],
            "hovering a run window keeps the run open"
        );
        {
            let session = open.as_mut().expect("open");
            assert!(session.select_pointer_row(2, Some(Handle(3))));
            assert_eq!(session.tree_sel, 3, "b's app tile");
        }
        assert_eq!(
            strip_sequence(open.as_ref().expect("open"), &snap),
            vec![0, 3],
            "hovering an app tile closes the run"
        );
    }

    #[test]
    fn combined_click_commits_the_clicked_tile_not_the_selection() {
        // The click seam the pointer Click arm composes: the boundary's
        // captured handle selects through the one-sequence map and the
        // commit resolves the clicked tile's own window: inside a run,
        // a group's front window is its child tile alone, never its
        // parent row.
        let snap = grouped_two_apps();
        let (mut open, _expanded) = combined_session(&snap);
        let session = open.as_mut().expect("open");
        // The keyboard left the selection on b's tile; a's run is open.
        session.tree_sel = 3;
        session.visible = strip_sequence(session, &snap);
        assert_eq!(session.visible, vec![0, 3], "the selection closed a's run");
        // Reopen a's run the honest way (↓ on a's tile), then click a
        // window tile through the flow a click takes.
        session.tree_sel = 0;
        assert!(enter_band(session, &snap));
        session.visible = strip_sequence(session, &snap);
        assert_eq!(session.visible, vec![1, 2, 3], "a's run open");
        assert_eq!(session.select_handle(Handle(1)), Some(Handle(1)));
        assert_eq!(session.tree_sel, 1, "the child tile, not the parent row");
        assert_eq!(commit_target(session, &snap), Some(Handle(1)));
        assert_eq!(session.select_handle(Handle(3)), Some(Handle(3)));
        assert_eq!(session.tree_sel, 3, "b's front window is b's tile here");
        assert_eq!(commit_target(session, &snap), Some(Handle(3)));
    }

    #[test]
    fn the_strip_lists_parked_children_and_the_two_window_rule_counts_them() {
        // Flag-on (minimized-listing M2.2): the run's liveness filter is
        // the session's frozen listing, so parked children list in the
        // run (after the live one, the visible-first order), and the
        // ≥2-windows rule counts them: one live plus one parked child
        // opens the run a single-live parent never gets (the flag-off
        // twin is the duplicate-tile pin below).
        let snap = snapshot(
            vec![
                app_toplevel(1, "app.a", &[1], State::ACTIVATED, 60),
                app_toplevel(2, "app.a", &[1], State::MINIMIZED, 50),
                app_toplevel(3, "app.b", &[1], State::default(), 40),
            ],
            Some(1),
        );
        let (mut open, _expanded) = combined_session_listing(
            &snap,
            Listing {
                scope: Scope::CurrentWorkspace,
                minimized: true,
                display: None,
            },
        );
        open.as_mut().expect("open").tree_sel = 1; // a's live child
        assert_eq!(
            strip_sequence(open.as_ref().expect("open"), &snap),
            vec![1, 2, 3],
            "a's run lists live then parked, b's tile after"
        );
    }

    #[test]
    fn strip_opens_the_selected_childs_parent_run_in_place() {
        // The derived shape: a child selection replaces its app's tile
        // with the app's window run at that very slot: the other apps'
        // tiles stay in place around it, at the front and mid-list
        // alike. Nothing sits below; nothing is always-open.
        let snap = combined_three_apps();
        let (mut open, _expanded) = combined_session(&snap);
        open.as_mut().expect("open").tree_sel = 4; // b's front child
        assert_eq!(
            strip_sequence(open.as_ref().expect("open"), &snap),
            vec![0, 4, 5, 6],
            "b's run mid-list: a's tile, the run, c's tile"
        );
        open.as_mut().expect("open").tree_sel = 1; // a's front child
        assert_eq!(
            strip_sequence(open.as_ref().expect("open"), &snap),
            vec![1, 2, 3, 6],
            "a's run at the front: the run, b's tile, c's tile"
        );
    }

    #[test]
    fn strip_level1_selection_shows_plain_app_tiles() {
        // A level-1 selection closes every run: the plain level-1 rows,
        // parents and leaves alike.
        let snap = combined_three_apps();
        let (mut open, _expanded) = combined_session(&snap);
        open.as_mut().expect("open").tree_sel = 3; // b's parent tile
        assert_eq!(
            strip_sequence(open.as_ref().expect("open"), &snap),
            vec![0, 3, 6],
            "three app tiles, no run"
        );
        let lone = grouped_lone_parent();
        let (mut open, _expanded) = combined_session(&lone);
        open.as_mut().expect("open").tree_sel = 3; // c's leaf tile
        assert_eq!(
            strip_sequence(open.as_ref().expect("open"), &lone),
            vec![0, 3],
            "the parent tile and the leaf"
        );
    }

    #[test]
    fn strip_never_duplicates_a_single_window_app() {
        // The duplicate-tile bug's regression test: a single-window app
        // grows no run below its tile, so its window shows exactly once
        // however the strip is derived.
        let lone = grouped_lone_parent();
        let (mut open, _expanded) = combined_session(&lone);
        let session = open.as_mut().expect("open");
        session.tree_sel = 3; // c's leaf tile
        let tree = session.tree.as_ref().expect("tree");
        let handle = tree.rows()[3].handle;
        let count = strip_sequence(session, &lone)
            .iter()
            .filter(|&&index| tree.rows()[index].handle == handle)
            .count();
        assert_eq!(count, 1, "the leaf's window shows exactly once");
    }

    #[test]
    fn shrunk_parent_coerces_the_child_selection_onto_its_tile() {
        // The mid-gesture shrink: b down to one live window while its
        // front child holds the selection. The derivation closes the
        // run on its own; the coercion then moves the selection onto
        // b's tile, so no child ever dangles inside a run that no
        // longer derives.
        let full = combined_three_apps();
        let shrunk = combined_three_apps_b_shrunk();
        let (mut open, _expanded) = combined_session(&full);
        open.as_mut().expect("open").tree_sel = 4; // b's front child
        assert_eq!(
            strip_sequence(open.as_ref().expect("open"), &shrunk),
            vec![0, 3, 6],
            "the shrunk run is closed by derivation, coercion or not"
        );
        assert!(coerce_shrunk_run(open.as_mut().expect("open"), &shrunk));
        assert_eq!(
            open.as_ref().expect("open").tree_sel,
            3,
            "lands on b's tile"
        );
        assert_eq!(
            strip_sequence(open.as_ref().expect("open"), &shrunk),
            vec![0, 3, 6]
        );
        assert!(
            !coerce_shrunk_run(open.as_mut().expect("open"), &shrunk),
            "a level-1 selection never coerces"
        );
    }

    #[test]
    fn combined_down_holds_the_two_window_floor() {
        // The ≥2 rule: ↓ on a tile whose app holds fewer than two live
        // windows is a no-op: a single-window app commits directly and
        // never grows a run below its tile (the duplicate-tile bug's
        // grave), and a shrunk parent holds the same floor.
        let lone = grouped_lone_parent();
        let (mut open, _expanded) = combined_session(&lone);
        let session = open.as_mut().expect("open");
        session.tree_sel = 3; // c's leaf tile
        assert!(!enter_band(session, &lone), "a leaf opens nothing");
        assert_eq!(session.tree_sel, 3, "the selection stays on the leaf");
        let full = combined_three_apps();
        let shrunk = combined_three_apps_b_shrunk();
        let (mut open, _expanded) = combined_session(&full);
        let session = open.as_mut().expect("open");
        session.tree_sel = 3; // b's tile, shrunk to one live window
        assert!(
            !enter_band(session, &shrunk),
            "a shrunk parent opens nothing"
        );
        assert_eq!(session.tree_sel, 3);
    }

    #[test]
    fn strip_width_freezes_across_down_and_up() {
        // The width freeze: the closed and open shapes of one selection
        // compute one slot count, so ↓ and ↑ never resize the card:
        // the strip reflows inside the frozen grid and back.
        let snap = combined_three_apps();
        let (mut open, _expanded) = combined_session(&snap);
        let session = open.as_mut().expect("open");
        session.tree_sel = 3; // b's parent tile
        let (closed, closed_width) = strip_render(session, &snap);
        assert_eq!(closed, vec![0, 3, 6], "plain app tiles");
        assert_eq!(
            closed_width, 4,
            "the open shape's slots: 3 apps - 1 tile + 2 windows"
        );
        assert!(enter_band(session, &snap), "↓ opens the run");
        let (opened, opened_width) = strip_render(session, &snap);
        assert_eq!(opened, vec![0, 4, 5, 6], "b's run at b's slot");
        assert_eq!(opened_width, 4, "the same frozen width");
        assert!(exit_band(session), "↑ closes the run");
        let (reclosed, reclosed_width) = strip_render(session, &snap);
        assert_eq!((reclosed, reclosed_width), (closed, closed_width));
    }

    #[test]
    fn opens_run_requires_two_live_windows() {
        // ↓'s ≥2 rule: an app tile opens its run only while the app
        // holds at least two live windows: a two-window parent yes; a
        // leaf and a shrunk parent no (they commit directly, never
        // growing a run below themselves).
        let full = combined_three_apps();
        let (open, _expanded) = combined_session(&full);
        let session = open.as_ref().expect("open");
        assert!(opens_run(session, &full, 0), "a's two live windows");
        assert!(opens_run(session, &full, 3), "b's two live windows");
        let lone = grouped_lone_parent();
        let (open, _expanded) = combined_session(&lone);
        assert!(
            !opens_run(open.as_ref().expect("open"), &lone, 3),
            "c's single window opens nothing"
        );
        let shrunk = combined_three_apps_b_shrunk();
        let (open, _expanded) = combined_session(&full);
        assert!(
            !opens_run(open.as_ref().expect("open"), &shrunk, 3),
            "b's lone live window opens nothing"
        );
    }

    #[test]
    fn card_width_floor_resolves_the_pair_caps_at_the_output_and_holds_the_card_floor() {
        use crate::ui::{CARD_FLOOR_W, WidthSetting};
        // Both auto: the structural floor, not content sizing.
        assert_eq!(
            card_width_floor(WidthSetting::Auto, WidthSetting::Auto, 1920),
            CARD_FLOOR_W
        );
        // A configured floor below the structural one is a no-op.
        assert_eq!(
            card_width_floor(
                WidthSetting::Px(CARD_FLOOR_W - 100),
                WidthSetting::Auto,
                1920
            ),
            CARD_FLOOR_W
        );
        // A percentage is the output's share; a pixel count is verbatim.
        assert_eq!(
            card_width_floor(WidthSetting::Percent(100), WidthSetting::Auto, 1920),
            1920
        );
        assert_eq!(
            card_width_floor(WidthSetting::Auto, WidthSetting::Px(640), 1920),
            640
        );
        // The pair collapses to the wider floor, whichever key carries it.
        assert_eq!(
            card_width_floor(WidthSetting::Percent(50), WidthSetting::Px(800), 1920),
            960
        );
        assert_eq!(
            card_width_floor(WidthSetting::Px(800), WidthSetting::Percent(50), 1920),
            960
        );
        // A pixel count past the output rides back down to it.
        assert_eq!(
            card_width_floor(WidthSetting::Px(9999), WidthSetting::Auto, 1366),
            1366
        );
        // A percentage is parser-guaranteed 100 at most, so never capped.
        assert_eq!(
            card_width_floor(WidthSetting::Percent(100), WidthSetting::Percent(100), 1366),
            1366
        );
        // An output narrower than the structural floor keeps the card whole.
        assert_eq!(
            card_width_floor(WidthSetting::Auto, WidthSetting::Auto, 400),
            400
        );
    }

    #[test]
    fn card_width_ceiling_is_the_floors_mirror() {
        use crate::ui::{CARD_FLOOR_W, WidthSetting};
        // Auto adds no ceiling.
        assert_eq!(
            card_width_ceiling(WidthSetting::Auto, CARD_FLOOR_W, 1920),
            None
        );
        // A pixel count under the output is verbatim.
        assert_eq!(
            card_width_ceiling(WidthSetting::Px(640), CARD_FLOOR_W, 1920),
            Some(640)
        );
        // A pixel count past the output rides back down to it.
        assert_eq!(
            card_width_ceiling(WidthSetting::Px(4000), CARD_FLOOR_W, 1920),
            Some(1920)
        );
        // A ceiling below the effective floor is raised to it: the
        // minimum wins, keeping the card legible.
        assert_eq!(
            card_width_ceiling(WidthSetting::Px(400), CARD_FLOOR_W, 1920),
            Some(CARD_FLOOR_W)
        );
        // A percentage is the output's share.
        assert_eq!(
            card_width_ceiling(WidthSetting::Percent(50), CARD_FLOOR_W, 1920),
            Some(960)
        );
    }

    #[test]
    fn the_width_ceiling_freezes_across_down_and_up() {
        // The freeze seam beside the width floor twin: a fresh session
        // starts unset and the serve loop writes the resolved ceiling
        // onto it at open; it rides the session's life, ↓ and ↑ reflow
        // the strip inside the same ceiling rather than re-deriving it.
        let snap = combined_three_apps();
        let (mut open, _expanded) = combined_session(&snap);
        assert_eq!(
            open.as_ref().expect("open").width_ceil,
            None,
            "a fresh session starts unset, like the floor"
        );
        open.as_mut().expect("open").width_ceil = Some(600);
        let session = open.as_mut().expect("open");
        session.tree_sel = 3; // b's parent tile
        assert!(enter_band(session, &snap), "↓ opens the run");
        assert_eq!(session.width_ceil, Some(600), "the ceiling survives ↓");
        assert!(exit_band(session), "↑ closes the run");
        assert_eq!(session.width_ceil, Some(600), "the ceiling survives ↑");
    }

    #[test]
    fn the_width_floor_freezes_across_down_and_up() {
        // The freeze seam beside the tiles twin: the serve loop writes
        // the resolved floor onto the freshly opened session and it
        // rides the session's life: ↓ and ↑ reflow the strip inside
        // the same floor, never re-deriving it.
        let snap = combined_three_apps();
        let (mut open, _expanded) = combined_session(&snap);
        open.as_mut().expect("open").width_floor = Some(900);
        let session = open.as_mut().expect("open");
        session.tree_sel = 3; // b's parent tile
        assert!(enter_band(session, &snap), "↓ opens the run");
        assert_eq!(session.width_floor, Some(900), "the floor survives ↓");
        assert!(exit_band(session), "↑ closes the run");
        assert_eq!(session.width_floor, Some(900), "the floor survives ↑");
    }

    #[test]
    fn the_hint_numbers_freeze_across_down_and_up() {
        // The freeze seam beside the width floor twin: the serve loop
        // writes the setting the open read onto the freshly opened
        // session and it rides the session's life: ↓ and ↑ reflow the
        // strip without ever re-reading the setting.
        let snap = combined_three_apps();
        let (mut open, _expanded) = combined_session(&snap);
        open.as_mut().expect("open").show_hint_numbers = false;
        let session = open.as_mut().expect("open");
        session.tree_sel = 3; // b's parent tile
        assert!(enter_band(session, &snap), "↓ opens the run");
        assert!(!session.show_hint_numbers, "hidden survives ↓");
        assert!(exit_band(session), "↑ closes the run");
        assert!(!session.show_hint_numbers, "hidden survives ↑");
    }

    #[test]
    fn the_scrollbar_flag_freezes_across_steps() {
        // The freeze seam beside the hint-numbers twin: a session is
        // built with the placeholder and the serve loop writes the
        // setting the open read onto it; every later step replays that
        // value instead of re-reading the config.
        let snap = snapshot(
            (1..=20)
                .map(|handle| toplevel(handle, &[1], State::default(), 21 - handle))
                .collect(),
            Some(1),
        );
        let (mut open, mut expanded) = flat_session(&snap);
        assert!(
            open.as_ref().expect("open").scrollbar,
            "a fresh session opens with the placeholder"
        );
        open.as_mut().expect("open").scrollbar = false;
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut expanded,
        );
        assert!(
            !open.as_ref().expect("open").scrollbar,
            "the flag survives a step"
        );
    }

    #[test]
    fn the_glass_setting_freezes_across_steps() {
        // The freeze seam beside the scrollbar twin: a session is built
        // with the placeholder and the serve loop writes the setting the
        // open read onto it; every later step replays that value instead
        // of re-reading the config.
        let snap = snapshot(
            (1..=20)
                .map(|handle| toplevel(handle, &[1], State::default(), 21 - handle))
                .collect(),
            Some(1),
        );
        let (mut open, mut expanded) = flat_session(&snap);
        assert_eq!(
            open.as_ref().expect("open").glass,
            crate::ui::GlassSetting::Auto,
            "a fresh session opens with the placeholder"
        );
        open.as_mut().expect("open").glass = crate::ui::GlassSetting::Off;
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut expanded,
        );
        assert_eq!(
            open.as_ref().expect("open").glass,
            crate::ui::GlassSetting::Off,
            "the setting survives a step"
        );
    }

    #[test]
    fn the_glass_decision_freezes_across_steps() {
        // The freeze seam beside the setting's twin: the serve loop
        // writes the open's decision onto the fresh session and every
        // later step replays it, so the overlay is told "frosted" or
        // "solid" by the frozen session and never by a new read.
        let snap = snapshot(
            (1..=20)
                .map(|handle| toplevel(handle, &[1], State::default(), 21 - handle))
                .collect(),
            Some(1),
        );
        let (mut open, mut expanded) = flat_session(&snap);
        assert!(
            !open.as_ref().expect("open").frosted,
            "a fresh session opens with the placeholder"
        );
        open.as_mut().expect("open").frosted = true;
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            Palette::dark(),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut expanded,
        );
        assert!(
            open.as_ref().expect("open").frosted,
            "the decision survives a step"
        );
    }

    // --- the glass decision (cosmic-glass G3) -----------------------------

    /// Every part of the compositor's glass support.
    fn full_glass_support() -> wayland::GlassSupport {
        wayland::GlassSupport {
            blur: true,
            corners: true,
            capability: true,
        }
    }

    /// The words the journal prints for a solid card, one per reason.
    const GLASS_OFF_WORDS: [&str; 6] = [
        "the setting",
        "the desktop",
        "a custom `card`/`text` pair",
        "no blur protocol",
        "no corner protocol",
        "no blur capability",
    ];

    /// The two words the journal prints for a frosted card.
    const GLASS_ON_WORDS: [&str; 2] = [
        "the desktop's system interface is frosted",
        "forced by `glass`",
    ];

    /// `glass_decision` over recording reads: `flags` and `alphas`
    /// remember the polarity each read was asked for, `None` when it
    /// never ran. `flag` is what the flag read answers.
    fn decide_glass(
        glass: crate::ui::GlassSetting,
        pair_present: bool,
        dark: bool,
        support: wayland::GlassSupport,
        flag: Option<bool>,
        flags: &std::cell::Cell<Option<bool>>,
        alphas: &std::cell::Cell<Option<bool>>,
    ) -> (Option<u8>, &'static str) {
        glass_decision(
            glass,
            pair_present,
            dark,
            support,
            |asked| {
                flags.set(Some(asked));
                flag
            },
            |asked| {
                alphas.set(Some(asked));
                Some(0xF0)
            },
        )
    }

    #[test]
    fn resolve_glass_follows_the_setting_before_anything_else() {
        use crate::ui::GlassSetting;
        let full = full_glass_support();
        // `off` never consults the flag: a frosted desktop changes
        // nothing, and an unreadable one is not the reason.
        for flag in [Some(true), Some(false), None] {
            assert_eq!(
                resolve_glass(GlassSetting::Off, flag, false, full),
                (false, "the setting"),
                "{flag:?}"
            );
        }
        // `auto` follows the flag; `None` (no readable answer) is off.
        assert_eq!(
            resolve_glass(GlassSetting::Auto, Some(true), false, full),
            (true, "the desktop's system interface is frosted")
        );
        assert_eq!(
            resolve_glass(GlassSetting::Auto, Some(false), false, full),
            (false, "the desktop")
        );
        assert_eq!(
            resolve_glass(GlassSetting::Auto, None, false, full),
            (false, "the desktop")
        );
        // `on` skips the flag.
        for flag in [Some(false), None] {
            assert_eq!(
                resolve_glass(GlassSetting::On, flag, false, full),
                (true, "forced by `glass`"),
                "{flag:?}"
            );
        }
    }

    #[test]
    fn resolve_glass_never_frosts_a_custom_pair() {
        use crate::ui::GlassSetting;
        // The user's own card is always solid, whatever else is true.
        for glass in [GlassSetting::Auto, GlassSetting::On] {
            assert_eq!(
                resolve_glass(glass, Some(true), true, full_glass_support()),
                (false, "a custom `card`/`text` pair"),
                "{glass:?}"
            );
        }
    }

    #[test]
    fn resolve_glass_needs_every_part_of_the_compositor_support() {
        use crate::ui::GlassSetting;
        let full = full_glass_support();
        // Each missing part is named, the others all present.
        assert_eq!(
            resolve_glass(
                GlassSetting::On,
                None,
                false,
                wayland::GlassSupport {
                    blur: false,
                    ..full
                }
            ),
            (false, "no blur protocol")
        );
        assert_eq!(
            resolve_glass(
                GlassSetting::On,
                None,
                false,
                wayland::GlassSupport {
                    corners: false,
                    ..full
                }
            ),
            (false, "no corner protocol")
        );
        assert_eq!(
            resolve_glass(
                GlassSetting::On,
                None,
                false,
                wayland::GlassSupport {
                    capability: false,
                    ..full
                }
            ),
            (false, "no blur capability")
        );
        // Nothing offered: the first missing part is the word.
        assert_eq!(
            resolve_glass(
                GlassSetting::On,
                None,
                false,
                wayland::GlassSupport::default()
            ),
            (false, "no blur protocol")
        );
    }

    #[test]
    fn the_glass_matrix_is_on_only_when_every_condition_holds() {
        use crate::ui::GlassSetting;
        let mut frosted = 0;
        for glass in [GlassSetting::Auto, GlassSetting::On, GlassSetting::Off] {
            for flag in [Some(true), Some(false), None] {
                for pair_present in [false, true] {
                    for blur in [false, true] {
                        for corners in [false, true] {
                            for capability in [false, true] {
                                let support = wayland::GlassSupport {
                                    blur,
                                    corners,
                                    capability,
                                };
                                let (on, word) = resolve_glass(glass, flag, pair_present, support);
                                let follows = match glass {
                                    GlassSetting::Off => false,
                                    GlassSetting::On => true,
                                    GlassSetting::Auto => flag == Some(true),
                                };
                                assert_eq!(
                                    on,
                                    !pair_present && blur && corners && capability && follows,
                                    "{glass:?} {flag:?} pair {pair_present} {support:?}"
                                );
                                assert!(
                                    if on {
                                        GLASS_ON_WORDS.contains(&word)
                                    } else {
                                        GLASS_OFF_WORDS.contains(&word)
                                    },
                                    "{glass:?} {flag:?} pair {pair_present} {support:?}: {word}"
                                );
                                frosted += usize::from(on);
                            }
                        }
                    }
                }
            }
        }
        // Auto frosts one way (flag true, no pair, all support); `on`
        // frosts under each of the three flag answers.
        assert_eq!(frosted, 4);
    }

    #[test]
    fn the_glass_reads_run_only_when_they_can_matter() {
        use crate::ui::GlassSetting;
        let full = full_glass_support();
        let flags = std::cell::Cell::new(None);
        let alphas = std::cell::Cell::new(None);

        // `off` reads neither.
        assert_eq!(
            decide_glass(
                GlassSetting::Off,
                false,
                true,
                full,
                Some(true),
                &flags,
                &alphas
            ),
            (None, "the setting")
        );
        assert_eq!(
            (flags.get(), alphas.get()),
            (None, None),
            "`off` reads nothing"
        );

        // A present pair reads neither, under `auto` and under `on`.
        for glass in [GlassSetting::Auto, GlassSetting::On] {
            assert_eq!(
                decide_glass(glass, true, true, full, Some(true), &flags, &alphas),
                (None, "a custom `card`/`text` pair"),
                "{glass:?}"
            );
            assert_eq!(
                (flags.get(), alphas.get()),
                (None, None),
                "a pair reads nothing under {glass:?}"
            );
        }

        // `on` skips the flag and reads the alpha.
        assert_eq!(
            decide_glass(
                GlassSetting::On,
                false,
                true,
                full,
                Some(false),
                &flags,
                &alphas
            ),
            (Some(0xF0), "forced by `glass`")
        );
        assert_eq!((flags.get(), alphas.get()), (None, Some(true)));

        // `auto` reads the flag; a desktop that is not frosted stops
        // there, and the alpha is never asked for.
        let flags = std::cell::Cell::new(None);
        let alphas = std::cell::Cell::new(None);
        assert_eq!(
            decide_glass(
                GlassSetting::Auto,
                false,
                false,
                full,
                Some(false),
                &flags,
                &alphas
            ),
            (None, "the desktop")
        );
        assert_eq!((flags.get(), alphas.get()), (Some(false), None));

        // A frosted desktop reads the alpha too, for the same polarity.
        assert_eq!(
            decide_glass(
                GlassSetting::Auto,
                false,
                false,
                full,
                Some(true),
                &flags,
                &alphas
            ),
            (Some(0xF0), "the desktop's system interface is frosted")
        );
        assert_eq!((flags.get(), alphas.get()), (Some(false), Some(false)));

        // Without the compositor's support the flag is still read (the
        // setting follows the desktop) but the alpha is not: it cannot
        // matter on a solid card.
        let flags = std::cell::Cell::new(None);
        let alphas = std::cell::Cell::new(None);
        assert_eq!(
            decide_glass(
                GlassSetting::Auto,
                false,
                true,
                wayland::GlassSupport::default(),
                Some(true),
                &flags,
                &alphas
            ),
            (None, "no blur protocol")
        );
        assert_eq!((flags.get(), alphas.get()), (Some(true), None));
    }

    #[test]
    fn a_missed_alpha_read_frosts_at_the_desktops_default() {
        use crate::ui::GlassSetting;
        // No store rung answers (or one answered below the floor): the
        // card frosts at cosmic-theme's own `Medium`, never solid, and
        // never at an Airlock-chosen level.
        assert_eq!(
            glass_decision(
                GlassSetting::On,
                false,
                true,
                full_glass_support(),
                |_| None,
                |_| None
            ),
            (
                Some(crate::theme::FROSTED_ALPHA_DEFAULT),
                "forced by `glass`"
            )
        );
        assert_eq!(crate::theme::FROSTED_ALPHA_DEFAULT, 0xC2);
        // A read that answers is the answer, not the default.
        assert_eq!(
            glass_decision(
                GlassSetting::On,
                false,
                true,
                full_glass_support(),
                |_| None,
                |_| Some(0xF0)
            )
            .0,
            Some(0xF0)
        );
    }

    #[test]
    fn a_solid_decision_leaves_the_palette_byte_identical() {
        use crate::ui::GlassSetting;
        let palette = Palette::custom(0x2B_2E_34, 0xC8_D5_E8)
            .with_selection(crate::ui::SelectionSetting::Accent, Some(0x63_D0_DF));
        let (frost, word) = decide_glass(
            GlassSetting::Off,
            false,
            true,
            full_glass_support(),
            Some(true),
            &std::cell::Cell::new(None),
            &std::cell::Cell::new(None),
        );
        assert_eq!((frost, word), (None, "the setting"));
        assert_eq!(
            frost.map_or(palette, |alpha| palette.frosted(alpha)),
            palette
        );
    }

    #[test]
    fn an_open_session_keeps_its_frozen_frosted_palette_across_a_glass_edit() {
        // The freeze, the followed palette's twin: the frosted card is
        // resolved once at open and baked into the palette the session
        // freezes, so a desktop toggle landing mid-gesture (here: the
        // solid card the next press would paint) changes nothing until
        // the session closes.
        let snap = snapshot(
            vec![
                toplevel(1, &[1], State::ACTIVATED, 30),
                toplevel(2, &[1], State::default(), 20),
            ],
            Some(1),
        );
        let (frost, _) = decide_glass(
            crate::ui::GlassSetting::Auto,
            false,
            true,
            full_glass_support(),
            Some(true),
            &std::cell::Cell::new(None),
            &std::cell::Cell::new(None),
        );
        let frosted = Palette::custom(0x2B_2E_34, 0xC8_D5_E8).frosted(frost.expect("frosted"));
        let mut open = None;
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            frosted,
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        assert_eq!(open.as_ref().expect("session opened").palette, frosted);

        // The desktop's toggle goes off between presses; the open
        // session still paints the frosted card it was opened with.
        session_step(
            &mut open,
            &snap,
            &snap.visible,
            Direction::Next,
            Scope::CurrentWorkspace,
            false,
            Palette::custom(0x2B_2E_34, 0xC8_D5_E8),
            StyleProfile::default(),
            DEFAULT_ROWS,
            false,
            crate::text::TextDecision::Bitmap,
            crate::ui::LayoutSetting::Vertical,
            crate::ui::ColumnsSetting::Auto,
            TILES,
            &mut HashSet::new(),
        );
        assert_eq!(
            open.as_ref().expect("session still open").palette,
            frosted,
            "a mid-gesture glass edit must not repaint the open session"
        );
    }

    /// A flat 20-window list, MRU order handle 1..=20.
    fn twenty_windows() -> Snapshot {
        snapshot(
            (1..=20)
                .map(|handle| toplevel(handle, &[1], State::default(), 21 - handle))
                .collect(),
            Some(1),
        )
    }

    #[test]
    fn the_anchor_is_the_handle_a_flat_session_selects_through() {
        let snap = twenty_windows();
        let (open, _) = flat_session(&snap);
        let session = open.as_ref().expect("open");
        // The opening press leaves the selection on position 1.
        assert_eq!(session.ring.selected(), Some(Handle(2)));
        assert_eq!(selection_anchor(session), Some(Anchor::Handle(Handle(2))));
    }

    #[test]
    fn the_anchor_is_the_tree_row_a_grouped_session_selects_through() {
        // A parent and its front child share a handle, so a grouped
        // session's anchor is the tree row it selects through.
        let snap = snapshot(
            (1..=12)
                .map(|handle| {
                    app_toplevel(
                        handle,
                        &format!("app.{handle}"),
                        &[1],
                        State::default(),
                        13 - handle,
                    )
                })
                .collect(),
            Some(1),
        );
        let (open, _) = grouped_session(&snap);
        let session = open.as_ref().expect("open");
        assert_eq!(session.tree_sel, 1, "the opening press steps to app 2");
        assert_eq!(selection_anchor(session), Some(Anchor::TreeRow(1)));
    }

    #[test]
    fn the_anchor_is_the_query_rings_selection_while_a_query_stands() {
        let snap = snapshot(
            (1..=20)
                .map(|handle| titled(handle, &format!("match {handle}"), "app", 21 - handle))
                .collect(),
            Some(1),
        );
        let (mut open, _) = flat_session(&snap);
        assert!(type_into(&mut open, &snap, 'm'));
        let session = open.as_ref().expect("open");
        let selected = session
            .filtered
            .as_ref()
            .expect("filtered")
            .selected()
            .expect("a match is selected");
        assert_eq!(selection_anchor(session), Some(Anchor::Handle(selected)));
    }

    #[test]
    fn a_kept_roll_is_the_one_just_named_or_the_one_still_anchored() {
        // Criterion 8: a scroll just named wins over whatever was carried.
        let carried = Some(Scrolled {
            start: 4,
            anchor: Anchor::Handle(Handle(2)),
        });
        assert_eq!(
            kept_roll(carried, Some(Anchor::Handle(Handle(2))), Some(7)),
            Some(7)
        );
        // With none named, the carried roll stands while its selection
        // does, and drops the moment the selection moves.
        assert_eq!(
            kept_roll(carried, Some(Anchor::Handle(Handle(2))), None),
            Some(4)
        );
        assert_eq!(
            kept_roll(carried, Some(Anchor::Handle(Handle(3))), None),
            None
        );
        // Nothing carried is the sticky rule, and a roll with no
        // selection to belong to is dropped.
        assert_eq!(kept_roll(None, Some(Anchor::Handle(Handle(2))), None), None);
        assert_eq!(
            kept_roll(None, Some(Anchor::Handle(Handle(2))), Some(7)),
            Some(7)
        );
        assert_eq!(kept_roll(carried, None, Some(7)), None);
        // A grouped session's roll hangs on its tree row the same way.
        let grouped = Some(Scrolled {
            start: 3,
            anchor: Anchor::TreeRow(4),
        });
        assert_eq!(kept_roll(grouped, Some(Anchor::TreeRow(4)), None), Some(3));
        assert_eq!(kept_roll(grouped, Some(Anchor::TreeRow(5)), None), None);
    }

    /// The model the daemon's funnel would draw for `session` over
    /// `snap`, on the roll a rebuild keeps: the scroll input `roll`
    /// names, else the carried one while its selection still stands.
    fn rolled_card(
        session: &mut Switch,
        snap: &Snapshot,
        roll: Option<usize>,
    ) -> Option<OverlayModel> {
        let anchor = selection_anchor(session);
        let scroll = kept_roll(session.scrolled, anchor, roll);
        let kept = session.viewport;
        let model = crate::ui::overlay_model(
            snap,
            &snap.visible,
            session.selected_handle()?,
            session.listing,
            &crate::icons::Cache::with_entries(Vec::new(), Box::new(|_name, _size| None)),
            2,
            &Palette::dark(),
            session.profile,
            crate::ui::Windowing {
                rows: session.rows,
                width_floor: session.width_floor,
                width_ceil: session.width_ceil,
                prev: kept,
                hint_numbers: session.show_hint_numbers,
                scrollbar: session.scrollbar,
                scroll,
            },
            crate::ui::TextBackend::Bitmap,
        )?;
        // The funnel's own bookkeeping: the window it drew is carried
        // on, and so is the roll it kept, at the start it was drawn at.
        session.viewport = Some(model.viewport);
        session.scrolled = scroll.map(|_| Scrolled {
            start: model.viewport.start,
            anchor: anchor.expect("a kept roll has a selection"),
        });
        Some(model)
    }

    #[test]
    fn a_roll_leaves_the_selection_alone_and_ends_when_it_moves() {
        // Criteria 8 and 9: a roll shows its window with nothing
        // selected on the card and the session's selection untouched;
        // the selection moving ends it and the sticky rule brings the
        // highlight back.
        let snap = twenty_windows();
        let (mut open, _) = flat_session(&snap);
        let session = open.as_mut().expect("open");
        assert_eq!(session.selected_handle(), Some(Handle(2)));

        let rolled = rolled_card(session, &snap, Some(10)).expect("card");
        assert_eq!(
            rolled.viewport,
            crate::ui::scrolled_window(20, DEFAULT_ROWS, 10)
        );
        assert!(
            rolled.rows.iter().all(|row| !row.selected),
            "the highlight is off the card"
        );
        assert_eq!(session.selected_handle(), Some(Handle(2)));
        assert_eq!(session.ring.selected(), Some(Handle(2)));
        assert!(session.shows_window(10));
        assert!(!session.shows_window(9));

        // The next step moves the selection: the roll is gone and the
        // window returns to the highlight.
        assert!(session.ring.select(Handle(5)).is_some());
        assert!(!session.shows_window(10));
        let stepped = rolled_card(session, &snap, None).expect("card");
        assert!(session.scrolled.is_none(), "the roll ended");
        assert_eq!(
            stepped.rows.iter().position(|row| row.selected),
            Some(1),
            "the highlight is back on the first content row"
        );
    }

    #[test]
    fn a_roll_outlives_a_window_leaving_the_list() {
        // Criterion 8: the roll is anchored to the selection itself, so
        // a window leaving elsewhere on the list keeps it, and the start
        // is re-clamped to the shorter list.
        let snap = twenty_windows();
        let (mut open, _) = flat_session(&snap);
        let session = open.as_mut().expect("open");
        rolled_card(session, &snap, Some(10)).expect("card");
        let lean = snapshot(
            (2..=20)
                .map(|handle| toplevel(handle, &[1], State::default(), 21 - handle))
                .collect(),
            Some(1),
        );
        let recomposed = rolled_card(session, &lean, None).expect("card");
        assert_eq!(
            recomposed.viewport,
            crate::ui::scrolled_window(19, DEFAULT_ROWS, 10),
            "the last window of the shorter list"
        );
        assert_eq!(
            session.scrolled.map(|scrolled| scrolled.start),
            Some(9),
            "the carried start follows the clamp"
        );
    }

    fn click(rows: isize) -> PointerInput {
        PointerInput::Roll { rows }
    }

    fn drag_to(start: usize) -> PointerInput {
        PointerInput::Scroll { start }
    }

    fn hover() -> PointerInput {
        PointerInput::Hover {
            row: None,
            handle: None,
        }
    }

    /// The window one run of scroll inputs folds into over a card showing
    /// window 10.
    fn folded(inputs: &[PointerInput]) -> Option<usize> {
        let mut fold = PendingRoll::over(Some(10));
        for input in inputs {
            assert!(fold.feed(input), "a scroll input folds");
        }
        fold.target
    }

    /// The cuts of one batch as `(the scroll inputs it folds, the input
    /// that runs after that flush)`.
    fn cuts(inputs: &[PointerInput]) -> Vec<(Vec<PointerInput>, Option<PointerInput>)> {
        cut_batch(inputs)
            .into_iter()
            .map(|cut| (cut.scroll, cut.then))
            .collect()
    }

    #[test]
    fn a_burst_of_rolls_names_one_window() {
        // Criterion 11: twenty clicks of one flick count from the window
        // the card shows and name one window, twenty rows on.
        let clicks: Vec<PointerInput> = (0..20).map(|_| click(1)).collect();
        assert_eq!(folded(&clicks), Some(30));
        // And so does a drag's run of motion events: the last window
        // under the thumb wins.
        let drag: Vec<PointerInput> = (3..9).map(drag_to).collect();
        assert_eq!(folded(&drag), Some(8));
        // Nothing scrolled names nothing.
        assert_eq!(folded(&[]), None);
    }

    #[test]
    fn rolls_and_scrolls_fold_in_order() {
        // A click after a drag counts from the drag's window; a drag
        // after clicks replaces their count.
        assert_eq!(folded(&[drag_to(4), click(3)]), Some(7));
        assert_eq!(folded(&[click(3), drag_to(4)]), Some(4));
        assert_eq!(folded(&[click(3), click(-5)]), Some(8));
        // A roll past either end stops there.
        assert_eq!(folded(&[click(-30)]), Some(0));
        assert_eq!(folded(&[click(30)]), Some(40));
        // With no window drawn a click names nothing and a drag still
        // does: a drag needs nothing to count from.
        let mut fold = PendingRoll::over(None);
        assert!(fold.feed(&click(5)));
        assert_eq!(fold.target, None, "no window to roll");
        assert!(fold.feed(&drag_to(3)));
        assert_eq!(fold.target, Some(3));
    }

    #[test]
    fn a_scroll_run_that_ends_the_batch_is_still_a_cut() {
        // The drain once flushed only ahead of the next non-scroll input,
        // so a run of scroll inputs that ended a batch, which is every
        // wheel click and every drag motion, was folded and then dropped
        // (2026-11-30). A batch's last run is a cut of its own: what it
        // folded is applied.
        assert_eq!(
            cuts(&[click(1), click(1), drag_to(4)]),
            vec![(vec![click(1), click(1), drag_to(4)], None)]
        );
        assert_eq!(cuts(&[drag_to(2)]), vec![(vec![drag_to(2)], None)]);
        assert_eq!(cuts(&[]), Vec::new());
    }

    #[test]
    fn every_other_input_runs_after_the_fold_ahead_of_it() {
        // Criterion 11: only scroll inputs fold. A click on the strip, a
        // hover, a row click, a close, the drag's press or its release is
        // the input after a cut, so the fold ahead of it is applied first.
        let others = [
            PointerInput::Wheel(Direction::Next),
            hover(),
            PointerInput::Click { handle: Handle(1) },
            PointerInput::Close {
                handle: Handle(1),
                app: false,
            },
            PointerInput::DragStart,
            PointerInput::DragEnd,
        ];
        for other in others {
            assert_eq!(
                cuts(&[click(2), other]),
                vec![(vec![click(2)], Some(other))],
                "{other:?}"
            );
            assert_eq!(
                cuts(&[other]),
                vec![(vec![], Some(other))],
                "{other:?}: nothing folded ahead of it"
            );
        }
        // A drag: its press, its motion folded as one run, its release.
        assert_eq!(
            cuts(&[
                PointerInput::DragStart,
                drag_to(1),
                drag_to(2),
                PointerInput::DragEnd
            ]),
            vec![
                (vec![], Some(PointerInput::DragStart)),
                (vec![drag_to(1), drag_to(2)], Some(PointerInput::DragEnd)),
            ]
        );
        // Two runs in one batch: the input between them splits them.
        assert_eq!(
            cuts(&[click(1), hover(), click(1)]),
            vec![(vec![click(1)], Some(hover())), (vec![click(1)], None)]
        );
    }

    #[test]
    fn every_input_belongs_to_exactly_one_cut_in_order() {
        // Over every batch of up to five inputs from a small alphabet:
        // the cuts replay the batch exactly, nothing is folded after an
        // input that runs, only a batch's last cut may end the batch, and
        // then only because something was folded.
        let alphabet = [
            click(1),
            drag_to(2),
            hover(),
            PointerInput::DragStart,
            PointerInput::DragEnd,
            PointerInput::Wheel(Direction::Previous),
        ];
        fn replay(
            batch: &mut Vec<PointerInput>,
            alphabet: &[PointerInput],
            check: &mut dyn FnMut(&[PointerInput]),
        ) {
            check(batch);
            if batch.len() == 5 {
                return;
            }
            for input in alphabet {
                batch.push(*input);
                replay(batch, alphabet, check);
                batch.pop();
            }
        }
        replay(&mut Vec::new(), &alphabet, &mut |batch| {
            let cuts = cut_batch(batch);
            let replayed: Vec<PointerInput> = cuts
                .iter()
                .flat_map(|cut| cut.scroll.iter().copied().chain(cut.then))
                .collect();
            assert_eq!(replayed, batch, "{batch:?}: every input, once, in order");
            for (index, cut) in cuts.iter().enumerate() {
                assert!(
                    !cut.scroll.is_empty() || cut.then.is_some(),
                    "{batch:?}: cut {index} is empty"
                );
                assert!(
                    cut.then.is_none_or(|input| !input.is_scroll()),
                    "{batch:?}: cut {index} runs a scroll input after the fold"
                );
                let last = index + 1 == cuts.len();
                assert!(
                    cut.then.is_some() || (last && !cut.scroll.is_empty()),
                    "{batch:?}: cut {index} ends the batch with nothing folded"
                );
            }
        });
    }
}
