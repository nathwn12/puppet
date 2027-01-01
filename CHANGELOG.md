# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

- Added the fifth MCP tool `ocr` backed by native Windows.Media.Ocr: `read` (PrintWindow capture for a locked window or explicit region, no activation, no foreground fallback), explicitly armed per-target `watch` threads with frame-hash skip, bounded in-memory rings, one lazy shared OCR worker, `latest`, cancellable `wait_for`, `stop`, and `list`. Engine language defaults to user profile languages with first-installed fallback; typed `ocr_unavailable`, `ocr_language`, and `ocr_timeout` errors; no disk writes or model downloads. Schemas, claims, conformance scripts, docs, and focused unit/contract tests updated; existing four tools unchanged.
- Build/CI/footprint: added the `ci` Cargo test profile and moved the CI test and advisory jobs plus conformance to `target/ci`, raised local Cargo parallelism to 16 jobs, and set the dist profile to `opt-level = "z"` with symbol stripping (measured dist `puppet.exe` 1,492,992 bytes with OCR on this host).
- OCR review fixes: `wait_for` now wakes promptly with a typed `bad_action` when its watcher is explicitly stopped; `truncated` reflects lines and words capped on the production extraction path; docs and tests align with the `ci` profile and five-tool surface.
- Comment/doc purge: stripped prose comments (workflows, TOML, Rust; safety/mirror warnings and the Cargo panic-unwind note kept), trimmed README/PUBLISHING, thinned this changelog, and made the CI GitHub Release job upsert the rolling `latest` release (latest commit/date body) instead of one release per version tag. npm version tags unchanged.
- Docs: refreshed the locally measured dist binary size to 1,459,200 bytes after the dist profile rebuild (footprint measurement only; no runtime change).

## [9.0.2] - 2026-12-22

### Fixed
- `puppet.exe` CLI arguments are now strict (gauntlet batch1): `--help`/`-h` print usage to stdout and exit 0; unknown arguments and extra arguments alongside `--help`/`--version` print usage to stderr and exit 2.
- Actions after burst-budget expiry are refused instead of running past the budget.
- A target cache miss re-resolves against a fresh enumeration instead of acting on the stale entry.
- `do` results state the discarded `bg_post` count explicitly.

### Changed
- Perf: `list_windows` uses a per-call pid-to-exe cache.
- Internal cleanup: zero-reference symbols deleted and `windows-sys` features trimmed; `client_rect_screen` deduped onto `target` and `token_cancelled` inlined; four redundant dxgi `pick_output` tests deleted.
- CI: fast/clippy/test legs run in parallel under the `build` aggregator, and the npm release runs as a solo job with a CI-owned GitHub Release.

## [9.0.1] - 2026-12-12

### Changed
- Version-bump release: the bump commit closes the range.
- CI fixes: tree formatted and clippy errors cleared so the required `build` gate passes on main again, and the blocking CI job skips live-desktop fixture tests so display-dependent tests no longer flake the required gate.
- Dependabot Actions bumps, a dated 9.0.0 changelog section, and a code-comment purge.

## [9.0.0] - 2026-12-11

### Added
- `elements` accepts optional `role`, `name`, `visible` and `region` filters.
- `screenshot` accepts optional `element` and `expect_fp`: the window capture is cropped to one control.
- `do` accepts optional `compact` (default `false`): each result is projected to its confirmation fields and the default output is unchanged.
- ADR 0002 records the TargetLock-cache evaluation: the cache is not added, because revalidation still runs and `titleContains` is not re-checked by it, and the measured cold row enumeration (2.4555 ms debug, 22 windows) is already covered by the 250 ms row cache for bursts.

### Changed (breaking)
- Puppet Flash stripdown: the tool surface is now exactly four tools (`list_windows`, `elements`, `screenshot`, `do`).

