# Hardware verification checklist

Airlock is a COSMIC Wayland app: runtime behavior can't be exercised
headless. This is the checklist a human runs on a real COSMIC session —
after meaningful changes, and always before calling a build release-ready.

Setup: a COSMIC session with windows on **at least two workspaces**, one of
them sticky, at least one minimized, and at least one application with two
windows on the current workspace (a second terminal is enough). The
multi-monitor placement checks at the end of section 3 also need a second
monitor at a different scale. Build and install first (`just install`), so
the presses below exercise the installed binary.

## 1. State layer

- [ ] `airlock list` prints every monitor once with its logical size and
      scale, every toplevel with title, app id, state flags, workspace set,
      and the monitors it is on, and every workspace with its monitor,
      naming the active (visible) workspaces
- [ ] The `outputs:` line matches the real monitors: name, logical size and
      scale as COSMIC's Displays settings show them
- [ ] Output matches what the dock/overview shows for the same windows

## 2. Terminal cycling and isolation

- [ ] `airlock alt-tab` focuses the next window of the **current** workspace
      in most-recently-used order; `airlock shift-alt-tab` reverses
- [ ] A window parked on another workspace is never focused, no matter how
      many presses
- [ ] The sticky window appears in the list on every workspace; minimized
      windows never do while `show_minimized` is off (the default)

## 3. Gesture (with the takeover installed)

- [ ] Hold Alt, tap Tab repeatedly — selection walks the list in MRU order;
      Shift+Tab reverses
- [ ] Releasing Alt focuses the selected window and dismisses the overlay
- [ ] Escape dismisses without switching
- [ ] A quick Alt+Tab tap (released before the overlay appears) still
      switches
- [ ] Two rapid invokes in a row behave as one continuous gesture session

### Gesture keys (Enter and arrows)

- [ ] While the overlay is up, Enter commits mid-hold — the selection
      focuses and the overlay unmaps, exactly as if Alt had been released
- [ ] Arrows step the selection both directions: Up/Left back, Down/Right
      forward, wrapping at the list ends like Tab
- [ ] Regression: Escape still dismisses without switching
- [ ] Regression: Alt release still commits the selection
- [ ] Regression: a quick Alt+Tab tap still switches, no lingering overlay
- [ ] Regression: Shift+Tab still walks back

### Pointer select (hover, click, wheel)

- [ ] Rest the cursor where the card will appear, then Alt+Tab — the
      selection does not jump to the row under it, and jitter inside
      that row moves nothing either
- [ ] The cursor turns to the pointing hand the moment it enters the
      card, both layouts and both themes, and returns to the arrow the
      moment it leaves
- [ ] Crossing rows walks the highlight one row per crossing; parking on
      a row and releasing Alt focuses it
- [ ] Hover a row, then press Tab — the step continues from the hovered
      selection, not from wherever the keyboard left it
- [ ] Leaving the card and returning to the same row re-selects it
- [ ] Click each row of a 5+-window list mid-hold — the clicked window
      focuses, the overlay unmaps, and a later Alt release is inert
- [ ] Repeat the click pass at 200% scale — clicks still land on the
      clicked row
- [ ] A click with the cursor off the card changes nothing; Alt release
      still commits the selection
- [ ] On the tall card, the wheel rolls the list one row per click, both
      directions, and the highlight stays on its window; a same-app
      overlay rolls within its own filtered list; on a list that fits
      the card the wheel does nothing (the horizontal band is the one
      layout where the wheel steps: see Layout)
- [ ] Rapid multi-notch flicks roll exactly one row per detent — a
      detent's machine-made echo (virtualized mice in the COSMIC VM were
      observed delivering one click twice, 1 ms apart) rolls nothing,
      while real repeats tens of ms apart all roll; a fast flick does
      not leave the card working through a backlog after the fingers
      stop
- [ ] A high-resolution wheel or trackpad scroll (deltas split below one
      click) rolls linearly — total rotation, not per
      frame speed, decides the rows; slow and flicks agree
- [ ] A slow mouse scan holds the overlay open (no 2 s idle close); the
      30 s hard close still applies
- [ ] The cursor stays visible over the card
- [ ] Regression: Tab / Shift+Tab / arrows / Enter / Escape / Alt
      release / quick tap behave exactly as before

