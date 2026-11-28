# Contributing to Airlock

Thanks for considering a contribution. Airlock is a workspace-isolated
Alt+Tab switcher for the COSMIC desktop: a daemon that takes over window
switching, the switcher overlay, and a small CLI. The design rationale
lives in [DESIGN.md](DESIGN.md); user docs in [docs/](docs/).

## Ground rule first: your desktop session is not a test bench

Airlock takes over Alt+Tab, binds Wayland input, and paints overlays.
Running it on your daily host hijacks your real desktop session — and
`just install` is host-forbidden too, because the spawn stub re-executes
the daemon on your next key press. Runtime and manual testing happen only
inside a COSMIC VM, per the
[VM development guide](docs/vm-development.md); snapshot first
(`just vm-snapshot`) when exercising install, uninstall, or crash paths.
Headless commands (`cargo build`, `cargo test`, `just check`,
`just fmt-check`) are safe anywhere Linux.

## Two paths in

**Bug fix** — small and behavioral: check whether an issue already
describes it (open one if not, using the bug template), branch, fix,
verify, open a PR. No ceremony beyond the gates below.

**Feature or behavior change** — open an issue first and agree the
behavior before writing code. Design decisions get recorded in the
maintainer's internal planning artifacts, which are not part of the
repository; from the contributor's side the contract is the issue thread
plus the PR's success-criteria section. A PR that changes behavior nobody
asked for will be asked to split.

## Setup

You need Linux. The build links the system Wayland stack, so:

- C toolchain and `pkg-config`, with the `wayland-client` and `xkbcommon`
  pkg-config modules (`libwayland-dev`, `libxkbcommon-dev` on Debian-family
  distros). `just deps` checks and installs these for you.
- Rust stable via rustup (the `Cargo.toml` `rust-version` pins the floor).
- [`just`](https://github.com/casey/just) — recommended; the gates are
  justfile recipes.

## The gates (must be green before a PR)

CI runs exactly these three on every PR; run them locally first:

- `just fmt-check` — formatting.
- `just check` — clippy with warnings denied, plus the shell scripts parse.
- `just test` — the full suite, the verification gate.

New behavior gets tests inline in `#[cfg(test)] mod tests` for everything
headless-testable. Runtime behavior is verified in the VM by hand, per the
[hardware checklist](docs/hardware-checklist.md) — unit tests can't see a
live compositor.

## Commits and branches

Branch off `main` (`fix/<short-desc>` or `feature/<short-desc>`) and keep
it short-lived. Commits are atomic and one logical thing each, in
conventional style with a scope where it helps: `fix(install): …`,
`docs: …`, `chore: …`. The message explains the why, not just the what.
Formatting never rides along with behavior changes.

## Opening the PR

The PR template asks for a summary, the success criteria (the outcomes a
reviewer can verify), and the verification checklist. Link the issue
(`Fixes #123`) so it closes on merge. CI must be green; review is by the
maintainer. Changes stay scoped — unrelated refactors and drive-by fixes
belong in their own PR.

## User-facing changes ship their docs

A merged feature or behavior change ships its user doc: a page or section
under `docs/`, linked from the README's Documentation index. If the change
has a research record, its row lands in `docs/research/README.md`; records
themselves are never edited after the fact.

## AI policy

LLMs are welcome for coding, but the bar for merging doesn't move: a
human in the loop who genuinely understands the work. If you can't
explain what a diff does and why it's right, it isn't yours to submit.
Contributions from autonomous agents are not accepted, and PRs that
appear to violate this may be closed without notice. Working
agent-first locally is fine — [AGENTS.md](AGENTS.md) documents this
repo's own tooling — as long as you, the human, own what you submit.

The same goes for prose as for code: please don't have an LLM write
your PR description or comment replies in full. We'd rather hear from
you directly — and we already have our own models.

Two allowances, both about disclosure:

- If an LLM translated or heavily edited your message (say you're not
  a native English speaker), put the machine translation in a quote
  block and include your original wording beneath it.
- If a snippet from an LLM chat is genuinely useful context, quote
  just the relevant part, label it as AI-generated, and add your own
  take on why it matters and what you take from it.

Adapted from [Zed's AI policy](https://github.com/zed-industries/zed/blob/main/CONTRIBUTING.md#ai-policy),
itself adapted from [ripgrep's](https://github.com/BurntSushi/ripgrep/blob/master/AI_POLICY.md).

## License

Airlock is GPL-3.0-only; contributions land under the same license.
