<!--
Thanks for contributing! Keep this PR focused on one logical change.
Fill in every section; write "n/a" where something doesn't apply rather than
deleting it, so reviewers can see it was considered.
-->

## What & why

<!-- What does this change do, and what problem does it solve? Link issues. -->

Closes #

## Change type

- [ ] Bug fix
- [ ] New feature
- [ ] Refactor (no behavior change)
- [ ] Tests / coverage
- [ ] Docs
- [ ] CI / build / dependencies

## Checklist

### Required by CI (run these locally first)

- [ ] `cargo fmt --all --check` passes
- [ ] `cargo clippy --workspace --all-targets` is warning-free
      (no `.unwrap()` in library crates; every `.expect()` has an invariant message)
- [ ] `cargo test` passes (unit + wiring tests)
- [ ] `node --test 'tests/*.test.mjs'` passes if `web/` or signaling changed

### Architecture rules respected

- [ ] No new inter-crate dependencies; crates stay decoupled (only the binary wires them)
- [ ] Nothing awaits inside the compositor thread (calloop bridge used instead)
- [ ] Frame-handling changes verified for **both** rendering paths (GPU/VA-API and CPU/Pixman/x264), or n/a
- [ ] `main.rs` remains thin orchestration (no business logic), or n/a

### Tests

- [ ] Unit tests added/updated for new logic
- [ ] E2E test added/updated if media, input, clipboard, or signaling behavior changed — or explicitly noted why not:
- [ ] New channels broadcast receivers are created before the compositor thread starts (or n/a)

## How to test this PR

<!-- Exact steps: commands, config, what to look for. For e2e-related changes,
     note which suite covers it and how to run it (see docs/for-developers.md#tests). -->

## Screenshots / recordings (if UI-visible)

<!-- Optional, but appreciated for web-client or output changes. -->