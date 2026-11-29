# Changelog

Consumer-facing changes, newest first. Phrased around what you can
observe, not internal mechanics.

## [0.4.7] — 2026-11-30

### Added

- **The Ctrl+N numbers can be hidden.** `show_hint_numbers = false`
  removes the digits from the tall card's right edge and from the
  horizontal band's tiles. The Ctrl+1..9 chords keep switching to the
  same windows, and the tall card gets a little narrower. The default,
  `true`, leaves every card as it is.
- **A long list can be scrolled.** When the list outgrows the tall
  card, a small bar in its own column on the right edge shows which
  part of the list is on the card and how much is hidden. Dragging the
  bar slides the list in whole rows and leaves the highlight on its
  window, so the highlighted row can scroll out of view; Enter still
  switches to it, and the next Tab brings it back before stepping on.
  A press on the bar never switches or closes, and a press in the
  column outside the thumb does nothing. The horizontal band has no
  bar, and `scrollbar = false` hides it and gives the column back.
- **The card can be given a width ceiling.** `max-width` caps how wide
  the tall card grows; a title too long for it elides with `…` instead
  of widening the card. It takes `"auto"` (the default, no ceiling), a
  percentage of the output, or a pixel count, and a value below the
  card's 512 px minimum changes nothing. The horizontal band ignores
  it because its tiles and caption share that minimum.
- **An app row closes the whole app.** With `grouping = true`, the ×
  on an app's entry, or on its tile in the horizontal strip, closes
  every window of that app in one click, each by the same polite close
  request a window row sends. There is no confirmation step: an app
  with unsaved work still asks on its own. Alt+minus on an app row
  closes one window, its most recent, exactly as before.
- **`airlock config` opens your settings file.** It hands
  `~/.config/airlock/config.toml` to your desktop's default application,
  so you no longer have to find the file first. When there is no file
  yet, it writes the all-commented starter and opens that; a file that
  is there is never rewritten. If nothing on the desktop opens it, the
  command prints the path and exits with an error.
- **The card goes frosted with the desktop.** When COSMIC's "Frosted
  system interface" is on, the Alt+Tab card is see-through at the
  desktop's own level, with the compositor blurring what is behind it,
  rounded to the card's corners. `glass = "off"` keeps the card solid,
  `"on"` forces it, and `"auto"` (the default) follows the desktop. A
  `card`/`text` pair of your own is never frosted, and a desktop that
  cannot blur shows the solid card; the daemon log says why.

### Changed

- **On a long list, the wheel scrolls instead of stepping.** On the
  tall card the mouse wheel now moves the list one row per click and
  leaves the highlight where it is; before, every click stepped the
  highlight like Tab. On a list that fits the card the wheel does
  nothing. The horizontal band's wheel still steps.
- **The width keys accept `"800px"`.** `width`, `min-width` and
  `max-width` read a pixel count written as a string with its unit the
  same as the bare number, so `min-width = "800px"` now sets the floor
  instead of failing the whole settings file. A quoted bare number,
  `"640"`, is still an error, and a bad value still keeps the last-good
  settings.
- **`airlock list` names your monitors.** It prints an `outputs:` line
  with each monitor's name, logical size and scale, and every workspace
  and window line now carries the monitor it is on, so a multi-monitor
  report arrives with the evidence to read it.
- **The card takes the desktop theme's colors.** Without a `card`/`text`
  pair, the switcher paints its fill and text in the COSMIC theme's own
  window colors for the desktop's mode, so a custom theme shows on the
  card too. The card's edge and the hint digits derive from those two
  colors as before, and the selection band keeps its rule. A theme
  whose colors contrast at less than 4.5:1 is not followed: the daemon
  log names the ratio and Airlock's card paints instead. The classic
  cards are one pair away: `card = "#1E2126"` with `text = "#F2F4F8"`,
  or `card = "#F7F4F0"` with `text = "#1E2126"`.

### Fixed

- **Under "Displays have separate workspaces", Alt+Tab lists only the
  display's windows.** With COSMIC's per-display workspaces, a gesture
  on one monitor used to offer the other monitor's apps too. It now
  lists the windows of the workspaces that monitor is showing, sticky
  windows where they sit, and leaves the other display alone. The
  all-windows key (Alt+Esc) and `isolated = false` rules still list
  everything, and under "Workspaces span displays" nothing changes. The
  daemon log names the resolved scope: `windows: this display` or
  `windows: all displays`.
