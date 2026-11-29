# Developing and testing in the COSMIC VM

Airlock takes over Alt+Tab on the user's real desktop, so honest end-to-end
testing means a real COSMIC session — ideally not the one you are typing in.
The rehearsal VM runs a stock Pop!_OS 24.04 (COSMIC) guest under KVM /
virt-manager on this host, with snapshots to make every install/uninstall
pass repeatable from a clean point.

The research behind every setting here (why virt-manager, why virgl, why not
Venus/VFIO/Boxes) lives in
[docs/research/cosmic-vm-environment.md](research/cosmic-vm-environment.md).

## What the VM proves — and what it can't

- ✅ Proves: install takes over Alt+Tab on a stock system, the switcher
  gesture works against a real compositor, crash paths survive (daemon
  kill, missing binary), uninstall restores byte-exactly.
- ❌ Can't prove: gesture *feel* (SPICE keyboard is not real keys), the
  Vulkan render path (a virgl guest runs wgpu on its GL backend), and
  multi-monitor layouts. Those need bare metal.

## Quick reference

`just vm-help` prints every variable, the override forms, and the run
order; `just vm-status` is the live preflight doctor. This page is the full
guide.

## One-time host setup

```bash
sudo apt install virt-manager          # pulls qemu-system-x86, libvirt-daemon-system, libvirt-clients
sudo usermod -aG libvirt "$USER"       # then LOG OUT / IN — groups only apply to new sessions
sudo virsh net-autostart default && sudo virsh net-start default
```

Verify: `virsh -c qemu:///system version` prints versions without a
password prompt. Only the `libvirt` group is needed — its daemon handles
`/dev/kvm` itself; you do not need the `kvm` group.

## One-time VM creation

In virt-manager → New VM:

| Setting | Value | Why |
|---|---|---|
| Install media | **Pop!_OS 24.04 LTS — Intel/AMD** ISO | every 24.04 ISO ships COSMIC; NVIDIA = drivers for hardware the VM does not have; ARM = wrong CPU. Checksum it against system76.com/download-pop |
| "Operating system" dropdown | **Ubuntu 24.04 LTS** | the dropdown is the libosinfo catalog, which lags; Pop is Ubuntu-based and this only sets defaults |
| RAM / CPUs | as-built: 4096 MiB / 4 | the [research record](research/cosmic-vm-environment.md) recommends 8 GB / 4 vCPU for comfort — the guest is a Rust build target too |
| Disk | 40 GB qcow2 (as-built) | thin — only occupies what is used; 60 GB if you plan to build in the guest |
| Firmware | **UEFI (OVMF)**, Secure Boot off | Pop's installer is UEFI-only; the download page says Secure Boot off |
| Video | model **Virtio** + **"3D acceleration" ticked** | the virgl checkbox — without it COSMIC renders in software and test results are contaminated |
| Disk bus / NIC | VirtIO (defaults) | |

The 3D checkbox is **not** in the main wizard — pick "Customize
configuration before install" and set it there.

After install: run Pop's updates once and reboot.

## One-time guest setup

Inside the VM:

```bash
sudo apt install qemu-guest-agent
```

This unlocks `just vm-push` / `vm-install` / `vm-uninstall`, which drive
the guest through libvirt's agent channel — no ssh, no keys.

## The per-build loop

From the repo on the host:

```bash
just vm-status                       # preflight: everything ok?
just vm-push                         # build → transfer over NAT bridge → sha256-verify → stage ~/.local/bin
just vm-snapshot pre-airlock         # clean point before the first install
just vm-install                      # Alt+Tab now runs airlock inside the VM
# ... rehearse (checklist below) ...
just vm-uninstall                    # stock switcher restored
just vm-restore pre-airlock          # optional: rewind to the snapshot
```

Since the keybinds hold the binary's absolute path, no re-login is needed
for the switcher after staging. `which airlock` in the guest only proves
terminal convenience: the guest shell reads `~/.profile` at login, so a
log out/in is needed once if you want the bare command. Later pushes to
the same path need nothing.

### The dev instance beside the stock release

The dev-identity feature (2026-11-29) gives the dev tree its own
complete identity — socket `airlock-dev.sock`, config
`~/.config/airlock-dev/`, desktop entry and icon `…Airlock.Dev.*` — so a
dev build runs beside an installed release instead of clobbering it. The
gesture itself is one shared keybind: `airlock-dev install` points
Alt+Tab at the dev image, `airlock install` points it back; the two
daemons coexist either way, each answering its own stubs.

The host-side harness stages the dev identity (`just dev-install`:
builds the dev leg, installs the fence launcher `~/.local/bin/airlock-dev`
and the dev desktop file; `just dev-reload`, `dev-stop`, `dev-uninstall`
touch only the dev instance). Inside the VM, the flow rides the same
push/install plumbing with two overrides:

```bash
just dev-install                     # host: build the dev leg + stage the launcher
BINARY="$PWD/target/dev-image/airlock-dev-image" just vm-push
VM_BIN="$VM_HOME/.local/bin/airlock-dev-image" just vm-install
```

Typical rehearsal: stock release installed first (`just vm-push` +
`vm-install` as above), then the dev push/install — the guest now runs
both identities, and each `install` flips the gesture to its own binary.
`airlock-dev install --uninstall` restores whatever the release takeover
replaced (the marker chain is shared and identity-agnostic), and the
install report names every claim it made.