### Number select (Ctrl+1..9 and the row hints)

- [ ] Hold Alt, tap Tab, press Ctrl+3 — the third row's window focuses,
      the overlay unmaps, and a later Alt release is inert
- [ ] The keypad digits do the same: Ctrl with keypad 3 reaches the third
      row
- [ ] Ctrl+9 with fewer than nine windows listed changes nothing — the
      overlay stays up and Tab still steps
- [ ] A number key without Ctrl does nothing mid-hold
- [ ] In an Alt+\` overlay, Ctrl+N addresses the Nth row of that
      application's list
- [ ] Rows one to nine show their digits `1` … `9` at the right edge,
      legible on both themes at 100% and 200% scale over a light and a
      dark wallpaper; with ten or more windows, rows beyond the ninth
      show nothing
- [ ] The selected row's hint stays legible over the highlight; a long,
      truncated title stops short of its hint
- [ ] Regression: Tab / Shift+Tab / arrows / Enter / Escape / Alt
      release / quick tap / hover / click / wheel behave exactly as before

### Same-app and quick toggle

- [ ] Alt+\` opens the overlay listing only the current application's
      windows — MRU order on an isolated workspace, the app's windows
      grouped by workspace under `isolated = false`; Tab walks them;
      Alt release commits
- [ ] Alt+Shift+\` opens the same list stepping backwards
- [ ] An application with a single window in scope is a silent no-op — no
      overlay, no switch
- [ ] On a default isolated workspace the list holds that application's
      windows here; on one with `isolated = false`
      ([settings](settings.md)), that application's windows everywhere
- [ ] `airlock quick-toggle`, run by hand, flips to the MRU-second window
      with nothing rendered; repeated runs ping-pong between the top two
      (the command keeps working with no key bound to it)
- [ ] Regression: Alt+Tab still lists every window in scope, not only the
      current application's

### All windows (Alt+Esc)

- [ ] On a workspace whose rules isolate it, Alt+Esc opens the card over
      every non-minimized window on every workspace (with
      `show_minimized = true`, each workspace's parked windows follow
      its live ones), grouped by
      workspace — the invoking workspace's windows first, other
      workspaces after in workspace order, workspace-less last — the
      rules cannot veto this invoke; Tab and the arrows walk it
- [ ] Alt release commits to a window parked on another workspace: the
      switch lands there
- [ ] Alt+Shift+Esc opens the same list stepping backwards
- [ ] Escape mid-gesture dismisses without switching; Alt+\` and plain
      Alt+Tab behave exactly as before on the same workspace
- [ ] With `all_windows_key = "Tab"`
      ([settings](settings.md)) and `airlock install` re-run, the family
      follows the configured key (Alt+Tab / Alt+Shift+Tab here)

### Minimized listing (`show_minimized`)

- [ ] With `show_minimized = true`
      ([settings](settings.md)), a plain Alt+Tab on an isolated
      workspace lists that workspace's parked windows after its live
      ones, MRU within each part; parked windows of other workspaces
      stay off the card, and the tiles carry no new marking
- [ ] Enter on a listed parked window un-minimizes and focuses it —
      the same commit path every window takes
- [ ] With the setting back off, the next Alt+Tab lists nothing new

### Workspace label

- [ ] With `show_workspace = true`
      ([settings](settings.md)), the card names the workspace you pressed
      on — small, top-left on the vertical cards, bottom-center on the
      horizontal band and the grouped strip
- [ ] An unnamed workspace shows the synthesized "# Workspace N" at
      the same position an `index = N` rule matches; a workspace whose
      name is just digits (COSMIC's numeric default) shows the same
      form carrying its digits, and a named workspace shows its name
      verbatim — the `#` mark paints on both text faces
- [ ] A workspace name long enough to hit its cap truncates with `…` and
      never widens the card; on the horizontal cards a full-length caption
      keeps clear of the label
- [ ] Typing a filter with the label showing keeps both lines (label
      above the query strip on a vertical card); the no-matches card
      keeps the label line too, so the card never jumps when the list
      empties. On a horizontal card a click on the label line addresses
      no tile
- [ ] Editing the setting mid-gesture never repaints the open card; the
      next press applies it