### Fixed
- `elements` paging no longer switches to the Win32 fallback when the UIA walk had entries but the returned page is empty (offset past the end, or filters excluding everything): `backend` stays `"uia"` and `empty_reason` explains the page.
- `tools/call` with an unknown tool name now returns a JSON-RPC `-32602` Invalid params error with no `result`, instead of an in-band tool error.
- Tool-level error results now carry a conforming `structuredContent` (`{"ok":false,"error":...}`) alongside their content blocks and `isError: true`.
- `wait_for` `kind:"element"` without `window` now polls the `do` call's locked target instead of the foreground window; `satisfied_by` also reports the owning `win`.
- `screenshot` element crops refuse with `capture_unavailable` when the target window moves between the capture and the element read, instead of returning a mis-cropped image.
- `elements` `detail:true` reads `text` only from the control whose `fp` the walk recorded: the fingerprint is re-checked before and after the read, and a mismatch omits the text and reports `text_error:"stale_ref"`.
- Modern (2026-07-28) tool error results keep their text content block; only the earlier stripdown dropped it.
- Element `click` now agrees between `dry_run` and live: a geometry refusal is never reported for a delivery path that needs no pixels, and a failed activation reports its real error before any geometry fallback.
- `bad_fmt` and `internal` are contract codes: they are listed in `ERROR_CODES` and the guide, and a test now checks every `error: <code>:` emitted in `src` against that list.
- The Win32 fallback `empty_reason` no longer says a filter matched nothing when `matched>0` and only `offset` is past the filtered tail; one shared reason builder serves both backends.
- `do` `compact:true` keeps every safety field (`blocked_by_uipi`, `effect`, `delivered`, `posted`, `dry_run`, `expand_state`, `satisfied_by`, `waited_ms`, `mode`) and only reduces `element` to `element_ref`/`element_fp` and drops `candidates`.
- The `do` action schema declares the honored `delivery`, `fallback`, `hover` and `verify` fields and rejects unknown keys per action.
- `finalize` applies one uniform longest-edge factor to both dimensions and refuses only a grossly non-uniform result; rounding within ±1 px is accepted.
- `do` checks the 300 s burst budget before every posted character of a long `type` and returns a typed `burst_budget_exceeded` with the posted count instead of success past the budget.
- Win32 element activation compares the enumerated child handle with the snapshotted handle before `BM_CLICK`, so a shifted or reparented path refuses instead of clicking a different control.
- `do` validates unknown keys per action at runtime for every action type, in dry and live runs alike, and refuses with the typed `bad_action` before planning or posting.
- `dry_run` runs the same move/resize coordinate checks and posted-click argument checks as live, and skips only the posting.
- `wait_for` `kind:"element"` on a locked target revalidates the lock about once per second and returns `target_gone` on a recycled or mismatched window.
- A timed-out UIA activation reports `delivered:"unknown"` and `effect:"unverified"` instead of claiming nothing was delivered.
- UIA identity is re-verified after the pattern query, and the enabled/fingerprint pair is checked around the read; the comments no longer claim an atomic check-then-act.
- `do` element results now carry `ref`; `settle_ms` pauses between executed actions; `events` counts posted messages from background delivery and long `type`.
- The coordinate rule spells out the y mapping instead of saying "the same for y".
- `screenshot` is no longer annotated read-only: it can write to `out`, so its hints are now non-read-only, destructive-capable and non-idempotent.
- The undeclared `move`/`resize` action aliases (including `dx`/`dy`) no longer execute: only the `TOOL_DO`-declared verbs run, unknown verbs refuse with `unsupported_verb`, and a schema-vs-runtime test pins the declared, allowed-key and dispatch verb sets together in both directions.
- Cancellation now reaches deadline helper threads: the cancel token is propagated across the spawn, the wait polls it in slices, and a cancelled UIA activation checks the real token before firing any pattern.
- `ERROR_CODES` now lists `cancelled`, `quality_clamped` and `quality_ignored`, and no longer lists the unreachable `bad_display` (the `display` argument is removed; an out-of-range internal display is now `internal`) or `no_clipboard_policy` (clipboard verbs refuse with `unsupported_verb`).
- `elements` no longer reports `truncated:true` for a full-size last page that has nothing after it; long `type` posting revalidates the target lock every 64 units and each `key` repeat revalidates before posting again.

