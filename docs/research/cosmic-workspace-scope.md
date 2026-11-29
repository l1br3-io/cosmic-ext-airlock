# COSMIC workspace scope — how windows map to monitors, and what carries the mode — research findings

**Date:** November 29, 2026 · **Author:** research agent for jpt · **Status:** Complete — conclusions adopted by the display-scope module: the mode is read from `com.system76.CosmicComp/v1/workspaces`, and a gesture's window list narrows to the invoking monitor only under `OutputBound`

**Scope:** what COSMIC's two workspace modes ("Displays have separate workspaces" / "Workspaces span displays") change about where a window lives and how it is exported, where the desktop records which mode it runs, and why neither a protocol nor a client API can substitute for that record. Written for Airlock's per-display window list; the placement, label and numbering decisions are separate.

**Method:** primary sources only — the cosmic-comp tree at tag `epoch-1.11.0` (read 2026-11-29; `src/shell/mod.rs`, `src/wayland/`, `src/input/`), `cosmic-comp-config` and `cosmic-settings` source read the same day, cosmic-client-toolkit 0.2.0 over smithay-client-toolkit 0.20.0, the protocol descriptions Airlock binds, and this host's live stores (`~/.config/cosmic`, `/usr/share/cosmic`, read 2026-11-29). cosmic-comp and cosmic-settings claims carry `file:line`; the protocol claims are negatives from reading the XML, stated as such.

---

## 1. TL;DR

| Question | Answer | Source |
|---|---|---|
| Does each monitor get its own workspace set? | Yes, in **both** modes: one `WorkspaceSet` and one `ext_workspace_group_v1` per output | `cosmic-comp/src/shell/mod.rs:511-533`, `:855-866`, `:908` §2 |
| Does "span displays" merge the sets? | No: `Global` keeps each set and mirrors workspaces into them by index | `src/shell/mod.rs:1279-1340`, `:1805-1811` §2 |
| Can a client tell the modes apart from group topology? | No: both expose one group per output | §2 |
| Where does a window sit? | Exactly one set's workspace object, exported on that set's handle only | `map_window`, `src/shell/mod.rs:3041-3086`; `src/wayland/protocols/toplevel_info.rs:639-661` §3 |
| What happens if a client filters to one monitor's group? | It hides every other display's windows in **both** modes, which is why the mode read is required | §3 |
| Do sticky windows have a workspace? | No: they are parked in the set's sticky layer and export no workspace handle | `toggle_sticky`, `src/shell/mod.rs:4982-4988` §4 |
| Where is the mode stored? | `com.system76.CosmicComp` v1, key `workspaces`, field `workspace_mode` | `cosmic-comp/src/config/mod.rs:176`; `cosmic-comp-config/src/lib.rs:77-80`, `workspace.rs:9` §5 |
| What is the default? | `OutputBound` ("Displays have separate workspaces") | `cosmic-comp-config/src/workspace.rs:35-36` §5 |
| Does any protocol carry the mode? | No | §6 |
| Can a client learn the pointer's output without a surface? | No: no `active_output` on the seat, pointer position is crate-private and surface-local | §7 |
| What did Airlock adopt? | Read the store once per gesture; narrow only under `OutputBound` with a current-workspace listing and a known monitor; sticky joins where it sits | §8 |

---

## 2. One workspace set and one group per output, in both modes

COSMIC's `Workspaces` type keeps one `WorkspaceSet` per output in both
modes, and each set exports its own `ext_workspace_group_v1`
(`cosmic-comp/src/shell/mod.rs:511-533`, `:855-866`, `:908`). The
"Workspaces span displays" mode does not merge the sets into one: it
mirrors workspaces across them **by index**
(`src/shell/mod.rs:1279-1340`, `:1805-1811`). A client therefore sees
the same group topology in both modes and cannot infer the mode from it.

Two consequences for anything that filters windows by monitor:

- Filtering to one group is a filter to one output's workspace set. That
  is the right answer under "Displays have separate workspaces" and the
  wrong one under "Workspaces span displays", where the other display's
  copy of the same workspace holds the windows that are physically
  shown there.
- The mode string itself has to come from somewhere other than the
  workspace protocol (§5, §6).

The output's name reaches clients through `OutputInfo.name`
(`HDMI-A-1`, `DP-2`, `WL-1`, `libcosmic`/`cosmic-client-toolkit`'s
output info), and a group carries its `outputs` and `workspaces`
(`WorkspaceState::workspace_groups()`), so monitor-to-workspace-set is
one lookup once the mode is known.

## 3. Where a window lives

A window is placed in exactly one set's workspace object
(`map_window`, `cosmic-comp/src/shell/mod.rs:3041-3086`) and exported on
that handle only (`src/wayland/protocols/toplevel_info.rs:639-661`).
Under "Workspaces span displays" the window is assigned to one display's
copy, not to both; the other display's copy of the same workspace
carries no handle for it.

Therefore a client that filters the toplevel list to the invoking
monitor's group hides the other display's windows in **both** modes.
That is not a bug in the workspace model; it is why narrowing must be
conditional on the mode, and why a mode-blind monitor filter would have
broken the spanning mode the previous release had just made correct.