- **Multi-monitor: the right workspaces list on each display.** COSMIC
  keeps one active workspace per output (or per output set when
  workspaces span displays), but Airlock kept only one of them, so
  windows went missing from the card. Under "Workspaces span displays"
  the card now lists every visible workspace's windows; under "Displays
  have separate workspaces" it lists the workspaces shown on the
  display it opened on, so each display offers its own apps.
  `airlock list` names all of them either way.
- **Multi-monitor: the card opens on the display you are using.** It
  used to always open on the first output, and its size and density were
  read from that output too. The card now opens on the display the
  pointer is on, at that display's scale and width, and stays there for
  the gesture; the daemon log names the monitor it chose.
- **Multi-monitor: workspace rules, the label and the numbers follow the
  display under the pointer.** `[[workspace]]` entries and
  `show_workspace` resolved against the first display's workspace, and
  `index` and "# Workspace N" counted every workspace on every display.
  All three now read the workspace shown on the display where the
  gesture started, with positions counted within that display's own
  workspace list.

## [0.4.6] — 2026-11-15

### Fixed

- **The one-command install left some users without the `airlock`
  command.** When the install directory was not on `PATH`, the script
  printed a line to add by hand, and Alt+Tab stayed dead between
  install and the next login. Now the script appends the export line to
  `~/.bashrc` and `~/.profile` itself (zsh: `~/.zshrc`; fish: it prints
  the `fish_add_path` line; opt-out with `AIRLOCK_NO_MODIFY_PATH=1`),
  and `airlock install` writes the binary's absolute path into the
  keybinds, so the switcher works the moment install finishes and never
  depends on the session `PATH`. Older installs heal on re-run:
  bare-command entries migrate to the absolute form, and uninstall
  still recognizes them.

## [0.4.5] — 2026-11-15

### Added

- **One-command install**: the prebuilt path no longer needs Rust.
  `curl -fsSL
  https://raw.githubusercontent.com/l1br3-io/cosmic-ext-airlock/main/scripts/install.sh
  | sh` downloads the x86_64 binary, verifies its sha256, installs it
  into a directory on your `PATH`, and runs `airlock install`. No sudo,
  no shell rc edits; when the directory is not on `PATH` it prints the
  line to add and leaves the takeover to you. Releases now carry the
  archive's checksum and a version-pinned copy of the script with the
  hash baked in. The cargo paths still work unchanged, and only they
  need the build packages.
- **Parked windows on the list (`show_minimized`)**: `show_minimized =
  true` lists each app's minimized windows after its live ones, most
  recently used first; the default `false` keeps today's behavior. Picking
  a parked window un-minimizes and focuses it.

### Changed

- **An open card no longer reshapes on a settings reload**: the scope
  and the minimized rule resolve once when the card opens, so an edit
  made while Alt is held applies at the next open, never mid-gesture.

## [0.4.4] — 2026-11-15

### Added

- **Alt+Esc opens the card over every workspace** — hold Alt, tap Esc:
  the overlay lists all workspaces' windows, grouped by workspace with
  yours first, and **Alt+Shift+Esc** steps backwards through it. The
  key moves with the new `all_windows_key` setting (a keysym name,
  default Escape), and the CLI gains the same two moves:
  `airlock show-all-windows` and `airlock show-all-windows-previous`.

### Changed

- **Quick-toggle leaves the default bindings** — its old Alt+Esc spot
  is now the all-windows card's, and the one-window jump is bound
  nowhere. Re-running `airlock install` migrates: the stale Alt+Esc
  entries come out, the new family goes in, and the report says so.
  Bind quick-toggle yourself in Settings → Input → Keyboard →
  Shortcuts → Custom if you use it.
- **The `…` tile counts what it hides** — a truncated list's dots
  paint at full text strength instead of the faint hint ink, and the
  hidden windows' count appears beneath them as the same count dots
  parent tiles use, saturating at three.

## [0.4.3] — 2026-11-13

### Fixed

