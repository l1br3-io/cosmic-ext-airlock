# Troubleshooting

- **Every shortcut reset to defaults right after installing (0.1.0).**
  Airlock 0.1.0 wrote its extra bindings with a keysym form COSMIC
  rejects (`key: Some(..)` instead of `key: "grave"`). cosmic-comp then
  discarded the whole `custom` shortcuts file and ran factory defaults
  for the live session — that file holds *all* your customizations, so
  everything looked reset. **Nothing was deleted**: your entries are
  still on disk, and either fix restores them immediately, no re-login:
  - `airlock install --uninstall` (any version) puts your file back
    byte-exactly, or
  - upgrade to 0.1.1 and re-run `airlock install` — it recognizes 0.1.0's
    malformed entries, replaces them with valid ones, and leaves your
    entries untouched.
  Only exception: if you saved a change in Settings → Shortcuts while the
  session showed defaults, that one save overwrote the file with what the
  screen showed.
- **Alt+Tab does nothing.** First press may be starting the daemon (~340 ms
  cold) — press again. If it persists, `airlock list` names any missing
  protocol. Since 0.4.6 the keybinds hold the binary's absolute path, so
  the switcher itself never depends on `PATH`; the installer adds the
  binary's directory to `~/.bashrc` and `~/.profile` only so typing
  `airlock` works.
- **The one-command installer stops before finishing.** It names the
  reason. A checksum mismatch means a corrupt download: re-run it, and if
  it repeats, do not install and report it. A missing prebuilt binary
  means your architecture has none: build from source instead. A `PATH`
  warning means you ran with `AIRLOCK_NO_MODIFY_PATH=1`: the takeover
  still completed; add the printed `export PATH=...` line to your shell
  startup to type `airlock` yourself.
- **Another tool fights over WindowSwitcher.** The user-level override is
  one slot; last writer wins. Re-run `airlock install` to take it back;
  `--uninstall` then restores whatever Airlock itself backed up.
- **Alt+` (the key above Tab) or Alt+Esc dead after install.** The key
  was already bound;
  install skipped it and said so in its output. Free it in Settings →
  Input → Keyboard → Shortcuts → Custom, then re-run `airlock install`.
- **After logout or a compositor crash.** The daemon exits by design; the
  next press spawns a fresh one, and a stale socket self-heals.
- **Overlay sticks.** A 30 s hard deadline always releases the grab, so
  this should not happen — if it does: `pkill -x airlock`, then press
  Alt+Tab to restart clean.
- **The card opens on the wrong monitor.** The card opens on the display
  the pointer is on — the same rule COSMIC uses for its own launcher —
  and stays there for the gesture. Move the pointer to the display you
  want before the first Alt+Tab; moving it while the card is up does not
  move the card. `airlock list` names every monitor and the workspaces
  and windows on each, so you can check what Airlock sees. The daemon
  log carries one `overlay on …` line per gesture, in one of three
  forms:
  - `overlay on DP-1 (enter), windows: this display` — the compositor
    named the monitor the card was placed on, and the card opened there.
  - `overlay on output 1 (fallback: no enter within 50 ms), windows: this display`
    — the compositor did not name a monitor in time, so the first
    monitor was used. Repeated fallbacks on a multi-monitor desktop are
    worth reporting.
  - `overlay on unknown monitor (fallback: no outputs), windows: all displays`
    — no monitor reported itself, so the card kept the 1080p width and
    the render floor's density.
  The last word names the window scope: `windows: this display` when the
  list follows the monitor the gesture started on (COSMIC's "Displays
  have separate workspaces"), `windows: all displays` when it spans the
  visible workspaces. See the next entry if the wrong one appears.
- **The card lists the other display's windows, or hides windows it
  should show.** Under "Displays have separate workspaces" the card
  lists only the workspaces the monitor you pressed on is showing;
  under "Workspaces span displays" it lists both displays' visible
  workspaces. Check Settings → Desktop → Workspaces, then the `windows:`
  word on the daemon's `overlay on …` line: `this display` for the first
  mode, `all displays` for the second. The **Alt+Esc** family and
  `isolated = false` rules always list every window, whatever the mode.
- **The card is not frosted, or is when you did not expect it.** With
  `glass = "auto"` (the default) the card follows the desktop's
  **Frosted system interface** toggle (COSMIC Settings → Appearance);
  `glass = "on"` and `"off"` force it either way, and a `card`/`text`
  pair of your own is always solid ([Glass](settings.md#glass)). The
  daemon log carries one `glass` line per gesture, naming the outcome
  and its reason:
  - ``glass on: the desktop's system interface is frosted`` — the
    toggle is on and the card followed it.
  - ``glass on: forced by `glass``` — `glass = "on"`.
  - ``glass off: the setting`` — `glass = "off"`.
  - ``glass off: the desktop`` — the toggle is off, or no COSMIC theme
    store could be read to answer it; a store that cannot be read adds
    its own line naming the paths it tried.
  - ``glass off: a custom `card`/`text` pair`` — your own colors are
    never frosted; drop the pair to follow the desktop.
  - ``glass off: no blur protocol`` — the compositor does not offer
    `ext_background_effect_manager_v1`.
  - ``glass off: no corner protocol`` — it does not offer
    `cosmic_corner_radius_manager_v1` at version 2, the version that
    rounds a layer surface's blur. An unrounded blur would show past the
    card's corners, so the card is solid.
  - ``glass off: no blur capability`` — the compositor offers the blur
    protocol but answered that it cannot blur.
  Nothing is ever painted see-through without a blur behind it. When the
  card is frosted and the desktop's level cannot be read, one more line
  names it (`no usable COSMIC frosted alpha`), and the card uses the
  desktop's factory default level.

Every release build goes through the
[hardware verification checklist](hardware-checklist.md); if something
behaves differently on your machine, that checklist tells you what to
report.
