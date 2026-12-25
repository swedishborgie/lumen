# Contributing to Lumen

Thanks for your interest in contributing! This guide covers everything you need
to make a change that CI will accept and reviewers can evaluate quickly. For
building, running, and testing Lumen locally see
[`docs/for-developers.md`](./docs/for-developers.md); for architecture see
[`dev-docs/`](./dev-docs/README.md).

---

## Before you start

- **Open an issue first** for anything non-trivial (new features, refactors,
  protocol changes). Small fixes can go straight to a PR.
- Read [`AGENTS.md`](./AGENTS.md) — it's the short form of the rules below and
  also what AI coding agents are instructed to follow, so it stays current.
- Check existing issues/PRs so you're not duplicating work.

## Ground rules that CI enforces

These are not style suggestions — CI fails without them:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets   # must be warning-free
cargo test                              # unit + wiring tests
npm ci && npm run lint                 # browser-client ESLint (needs Node 22+)
node --test 'tests/*.test.mjs'          # browser-client tests (needs Node 22+)
```

### Panic hygiene (the big one)

- **`.unwrap()` is banned in the six library crates** (`lumen-compositor`,
  `lumen-audio`, `lumen-encode`, `lumen-webrtc`, `lumen-web`, plus
  `lumen-turn`/`lumen-gamepad`) — enforced with `clippy::unwrap_used = deny`.
  The `lumen` binary crate and `lumen-e2e-fixture` are exempt (fatal-by-design
  startup / test infrastructure).
- **`.expect()` is allowed everywhere but must carry a message** stating the
  invariant, so it stays visible in review (`expect_used = warn`).
- Legitimate panic sites — mutex poison, infallible static parses like
  `"127.0.0.1".parse()`, Smithay client data inserted at connect time — use
  `expect` with an explanatory comment or a narrow `#[allow(clippy::unwrap_used)]`.
- Test code (`#[cfg(test)]` modules, `tests/`) is exempt via module-level
  `#[allow]` — a failed assertion should panic.

### Error handling

- Library crates: `thiserror` typed errors returned as `Result<T, CrateError>`.
- Main binary: `anyhow` for context-enriched results.
- No blocking calls on the Tokio runtime — `spawn_blocking` for anything
  CPU-bound or doing blocking I/O.

## Architecture rules you must not break

- **Crates are intentionally decoupled.** No crate depends on another crate in
  this workspace; only the main binary (`src/main.rs`) wires them together via
  channels and `Arc`s threaded through each crate's `Config` struct. Don't add
  inter-crate dependencies or global state.
- **The compositor runs on a dedicated `std::thread`** with a blocking calloop
  loop. Never await inside it; bridge async→compositor with `calloop::channel`,
  never `tokio::sync` channels.
- **There are two rendering paths** (GPU/VA-API zero-copy and CPU/Pixman/x264).
  Any change to frame handling must be verified for both — see
  [rendering paths](./dev-docs/architecture.md#rendering-paths).
- `main.rs` stays thin orchestration — no business logic.

## Where does my change belong?

| Concern | Crate / path |
| --- | --- |
| Wayland protocols, input injection, frame capture | `crates/lumen-compositor` |
| PipeWire capture, Opus encoding | `crates/lumen-audio` |
| H.264 encoding (VA-API, x264, NVENC) | `crates/lumen-encode` |
| WebRTC sessions, SDP/ICE, RTP | `crates/lumen-webrtc` |
| HTTP/WebSocket signaling, static files | `crates/lumen-web` |
| TURN relay | `crates/lumen-turn` |
| Virtual gamepad devices | `crates/lumen-gamepad` |
| Orchestration / wiring only | `src/` (main binary) |
| Browser client | `web/` + `tests/*.test.mjs` |

If you need a new channel, define it in `main.rs` and thread it through the
relevant `Config` structs. If you add a `tokio::broadcast` consumer, call
`receiver()` **before** the compositor thread starts or you'll miss early frames.

## Browser client

Vanilla JavaScript, no build step — `web/` is served directly. `LumenClient`
(`lumen-client.mjs`) owns WebRTC logic; `LumenUI` (`lumen-ui.mjs`) owns DOM.
Data-channel messages are JSON (schema in
[lumen-webrtc docs](./dev-docs/components/lumen-webrtc.md#data-channel-messages)).
Keyboard input uses Linux evdev scancodes via `KEY_MAP`; extend that table for
new keys and keep it consistent with the compositor's +8 → XKB conversion.

The repo-root `package.json` exists only for dev tooling (ESLint, happy-dom,
c8); nothing in `web/` imports from it at runtime, and the served client has no
dependencies. Run `npm ci && npm run lint` before pushing browser-client
changes — CI lints `web/` and `tests/` with the flat config in
`eslint.config.mjs`. DOM-touching modules are unit-tested against a headless
DOM (happy-dom) via `tests/fixtures/dom.mjs`; see CONTRIBUTING.md.

## Testing expectations

- **Unit tests** live next to the code (`#[cfg(test)]` modules). Pure logic
  should be unit-testable without a daemon, GPU, or Wayland session — if your
  change makes that harder, that's a signal to extract testable seams.
- **Wiring tests** (`tests/wiring.rs`) cover the orchestration channel graph
  in-process. Add cases when you touch `src/tasks.rs` or channel wiring.
- **E2E tests** (`crates/lumen-e2e`, `#[ignore]`d by default) run against a
  real daemon in a container or directly. They're optional to run locally but
  CI runs them on Rust changes — see [the testing guide](./docs/for-developers.md#tests)
  for setup. Behavior changes to media/input/clipboard paths need an e2e case.
- **Coverage** is tracked on `main` via Codecov with a regression gate
  (~37% region coverage, merged unit + daemon-e2e profiles). The browser
  client's Node test suite reports separately under the `js` flag. New untested
  code will show up in either; PRs that add significant logic without tests may
  be asked to add some.
- **DOM-dependent browser-client code** is tested against a real headless DOM
  via happy-dom: use the `withDom(t)` helper from `tests/fixtures/dom.mjs`,
  which installs a fresh `Window` as the process globals for one test and
  restores them afterwards. Prefer extracting pure state machines (see
  `web/ui/touch-state.mjs`) where possible, but focus/event/listener behaviour
  belongs in happy-dom tests rather than hand-rolled stubs.

## Commit and PR conventions

- Commit subjects use conventional-commit prefixes seen in the history:
  `feat:`, `fix:`, `test:`, `refactor:`, `ci:`, `docs:`, `deps:`, `style:`,
  `chore:`. Keep the subject under ~72 chars; explain *why* in the body.
- One logical change per PR. Branch from `main`; branch names like
  `fix/<topic>` or `test/<topic>` are the norm.
- Fill in the **PR template** checklist — it mirrors what CI and reviewers look
  at. Mark items honestly; "not applicable" is fine, silence is not.
- Dependabot PRs (grouped weekly) are reviewed separately; don't mix dep bumps
  with code changes.

## Getting help

Open a draft PR early if you're unsure about approach — reviewers would rather
steer a draft than reject a finished PR that went the wrong way.