### Changed
- The tool-surface byte budget rises from 9000 to 9500 to fit the declared action fields; per-tool budgets are unchanged.
- The tool output schemas now declare the added payload fields (`elements.filters`/`matched`, `screenshot.element`, `do.compact`); the frozen P2a fixture is updated to match.
- npm README: correct install and verify commands, document the config-file alternative and list all four tools.

## [8.1.0] - 2026-11-30

- Server-side MCP Skills (SEP-2640): `skills/list`, `skills/get`, and `resources/read` for embedded skills; `initialize`/`server/discover` advertise `resources` and the `io.modelcontextprotocol/skills` extension. (+3 more entries)

## [8.0.3] - 2026-11-26

- npm: cosmetic-only polish of the `puppet-mcp` package page and discovery (+2 more entries)

## [8.0.0] - 2026-11-14

- `do` element mutations now require `expect_fp`: `invoke` and `click` with an (+16 more entries)

## [7.0.1] - 2026-11-03

- `diff` accepts its own identical result. Its `outputSchema` now allows

## [7.0.0] - 2026-11-03

- `screenshot` gains `out`: an optional absolute path. (+9 more entries)

## [6.1.4] - 2026-11-02

- Packaging-only: `npm/package.json` restored to the two guards.

## [6.1.3] - 2026-11-02

- The `do` wall-clock budget now bounds the SLEEPS, not only the action loop. (+5 more entries)

## [6.1.2] - 2026-11-01

- Test-only change: the live capture test is gated behind `PUPPET_LIVE_DESKTOP`

## [6.1.1] - 2026-11-01

- `screenshot` with `elements:true` (desktop/region) samples the foreground (+1 more entries)

## [6.1.0] - 2026-11-01

- `do` results carry top-level `ok` (true only when every action succeeded) and (+10 more entries)

## [6.0.1] - 2026-10-28

- Refresh compatible locked dependencies, including crc32fast, equivalent, (+1 more entries)

## [6.0.0] - 2026-10-24

- **`clipboard_set` is deny-by-default.** Overwriting the owner's global (+1 more entries)

## [5.0.0] - 2026-10-23

- **Background text now requires `allow_foreground:true`.** `type` with an (+7 more entries)

## [4.5.5] - 2026-10-23

- Release gate: the pre-publish cleanroom installed the tarball and booted (+1 more entries)

## [4.5.4] - 2026-10-23

- Version-only rebuild of unchanged engine source, cut to exercise the

## [4.5.3] - 2026-10-21

- fix: npm package shipped a manifest with stale engine hashes; packaged manifest now verified against the built assets before publish.

## [4.5.2] - 2026-10-21

- Launcher `--version` prints `puppet-mcp <version>` and exits 0 (+2 more entries)

## [4.5.1] - 2026-10-20

- Docs: one-release policy — use `npx puppet-mcp@latest`; a pinned version is only installable while its GitHub release exists.

## [4.4.1] - 2026-10-18

- Docs-only patch: the README rewritten to the house skeleton with the

## [4.4.0] - 2026-10-18

- `instructions` in the `initialize` result: a usage contract for a (+3 more entries)

## [4.5.0] - 2026-10-20

- `do` parameter `desktop: "hidden"` (opt-in, default null): launches the (+7 more entries)

## [4.3.0] - 2026-10-12

- `do` action `set_value`: writes text via UIA `ValuePattern.SetValue`

## [4.2.1] - 2026-10-12

- Removed the `ref:` invoke selector: a `ref` token pins only window + (+1 more entries)

## [4.2.0] - 2026-10-12

- Standalone `elements` tool: zero-pixel structured UI enumeration for a (+1 more entries)

## [4.1.0] - 2026-10-11

- Native Rust port of the Python incumbent — no Python runtime or venv at (+4 more entries)
