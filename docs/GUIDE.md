# Puppet Flash guide

Depth for the five tools: how a call is provisioned and locked, every option, every
argument and return shape, the `do` burst, and what the desktop refuses to give up.

For install, see [the README](../README.md).

## How it works

### Provisioning model

`puppet-mcp` on npm is a dependency-free Node launcher plus a pinned manifest
(`npm/engine-manifest.json`) and the runtime zip bundled under `bin/`: npm is the
release, and a normal first run needs no download and no release page. On the
first serve run (no args) the launcher:

1. Refuses any platform except Windows x86_64 (override for diagnostics only:
   `PUPPET_MCP_ALLOW_NON_WINDOWS=1`).
2. Resolves the engine cache directory,
   `%LOCALAPPDATA%\puppet\engine\<serverVersion>-<bundleSha8>\`.
3. Provisions `runtime.archive` in this order: an explicit local-bundle override
   (diagnostics only), then the zip bundled in the tarball (the normal path),
   then — only for older published versions whose tarball carried no bundle —
   the manifest-pinned URL on the tagged GitHub Release. Every source is
   verified by size and sha256 **before** extraction, and the extracted
   `puppet.exe` is verified against the manifest hash.
4. Spawns the server with stdio passthrough. All launcher chatter goes to stderr; stdout
   belongs to the MCP channel.

Later runs reuse the cache and re-verify it every time. A version mismatch between the
launcher, the manifest and the cached engine leaf fails closed **before** any
provisioning or spawn — a stale cache path (for example via an override) is refused, never
run. A mismatched hash writes nothing.

`@latest` is the supported install; a pin is a reproducibility aid, not a long-term
address. A fresh install from a bundled tarball works fully offline; only an older
tarball without a bundled zip downloads, from its manifest-pinned URL.

### The target lock

Every acting tool (`screenshot`, `do`, `elements`) accepts one `target`
selector and resolves **exactly one** window for the call:

```json
{ "hwnd": 123456 }
{ "pid": 4242 }
{ "exe": "notepad.exe" }
{ "appId": "Microsoft.Windows.Notepad" }
{ "titleContains": "Untitled" }
{ "className": "Notepad" }
```

All present fields must match (AND). `exe` is case-insensitive with or without `.exe`,
`appId` is read from the window's AppUserModelID property store, `titleContains` is a
case-insensitive substring, `className` is a case-insensitive equality. A plain selector
string (`hwnd:1234`, `exe:notepad.exe`, `title:...`, `class:...`) works as sugar.

The window is resolved once, then **revalidated before every action**: `IsWindow`, owner
pid, process creation time (`GetProcessTimes`), image name, window class, AppUserModelID.
The creation time is what separates a reused PID from the real process — a recycled pid
that passes every other check is still `target_gone`. An ambiguous or vanished target is a
typed error (`ambiguous_target` with the candidate list, or `target_gone`) and the call
does nothing. There is **no fallback to the foreground window, ever**.

### Why it never steals focus, moves the pointer, or writes the clipboard

Background-only policy, absolute: the server may be driving a machine whose
owner is playing a fullscreen game, so puppet works purely in the background
or says it cannot. There is **no escalation path**: `SendInput` is never
called, `SetCursorPos` / `SetForegroundWindow` / `BringWindowToTop` /
`mouse_event` have zero call sites anywhere (pinned by a source scan in
`tests/no_steal.rs`), and the schemas carry no escalation flags at all.

| Verb | Result |
| --- | --- |
| `invoke` on an element, `click` with coords on a locked target | posted (`PostMessage`) or UIA pattern |
| plain `type`, `key` on a locked target | posted `WM_CHAR` / `WM_KEYDOWN` / `WM_SYSKEYDOWN` (verified by default, see below) |
| `move_window` / `resize_window` on a locked target | `SetWindowPos` with `SWP_NOACTIVATE`, never activating or raising |
| any removed verb (`drag`, `scroll`, `hotkey`, `focus_window`, clipboard, `wait`) | refused with `unsupported_verb`, never acted on |
| click with coords and no locked target | refused with `no_cursor_policy` |
| `type` with an element, `set_value` | refused with `background_unavailable` naming the control (their UIA provider may take the foreground) |

Without a locked target, keyboard verbs refuse with `target_required` — the
foreground is never an option. Every refusal happens **before anything is
sent**, under `dry_run` too. `move_window`/`resize_window` use
`SWP_NOACTIVATE` and never activate or raise.

The guarantee is structural, not a promise: there is no injection API to
reach, and `tests/no_steal.rs` proves the symbols appear nowhere. Every
acting or capturing call also records `GetForegroundWindow` and `GetCursorPos`
before and after and returns `foregroundUnchanged` / `cursorUnchanged` —
that is telemetry, not the guarantee.

### Coordinates

Under a target, `x`/`y` are **client-area physical pixels** (`GetClientRect` space, origin
at the client top-left); the server is per-monitor DPI aware, so client pixels are device
pixels on every monitor. `move_window` and `resize_window` are the exception: they pass
screen pixels straight to `SetWindowPos`. Window and element rects stay in screen pixels. Posted
message coordinates are signed 16-bit, so anything outside `-32768..32767` is refused with
`bad_coordinates` before a message is posted — never silently truncated to a wrong point.

### Caps

| Limit | Value |
| --- | --- |
| Screenshot long edge | 800 px by default, hard cap 1280 px |
| `elements` entries per page | 200 |
| Element `text` (detail) | 4000 chars, `text_truncated` flag |
| Tool calls in flight | 8 (`-32603 Server busy` past that) |
| `elements` walk depth | 1..32, default 8 |
| Armed `ocr` watchers | 16 at most; each needs an explicit `watch` |
| Per-watcher OCR ring | 1..64 records (default 8); text caps at 65,536 chars |

Concurrency: 4 workers; only the mutating tool (`do`) serializes on a shared
input lock, so a `screenshot` can run while a `do` action waits. Long sleeps never block
`ping`, `initialize`, `tools/list` or a cancellation. Past 8 calls in flight the next one
gets `-32603 Server busy` immediately — it is refused, not queued.

## Configuration

### Launcher flags (`puppet-mcp`)

| Flag | Default | Effect |
| --- | --- | --- |
| *(no args)* | — | Provision the pinned server on the first run, then serve MCP over stdio. |
| `--doctor` | off | Print the launcher version, pinned manifest, resolved engine path, parsed engine version and whether they match; perform no fetch; exit 0. |
| `--print-manifest` | off | Alias for `--doctor`. |
| `--version` | off | Print `puppet-mcp <launcherVersion>`, exit 0. |
| `--help`, `-h` | off | Print usage, including the cache path template and every override name. |

### Server flags (`puppet.exe`)

| Flag | Default | Effect |
| --- | --- | --- |
| *(no args)* | — | Serve MCP over stdio. This is what an MCP client uses. |
| `--help`, `-h` | off | Print usage to stdout and exit 0 before any Win32 call or the stdio pump. |
| `--version`, `-V` | off | Print `puppet <version> (<git sha>)` and exit 0 before any Win32 call or the stdio pump. |
| *(anything else)* | — | Print usage to stderr and exit 2. Unknown arguments and extra arguments alongside `--help`/`--version` are refused, never served over stdio. |

### Environment variables

| Variable | Default | Effect |
| --- | --- | --- |
| `PUPPET_ENGINE_CACHE` | `%LOCALAPPDATA%\puppet\engine\<serverVersion>-<bundleSha8>` | Absolute directory for the engine cache. A value that already names an engine leaf (`<semver>-<sha8>`) is used as-is, so a stale pin is refused by the version gate instead of being provisioned past. |
| `PUPPET_ENGINE_BUNDLE` | unset | Names a local zip to verify and extract ahead of the zip bundled in the tarball (the normal path, which precedes any download). Pre-publish diagnostics only — size and sha256 are still checked. |
| `PUPPET_MCP_ALLOW_NON_WINDOWS` | unset | `1` bypasses the Windows-only **launcher** gate for diagnostics. The server still runs on Windows x64 only. |
| `LOCALAPPDATA` | set by Windows | Cache root. Unset means the cache directory cannot resolve and the launcher fails with a fixable message. |
| `PUPPET_LIVE_DESKTOP` | unset | `1` enables the live-gated integration tests (`timeout_bound`, and the live halves of the element tests). Development only; the suite skips them cleanly without it. |
| `PUPPET_UIA_TIMEOUT_MS` | `5000` | Deadline for one bounded UIA operation (`elements` walk, `invoke`/`set_value` activation). Clamped to `50..120000`. Exceeding it returns `uia_timeout`. |
| `PUPPET_CAPTURE_TIMEOUT_MS` | `10000` | Deadline for one `PrintWindow` capture. Clamped to `50..120000`. Exceeding it returns `capture_timeout`. |
| `PUPPET_OCR_TIMEOUT_MS` | `15000` | Deadline for one native OCR recognition or engine probe. Clamped to `50..120000`. Exceeding it returns `ocr_timeout`. |

Test-only knobs, never needed to use the server: `PUPPET_TEST_BURST_BUDGET_MS` can
only shorten the `do` budget (clamped to 500 ms..300 s, `src/burst.rs`), and
`PUPPET_TEST_STALL_UIA_MS` / `PUPPET_TEST_STALL_CAPTURE_MS` simulate a stalled
provider once per process (`src/deadline.rs`). `PUPPET_GIT_SHA` / `PUPPET_GIT_DIRTY`
in `--version` output are injected by `build.rs` at compile time, not read at run time.

A cold release build that misses the cache takes ~34 s locally; incremental rebuilds are faster. Treat it as a local measurement, not a guarantee.

Tool-level defaults live with each tool below.

## Every tool

All five are declared in `src/schemas.rs` with a real `outputSchema`; the tool descriptions
are the contract.

### `screenshot`

Capture for a vision model. Never activates, raises, restores or moves the pointer.
It is still annotated non-read-only and destructive-capable: with `out` it writes a file.

| Argument | Default | Meaning |
| --- | --- | --- |
| `target` | `null` | Selector object or string; wins over `window`. |
| `window` | `null` | Selector for a side-effect-free window capture. |
| `region` | `null` | `[left,top,right,bottom]` in virtual-desktop px, applied after the window crop. |
| `max_px` | `800` | Long-edge clamp, aspect-preserving, never upscales; hard cap 1280. Omitted means 800; an explicit `null` means the 1280 cap. |
| `fmt` | `"jpeg"` | `jpeg` by default (`jpg` is an alias), or explicit `png`. Explicit `png` is opt-in and costs about 31% more than the jpeg default. |
| `quality` | `80` | JPEG quality 1..100; PNG ignores it (a `quality` sent with `png` warns `quality_ignored`). |
| `grid` | `false` | Overlay a light 128 px lattice. |
| `allow_crop_fallback` | `false` | Permit a foreground-only desktop crop to `dwm_rect` when `PrintWindow` refuses. |
| `out` | `null` | Absolute path only (a relative path refuses with `bad_out`): also write the exact returned bytes to disk (parent dirs created) and add `out:{path,bytes,fmt}` to the payload. An existing file is refused with `bad_out` and left byte-identical unless `overwrite` is set. |
| `overwrite` | `false` | Permit `out` to replace an existing file. Without it the write refuses before truncating anything. |
| `element` | `null` | Element path (or `ref` from `elements`): crop the window capture to that control. Cannot be combined with `region`. |
| `expect_fp` | `null` | Fingerprint the caller verified: a mismatch refuses with `stale_ref` and no image. |

**Returns** `[image, coordinate_map_json]`.
The map carries `source{x,y,w,h,kind}`, `scale`, `monitors{count,origin,virtual,rects}`,
`cursor`, `window`, `capture`, `formula`, `foregroundUnchanged`, `cursorUnchanged`,
`element` when an element crop was requested, and `warnings` only when the server altered
a request (`quality_clamped`, `quality_ignored`).
`capture.blank_check{max_channel,verdict,threshold}` is the blank-frame measurement:
full-frame only (`max channel < 8`), never partial or stale. Map
image pixels back with:

```text
screen_x = source.x + round((img_x + 0.5) * source.w / image.w)   // same for y
```

`monitors.rects` is per monitor in `[l,t,r,b]` shape.
For window captures `source.x/y` equal the `dwm_rect` origin and `source.kind` is
`"window"`. If the window moves while it is being captured, the map reports the
POST-capture origin and `capture.moved_during_capture:true` (a pure translation is
recaptured once and the second result is returned) — a stale origin is never presented
as current. Element listings come from the `elements` tool; a screenshot can crop to one
element but never lists them. With `element`, the capture is the locked window and
the returned image is the control rectangle clamped to the capture. `element`
accepts the `path` field, the full `ref` (`<hwnd>.<path>`) or `path:<path>`.
The map gains `element{path,fp,expect_fp,fp_matched,backend,role,name,auto_id,invokable,rect}`
and `source.kind` is `"element"`. A missing control or a fingerprint mismatch is
refused with `stale_ref`; a control with no area or no overlap of the capture is
refused with `offscreen_element`. Both refusals carry no image. If the target window
moves between the capture and the element read, the call refuses with
`capture_unavailable` instead of returning a mis-cropped image. Two limits remain:
a control that moves *inside* the window between the element read and the crop can
still be mis-cropped (the window-frame checks cannot see an internal layout shift),
and `expect_fp` here is advisory identity only — it hashes role, name, auto_id and
invokable, never the rect, and omitting it still returns the crop with
`fp_matched: null`.

Errors are `["error: <code>: <detail>"]` with
`bad_region|bad_window|empty_crop|capture_failed|ambiguous_target|bad_target|target_gone|window_minimized|capture_unavailable|bad_out|bad_fmt|stale_ref|offscreen_element|cancelled`.

```json
{ "target": { "titleContains": "Untitled - Notepad" }, "max_px": 1280 }
```

### `list_windows`

Read-only. No positional arguments; nothing is touched.

| Argument | Default | Meaning |
| --- | --- | --- |

**Returns** `{ windows: [{ hwnd, pid, exe, title, rect, dwm_rect, client_rect, dpi }] }`. `rect` is `GetWindowRect` (compatibility, includes the invisible border); `dwm_rect` is `DWMWA_EXTENDED_FRAME_BOUNDS` (the mapping truth, else `rect`); `client_rect` is in screen space.

### `do`

Burst tool — one MCP round-trip runs an ordered batch. Full action list and ordering in
[the `do` burst](#the-do-burst).

| Argument | Default | Meaning |
| --- | --- | --- |
| `actions` | required | Array of action objects, run in order. At most 256 actions. |
| `target` | `null` | Selector locking one window for the whole call. |
| `dry_run` | `false` | Validate and report; inject nothing. |
| `settle_ms` | `0` | Sleep between actions. |
| `compact` | `false` | Project each result to its confirmation fields; the default output is unchanged. |
| `focus_guard` | `false` | When `true`, the payload adds `focus_restored`; if focus moved during the burst it is `false` with a typed `focus_guard_error` (the server never restores focus itself). |

**Returns** `{ results: [{ index, type, ok, ms, mode?, delivered?, effect?, posted?, changed?, bbox?, code?, error? }], total_ms, sendinput_calls,
sendinput_ms, events, focus_before, focus_after, foregroundUnchanged, cursorUnchanged,
target_locked?, target_pid?, target_exe? }`. `sendinput_calls` and `sendinput_ms` are always 0
(`SendInput` is never called); `events` counts posted messages from background delivery and `type` posts; `key` posts do not add to `events` and report their count only in the per-action `posted` field.

`compact:true` keeps every result field except `element` (reduced to
`element_ref`/`element_fp`) and `candidates`, and adds `compact:true`.

A burst is bounded: at most **256 actions** and **300 s** of total wall-clock time.
The budget is checked before every posted unit, including each `WM_CHAR` of a long
`type`. `PostMessageW` is a blocking syscall: a call already blocked on a full target
queue cannot be preempted, so the budget bounds work between calls, not one stuck call.
Exceeding either is a typed `burst_budget_exceeded` result naming the limit and the
actual value, in the same per-result shape as a failed action; over the action cap
nothing runs, and once the time budget expires the remaining actions do not run. A
`wait_for` that would outlive the remaining budget is refused/clamped and
reported the same way — the global input lock is never held past the budget.

```json
{
  "target": { "titleContains": "Untitled - Notepad" },
  "actions": [{ "type": "type", "text": "hello" }],
  "dry_run": true
}
```

### `elements`

Read-only structured UI tree: zero pixels, no input, no focus change.

| Argument | Default | Meaning |
| --- | --- | --- |
| `target` | `null` | Selector; wins over `title`/`hwnd`. |
| `title` | `null` | Selector string; the same target lock as `target` (`{titleContains}`), revalidated before the action. |
| `hwnd` | `null` | Window handle. |
| `detail` | `false` | Keep raw `win`/`hwnd` per entry and add TextPattern `text`. |
| `max_depth` | `8` | UIA walk depth 1..32. |
| `offset` | `0` | Skip that many leading controls for paging. |
| `role` | `null` | Keep entries whose `role` contains this text (case-insensitive). |
| `name` | `null` | Keep entries whose `name` contains this text (case-insensitive). |
| `visible` | `null` | `true` keeps entries with `offscreen:false`; `false` keeps `offscreen:true` entries. |
| `region` | `null` | `[left,top,right,bottom]` in screen px: keep entries whose rect intersects it. |

One of `title`, `hwnd` or `target` is required.

The walk is bounded: a provider that stops answering returns `uia_timeout` inside 5 s
(`PUPPET_UIA_TIMEOUT_MS`) instead of holding the worker. `elements` itself still answers —
the Win32 fallback fills the page, `backend` says `"win32"` and `uia_error` carries the
typed reason.

**Returns** `{ backend, truncated, rect_space, elements, uia_available, uia_error,
fallback, empty, empty_reason, depth_capped, depth_limit, next_offset,
filters?, matched?, foregroundUnchanged, cursorUnchanged }`. Each entry is
`{ ref, role, name, auto_id, rect, offscreen, invokable, path, fp }` (`detail:true` keeps
`win` (and `hwnd` on the Win32 fallback) and adds `text` where readable).

- `offscreen:true` marks an entry whose `rect` has no area (`[0,0,0,0]`, or a zero/negative
  width or height): a control scrolled out of view, virtualized, or collapsed. The rect is
  kept for shape stability but must not be read as geometry — there is no pixel to aim at.
  A `click` on such an element is not refused for geometry alone: a UIA pattern and the
  Win32 posted click both need no pixel. It is refused only when its delivery path cannot
  act. On the Win32 backend `dry_run` and live run the same preflight (path, control
  handle, live fingerprint, invokable) and refuse with `background_unavailable`. A
  refused click never posts, and `dry_run` never posts. For the UIA pattern route
  `dry_run` reports the route without invoking the provider, so a provider-level pattern
  failure remains a live-only outcome.
- `text` (with `detail:true`) is read from the same control whose `fp` the walk recorded:
  the read re-checks the fingerprint before and after and omits the text (reporting
  `text_error:"stale_ref"`) instead of returning another control's text.
- `ref` is `"<hwnd>.<path>"`, a per-enumeration correlator — **not** a durable handle.
  `invoke`/`set_value` re-enumerate and match `name:`/`auto_id:`/`path:`.
- `fp` is a stable identity fingerprint (FNV-1a over role/name/auto_id/invokable, 16 hex
  chars). Pass it as `expect_fp` to refuse a stale ref instead of acting on the wrong
  control.
- `next_offset` carries the next page when the 200-entry cap is hit and controls remain,
  else `null`. Both backends page identically.
- Filters apply to the cached full walk before paging, so `offset` counts filtered
  entries and `next_offset` continues the filtered sequence. The cache key stays the
  window and depth, never the filters: changing a filter never serves a stale page.
  `filters` echoes the applied filters and `matched` is the filtered total. A page can
  be empty because a filter excluded everything; `empty_reason` says so and `backend`
  stays the backend that produced the walk.
- `backend` names what served the call: `"uia"` (native UIAutomation COM walk) or
  `"win32"` (`EnumChildWindows` fallback). An empty list is reported, never implied:
  `empty:true` with `empty_reason`, plus `uia_available` and `fallback`.

```json
{ "target": { "exe": "notepad.exe" }, "detail": false }
```

### `ocr`

Native Windows OCR (`Windows.Media.Ocr`) for one locked window or an explicit desktop
region. The engine is lazy: the server starts no OCR worker until the first `read`,
`watch`, or language probe, and `list`/`latest`/`stop` never start it.

| Argument | Default | Meaning |
| --- | --- | --- |
| `action` | `"read"` | `read`, `watch`, `latest`, `wait_for`, `stop`, or `list`. Unknown actions refuse with `bad_action`. |
| `target` | `null` | Selector object or string, same target lock as the other tools. |
| `window` | `null` | Selector string; `target` wins over `window`. |
| `region` | `null` | `[left,top,right,bottom]` in screen px. For a window, it crops the locked `PrintWindow` capture; without a target it grabs that explicit desktop region with GDI. |
| `language` | `null` | Optional BCP-47 language tag. Must match an installed recognizer. Omitted/null uses the user profile languages and falls back to the first installed recognizer. |
| `id` | `null` | Watcher id returned by `watch`; required by `latest`, `wait_for`, and `stop`. |
| `interval_ms` | `1000` | Watcher capture interval, 100..60000. |
| `ring_size` | `8` | Per-watcher result ring capacity, 1..64. |
| `timeout_ms` | `5000` | `wait_for` deadline, 0..300000. |
| `since_seq` | `null` | `wait_for` baseline; omitted waits for the next result after the current watcher sequence. Explicit `0` returns the first available result or waits for it. |

Actions:

- `read` captures one locked window with `PrintWindow` (never `allow_crop_fallback`, never
  activation) or an explicit desktop region, hashes the pixels, runs OCR on the single
  shared worker, and returns `{ ok, action, backend, engine, source, frame_hash, text,
  lines, text_angle, truncated, width, height, captured_ms, foregroundUnchanged,
  cursorUnchanged }`. `lines[]` carries `{ text, words: [{ text, rect: [x,y,w,h] }] }`;
  `rect` is in the OCR input image space. The image is downscaled uniformly only when it
  exceeds the engine's `max_image_dimension`.
- `watch` requires `target`/`window` (per-target only), probes the language/engine first so
  absence is a typed error at arm time, and returns a watcher summary with `id`. Its
  detached thread revalidates the lock and captures at `interval_ms`, hashes each frame,
  and **skips OCR when the hash matches the last recognized frame** (`skipped_frames`
  reports the skips; `frames_seen`, `ocr_runs`, `seq`, `ring_len` are in the summary).
  A capture or OCR failure stops the watcher with `status:"error"` and the typed `error`.
- `latest` returns `{ watcher, available, result }` where `result` is the newest ring
  record or `null`.
- `wait_for` blocks until a ring record with `seq > since_seq` (default: current `seq`)
  arrives, then returns `{ watcher, result, available:true, waited_ms }`. It is cancellable,
  wakes promptly with a typed `bad_action` if the watcher is explicitly stopped before a
  new result, returns an errored watcher's error, and times out with `ocr_timeout`.
- `stop` disarms and removes the watcher, returning `{ stopped:true, watcher }`.
- `list` returns `{ watchers, count }` sorted by watcher creation order.

**Returns** the shapes above (plus `ok:true` and `action` on every success). Limits:
at most 16 watchers, ring 1..64, one OCR worker, no default watcher, no whole-desktop loop,
no disk cache or writes, and no model downloads. The native OCR engine is the Windows OS
component; text and word geometry stay in memory and are not logged to disk.

Errors are typed: `ocr_unavailable` (native API/engine or any installed language is
absent, or recognition infrastructure fails), `ocr_language` (an explicit language is
malformed, too long, or not installed; the message lists available tags), `ocr_timeout`
(recognition, engine probe, or `wait_for` deadline), plus existing `bad_action`,
`target_required`, `bad_region`, `empty_crop`, and capture/target errors. Unknown
arguments are validation errors; a typo in `action` is `bad_action`. Default language
fallback: user profile languages first, then the first installed recognizer; absence is
reported, never downloaded.

```json
{ "target": { "titleContains": "Untitled - Notepad" } }
```

## The `do` burst

### Actions

| Type | Arguments | Delivery |
| --- | --- | --- |
| `click` | `x`,`y` or `element`+`index`+`expect_fp`, `button` (left/right/middle), `count`, `hover` | UIA pattern first on an element, else one posted down+up; needs a locked target or `no_cursor_policy` |
| `move_window` | `x`,`y` | `SetWindowPos` with `SWP_NOACTIVATE` on the locked target |
| `resize_window` | `width`,`height` | `SetWindowPos` with `SWP_NOMOVE` and `SWP_NOACTIVATE` on the locked target |
| `type` | `text` | `WM_CHAR` posted to the locked target's writable text control (`delivered:"posted"`, `effect:"unverified"`) |
| `key` | `name`, `hold_ms` (default 80), `repeat` (1..100), `gap_ms`, `verify` (default `true`) | `WM_KEYDOWN`/`WM_SYSKEYDOWN` posted to the locked target with a correct lParam (repeat 1, scan code, extended bit, key-up bits); verified by default with a before/after pixel diff |
| `wait_for` | `kind` (`window_appear`/`window_disappear`/`element`), `selector`, `timeout_ms`, `poll_ms`, `window`, `element`, `expect_fp`, `state` | polls; cancellable |
| `invoke` | `element` (`name:`/`auto_id:`/`path:`), `index`, `expect_fp`, `state` (`expand`/`collapse`), `fallback` (`none`; `click` is refused with `no_cursor_policy`) | UIA Invoke/SelectionItem/Toggle, or Win32 `BM_CLICK` |
| `set_value` | `element`, `text`, `expect_fp` | always refused with `background_unavailable` naming the element |
| `delivery` | on every action: `auto`, `posted` or `sendinput` | `sendinput` is refused with `no_foreground_policy` |

The action schema declares every field the server honors and rejects unknown keys, so a
typo is a validation error, not a silently ignored argument.
| any removed verb | its old arguments | refused with `unsupported_verb` |

Notes that keep the actions honest:

- `click` on an element reports `delivered:"uia"` (pattern, preferred) or
  `delivered:"posted"` plus `effect:"verified"|"pattern-returned"|"unchanged"|"unverified"`.
  A posted click whose readable control state did not change fails with
  `background_unavailable` instead of claiming success. A raw `x`/`y` click always reports
  `delivered:"posted"`, `effect:"unverified"`. An element with no on-screen rectangle is
  refused **before** any input with `offscreen_element`: its "centre" would be the target's
  client origin, so nothing is posted and the message names the fix (scroll it into view,
  or use `invoke`).
- `invoke` never falls back to a pixel click. Passing `"fallback":"click"` does not
  enable one: when the pattern call fails, that flag is refused with
  `no_cursor_policy` (`delivered:"none"`, `effect:"unchanged"`) and the pointer is
  never moved. An
  ambiguous selector returns `ok:false` with a `candidates` list unless `index` is explicit
  (even `0`). Every result names its path in `via`
  (`uia-invoke|uia-select|uia-toggle|win32-click|pixel-click|none`) plus `backend` and
  `resolution` (`found|not-found|ambiguous|list-failed|stale|uipi_blocked`).
- `invoke` and element `click` resolve against the **first elements page only**
  (offset 0, the 200-entry cap): a control past that page reports `not-found`
  even though `elements` can page to it with `offset`. Action resolution does
  not page.
- `invoke` `state:"expand"|"collapse"` drives **only** UIA ExpandCollapse (a typed error
  without it — never Invoke, so a SplitButton cannot open a menu instead of collapsing) and
  reports `expand_state` (`Collapsed|Expanded|PartiallyExpanded|LeafNode`).
- `set_value` and `type`-on-an-element are refused with
  `background_unavailable` naming the control, before any provider call. The
  UIA provider behind them may take the foreground, and no flag buys that.
- `type` posts `WM_CHAR` per UTF-16 unit to the locked target's writable
  text control (a read-only control is skipped: typing there would be a
  silent no-op). Delivery is reported (`delivered:"posted"`,
  `effect:"unverified"`), never implied.
- Posted `key` is verified by default: the target is captured
  before and after (native pixels, lossless) and diffed per channel at
  threshold 0. `effect:"changed"` carries the exact `changed` count and the
  union `bbox:[x,y,w,h]`; `effect:"unchanged"` carries `changed:0` and
  `bbox:null` — a result, not an error. Pass `verify:false` for
  `effect:"unverified"`. An 80 ms hold sits between down and up by default.
  A target that cannot be captured (e.g. a message-only window) makes
  `verify:true` fail honestly with `delivered:"none"`.
- `key` holds Shift when the layout (`VkKeyScanW` high byte) requires it, and
  sends `WM_SYSKEYDOWN`/`WM_SYSKEYUP` when Alt is held, with a correct
  lParam (repeat 1, `MapVirtualKeyW` scan code, extended bit, context code,
  previous-state + transition bits on key-up).
- `wait_for` `kind:"element"` polls the element model: `window` optional (default
  foreground), `element` a required `name:`/`auto_id:`/`path:` selector, `state` `appear`
  (default)/`disappear`/`enabled`/`disabled` (UIA IsEnabled, or the Win32 enabled flag).
  A control need not be invokable to be waited on. If the window disappears mid-wait,
  `disappear` is satisfied and the other states keep polling to timeout; a malformed
  selector, an ambiguous match or an unresolvable window is a per-action error.
- Removed verbs (`drag`, `scroll`, `hotkey`, `down`, `up`, `focus_window`,
  `wait`, clipboard verbs) are refused with `unsupported_verb` before
  anything is sent — a refused call touches nothing.

### Ordering guarantees

1. **Array order is execution order.** Actions run sequentially; nothing is reordered or
   deduplicated.
2. **Posted, never coalesced through input.** Keyboard and pointer verbs post
   one message group per action (`posted` counts them); there is no input
   queue and no `SendInput` call (`sendinput_calls` is always 0).
3. **No barriers to flush.** `wait_for`
   poll or refuse on their own; nothing queues input behind them.
4. **Continue-always.** A per-action failure never aborts the burst: that action reports
   `ok:false` and the remaining actions still run. `ok:false` at the action level means a
   malformed action or a typed refusal — not a reason to skip the rest.
   The call-level verdict is separate: the payload carries top-level `ok` (true only when
   **every** action succeeded) and `failed` (how many did not). The MCP envelope reports
   `isError:true` only when **no** action succeeded — a burst where the target vanished
   before the first action is a real failure, a burst with one bad action among good ones
   is not.
5. **A timeout is not an error.** `wait_for` that times out returns `ok:true` with
   `satisfied:false` (the flag, never an error), so the batch continues. `ok:false` is
   reserved for a malformed action or an unresolvable selector.
6. **Revalidation.** The target lock is revalidated before every action, not once per call,
   and again every 64 posted units inside a long `type` and at each `key` repeat.
7. **`dry_run` is inert.** It validates and reports exactly what the live
   call would do — including the policy refusals, the move/resize coordinate checks,
   and the posted-click argument checks — but posts nothing.
   `invoke` still resolves the element and reports
   `found`/`not-found`/`ambiguous` plus the path it would use.
8. **Elevation is refused, not switched.** Input aimed at a higher-integrity target is
   refused before injecting with `uipi_blocked`, naming the elevated exe/pid/hwnd and
   setting `blocked_by_uipi:true` on the action — under `dry_run` too. The mode is never
   silently changed and success is never pretended.

## Troubleshooting and limitations

### Typed errors and what to do

| Code | Meaning | Fix |
| --- | --- | --- |
| `ambiguous_target` | Selector matched more than one window. | Use the returned candidate list; add `className`/`appId`/`hwnd`. |
| `target_gone` | The locked window vanished, or the pid was recycled (creation time differs). | Re-list with `list_windows` and re-select. |
| `bad_target` | Malformed selector. | Check the grammar in [the target lock](#the-target-lock). |
| `bad_fmt` | `screenshot` `fmt` is not png or jpeg. | Pass `"png"` or `"jpeg"`, or omit it for jpeg. |
| `bad_action` | A `do` action carries a key its type does not accept (a typo). | Use the keys the action schema declares for that type; the error names both sets. |
| `internal` | The server could not render a tool payload. | Report the exact call; this is a server bug, not a caller error. |
| `target_required` | The verb needs a lock. | Pass `target`. |
| `no_foreground_policy` | The verb would take the foreground (`delivery:"sendinput"`). | Nothing buys the foreground: use a locked target with a posted verb. |
| `no_cursor_policy` | The verb would move the system pointer (cursor-less click). | Pass a locked target for an exact posted message. |
| `unsupported_verb` | The verb is not in the lite set (`drag`, `scroll`, `hotkey`, `focus_window`, clipboard, `wait`, `wait_for` `pixel`/`stable`). | Use a lite verb: `invoke`, `click`, `type`, `key`, `set_value`, `move_window`, `resize_window`, `wait_for`. |
| `background_unavailable` | No background path exists for this action (e.g. `type`/ `set_value` on an element, whose provider may focus), or a posted click proved no effect. | Re-target, or use a posted verb. |
| `bad_coordinates` | Posted coordinates outside the signed 16-bit range. | Stay within `-32768..32767`. |
| `window_minimized` | Target is minimized. | Restore it yourself first; it is never restored implicitly. |
| `capture_unavailable` | `PrintWindow` refused or returned a blank/black frame. | Try `allow_crop_fallback:true` on the foreground window, or capture a region. |
| `stale_ref` | `expect_fp` did not match the re-walked control. | Take a fresh `elements` snapshot and retry. |
| `uipi_blocked` | Target runs at higher integrity. | Run the server at the same or higher integrity level. |
| `burst_budget_exceeded` | A `do` burst exceeded 256 actions or the 300 s total budget. | Split the batch; the result names the limit and the actual value. |
| `uia_timeout` | A UIA call (element walk, `invoke`, `set_value`) did not return within 5 s: the target's UI thread is not responding. | Retry once the app is responsive, or capture the desktop instead. `elements` still answers from the Win32 fallback and reports the reason in `uia_error`; an abandoned activation's effect is unverified. |
| `capture_timeout` | A `PrintWindow` capture did not return within 10 s: the target's UI thread is not responding. | Retry, or capture the desktop instead. |
| `cancelled` | The call was cancelled while a UIA or capture helper was still running. | The helper returns promptly with delivered unknown and effect unverified; re-issue the call if still needed. |
| `bad_out` | `screenshot` `out` is relative, or names an existing file without `overwrite:true`. | Pass an absolute path; set `overwrite:true` only when replacing that file is intended. |
| `ocr_unavailable` | Native Windows OCR or any installed recognizer language is absent, or recognition infrastructure fails. | Install a Windows OCR language pack; never expects a model download. |
| `ocr_language` | Requested `ocr` language is malformed or not installed. | Use one of the available tags in the error, or omit `language` for profile languages with first-installed fallback. |
| `ocr_timeout` | OCR recognition, engine probe, or `wait_for` exceeded its deadline. | Retry, inspect `latest`/`list`, or raise `PUPPET_OCR_TIMEOUT_MS` (recognition) or `timeout_ms` (`wait_for`). |

`-32603 Server busy` means more than 8 tool calls were in flight; the ninth is refused, not
queued.

### What UIA cannot reach

- **Elevated windows.** UIPI blocks both messages and UIA across integrity levels. Input is
  refused before injection (`uipi_blocked`).
- **UAC and other secure-desktop prompts.** Consent UI lives on the secure desktop; nothing
  here can reach it.
- **Minimized windows.** `screenshot` returns `window_minimized` rather than restoring.
- **Custom-drawn and framework-hosted surfaces.** UIA exposes what a provider chooses to
  expose: a control that paints its own surface without patterns may yield nothing, in
  which case the walk returns empty (`empty_reason`) or the `win32` fallback lists only
  HWND-based children. Anonymous layout nodes (no name, no `auto_id`, not invokable) are
  dropped.
- **Offscreen and virtualized items.** The walk is raw-view: offscreen items appear only as
  their provider exposes them, and controls deeper than `max_depth` are hidden with
  `depth_capped:true`.
- **Composited pixels.** Capture is `PrintWindow(PW_RENDERFULLCONTENT)` — a pixel copy of
  the window, not a composited screen; some windows paint flat or refuse. Windows.Graphics.
  Capture (WGC) is **deferred**: it needs a WinRT frame pool plus D3D11 in this stack and is
  untestable on a single-monitor box here, so `PrintWindow` covers the verifiable cases.
- **Posted keyboard is the route.** `WM_CHAR`/`WM_KEYDOWN`/`WM_SYSKEYDOWN`
  go straight to the locked target (never the foreground): plain `type` to
  its writable text control, `key` with a correct lParam and an 80 ms
  default hold, verified by default with a before/after pixel diff. `delivery:"sendinput"`
  is refused outright.

### Posted input is best-effort

Background mode is **not** equivalent to real input. `PostMessage` input is not honoured by
every app, and a per-action posted count reports messages queued, not effects produced —
verification (a before/after pixel diff on keys, `text_readback` or a verified control
state) is the proof they landed. When no background path exists, the
answer is a typed error, never a silent foreground switch.

### Known shape quirks

- `elements` `text` never participates in `fp`, so reading text cannot invalidate a ref.
- `wait_for` `kind:"element"` without `window` uses the call's locked target when one
  exists, else the foreground window; no foreground window is `satisfied:false` with a
  reason, not an error. A locked target is revalidated about once a second while the
  wait polls; a recycled or mismatched target returns `target_gone`.

## Further reading

- [Publishing](PUBLISHING.md) — owner-only release lane.
- [CHANGELOG](../CHANGELOG.md) — what changed, per version.