- [ ] With the setting off (or removed), every card renders exactly as
      before — no reserved line, no height change

### Overlay visuals (icons, card, HiDPI)

- [ ] Six or more applications show their real themed icons in the rows,
      including an SVG-only icon (Firefox) and a Flatpak application
- [ ] An application with no themed icon shows the generic window glyph,
      and the daemon log names it once (`no icon for app_id …`)
- [ ] The card reads on a **light** and a **dark** wallpaper: hairline
      border and rounded corners visible and clean on both (screenshot
      each)
- [ ] The selected row's inset highlight is legible on both wallpapers
      and walks the rows at Tab speed
- [ ] Set the display to 200% scale: text and icons stay crisp (no
      upscaled blur), the card stays centered
- [ ] At 100% scale the titles read at a glance — the 12-px re-pin
      (2026-11-07); the icons still carry the row, the title confirms
- [ ] A 48+-character title truncates with `…`; an untitled window shows
      `(untitled)`
- [ ] `show_hint_numbers = false`
      ([settings](settings.md)): the next Alt+Tab shows no Ctrl+N digits
      on the tall card, flat and grouped, and no digit badges on the
      horizontal band; the tall card is narrower beside a long title,
      the band's tiles keep their size and spacing, and Ctrl+1 still
      switches to the first entry
- [ ] `max-width = 600` with a long-title list: the tall card is exactly
      600 px wide and its titles end in `…`; `max-width = "50%"` sizes
      the card to that share of each monitor; `max-width = 400` keeps
      the 512 px minimum and the daemon log says the floor wins; on the
      band, `columns = 12` with `max-width = 600` still paints the same
      twelve tiles (screenshot the tall card)
- [ ] `max-width = "600px"` beside another edited key: the next Alt+Tab
      applies both and the tall card is exactly 600 px wide, as with the
      bare number; `"600 px"` names `max-width` in a diagnostic and the
      last-good settings hold

### Rows (list density)

- [ ] A 20+-window list at the default: eight windows in view mid-list,
      nine at either end, `…` rows at the truncated edges
- [ ] Step the list end to end: the card's height never changes while
      the window moves, and the selection never lands on a `…` row
- [ ] `rows = 10`, then `rows = 3`: the next Alt+Tab keeps that many
      windows in view, no restart; a flip mid-gesture windows nothing
      until the next press
- [ ] `rows = 11` and `rows = "8"` each log a `settings:` diagnostic
      naming `rows`; switching keeps working on the last-good value
- [ ] Pointer and Ctrl+N on a `…` row are inert: no selection move, no
      switch; the next Tab still steps
- [ ] At 1× and 2×, both themes, over a light and a dark wallpaper: the
      `…` rows read at a glance (screenshot each)
- [ ] A list of ten or fewer at the default — any list within `rows` —
      matches the card before windowing: same height, no `…` rows
