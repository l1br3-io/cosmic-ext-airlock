<!--
Reminder: Airlock takes over Alt+Tab and grabs Wayland input on the host
it runs on. Runtime testing belongs in the COSMIC VM — never your daily
desktop. See docs/vm-development.md and CONTRIBUTING.md.
-->

## Summary

<!-- What changed and why. Link the issue this resolves: Fixes #123 -->

## LLM use

<!-- rust-lang/rust's disclosure policy: LLM-assisted changes are not banned, but are held to a higher standard of review. -->

If an LLM generated any part of this PR, including this description, disclose it here: what it produced and how you reviewed it.

## What "done" means

<!-- The concrete outcomes a reviewer can verify against. If the change
came from a discussed issue, restate the agreed behavior here — reviewers
cannot see any internal planning notes. -->

## Verification

- [ ] `just fmt-check` green
- [ ] `just check` green (clippy, warnings denied; shell scripts parse)
- [ ] `just test` green
- [ ] New behavior covered by tests (inline `#[cfg(test)]`) where headless-testable
- [ ] Runtime behavior (if touched) exercised in the COSMIC VM — not on the host

How did you test this PR?
<!-- Describe how you tested the changes and your setup; paste command output, or VM notes for runtime behavior. -->

## Docs

- [ ] No user-facing behavior change, or the change ships its `docs/` page/section linked from the README Documentation index

## Scope

- [ ] No unrelated refactors, formatting churn, or drive-by fixes mixed in