`ToplevelInfo.output` carries the outputs a window is visible on
(cctk's toplevel info), which is the one spatial fact a client gets for
free; it is what a sticky window's home is read from (§4).

## 4. Sticky windows carry no workspace

Sticky windows have no workspace handle at all:
`toggle_sticky` parks them in the set's sticky layer and toplevel info
reports no workspace set for them (`cosmic-comp/src/shell/mod.rs:4982-4988`).
Their only spatial home is the output set, so a per-monitor window list
has to keep them by `ToplevelInfo.output`: a sticky window joins a
narrowed list only where it sits, and one straddling both displays joins
both. With no narrowing, every sticky window lists, as before.

## 5. The store: `com.system76.CosmicComp` v1, `workspaces`

The compositor reads its configuration through cosmic-config with the id
`com.system76.CosmicComp` and version 1
(`cosmic-comp/src/config/mod.rs:176`). The v1 struct
`CosmicCompConfig` carries `workspaces: WorkspaceConfig`
(`cosmic-comp-config/src/lib.rs:77-80`); the field is `workspace_mode`
(`cosmic-comp-config/src/workspace.rs:9`), with
`#[default] OutputBound` (`:35-36`).

cosmic-settings writes the same key from its workspaces page
(`cosmic-settings/src/pages/desktop/workspaces.rs:37-38`, `:101-108`),
and its user-facing labels are `span = Global` and
`separate = OutputBound` (`i18n/en/cosmic_settings.ftl:547-549`). The
setting Airlock's docs call "Workspaces span displays" is therefore
`Global`; "Displays have separate workspaces" is `OutputBound`.

The file is one RON struct. This host's user store, read 2026-11-29:

```
(
    workspace_mode: OutputBound,
    workspace_layout: Horizontal,
    action_on_typing: r#None,
    workspace_wraparound: true,
)
```

The siblings matter to a hand-reader only as noise: `action_on_typing`
carries RON's `r#None` escape (the field is `Option<String>` and RON
spells the `None` variant `r#None`), so a parser must find
`workspace_mode:` by name rather than scan for a bare enum word. A
missing, unreadable, or unrecognized value resolves to `OutputBound`,
which is cosmic-comp's own default, so a follower and the compositor
cannot disagree about the fallback.

## 6. No protocol carries the mode

None of the protocols Airlock binds names the mode. `ext_workspace`
groups and their capabilities, `zcosmic_toplevel_info`, and
`zcosmic_workspace_handle_v2` carry spatial facts and states (outputs,
coordinates, names, active/focused flags); reading their fields yields
no workspace-mode value and no group count that distinguishes the two
modes (§2). The claim is a negative from reading the protocol XML and
the compositor's protocol implementation at the tag, not a citation of
one line.

## 7. No client-side pointer output

There is no way to name the monitor under the pointer without a
surface:

- The seat exposes no `active_output`
  (`smithay-client-toolkit-0.20.0/src/seat/mod.rs`).
- Pointer position is crate-private and surface-local
  (`src/seat/pointer/mod.rs:161-183`, `:233-281`), so it cannot be read
  by a client that owns no surface.
- `OutputInfo.logical_position` exists
  (`src/output.rs:333-368`) but needs a global pointer point to compare
  against, which no client API provides.

A surface is therefore the only way to learn the invoking monitor
(`wl_surface.enter`), and a gesture that opens none, such as a card-less
quick toggle, cannot know it.

## 8. What Airlock's window scope adopts

- **Read the store, not a proxy.** `workspace_mode` from
  `CosmicComp/v1/workspaces`, once per gesture, through the same
  user/system ladder the appearance stores use; any miss is
  `OutputBound`, cosmic-comp's default.
- **Narrow only under `OutputBound`.** Under `Global` the visible set is
  already the spanning answer; a monitor filter there would hide the
  other display's windows (§3).
- **Keep the all-windows surfaces global.** `isolated = false` rules and
  the Alt+Esc family are the explicit every-window escape hatch; their
  listing is the global one, workspace-major order untouched.
- **Quick toggle stays global.** It opens no surface and cannot name the
  monitor (§7), so it keeps today's list and first-visible-workspace
  rule.
- **Sticky joins where it sits.** `ToplevelInfo.output`, never a
  workspace handle, because there is none (§4).
- **Fall back to the first visible workspace's monitor set** when the
  monitor is unknown or shows none of the visible workspaces, the same
  fallback the workspace rules already take.
- **Name the resolved scope in the open log line**, because that is now
  the fact a multi-monitor report turns on.

## 9. Not verified

- **Runtime behavior on a live build.** Every compositor claim above is
  source-read at the tag; no COSMIC session with two monitors was driven
  while writing this record. The two-monitor acceptance checks ship in
  the project's hardware checklist and are the remaining evidence.
- **The live `Workspace.outputs` mapping.** That a group's outputs reach
  cctk's `Workspace.outputs` exactly as the compositor groups them
  (one output under `OutputBound`, each display's copy under `Global`)
  was read from the toolkit and the protocol path, not observed on a
  running two-monitor desktop. A mismatched mapping would drop windows
  from the narrowed list; `airlock list` prints each workspace's
  monitors, which is the first thing to check if it does.
- **Protocol negatives** (§6) are from reading the XML; a future protocol
  version could add a mode field, and the record would then be
  superseded rather than corrected.
- **The installed cosmic-comp vintage** was not run: `epoch-1.11.0` is
  the source tag these findings were read at, and the host's
  cosmic-settings files are the same 1.11 vintage.