- [ ] Same-app cycling (Alt+\`) on one app with more than `rows`
      windows open windows the same way

### Scroll bar (long list)

Run this section on a release build or the optimized dev image: the
debug image cannot show the gesture at speed.

- [ ] With 20+ windows and the default `rows = 8`, the tall card paints
      a thumb in its own 20-px column at the right edge, clear of the
      selection band, over both themes and both wallpapers; a card whose
      list fits paints none and keeps its width
- [ ] Tab through more rows than the card shows: the thumb stays still
      while the highlight walks the card, and moves each time the list
      scrolls
- [ ] Drag the thumb to the list's tail: the rows slide under it, the
      `…` row above updates, the thumb follows the pointer, and no row
      is highlighted; drag back to the head and the highlight is on the
      same window as before
- [ ] Roll the wheel one click each way, over the rows and then over
      the bar: the list moves one row and the highlight does not; a
      click past either end moves nothing
- [ ] With the highlight out of view, press Tab: the list jumps back
      and the highlight is on the first content row (it was above the
      card) or the last (below it); with it out of view, let go of Alt:
      the highlighted window focuses
- [ ] Press in the bar's column outside the thumb: nothing happens (no
      switch, no close)
- [ ] Hold the drag still past two seconds with Alt held: the card
      stays up
- [ ] `scrollbar = false`: no bar paints, the card is 20 px narrower,
      a press at the card's right edge does nothing (no switch, no
      close), and the wheel still rolls the list
- [ ] `grouping = true`: the bar covers the tree's visible rows, and a
      drag to the tail leaves the tree's selection where it was; type a
      character: the list jumps back to the match
- [ ] `show_hint_numbers = false`: the bar keeps its place and the
      digits' band is gone (screenshot each)
- [ ] `layout = "horizontal"`: no bar, and the wheel still steps the
      tiles as before

### Layout (the horizontal card)

- [ ] `layout = "horizontal"` on a 20+-window list: a wide band of
      tiles at 1× and 2×, both themes, over a light and a dark
      wallpaper — each tile the app icon with its clamped title, the
      trailing `…` tile marking the truncated edge (screenshot each)
- [ ] Left/Right step the band; Tab/Shift+Tab and the wheel step the
      same sequence; Up/Down still step (aliases); stepping past the
      edge scrolls just enough — the selection never lands on the `…`
      tile
- [ ] Ctrl+N: the first nine tiles show their digit badges in reading
      order and commit instantly; a tile past nine answers no chord and
      shows none; hover moves the selection per tile, a click commits
      it, and the `…` tile is inert to pointer and chords alike
- [ ] `columns = "auto"` fits two-thirds of the invoking output's
      logical width (never fewer than three tiles) — check on two
      different output sizes; `columns = 3`, then `columns = 12`,
      applies on the next press, no restart; `rows` changes nothing on
      the band
- [ ] `layout = "vertical"` restores the tall card unchanged; the
      quick tap, Escape, and the 2-s idle close behave exactly as on
      the vertical card
- [ ] `grouping = true` with `layout = "horizontal"` renders the
      grouped card — vertical — unchanged
- [ ] `layout = "side"` and `columns = 2` each log a `settings:`
      diagnostic naming their key; switching keeps working on the
      last-good value

### Geometry (style and density follows)

- [ ] Flip COSMIC's Appearance style Round → Slightly-Round → Square;
      each next Alt+Tab follows — corners at 12 / 8 / 2 px, the
      selection band rounding with the card (capped at 8), Square's 2
      reading as a deliberate hair of rounding, not a bug
- [ ] Flip COSMIC's interface density Compact → Comfortable → Spacious;
      each next Alt+Tab follows — rows 40 / 48 / 56 px, icon-driven at
      every step, the card's width never moving
- [ ] Both follows at 1× and 2×, both themes, over a light and a dark
      wallpaper (screenshot each cell — the 3×3 sheet renders headless:
      `cargo run --example overlay-preview -- /tmp/geometry.png
      --geometry`)
- [ ] A style or density flip mid-gesture changes nothing until the
      next press — the open card keeps its shape under held Alt
- [ ] Round + Comfortable (COSMIC's factory default) renders the card
      exactly as before the follow — no visible change for the default
      desktop
- [ ] Spacious + `rows = 10`: the daemon log names the clamp (density,
      text size, setting, clamped value — eight), the card fits the
      panel, and the setting keeps its value after the density drops
      back
- [ ] Move the COSMIC stores aside (rename `~/.config/cosmic`); the
      next Alt+Tab paints the factory-default geometry with one
      aggregated diagnostic per follow, and switching is unaffected

### Font (typography)

- [ ] No `font` key: the card paints the COSMIC interface font at
      12 px — Open Sans on the default desktop — at 1× and 2×, both
      themes, over a light and a dark wallpaper
- [ ] Flip COSMIC Settings' own interface font; the next Alt+Tab
      follows (the follow is the key's default)
- [ ] `font = "<an installed family>"` paints it at the next gesture,
      live-apply without restart; an edit mid-gesture never repaints
      the open card (frozen until the next press)
- [ ] CJK, emoji, and accented title rows render their real glyphs —
      fallback chains, no folding, no `?` (screenshot each)
- [ ] A 64-char title truncates at the pixel budget with the font's
      real `…`, a full gap clear of the hint band; the hint band
      aligns on the new metrics
- [ ] `font = "Not Installed"`: the daemon log names the key, the card
      paints the interface font, switching is unaffected
- [ ] A wrong-type `font` (`font = 12`) fails the file with the named
      diagnostic and last-good holds
- [ ] No loadable fonts on the guest (move the font directories
      aside): the card paints the built-in bitmap face — the floor —
      and switching still works
- [ ] Regression: Tab / arrows / Enter / Escape / pointer input / Alt
      release behave exactly as before; no added latency on open
      (shaping and masks are cached; the scan is startup-only)

### Font size

- [ ] No `font_size` key: the card is the 12-px default, byte-for-byte
      the same as before the key (the byte-identity regression)
- [ ] `font_size = 8`, `16`, and `24` at 1× and 2×, both themes, over a
      light and a dark wallpaper: titles, query strip, hint digits, and
      the band's caption and badges all scale; rows grow above 12 px;
      hints and the parent caret never collide with titles
- [ ] At 24 px a max-width title elides sooner than at 12 px and the
      card does not widen past its ~600-px title band
- [ ] At 24 px the parent pips keep their clearing under the title in
      the vertical grouped card; the band's pips and badges stay clear
      of the icon and caption
- [ ] At 24 px + Spacious, the default `rows = 8` clamps (to six): the
      daemon log names density, text size, setting, and clamp; the card
      fits the 720-px panel and the setting keeps its value
- [ ] An edit mid-gesture never repaints the open card; the next press
      applies the new size
- [ ] `font_size = 30` (or a non-integer) fails the file with the named
      diagnostic and last-good holds
- [ ] No loadable fonts: the bitmap face scales with `font_size` too

### Theme (card color)

- [ ] `theme = "light"` on a dark-mode desktop: the next Alt+Tab paints
      the light card; `theme = "dark"` paints the dark card on a
      light-mode desktop
- [ ] `theme = "auto"` follows the desktop: flipping COSMIC's dark mode
      (Settings or a schedule) shows on the next Alt+Tab, both
      directions; a flip mid-gesture does not repaint the open card
- [ ] The light card reads on a light and a dark wallpaper: border,
      corners, and selection legible on both (screenshot each); repeat
      at 200% scale
- [ ] The dark card is unchanged from pre-theming builds (visual compare
      against an older screenshot)
- [ ] With `theme = "auto"`, rename
      `~/.config/cosmic/com.system76.CosmicTheme.Mode/v1/is_dark` — the
      next Alt+Tab paints dark and the daemon log carries one
      diagnostic; restore the file
- [ ] Edit `theme` while the daemon runs: the next press reflects it, no
      restart
- [ ] Regression: Tab / Shift+Tab / arrows / Enter / Escape / pointer
      input / Alt release behave exactly as before; no added latency on
      open
- [ ] Re-measure daemon RSS (section 7) — unchanged from the reference
      row

### Glass (frosted card)

Needs a COSMIC session whose compositor offers the blur protocol and
the corner-radius protocol at version 2 (the cosmic-comp installed on
the development desktop does, read 2026-11-29). Anywhere else every step
reads `glass off: no … protocol` and the card is solid: the correct
fallback, not a failure.

- [ ] With **Frosted system interface** on in COSMIC Settings
      (Appearance) and `glass` unset: Alt+Tab paints a see-through card
      with blur behind it, and the daemon log carries one
      ``glass on: the desktop's system interface is frosted`` line per
      gesture
- [ ] The blur is rounded to the card's corners at 100% scale: no
      blurred square past a corner, no visible seam between the card's
      own anti-aliased arc and the blur's edge (screenshot a corner,
      zoomed)
- [ ] The same at 200% scale (screenshot a corner, zoomed)
- [ ] Switch **Frosted system interface** off: the next Alt+Tab paints
      the solid card and the log says ``glass off: the desktop``; a flip
      mid-gesture does not repaint the open card
- [ ] `glass = "on"` with the toggle off: the next Alt+Tab is frosted
      (``glass on: forced by `glass```)
- [ ] `glass = "off"` with the toggle on: the next Alt+Tab is solid
      (``glass off: the setting``)
- [ ] A `card`/`text` pair with `glass = "on"` and the toggle on: solid
      (``glass off: a custom `card`/`text` pair``)
- [ ] Move the glass opacity slider in COSMIC Settings: the next Alt+Tab
      is see-through at the new level
- [ ] Edit `glass` while the daemon runs: the next press reflects it, no
      restart
- [ ] Release the gesture: the blur leaves with the card, nothing stays
      blurred where it was
- [ ] Regression: the warm-press round-trip (section 7) is unchanged,
      and Tab / Shift+Tab / arrows / Enter / Escape / pointer input /
      Alt release behave exactly as before on the frosted card

### Grouping (app tree)

- [ ] Set `grouping = true` on a workspace with 3+ apps — one
      multi-window, one single-window, and one un-attributable window if
      available: the card opens on collapsed app entries plus top-level
      rows, each entry carrying window-count pips below the app name and
      an inline right-pointing caret, each row's Ctrl+N key shown as a
      bare digit at the right edge (children show none)
- [ ] Tab / Shift+Tab and ↑/↓ are one linear walk over the
      visible rows, wrapping: entries, leaves, and expanded groups'
      windows together; the walk lands on an expanded entry like any
      row; the wheel rolls the list and moves no selection; Alt+W does
      nothing
- [ ] → on an entry expands it and enters — landing one past the window
      you just left when it is your own app — and the caret turns
      down; ← on a child returns to the entry with the group still
      expanded; ← on the expanded entry collapses it
- [ ] ` (the key above Tab) on a collapsed app entry opens that app's
      windows — plain ` on their most recently used one, Shift+` on the
      last — and the group expands for it exactly as → does, the state
      persisting; on the expanded entry it collapses in place; from a
      window row it cycles the same app's windows, wrapping, never
      crossing into another, and the group stays open while it cycles;
      on a single-window app it holds without dead ends; the grouped
      strip obeys the same key from its tiles, and with a query
      standing the key types instead
- [ ] The strip (`grouping = true` with `layout = "horizontal"`): Tab
      from an app tile steps app tiles; from inside an open run it
      steps the run's windows like ←/→ — the run staying open until
      the walk steps off its edge, never closing on the first press
- [ ] Nothing descends into a collapsed group: a workspace holding a
      single collapsed entry keeps the selection under repeated Tab
- [ ] Ctrl+N activates the Nth app entry's window instantly; expanded
      children show no chord hint
- [ ] Releasing Alt on an entry (or Enter) activates that app's most
      recently used window; a quick tap lands one window past the one
      you left when your group is expanded, on the next app entry when
      it is collapsed
- [ ] Expansion persists across gestures: expand an app, release Alt,
      Alt+Tab again — the group is still expanded (until the daemon
      restarts)
- [ ] A tree taller than `rows`: the `…` windowing rides the flattened
      sequence; Ctrl+N and the pointer are inert on the dots
- [ ] Pointer on the tree: hover and click select rows — an expanded
      entry commits its front window like any row
- [ ] Click a collapsed entry's caret: the group expands, the caret
      turns down, the entry keeps the selection, and the first child
      shows (a tail group rolls up just enough for it); clicking the
      caret again collapses it; clicking anywhere else on the row
      still commits the app's front window; a long title that clips
      the caret leaves no target; with a query standing there is no
      caret to click
- [ ] `grouping = false` regression: the flat card and every key behave
      exactly as before
- [ ] Edit `grouping` while the daemon runs: the next Alt+Tab uses it;
      `grouping = 1` logs a `settings:` diagnostic naming the key and
      the last-good value holds; a config still carrying the removed
      `scoped_cycling` key parses fine (ignored unknown)

### Type-to-filter

- [ ] Hold Alt+Tab on a workspace with mixed apps; type a word from one
      title: the card narrows to its matches, the query strip above the
      rows showing what you typed with a caret; the first match is
      selected
- [ ] Typing filters on title *and* app name (type an app's name); the
      match is case-insensitive
- [ ] With `grouping = true`: typing flattens the card to matching
      windows — collapsed groups' windows match all the same; clearing
      the query restores the tree with the kept window selected
- [ ] Alt+\` (same-app): typing filters within that app's windows
- [ ] Tab / arrows step the matches only, and the wheel rolls them;
      Enter and Alt-release
      commit the selected match
- [ ] Ctrl+N still instant-commits over the filtered rows; plain digits
      type
- [ ] Backspace edits; on an empty query it does nothing — never
      dismisses
- [ ] Escape clears a standing query first (the card restores, selection
      kept when live); the second Escape dismisses
- [ ] A query matching nothing keeps the card with the "no matches"
      verdict; Enter commits nothing; Backspace recovers
- [ ] A 65th typed character is ignored; an overlong query shows its
      tail in the strip with a leading ellipsis
- [ ] Regression: without typing, every card and key behaves exactly as
      before

### Closing windows

- [ ] Flat card: walk to a window you can spare, Alt+minus (top-row) —
      it closes, the selection lands on the next visible row (wrapping),
      the card stays up for another close, and the closed row leaves
      the card the moment the window goes — no further key or pointer
      input needed
- [ ] Keypad minus closes the same; Shift+minus (underscore) types into
      the query (starting one if none stands) — never closes
- [ ] Repeated closes walk the card down; closing the last eligible
      window dismisses the overlay (nothing left to switch to)
- [ ] `grouping = true`: Alt+minus on a collapsed entry closes that
      app's front window — the window the entry commits; the card
      recomposes (the count pips follow the count, saturating at three;
      the entry itself goes when its last window closes)
- [ ] Expanded group: the × badge reveals on a child row's icon under
      the pointer, and clicking a child's × closes that window
- [ ] `grouping = true`, app row: give one app three windows (a
      terminal with a running process among them), hover its entry and
      click its ×: all three close in one click with no confirmation
      step, and the terminal shows its own confirmation before it goes;
      the card recomposes and the selection sits on the next app.
      Alt+minus on the same app row closes one window, the front one
- [ ] The × reveals only while the pointer rests on a row's icon; the
      row's key-hint band stays put (the chord no longer yields), and
      the `…` rows and the pointerless card never show the badge
- [ ] Click split: a click on the × badge closes; a click anywhere else
      on the row (including the rest of the icon) activates as before
- [ ] Regression, `show_workspace = true` on the vertical card: the ×
      reveals below the workspace label and a click on the badge still
      closes — never activates — the row it sits on
- [ ] Horizontal band and grouped strip: the same × badge reveals on a
      hovered tile's icon at its top-right corner, clicking the badge
      closes what the tile addresses (a window tile's window, an app
      tile's whole app), and clicking the rest of the icon still
      activates; an app tile's × closes all its windows in one click,
      its Alt+minus still closes the front window, and the `…` tile
      never shows the badge
- [ ] With a standing query: closing a match narrows the card within
      the matches; the query survives the close
- [ ] A window someone else closes mid-gesture drops off the card the
      same way (no × needed); closing never adds a window back
- [ ] Regression: without closing anything, every card, key, and click
      behaves exactly as before

### Multi-monitor placement (the card follows the pointer)

- [ ] With the pointer on each monitor in turn, press Alt+Tab: the card
      opens on that monitor, at that monitor's density and width
- [ ] With the keyboard focus on a window on the other monitor, the card
      still opens where the pointer is
- [ ] Move the pointer to the other monitor while the card is up: the
      card stays where it opened
- [ ] Alt+Esc behaves the same on both monitors
- [ ] The daemon log shows one `overlay on … (enter)` line per gesture,
      naming the monitor the card opened on; no fallback line
- [ ] The card never appears at the wrong density: titles and icons stay
      crisp on the lower-scale monitor too, no upscaled blur
- [ ] Workspace rules and the label follow the pointer. Under COSMIC's
      "Displays have separate workspaces", with a differently named
      workspace active on each monitor, Alt+Tab under the pointer on each
      monitor shows that monitor's workspace name, and an
      `isolated = false` rule set for it applies there (the other
      monitor's name and rule do not)
- [ ] Repeat under "Workspaces span displays": the same label and rule
      apply with the pointer on either monitor
- [ ] `index = 2` targets the second workspace of the monitor under the
      pointer, not the second workspace counted across both monitors
- [ ] Under "Displays have separate workspaces", Alt+Tab on each monitor
      lists only that monitor's windows: with one window open on each
      monitor, the card offers the window on the monitor you pressed on,
      not both
- [ ] Under the same setting, a sticky window lists only on the monitor
      it sits on, and a window straddling both lists on both
- [ ] Under the same setting, the daemon log says
      `windows: this display` on every gesture
- [ ] Switch COSMIC to "Workspaces span displays": both displays'
      visible workspaces list again, the log says `windows: all displays`,
      and the label, `index` rules and numbers still follow the pointer's
      monitor
- [ ] Under "Displays have separate workspaces", the Alt+Esc family and
      an `isolated = false` rule still list every window on both displays

## 4. Takeover and restore

- [ ] `airlock install` redirects Alt+Tab / Shift+Alt+Tab to Airlock at user
      level; the override survives re-login; `/usr/share` is untouched
- [ ] `airlock install --uninstall` brings the previous switcher back
      exactly (diff `~/.config/cosmic/com.system76.CosmicSettings.Shortcuts/v1/system_actions`
      before install and after uninstall: byte-identical)
- [ ] `airlock install` also adds four marked custom bindings — Alt+\`,
      Alt+Shift+\`, the all-windows pair Alt+Esc / Alt+Shift+Esc — to
      the sibling `custom` file; a key already bound by one of your
      shortcuts is skipped with a diagnostic, never clobbered
- [ ] A machine upgraded from 0.4: the re-run of `airlock install` that
      applies this release reports the old `Escape → airlock
      quick-toggle` entry as a **migration**, and the file holds no
      quick-toggle spawn afterward; quick-toggle is bound nowhere
- [ ] **Every pre-existing shortcut still fires right after install** —
      before anything else, press a custom shortcut you already had; the
      0.1.0 regression here made cosmic-comp discard the whole `custom`
      file (factory-default session) because one emitted keysym didn't
      parse. Confirm `journalctl --user -b | grep "custom config error"`
      shows nothing new
- [ ] Alt+\`, Alt+Esc, and Alt+Shift+Esc actually fire (not just
      appear in the file); Esc's keysym name is `Escape`
- [ ] `--uninstall` restores the `custom` file byte-exactly too (same
      diff), or deletes it when install created it; unmarked entries
      survive

## 5. Live-state edge cases

- [ ] Close the selected window while the overlay is up — commit is a no-op,
      the daemon survives
- [ ] Move a listed window to another workspace mid-gesture — the gesture
      dismisses (the list is never silently swapped under a held Alt)
- [ ] Toggle a window sticky while listed — the next invoke reflects it
- [ ] Switch workspaces mid-gesture — dismisses; the next press starts fresh
      against the new workspace
- [ ] Invoke on an empty workspace — the overlay shows nothing, commit is a
      no-op
- [ ] Restart the compositor (or log out/in) — the daemon exits loudly; the
      next press auto-spawns a fresh one and cycling works again

## 6. Soak

- [ ] 10+ rapid presses in a row: no panics, no stuck keyboard grab, the
      overlay never lingers past the gesture

## 7. Performance

Measure and compare against the targets:

| Measurement | How | Target | Reference (2026-11-02) |
|---|---|---|---|
| Daemon RSS / threads | `ps -o rss=,nlwp= -C airlock` | < 30 MB | 8.0 MB / 1 thread |
| Warm press round-trip | `time airlock alt-tab` (daemon running) | < 50 ms | < 10 ms |
| Cold press (respawn + settle + switch) | `time airlock alt-tab` (daemon stopped) | — | ~340 ms |

The 2026-11-02 values are the overlay-visuals build: the +4 MB RSS is
the icon corpus and resvg, the ~40 ms of extra cold time is the
one-time desktop-entry enumeration — both prices of real app icons,
both far inside the budgets. Warm presses were measured from outside
the session through the guest agent (timer granularity 10 ms); spawn
with the session's `XDG_CURRENT_DESKTOP`/`XDG_SESSION_TYPE` or cosmic-comp
withholds the initial toplevel burst and the daemon never settles.

For scale: the switcher path this replaces (cosmic-launcher's
cosmic-switch-less) measured ≈ 170 MB RSS.

## Latest pass

2026-11-02 — full pass (sections 1–7) by the developer on the live
session with the overlay-visuals build: icons on 6+ apps including an
SVG-only icon, both wallpaper polarities, 200% scale crisp, gesture and
same-app regressions clean, plus the reference measurements above.

2026-10-25 — full pass (sections 1–6) by the developer on the live session,
plus the reference measurements above with the overlay-polish build.
