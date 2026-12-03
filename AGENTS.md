# Nimbus — Agent & Engineering Handbook

Single source of truth for AI agents and engineers in the **Nimbus** repository.
Read it before touching code, diagnostics, packaging, Git or GitHub.

**Precedence.** `Cargo.toml`, `Cargo.lock`, `mise.toml`, command output and the
code describe reality; this file describes intent. When they disagree, fix
whichever is wrong in the same change. Rules no tool checks are enforced in
review — nothing here is decorative.

Sections: 0 Code · 1 Agents · 2 Rust · 3 Architecture · 4 Toolchain ·
5 Protocol & media · 6 Verification · 7 Secrets · 8 Git · 9 Issues · 10 PRs.

---

## 0. Code Is the Source of Truth

Names, types, structure and observable behaviour are the specification.
Committed artefacts are code, configuration and the two allowed documents.

- **FORBIDDEN**: `*.md` / `*.mdx` or a `docs/` tree. The only allowed documents
  are `AGENTS.md` and `README.md`; `README.md` is user-facing and never a
  substitute for reading the code.
- **FORBIDDEN**: tests in every form — no `tests/` or `__tests__/` tree, no
  `#[cfg(test)]` module, `#[test]`, `#[ignore]`, test helper, fixture, test
  project, suite, harness or runner. There is no test task in `mise.toml`. Verify
  by running the changed surface from a throwaway script under gitignored
  `tmp/`, then delete it. Test-shaped code is never committed.
- **FORBIDDEN**: any comment — line, block, doc, module doc, banner
  (`// ----`, `# ---`, `// ====`), explanatory note, `// SAFETY:` or
  `// TODO` in any language. If a fact matters, encode it in names, types,
  structure or `README.md`. Delete comments you find while editing.
- **ALLOWED** comments are only toolchain directives that change tool
  behaviour: `#[allow(...)]` / `#[expect(...)]` attributes, `rustfmt::skip`,
  `@ts-expect-error` / `@ts-ignore` / `@ts-nocheck`, `eslint-disable*` /
  `biome-ignore` / `oxlint-disable`, `# noqa` / `# type: ignore`, PEP 723
  `# /// script`, shellcheck directives, Dockerfile `# syntax=` / `# escape=`,
  shebangs, C# `#region` / `#endregion` / `#pragma`. Delete a directive that no
  longer suppresses anything.
- **FORBIDDEN**: dead code, stubs, placeholder fallbacks, commented-out code,
  `TODO` / `FIXME` markers, or a public API kept only for a hypothetical
  consumer. Remove code whose last use is gone.
- **FORBIDDEN**: adding a second convention for a job the repository already
  solves (a second error type, channel pattern, render path, config loader or
  protocol encoder).
- **REQUIRED**: descriptive names, small single-purpose functions, precise
  domain types.
- **REQUIRED**: keep `README.md` truthful when a user-visible setting,
  environment variable, command, platform requirement or known limitation
  changes. Do not create additional documentation to explain code.
- **REQUIRED**: when this file conflicts with a toolchain mandate, toolchain
  wins and this file is corrected in the same change.

## 1. How Agents Work Here

`mise` is the only entry point for toolchains and local tasks:

```sh
mise trust
mise install
mise tasks
```

- **REQUIRED**: target exit code 0 with **zero errors and no new warnings** from
  `mise run lint` and the build of the changed surface.
- **FORBIDDEN**: staging, committing, pushing, tagging or opening a PR without
  explicit user instruction in the current conversation.
- **FORBIDDEN**: creating issues, sub-issues or tracking tickets unless the user
  explicitly asked for that specific issue.
- **FORBIDDEN**: emailing, messaging or contacting any external party. Show
  recipients, subject and body; wait for confirmation.
- Search with `rg`, excluding `target/`, `.git/` and generated build output.
- Keep a change scoped to one logical task. Report unrelated findings; do not
  fix them in the same change unless the user asks.
- Read the crate you touch. Do not guess protocol bytes, SDP fields, platform
  APIs or `str0m`/`wgpu`/`egui` behaviour; inspect the code or fixtures in
  `tmp/`.
- No tool should rewrite files except the formatter and the documented release
  scripts. Never hand-edit generated artefacts under `target/`.

## 2. Rust Standards

Workspace crates use Rust 2024. `cargo fmt` owns layout; `clippy` owns
mechanical review. Do not hand-format around either.

### Types and errors