- **Icons shipped as 8-bit palette PNGs render instead of degrading to
  a bare glyph** — some Flatpak exports (Obsidian's among them) carry
  their icon masters as indexed PNGs. The rasterizer assembled only
  RGB and RGBA pixels, so a palette payload was rejected and the row
  degraded to a bare glyph. Indexed sources are now expanded to
  truecolor by the decoder — palette indices and their tRNS alpha both
  resolve — before any bytes reach the assembly, so those icons render
  instead of disappearing.

## [0.4.2] — 2026-11-11

### Fixed

- **The × closes again on the labeled vertical card** — with the
  workspace label showing (`show_workspace = true`), the vertical
  card's × badge revealed in the right place but its click territory
  sat 16 px above it, so a click on the visible × fell through and
  activated the window instead of closing it. The territory now sits
  exactly under the badge it belongs to.

### Added

- **The pointing-hand cursor over the card** — the cursor turns into
  the hand the moment it enters the card and stays until it leaves:
  everything on the card is a click target. Needs the compositor's
  cursor-shape protocol (COSMIC has it); without it the cursor simply
  stays whatever it was.

### Changed

- **A bigger × on every thumbnail** — the close badge a hovered window
  tile reveals on its icon's top-right corner grows from 12 to 16
  logical px (the × ink keeps its size, gaining air), and its click
  territory grows with it (16 → 20 px), so the smallest target on the
  card is easier to see and to hit. Both cards share the one badge, so
  the vertical rows' × grows with it.

## [0.4.1] — 2026-11-10

### Changed

- **Tab keeps an open run open on the strip** — in the grouped
  horizontal card, pressing Alt+Tab from inside an app's open window
  run used to jump straight to the next app tile and close the run.
  It now steps the run's windows one at a time, like the arrows and
  like the vertical tree's Tab through an expanded group, and the run
  closes only when the walk steps off its edge. From an app tile, Tab
  still steps app tiles.
- **The key above Tab collapses an open group** — pressing ` on an app
  entry that is already expanded now collapses the group in place
  instead of opening it again; a collapsed entry still opens on the
  most recently used window, **Shift+`** on the last. Inside a group
  the key is unchanged: ` cycles to the app's next window and
  **Shift+`** to the previous one, wrapping within the app.

## [0.4.0] — 2026-11-09

### Added

- **The `font_size` setting** — set the card's text size in logical
  pixels, 8–24 (default 12). Titles, the query strip, hint digits, and
  the horizontal band's caption and badges all follow, as do the lines
  and heights that hold them: rows grow to keep the count pips clear,
  and the query strip and band caption grow with their text. The title
  band keeps its physical width by fitting fewer characters instead of
  stretching, so a larger size elides long titles sooner rather than
  widening the card. Rows growing means fewer windows fit the 720-px
  panel, so the `rows` budget clamps as it does at Spacious density;
  the daemon log names the density, text size, and clamp. The 8×8
  bitmap floor scales too. Read when a gesture starts; a value outside
  8–24 is named in a diagnostic and the last-good settings apply.
- **The key above Tab walks the vertical tree too** — the ` carve-out
  that steps the selected app's windows no longer belongs to the
  horizontal strip alone: a vertical grouped card steps as well,
  where it used to type a backtick into the query. From an app entry,
  ` opens that app's windows on their most recently used one
  (Shift+` on the last), and the group expands for it — the same
  persistent expansion state the → key writes; from a window row it
  steps within the same app, wrapping, never crossing into another,
  and a single-window app holds without dead ends. With a query
  standing the key types its own character as before, and the flat
  card keeps typing it outright. See docs/settings.md — Grouping.

## [0.3.0] — 2026-11-09

### Added

- **The `width` and `min-width` settings** — hold either card at a
  width floor: `"auto"` (the default) keeps today's content-sized
  card, `"100%"` spans the invoking output's logical width, and any
  percentage 1–100 or whole pixel count sets the floor. The card grows
  to the larger of the two keys and its content, so a value below what
  the card needs changes nothing and a title never clips; a pixel
  count past the output clamps to it with a logged note. Rows and
  tiles stay left-aligned in the air the floor buys, and the edit
  live-applies at the next gesture.
- **The `layout` setting — a horizontal switcher card** —
  `layout = "horizontal"` lays the same MRU list out as a wide band of
  tiles in a short card: each tile the window's app icon with its
  title beneath (clamped to the tile), a `…` tile at the truncated
  edge, the band scrolling just enough as you step past it. Left and
  Right become the primary step keys; Ctrl+1..9, hover, click, and the
  wheel address tiles exactly as they address rows. `columns` sizes
  the band — `"auto"` (the default) fits two-thirds of the invoking
  output's logical width per monitor, or a whole number 3–12 pins the
  tile count. Both live-apply at the next gesture; the default
  vertical card is unchanged, and a grouped session still renders the
  vertical grouped card.
- **The `font` setting and real typography** — titles render in the
  desktop's own interface font by default (Open Sans on a default
  desktop; flip COSMIC Settings' font and the next Alt+Tab follows),
  and `font = "Fira Sans"` — any installed family — overrides it,
  live-applying at the next gesture. Unicode titles render their real
  glyphs — CJK, emoji, accents — through fallback chains, replacing
  the ASCII folding of every earlier version (the fold survives only
  as the zero-fonts bitmap floor, the paint of last resort on a system
  with no loadable fonts). Size stays 12 px and weight Regular —
  family only. A family nothing installs logs one diagnostic naming
  the key and paints the interface font; font I/O can never break
  switching. Note: fonts are scanned once at daemon startup, so a font
  installed later needs a daemon restart to appear.

- **Desktop-followed geometry** — the card's shape follows the COSMIC
  desktop, no keys. The corner radius follows Appearance → Style
  (Round / Slightly-Round / Square → 12 / 8 / 2 px, the selection
  band rounding with the card, capped at 8), and the row rhythm
  follows the interface density (Compact / Comfortable / Spacious →
  40 / 48 / 56-px icon-driven rows; the card's width never moves).
  Both apply at the next Alt+Tab after the desktop setting flips; a
  factory-default desktop (Round + Comfortable) renders exactly the
  card every prior version painted. At Spacious density the `rows`
  budget auto-clamps to the 720-px fit — `rows = 9` or `10` open with
  eight windows in view and one daemon-log diagnostic naming the
  clamp; the setting keeps its value.

- **App grouping** — the `grouping = true` setting re-partitions the
  switcher into a two-level tree. Level 1 is the app layer, collapsed
  by default: the card opens on app entries alone, each committing its
  app's most recently used window. Tab, Shift+Tab, the arrows, and the
  mouse wheel are one linear walk over the visible rows — entries,
  leaves, and expanded groups' windows together, wrapping, with an
  expanded entry a normal row like any other. → expands the selected
  group and enters it (landing one past the window you just left when
  it's your own app); ← returns a child to its entry (the group stays
  expanded) and collapses an expanded entry; each app's
  expanded/collapsed state persists across gestures; Ctrl+N activates
  an app entry's window instantly. Nothing ever descends into a
  collapsed group. An entry's structure reads at a glance: a solid
  disclosure triangle (right = collapsed, down = expanded) and a count
  chip beside its title. See
  docs/settings.md — Grouping.
- **Type-to-filter** — while the card is up, typing narrows it: the
  query collects in a strip above the rows (a static caret marking its
  end, the tail shown when it overflows), matching windows by title or
  application name case-insensitively, selecting the first match. Tab,
  the arrows, and the wheel step the matches; Enter or Alt-release
  commits the selected one. Backspace edits; Escape clears a standing
  query before dismissing; a query matching nothing keeps the card with
  a one-word verdict instead of closing it. Works in every mode — flat,
  grouped (the tree flattens while a query stands), and the same-app
  view — because it narrows the frozen list, and it never re-derives
  that list mid-gesture. See docs/how-it-works.md — Type-to-filter.
- **Close windows from the card** — Alt+minus (top-row or keypad) closes
  the selected row's window; hovering a window row reveals a small ×
  badge on its icon's top-right corner that closes on click. The
  horizontal band and grouped strip paint the same badge on their
  tiles, so the pointer affordance is identical in either layout; the
  rest of the row or tile still activates. A group entry closes its app's front window
  — every row closes what it activates. After each close the selection
  advances to the next visible row and the card stays up for repeated
  closes; closing the last eligible window dismisses the overlay.
  Alt+minus works in every mode; the × is the pointer's window-row and
  window-tile affordance (never group entries, app tiles, or `…` rows).
  See docs/how-it-works.md — Closing windows.
- **A starter config on install**: `airlock install` now drops a fully
  commented `~/.config/airlock/config.toml` — every setting documented,
  nothing enabled, so behavior is unchanged until you uncomment a line.
  An existing config is never touched, and `--uninstall` removes the
  starter only if you never edited it.

### Changed

- **The grouped tree's marks quieted.** A grouped row now shows a bare
  digit for its Ctrl+N key — the same digit the horizontal tiles paint —
  instead of repeating `Ctrl+N` on every row, and the card gives that
  column back (it narrows by 60 px). An app entry's window count is the
  horizontal band's pip vocabulary, adapted below the app name: muted
  dots that saturate at three, with the small caret on the title line
  replacing the large solid triangle that floated at the card's right
  edge.
- **Titles degrade less, stated the same**: Latin accents fold to their
  base letter (`é` → `e`) and dropped combining marks no longer read as
  `?` (a macOS-built `café.txt` shows `cafe.txt`). Punctuation folds as
  before; anything with no ASCII form — CJK, Cyrillic, ligatures like
  `æ` — still renders as `?`.
- The `…` overflow marker sits centered on the card again (it drifted
  2 px right), and the selection band's ends round to match the card's
  corners instead of ending as clipped stripes; the card edge now
  breathes twice the row gap.
- The starter config's "full reference" comment links straight to the
  settings doc instead of the repository root. Existing configs are
  never rewritten; only fresh installs write the new line.

### Fixed

- **Config edits reliably live-apply at the next gesture.** The reload
  check compared mtimes, which miss edits on filesystems with coarse or
  stale timestamps (VM shared folders are the known case) and never move
  when a boolean flips — `grouping = true` to `false` keeps the byte
  count — so a changed config could serve stale settings until the
  daemon restarted. The check now compares the file's bytes, and every
  adoption logs one line (`config change adopted: layout=… grouping=…`)
  so an ignored edit is traceable in the journal.
- **Alt+Shift+` steps the focused app's windows backwards** in the
  grouped strip. Holding Shift delivers the shifted keysym (`~` on a US
  layout), which the key match did not recognize, so the documented
  backwards step never fired. Both levels now map; typing ` and `~`
  into a query still works everywhere.

## [0.2.0] — 2026-11-07

### Added

- **`rows` setting**: how many windows the card keeps in view on a long
  list (`rows = 3`–`10` in `~/.config/airlock/config.toml`, default 8).
  The `…` continuation rows now ride on top of that budget instead of
  spending it — a long list keeps eight windows in view mid-list where
  it showed six.
- **Ctrl+1..9 picks a row directly**: with the overlay open, press Ctrl
  plus a number (top row or keypad) to switch to that row's window at
  once — the same outcome as clicking it. The first nine rows show
  their key at the right edge. (This shipped in 0.1.1's binary; its
  notes missed it.)

### Changed

- **Larger titles**: overlay text renders at 12 px (was 8), staying
  legible at a glance on 100%-scaled displays; the card widens to at
  most 748 px and long titles truncate a little sooner to match.

## [0.1.1] — 2026-11-07

### Fixed

- **Installing no longer resets every shortcut to defaults.** 0.1.0 wrote
  its Alt+grave / Alt+Shift+grave / Alt+Esc bindings in a form COSMIC
  rejects, which made cosmic-comp discard the `custom` shortcuts file —
  the file that holds all your customizations — and run factory defaults
  for the live session. Your entries were never deleted from disk:
  `airlock install --uninstall` (any version) restores them byte-exactly,
  or upgrade and re-run `airlock install` to repair the file in place.
- **Alt+Esc now actually fires** — 0.1.0 bound the non-existent `Esc`
  keysym; the key's real name is `Escape`.
- Re-running install over a 0.1.0 machine replaces the malformed entries
  with valid ones instead of leaving them beside the new ones.

## [0.1.0] — 2026-11-06

Initial release.

### Added

- **Workspace-isolated Alt+Tab**: the overlay lists only the current
  workspace's windows in most-recently-used order — sticky windows
  appear everywhere, minimized windows nowhere, other workspaces'
  windows never. Tab / Shift+Tab / arrow keys walk the list; releasing
  Alt or pressing Enter commits; Escape dismisses; a quick tap still
  switches before the overlay appears.
- **Application icons in the overlay**, resolved through the same
  desktop-entry and icon-theme pipeline the COSMIC launcher uses; apps
  without a themed icon fall back honestly. Text renders at 8 px and
  stays sharp on HiDPI displays.
- **Long lists stay glanceable**: the card shows at most eight rows at
  a time; `…` rows mark where the list continues, and the window
  follows the selection when stepping runs past an edge.
- **Same-application cycling** (Alt+grave, Alt+Shift+grave) and a
  **no-overlay quick toggle** (Alt+Esc) to the previous window.
- **Pointer input on the overlay**: crossing rows with the mouse moves
  the selection, clicking a row focuses it, and the scroll wheel steps
  the list — the same outcomes as the keyboard gesture.
- **Direct row selection with Ctrl+1..9**: while the overlay is up,
  Ctrl plus a number key activates that row immediately; each row
  shows its key next to it.
- **Per-workspace isolation config**: a workspace can opt into the
  global switcher (`isolated = false`) by name or position.
- **Theme setting**: `theme = "dark"`, `"light"`, or `"auto"` (default
  `auto`) — the card follows the desktop's dark/light preference, with
  a light variant that stays readable on bright wallpapers.
- **`airlock install`**: the complete setup — claims Alt+Tab at user
  level and places the app icon and desktop entry in `~/.local/share`;
  `--uninstall` reverts everything. Already-bound keys are skipped and
  named, never clobbered; a hand-edited asset file is kept and named,
  never deleted.
- Small print: ~8 MB RSS daemon, single-threaded, warm presses in
  single-digit milliseconds.
