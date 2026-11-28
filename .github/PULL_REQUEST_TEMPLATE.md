<!--
Reminder: Airlock takes over Alt+Tab and grabs Wayland input on the host
it runs on. Runtime testing belongs in the COSMIC VM — never your daily
desktop. See docs/vm-development.md and CONTRIBUTING.md.
-->

## Summary

<!-- What changed and why. Link the issue this resolves: Fixes #123 -->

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

## Docs

- [ ] No user-facing behavior change, or the change ships its `docs/` page/section linked from the README Documentation index

## Scope

- [ ] No unrelated refactors, formatting churn, or drive-by fixes mixed in
