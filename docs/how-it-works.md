# How the switcher behaves

The full-fidelity description of the overlay and its gestures: the
README keeps the short version. Per-workspace configuration lives in
[settings.md](settings.md); the release-by-release verification of this
behavior is the [hardware checklist](hardware-checklist.md).

## The keyboard gesture

Hold **Alt** and tap **Tab**: an overlay lists the windows of the
current workspace in most-recently-used (MRU) order.

- **Tab** walks forward, **Shift+Tab** walks back. The arrow keys step
  too: **Up** or **Left** back, **Down** or **Right** forward.
- Releasing **Alt** focuses the selection and dismisses the overlay.
- **Enter** confirms the selection without letting go of **Alt**.
- **Escape** dismisses without switching.
- A tap released before the overlay appears still switches.
- **Ctrl+1** through **Ctrl+9**, keypad digits included, switch to
  that row's window. The first nine rows show their key at the right
  edge; deeper rows show none. Without **Ctrl**, the number row does
  nothing.

## The pointer gesture

The mouse drives the same gesture while the overlay is up. Crossing
between rows, or tiles on the horizontal card, moves the selection
with the cursor. Wherever the pointer rests when the overlay appears,
including where the card itself appears, it selects nothing.

**Clicking** a row focuses that window and dismisses the overlay: the
same outcome as releasing **Alt**. Resting the pointer on a row reveals
a small **×** badge on the row's icon; clicking that closes what the row
addresses instead (on an app row, every window of the app; see
[Closing windows](#closing-windows)). The **scroll wheel** moves the
list one row per click when it is longer than the card, forward or
back, and does nothing when the card shows all of it; it never moves
the highlight (see [The card](#the-card)). A slow
scan never times the overlay out.

## The frozen list

The list is frozen for the gesture: a window that opened after the
overlay appeared is not on it. Neither the pointer, the wheel, nor a
number key can reach it mid-gesture.

## Grouped mode

The `grouping = true` setting re-partitions the same list into a
two-level tree: one entry per application, ordered by each app's most
recently used window, with that app's whole window set nested beneath
it. A top-level row stands for each window COSMIC cannot attribute to
any app, and for each single-window app. Groups start collapsed;
expanding one with **→** is remembered for as long as the daemon runs.
Committing an entry activates that app's most recently used window.

The keys re-bind to the tree, one walk:

- **Tab** and **↑/↓** are the same linear step: one
  visible row at a time, wrapping, through entries, leaves, and the
  windows of expanded groups alike. The wheel rolls the list and
  leaves the highlight where it is.
- A collapsed group contributes only its entry.
- **→** expands and enters, landing one past the window you just left
  when it is your own app.
- **←** on a child returns to its entry, and the group stays expanded;
  on an expanded entry it collapses the group.
- **Ctrl+N** activates the Nth app entry's window.

The pointer picks rows like the keyboard does, expanded entries
included. Clicking an entry's caret toggles its group: the first
window appears and the card rolls just enough to show it. The entry
keeps the selection, and only the caret's own column does this; the
rest of the row still activates the app's most recently used window.
The frozen-list rule holds for the tree: the window set never changes
mid-gesture, only what stands expanded. The full table,
including how a fast tap lands, lives in
[settings.md](settings.md#grouping).

## Type-to-filter

While the card is up, typing filters it. Printable keys type straight
through the held **Alt**: the query collects in a strip above the
rows, and each keystroke narrows the card to the windows whose title
or application name contains it, case-insensitive. The selection
lands on the first match.

- **Tab** and the arrows step the matches; the wheel rolls them.
- **Enter** or releasing **Alt** switches to the selected one.
- **Backspace** erases the last character; on an empty query it does
  nothing.
- **Escape** clears a standing query first. Only an empty query
  dismisses.

It works in every mode: the flat list, the grouped tree, which
flattens to its matching windows while a query stands, and the
same-app view. **Ctrl+N** keeps its chord; every other printable key,
digits included, types. One carve-out: **`** (the key above Tab) in a
grouped card — the vertical tree or the horizontal strip — toggles the
selected app's group from its entry and cycles that app's windows from
inside it instead, and types only while a query stands. See
[Grouping](settings.md#grouping).

Clearing the query restores the card you had, keeping the window you
had selected when it is still there. When nothing matches, the card
keeps the query with a one-word verdict and commits as a no-op. The
query dies with the gesture: nothing persists, and the window list
never re-derives mid-gesture.

## Closing windows

Windows close from the card without leaving the gesture.

- **Alt+minus**, the top-row minus or the keypad's, closes the
  selected row's window.
- Clicking the **×** on a window row closes that row's window instead
  of activating it. The **×** is a small knockout badge on the row's
  icon's top-right corner; the horizontal band and grouped strip paint
  the same badge on their tiles, so the pointer affordance is identical
  in either layout and the rest of the row or tile still activates.
- Clicking the **×** on an app row closes every live window of that
  app, each by the same polite close request a window row sends. There
  is no confirmation step: an app with unsaved work still asks on its
  own. Alt+minus on the app row still closes one window, the app's most
  recent.

A window row closes exactly what it activates: a leaf or child row
closes its window, a query row the window it shows. An app row's close
is the one place a row closes more than it activates, and its windows
go together, in most-recent order.

After each close the selection moves to the next visible row,
wrapping, if it rested on a closing window. An app row's close moves
the selection past the whole group. The card stays up, so one held
gesture can prune a stack of windows: Alt+minus, Alt+minus, then Tab to
what survives, or one click on an app row to close the app. Closing the
last eligible window dismisses the overlay.

The × is the pointer's affordance on every row with a window: window
rows and tiles, app rows and app tiles, never the `…` rows. A refused
close keeps the windows that stayed open on the card. Alt+minus works
in every mode, and through a standing query. A window someone else
closes mid-gesture drops off the card the same way, and closing never
adds one back: the frozen-list rule holds.

## The card

Each row shows the window's application icon next to its title,
resolved through the same desktop-entry and icon-theme pipeline the
COSMIC launcher uses. An application with no themed icon falls back to
a generic window glyph. The card is a rounded rectangle with a
hairline border, up to about 700 px wide at the largest text size, with
the selected row highlighted. Text renders at the configured
`font_size` (12 px by default) and stays sharp on HiDPI displays:
the overlay renders at the output's scale, and it opens on the display
the pointer is on, at that display's density and width. COSMIC places
the card on the monitor you last moved the pointer to, and it stays
there for the gesture: moving the pointer afterwards does not move the
card. The `theme` setting picks
the card; `auto`, the default, follows the desktop's dark/light
preference. See [settings.md](settings.md#theme).

A list longer than the card shows a window of it between `…` rows at
the truncated edges, with a small scroll bar in its own column along
the card's right edge. The thumb shows which part of the list is on the
card and how much of it is hidden, and it moves when the list moves.
Dragging the thumb, or rolling the wheel, slides the list in whole
rows and leaves the highlight on its window, so the highlighted row
can scroll out of view. Enter still switches to it, and the next Tab
brings it back before stepping on. The bar appears only while the list
hides rows, only on the tall card, and `scrollbar = false` hides it
(the wheel keeps rolling). See
[settings.md](settings.md#scrollbar).

The `layout = "horizontal"` setting trades the column for a wide,
short **band**: the same windows as compact, icon-only tiles, each
tile the app icon with its chord's digit, under one caption that
names the selected window, ended by a `…` tile when the list
outgrows the strip.

- **Left** and **Right** step the strip.
- **Ctrl+N** and the pointer address its tiles exactly as they
  address rows.

The `columns` setting sizes it: two-thirds of the invoking output
(`"auto"`, the default) or a pinned 3 to 12 tiles. Either way the card
is at least 512 px wide, and `width` and `min-width` raise that floor:
`"auto"` (the default) adds no floor above it, `"100%"` spans the whole
output, and a pixel count sets the number. See
[settings.md](settings.md#layout) and [settings.md](settings.md#width).

## Workspace scoping

Only windows whose workspace set includes a workspace that is currently
shown on a display are listed, and which workspaces count depends on
COSMIC's monitor setting. Under **Workspaces span displays** one
workspace spans both monitors, so the switcher lists every visible
workspace's windows. Under **Displays have separate workspaces** each
monitor has its own workspace, so the card lists the windows of the
workspaces shown on the monitor it opened on: Alt+Tab on one display no
longer offers the other display's apps. Sticky windows appear on every
workspace of the monitor they sit on, minimized windows nowhere
unless `show_minimized = true` lists them after the live ones
([settings](settings.md#show-minimized)), and a window parked on
another workspace can never be focused through plain Alt+Tab. The
isolation is per-workspace configurable: a workspace can opt into the
global switcher through a config file, and both that and the **Alt+Esc**
family below list every window whatever the monitor setting says. See
[settings.md](settings.md).

The workspace *rules* and the label follow the monitor under the pointer
instead: a `[[workspace]]` entry and `show_workspace` resolve against the
workspace that monitor is showing, and both `index` positions and the
label's synthesized number count within that monitor's own workspace
list, so a second monitor's copies never shift them. The listed windows
follow the same monitor, so the rules, the label and the numbers always
describe the list you see.

## The extra keys

`airlock install` also claims four more keys.

- Hold **Alt** and tap **`** (the key above **Tab**): the overlay
  lists only the current application's windows — MRU order on an
  isolated workspace; under `isolated = false`, that application's
  windows everywhere in the grouped order of the Alt+Esc card below. An
  application with fewer than two windows in scope does nothing.
- **Alt+Shift+`** opens it stepping backwards.
- **Alt+Esc** opens the card over every workspace's windows, grouped by
  workspace — the invoking workspace's windows first, the other
  workspaces in workspace order, workspace-less windows last, most
  recent within each group — the `[[workspace]]` isolation rules aside,
  this one invoke bypasses them. **Alt+Shift+Esc** opens it stepping
  backwards. The key is the `all_windows_key` setting, `Escape` by
  default; see [settings.md](settings.md#all-windows-key).
- Quick-toggle — the old no-overlay flip to the MRU-second window —
  keeps its `airlock quick-toggle` command but no default key; bind it
  by hand in Settings → Input → Keyboard → Shortcuts → Custom if you
  want it back.

## The daemon

A small daemon keeps a live snapshot of the compositor state; the
keybind stubs are milliseconds-thin and auto-start the daemon on first
press. The overlay is software-rendered: no GPU required.