- **REQUIRED**: typed errors at library boundaries (`xcloud::Error`,
  `nimbus_media::MediaError`); `anyhow` only at application boundaries where
  context matters.
- **FORBIDDEN**: `unwrap()` / `expect()` on network input, server JSON, decoded
  frame data, user settings, environment variables or filesystem paths.
  Startup-only failures for a thread/runtime/client that cannot be constructed
  may use `expect` with a true invariant.
- **FORBIDDEN**: `as` casts for untrusted lengths, indices or protocol fields;
  use `TryFrom`/`try_into` and return an error.
- **FORBIDDEN**: sentinel strings or bare `serde_json::Value` where a named
  struct/enum belongs. `Value` is allowed only at a genuinely dynamic boundary
  and must be narrowed immediately.
- **REQUIRED**: preserve the distinction between transient failures (429, 5xx,
  network), re-authentication (`ReauthRequired`) and permanent rejection. Do
  not cache a transient failure as a permanent capability.
- **FORBIDDEN**: swallowing errors that affect the user or stream state with
  `let _ = ...`; log with context or propagate.

### Concurrency

- **FORBIDDEN**: blocking I/O on the UI, network or decode threads; use
  channels, `tokio` and `spawn_blocking`.
- **FORBIDDEN**: decoding media on the `xcloud-net` thread, or running HTTP on
  the UI thread.
- **FORBIDDEN**: panicking inside worker threads. Return an error or send an
  explicit `StreamEvent::Disconnected`.
- **REQUIRED**: new queues are bounded, or the change explains why the producer
  cannot outrun the consumer. Media backpressure is a correctness property.
- **REQUIRED**: async work has a cancellation path; results that outlive their
  owner carry a generation/session id and are ignored when stale.

### Unsafe

- **REQUIRED**: `unsafe` only at an FFI/GPU boundary (`crates/media`,
  `crates/nimbus/src/render`). The structure must make the invariant evident;
  no comment may be used to justify it.
- **REQUIRED**: `unsafe impl Send/Sync` is self-evidently justified by the
  handle's ownership and thread confinement. Do not add another raw-handle
  assertion like `SendDisplayHandle` without proof and a recorded risk.
- **FORBIDDEN**: new `unsafe` in `xcloud` or the UI/state machine without
  explicit user approval.

### Dependencies and performance

- **REQUIRED**: workspace dependencies live in the root `Cargo.toml`; one crate
  per job (HTTP, runtime, JSON, image, GUI). A second library in an occupied
  category is a defect unless it replaces the incumbent in the same change.
- **REQUIRED**: a new dependency states what the platform/std/existing crate
  cannot do, and is removed on its last use.
- **FORBIDDEN**: adding a C or system-library dependency to the macOS build.
  macOS uses VideoToolbox, CoreAudio, IOKit and pure-Rust Opus; Linux uses the
  static FFmpeg built by `mise run ffmpeg`.
- **FORBIDDEN**: per-frame allocations, copies or lock contention in the video
  path without a measured reason. Reuse buffers (`BufferPool`), the mailbox and
  zero-copy paths that already exist.
- Performance claims require a release build, named hardware and numbers from a
  throwaway harness or the stats overlay; never state a latency win from code
  reading alone.

## 3. Architecture and Boundaries

| Crate | Owns | Must not depend on |
|---|---|---|
| `crates/xcloud` | Microsoft auth, GSSV REST, catalog, ICE/STUN/Teredo, `str0m` session, data-channel protocols, mock server | `egui`, `wgpu`, `winit`, `nimbus-media` |
| `crates/media` | H.264 decode (VideoToolbox/VA-API/OpenH264/software), Opus decode, frame layouts | UI, app state, xCloud API |
| `crates/nimbus` | winit shell, egui UI, wgpu renderer, gilrs, cpal, orchestration | protocol definitions that belong in `xcloud` |

Threads: **main** (winit; keyboard/controller to the stream), **gamepads**
(blocks on gilrs), **ui** (egui + wgpu + app state), **xcloud-net** (`str0m`,
sockets, data channels, `mio` waker), **video-decode**, **audio**, and two
`tokio` workers for HTTP.

Non-negotiable invariants:

- The network thread owns `str0m`, UDP sockets and data-channel state, and never
  blocks on anything but `mio::Poll`. Input reaches it through
  `StreamHandle` + `mio::Waker`, not a 60 Hz polling loop.