The fence: every launch through the `airlock-dev` launcher rides a
systemd-run user scope capped at `AIRLOCK_DEV_MEM_MAX` (4 GiB) high
watermark `AIRLOCK_DEV_MEM_HIGH` (3 GiB), so a runaway dev build dies at
its own cgroup. Keybind spawns go straight to the image path (outside
the fence) — the same absolute-path property the release has.

### Manual bootstrap (before the guest agent exists)

```bash
# host
python3 -m http.server 8000 --bind 192.168.122.1 --directory target/release
# guest
curl -O http://192.168.122.1:8000/airlock && sha256sum airlock   # vs host: sha256sum target/release/airlock
mkdir -p ~/.local/bin && mv airlock ~/.local/bin/ && chmod +x ~/.local/bin/airlock
```

### Iterating on code changes

`just vm-push` is the whole loop. It builds the release binary, transfers
and sha256-verifies it, stages it in the guest, and stops the guest's
running daemon — a warm daemon keeps serving the old code, so this step is
what makes the next test run the new build. Press Alt+Tab in the VM
afterwards; the stub spawns the fresh binary.

- Quality gates first on the host: `just check` and `just test`.
- No re-install needed: the takeover points at the binary *path*
  (`~/.local/bin/airlock`), not the binary. Re-run `just vm-install` only
  after `just vm-restore pre-airlock` or `just vm-uninstall`.
- Each push resets the daemon's in-memory MRU order — fresh state is what
  you want when testing a change anyway.
- Manual fallback, in a guest terminal: `pkill -x airlock`.

`just vm-status` shows the guest daemon's state (running with pid, or not
running — it auto-spawns on the next Alt+Tab).

## Variables

Every setting is an environment variable. Override any of them per run:

```
VM_USER=alice just vm-push          environment prefix
just vm-user=alice vm-push          assignment, before the recipe
just --set vm-user alice vm-push    same, long form
```

| Variable | Meaning | Default |
|---|---|---|
| `VM_NAME` | libvirt domain | `PopOs24.04` |
| `VM_USER` | desktop user inside the guest | `jpt-virt` |
| `VM_HOME` | guest home directory | looked up in the guest's `/etc/passwd` |
| `VM_BIN` | guest binary path | `$VM_HOME/.local/bin/airlock` |
| `BRIDGE_IP` | host IP on the VM NAT bridge | `192.168.122.1` |
| `PORT` | transfer port | `8000` |

## The rehearsal checklist

Run through in order; note anything odd. `just vm-restore pre-airlock`
rewinds to re-run from scratch.

- [ ] `just vm-install` — output says both keys now run airlock, and how to undo
- [ ] file check: `head -3 ~/.config/cosmic/com.system76.CosmicSettings.Shortcuts/v1/system_actions`
      → two `// airlock-v1` marker lines + body
- [ ] quick-tap Alt+Tab: switches to the MRU window, no overlay lingering
- [ ] hold Alt, tap Tab: overlay appears, cycles current-workspace windows only
- [ ] release Alt: commits the selection, overlay gone
- [ ] windows parked on *other* workspaces never appear in the list (the core feature)
- [ ] Shift+Alt+Tab cycles backwards
- [ ] Escape (or any focus/workspace change) dismisses cleanly
- [ ] mid-gesture kill: `pkill -9 airlock` while the overlay is up → overlay
      dies → the next Alt+Tab auto-spawns a fresh daemon
- [ ] missing-binary escape hatch: `rm ~/.local/bin/airlock`, press Alt+Tab
      (nothing happens — expected), then hand-restore: delete the two
      `// airlock-v1` marker lines and put the stock switcher lines back
      (`cosmic-launcher alt-tab` / `cosmic-launcher shift-alt-tab`), or
      restore the snapshot
- [ ] `just vm-uninstall` (binary back in place first) → stock switcher
      behaves exactly as before, markers gone
- [ ] byte-diff: restore the `pre-airlock` snapshot and compare
      `system_actions` against the post-uninstall copy — identical = pass

## Troubleshooting

`just vm-status` runs every precondition and reports ok/MISSING. The
common MISSING lines:

| `vm-status` says | Fix |
|---|---|
| `MISSING virsh` | `sudo apt install libvirt-clients` (or the full virt-manager stack) |
| `MISSING qemu:///system` | `sudo usermod -aG libvirt "$USER"`, then log out and back in |
| `MISSING domain '…'` | `virsh list --all` to find the name; `VM_NAME=<name> just vm-status` |
| `MISSING VM not running` | start it in virt-manager |
| `MISSING guest IP` | the VM's NIC is not on the `default` NAT network — attach it |
| `MISSING guest agent` | inside the VM: `sudo apt install qemu-guest-agent` |
| `MISSING guest user '…'` | `VM_USER=<name> just vm-push` |
| `MISSING bridge IP …` | `sudo virsh net-start default` (or override `BRIDGE_IP=`) |
| `MISSING release binary` | `just release` (`vm-push` builds it too) |

Runtime failures: a **checksum mismatch** means the transfer was corrupted
— retry. **Port busy** with something that is not this transfer: set
`PORT=<other>`. **Guest has neither curl nor wget**: `sudo apt install
curl` inside the VM. **Snapshot revert failed**: check it exists
(`virsh snapshot-list <VM_NAME>`).

Guest IP is DHCP and changes across reboots (`virsh domifaddr <VM_NAME>`
or `just vm-ip`); the host bridge address is fixed at 192.168.122.1.

## Teardown

Done with the VM forever: delete it in virt-manager and tick "delete
associated storage". Everything VM-related lives under
`/var/lib/libvirt/images/` — nothing on the host outside that plus the
four apt packages from host setup.