- Encoded media crosses threads as channels; decode never happens on the
  network thread. The renderer is handed the newest decoded picture, not a
  FIFO of stale frames.
- Do not add a jitter buffer to hide latency or reordering. Loss is repaired
  with NACK/RTX and PLI; the 700 ms keyframe wait is the recovery policy.
- `Resolution` is a server capability selector (`android` / `windows` /
  `tizen`), not a local display preference. Do not change the high-bitrate
  profile's device name without a server-side reason.
- Only Apple Silicon macOS, x86_64 Linux/Steam Deck, and x86_64 Windows are
  supported. The compile-time gate in `crates/media/src/lib.rs` is
  intentional; adding another platform is a product decision requiring explicit
  approval. Windows prefers Media Foundation hardware decode with the bundled OpenH264 CPU fallback.
- Account state is centralised in `Account`. Token caches, refreshes and the
  atomic `0600` token file are not bypassed by ad-hoc HTTP calls.
- The UI is controller-first: every screen is reachable with D-pad/stick, A and
  B, with a visible focus state and large targets. Keyboard and mouse remain
  fallbacks, not the primary design.

## 4. Toolchain and Platform Support

- **FORBIDDEN**: Homebrew Rust, `rustup` outside `mise`, global tool installs or
  a second package manager. `mise.toml` pins the toolchain.
- **REQUIRED**: keep `[profile.dev.package."*"] opt-level = 2`; dependencies
  stay optimized in dev because decode and network latency are observable.
- **REQUIRED**: Linux builds use static FFmpeg via `FFMPEG_DIR`
  (`mise run ffmpeg`). macOS never links FFmpeg. Windows builds OpenH264 from
  source and needs the MSVC toolchain plus `nasm`.
- `mise.toml` tasks are the public command surface. Add or rename a task only
  when the README and this file are updated with it. There is no `test` or
  `bench` task because there is no test suite.
- Packaging scripts (`packaging/macos`, `packaging/linux`) own `.app`, DMG,
  Deck tarball and checksum creation. Do not hand-edit their output or commit
  `target/`.
- Release tasks (`mise run release:macos`, `mise run release:deck`) own
  versions, tags and published notes. Do not move a release tag or bump the
  version by hand unless asked.

## 5. Protocol and Media Changes

The xCloud protocol is reverse-engineered and validated against a local mock
server. It has not been run against Microsoft's live servers; do not describe
it as production-proven.

- **REQUIRED**: every wire-format change updates the module-level packet layout
  in code structure and the encoder/decoder together. There is no test to catch
  a byte mismatch; exercise the changed path against the mock server or a
  throwaway `tmp/` harness.
- **REQUIRED**: keep fallbacks. H.264 High→Main→Baseline, input v7/v8+, VA-API
  hardware→software and VideoToolbox zero-copy→CPU must all remain valid paths.
- **REQUIRED**: update `crates/xcloud/examples/mock_server.rs` when a client
  change needs a server side to prove it end to end.
- **FORBIDDEN**: committing captured tokens, real account data, real console
  IDs, or a real SDP capture. Mock data is the default.
- **FORBIDDEN**: changing client IDs, the `tizen` device profile, auth scopes or
  token storage permissions without explicit approval and live verification.
- Media changes preserve low delay: one access unit in, one picture out, no
  reorder buffering, buffer reuse, and the renderer's zero-copy path on macOS.

## 6. Verification

There is no test suite. A change is proved by running the changed surface.

| Change | Run |
|---|---|
| any Rust | `mise run lint`, then build the touched crate |
| `xcloud` protocol/auth/API | `cargo build -p xcloud`, `RUST_LOG=xcloud=debug` against `mise run mock` |
| `media` decoder | `cargo build -p nimbus-media`; measure with a throwaway `tmp/` harness |
| Windows | `packaging/windows/build.ps1` on Windows (MSVC + nasm), or the Windows CI workflow |
| app, UI, renderer, input | `cargo build -p nimbus`, then `mise run mock` and drive the actual screen |
| packaging / Deck | `mise run bundle:macos`, `mise run deck:build` or `mise run release:deck` |
| before push | `mise run lint` and the builds for every touched crate |

- **REQUIRED**: exercise the changed surface. For UI and streaming, use
  `mise run mock`, `NIMBUS_AUTOSTREAM=home` and `NIMBUS_SCREENSHOT=<png>` and
  inspect the result. Do not report a UI change as verified from compilation.
- **REQUIRED**: temporary harnesses live under gitignored `tmp/` and are deleted
  before the change ends. Never commit them.
- **REQUIRED**: report exactly what was run and what was not. Platform limits
  are facts: VideoToolbox cannot be verified on Linux; Deck behaviour cannot be
  verified on macOS.
- **FORBIDDEN**: spending local time on unrelated crates when the touched
  crate's build answers the question; run the broader check once, after the
  last edit.
- **FORBIDDEN**: suppressing a lint warning without a proved false positive.
  `#[allow(...)]` is narrow, carries a reason in the change description, and is
  called out in review.
- **REQUIRED**: zero tolerance for stale reads, cancelled work and lifecycle
  bugs that type-check but fail at runtime. The compiler does not review state
  machines, cancellation, reconnects or token refresh.

## 7. Secrets and Private Data

Nimbus holds a Microsoft refresh token and account/console identifiers. Treat
them as credentials, not as harmless local state.

- **FORBIDDEN**: committing `account.json`, tokens, gamertags, XUIDs, console
  IDs, full auth HTTP bodies, or screenshots containing them.
- **FORBIDDEN**: logging or pasting an `Authorization` header, refresh token,
  access token, transfer token or raw `/v2/login/user` response. Redact before
  sharing a log.
- **REQUIRED**: run manual checks and screenshots against `NIMBUS_MOCK` and a
  temporary `NIMBUS_HOME`; delete the directory afterwards.
- **REQUIRED**: preserve the token file's `0600` permissions and temp-file
  rename. Never loosen them for convenience.
- **FORBIDDEN**: adding telemetry, analytics, crash reporting or a network
  callback that sends account data without explicit approval.
- `NIMBUS_*` debug variables are documented in `README.md`. When adding one,
  document it there and make automation silent (`NIMBUS_MUTE` behaviour).

## 8. Git

`origin/main` is the default branch. Work on a focused branch unless the change
is trivial.

- Branch names: `feat/`, `fix/`, `chore/`, `refactor/`, `docs/`, `perf/`
  (`feat/deck-hdr`, `fix/keyframe-stall`).
- **REQUIRED**: conventional, imperative commit prefixes where practical
  (`feat:`, `fix:`, `perf:`, `build:`, `docs:`, `chore:`). Existing history is
  not a reason to invent a new vague prefix.
- **FORBIDDEN**: force-pushing a shared branch, rewriting published history,
  committing `target/` or generated media, or including unrelated changes in a
  commit.
- **REQUIRED**: before pushing, run the §6 gate for the changed surface and
  include what was run in the handoff.
- **FORBIDDEN**: staging, committing or pushing without explicit user
  instruction. This applies to agents and scripts alike.
- A branch is rebased or merged only when the user asks; do not rewrite a
  contributor's branch.

## 9. Issues

- **FORBIDDEN**: opening an issue or tracking ticket unless the user explicitly
  asked in the current conversation. An agent that spots extra work reports it
  in its reply.
- When asked to file one: search open issues first, then use a short,
  specific, imperative title. Include context, reproduction steps, expected vs
  actual, platform (Apple Silicon macOS / Steam Deck), commit or build, and
  redacted logs.
- Label by area when the repository has labels: `crate` (`xcloud`, `media`,
  `nimbus`), `platform`, `protocol`, `performance`, `packaging`, `ci`,
  `security`, `tech-debt`. Do not invent a label that the repository does not
  have.
- One concrete problem per issue; checklist items belong in the same issue.
  Never use an issue as a vague complaint.

## 10. Pull Requests

- **FORBIDDEN**: opening a PR without explicit user instruction, or opening one
  without a linked issue unless the user asked for a trivial docs/typo PR.
- **REQUIRED**: a PR states the user-visible change, the protocol/platform
  impact, the exact verification commands and their result, and anything that
  could not be tested.
- **REQUIRED**: a draft PR when the branch is complex or more commits are
  coming; mark it ready only when §6 passes and the description is final.
- **REQUIRED**: review risky changes in a fresh context. Review the diff, not
  the author's summary; report defects with file/line evidence. A round that
  finds correctness, cancellation, protocol or packaging problems blocks the
  merge.
- **FORBIDDEN**: merging with a failing build, dead code, unexplained
  suppressions, or a platform claim not covered by a real run.
- Merging is the user's decision unless they asked you to merge. Use the
  repository's requested merge strategy; do not change branch protection or
  release settings.
