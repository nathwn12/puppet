<p align="center">
  <img src="https://raw.githubusercontent.com/nathwn12/puppet/main/assets/icon.svg" width="120" height="120" alt="puppet icon" />
</p>

<h1 align="center">Puppet Flash</h1>

<p align="center"><strong>Drive Windows apps background-first with five MCP tools that leave your pointer and focus alone.</strong></p>

<p align="center">
  <a href="https://www.npmjs.com/package/puppet-mcp"><img src="https://img.shields.io/npm/v/puppet-mcp" alt="npm version" /></a>
  <a href="https://github.com/nathwn12/puppet/actions/workflows/ci.yml"><img src="https://github.com/nathwn12/puppet/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
  <img src="https://img.shields.io/badge/language-Rust-dea584?logo=rust&logoColor=white" alt="Rust" />
  <img src="https://img.shields.io/badge/platform-windows--64bit-2b3137?logo=windows&logoColor=white" alt="Platform" />
  <img src="https://img.shields.io/badge/tools-5-brightgreen" alt="5 tools" />
  <img src="https://img.shields.io/badge/license-MIT-green" alt="MIT" />
</p>

**Windows 10/11 x64 only.**

The server name stays `puppet` and the binary stays `puppet.exe`. Only the display title is Puppet Flash.

**[Quick Start](#quick-start) · [Tools](#tools) · [Install](#install) · [Use it](#use-it) · [Compatibility](#compatibility) · [Configure it](#configure-it) · [Requirements](#requirements) · [License](#license)**

## Quick Start

```sh
opencode mcp add puppet -- npx -y puppet-mcp
npx -y puppet-mcp --doctor   # launcher reports the pin without fetching the engine and exits 0
```

| Problem | Puppet Flash |
| --- | --- |
| Driving a desktop app steals focus and moves your pointer | **Background-first** — UIA patterns, then posted messages; the pointer never moves and the owner window never activates |
| Coordinate clicks break when the UI shifts | **Guarded element actions** — every element carries a fingerprint (`expect_fp`); a stale ref refuses with a typed error instead of clicking the wrong thing |
| Screenshots that show your cursor and steal the foreground | **Evidence without activation** — `PrintWindow` capture, pointer never in the pixels, even for occluded windows |

Five tools: `list_windows`, `elements`, `screenshot`, `do`, and `ocr` — see [Tools](#tools) below.

## Tools

Five tools, each with an input and output schema:

- `list_windows` - visible top-level windows with hwnd, pid, exe, title, rects, and dpi. Read-only.
- `elements` - structured UI elements for one locked window, each with a ref and fingerprint (`fp`) for guarded actions. Optional `role`, `name`, `visible` and `region` filters page the filtered sequence over the unfiltered walk cache. Zero pixels, no focus change.
- `screenshot` - one window or a screen region as jpeg (quality 80, max 800 px by default, hard cap 1280 px; jpeg is the parity default, explicit png is opt-in at about 31% more) with a compact coordinate map. Optional `element`+`expect_fp` crops to one control and refuses a stale or offscreen one with a typed error. No activation; the pointer is never in the pixels.
- `do` - an ordered batch of lite actions against one locked target: `invoke`, `click`, `type`, `key`, `set_value`, `move_window`, `resize_window`, `wait_for`. Element actions require `expect_fp`; a stale fingerprint refuses with `stale_ref`. `set_value` is in the schema but always refuses with `background_unavailable` naming the element. Its UIA provider may take the foreground. `type` on an element refuses the same way. Optional `compact:true` returns a short confirmation per action and leaves the default output unchanged.
- `ocr` - native Windows OCR with actions `read`, `watch`, `latest`, `wait_for`, `stop`, and `list`. `read` captures one locked window through `PrintWindow` (or an explicit desktop region) without activating it, then returns text, lines, words, and frame hash. A watcher exists only after an explicit `watch` against one target: each watcher polls that window, skips identical frame hashes, and feeds OCR through one shared worker into a bounded in-memory ring; `latest`, `wait_for`, `stop`, and `list` query or disarm it. Language defaults to the user profile languages and falls back to the first installed recognizer; an explicit uninstalled language refuses with `ocr_language`, missing OCR support with `ocr_unavailable`, and recognition or wait deadlines with `ocr_timeout`. No foreground fallback, no disk writes, no model downloads, and no whole-desktop loop.

Nothing falls back to the foreground window. The pointer never moves, the owner window never activates, and the clipboard is never touched.

## Install

OpenCode adds a local stdio server in one command:

```sh
opencode mcp add puppet -- npx -y puppet-mcp
```

Everything after `--` is the server command. Add `--global` to write the global config instead of the project config; add `--env key=value` (repeatable) for variables such as `PUPPET_UIA_TIMEOUT_MS`. OpenCode reloads config on save, so no restart is needed.

To write the same entry yourself, edit the config file - Windows `%USERPROFILE%\.config\opencode\opencode.jsonc`, macOS/Linux `~/.config/opencode/opencode.jsonc`:

```jsonc
{
  "$schema": "https://opencode.ai/config.json",
  "mcp": {
    "servers": {
      "puppet": {
        "type": "local",
        "command": ["npx", "-y", "puppet-mcp"]
      }
    }
  }
}
```

Config values accept `{env:USERPROFILE}` / `{env:HOME}` expansion; that is config syntax, not shell expansion.

Verify the install:

```sh
opencode mcp list                  # lists the configured servers
npx -y puppet-mcp --doctor         # launcher reports the pin without fetching the engine and exits 0
```

The client spawns npx, which runs the bundled binary and speaks newline-delimited JSON-RPC 2.0 on stdio. stdout carries protocol frames only; diagnostics go to stderr. A global package install is refused on purpose; the server belongs in the client's process tree. The first real call provisions the pinned binary from the runtime zip bundled in the npm package, sha256-verified. Each version tag also refreshes the rolling `latest` GitHub Release.

## Use it

Ask the agent to list the visible windows, read the elements, capture the window, then act on the locked target:

> **Illustrative MCP sequence.** Call `list_windows` and choose the intended window by title and process. Pass its `hwnd` to `screenshot` and `elements`. Find the intended Install button and confirm it is invokable. If the match is missing or ambiguous, stop. Otherwise, call `do` on the same target with an `invoke` action. Use that button's `ref` as `element` and its `fp` as `expect_fp`.

Acting tools lock one target and revalidate it before every action. Input aimed at an elevated window is refused with `uipi_blocked`, a vanished target with `target_gone`, and a stale element with `stale_ref`. Every argument and typed error is in the [guide](https://github.com/nathwn12/puppet/blob/main/docs/GUIDE.md).

## Compatibility

Any MCP client that speaks stdio can host the server, on Windows. The launcher needs Node 22.14 or newer; the server is a native Windows x64 binary.

- Dual-era MCP: legacy `initialize` (2025-11-25 and 2025-06-18) keeps working. Modern clients use per-request `_meta` version 2026-07-28 with `server/discover`; an unknown modern version returns `-32022` with the supported and requested versions.
- Capabilities advertise tools only. There are no prompts, resources, logging, roots, sampling, or elicitation capabilities; those methods return `-32601`.
- The `do` batch uses UIA patterns first, then posted window messages, so it works with controls that expose automation patterns and windows that accept only messages.
- UIA reads fall back to Win32 child enumeration when automation is unavailable.

## Configure it

No flag serves MCP over stdio. The launcher also takes `--doctor`, `--print-manifest`, `--version` and `--help`.

| Variable | Default | Effect |
| --- | --- | --- |
| `PUPPET_ENGINE_CACHE` | the engine's own leaf under the per-user cache | Absolute cache directory for the pinned binary. |
| `PUPPET_UIA_TIMEOUT_MS` | `5000` | Deadline for one bounded UIA operation, clamped to 50..120000. |
| `PUPPET_CAPTURE_TIMEOUT_MS` | `10000` | Deadline for one `PrintWindow` capture, clamped to 50..120000. |
| `PUPPET_OCR_TIMEOUT_MS` | `15000` | Deadline for one native OCR recognition, clamped to 50..120000. |

Raise the UIA deadline for a slow target. Add this to the `puppet` entry from Install, or pass `--env PUPPET_UIA_TIMEOUT_MS=15000` to `opencode mcp add`:

```jsonc
"environment": { "PUPPET_UIA_TIMEOUT_MS": "15000" }
```

## Breaking changes

The Puppet Flash stripdown removes surface. Removed:

- Tools: `cursor`, `window`, `diff`.
- The hidden-desktop mode (`desktop:"hidden"`, `background`, `background_args`).
- The skills extension (`skills/list`, `skills/get`, `resources/list`, `resources/read`) and the `resources` capability.
- `do` long-tail verbs: `drag`, `scroll`, `down`, `up`, `hotkey`, `focus_window`, `wait`, `clipboard_get`, `clipboard_set`, and `wait_for` kinds `pixel` and `stable`. Removed verbs refuse with `unsupported_verb`.
- `screenshot` arguments `display` and `elements`; a bare screenshot now needs a `window`, `target`, or `region`.
- `list_windows` argument `include_app_ids`; window entries no longer carry `appId` or `elevated`.

Migrations:

- Coordinates come from the screenshot coordinate map (`source` + `scale`), or from `elements` rects. The `cursor` tool is gone; read the pointer position from a screenshot result if you need it.
- Move or resize a window with `do` actions `move_window` and `resize_window` on a locked target.
- Compare two frames with two screenshots and compare them yourself; the `diff` tool is gone.

## Requirements

- Node 22.14 or newer, for the `npx` launcher.
- An MCP client that speaks stdio.
- The first run provisions the pinned server from the bundled runtime zip and verifies its sha256. It installs nothing system-wide.
- The server cannot drive an elevated window, reach a UAC prompt, or restore a minimized one; each is a typed error.
- Native OCR uses the OCR language packs already installed in Windows; it never downloads models. With no recognizer installed, `ocr` returns `ocr_unavailable`.
- Measured dist `puppet.exe` footprint with the OCR tool (LTO, size optimization, symbol stripping): 1,492,992 bytes.

Windows support is stated at the top of this file; see the [guide](https://github.com/nathwn12/puppet/blob/main/docs/GUIDE.md) for the tool contract. Development, the test gate and the release lane live in [CONTRIBUTING](https://github.com/nathwn12/puppet/blob/main/CONTRIBUTING.md).

## Status

**Active** - maintained, issues welcome.

## License

MIT. See [LICENSE](LICENSE). Third-party notices are in [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md).

## Building with Whizzler (optional)

Whizzler is a drop-in cargo replacement (same Cargo.toml/lock, per-build revert `--codegen llvm`): `whizzler +nightly-2026-11-13 build --release`.

## Links

- [Issues](https://github.com/nathwn12/puppet/issues)
- [Releases](https://github.com/nathwn12/puppet/releases)
- [Guide](https://github.com/nathwn12/puppet/blob/main/docs/GUIDE.md)
- [Headless desktop (removed)](https://github.com/nathwn12/puppet/blob/main/docs/HEADLESS.md)
- [Publishing](https://github.com/nathwn12/puppet/blob/main/docs/PUBLISHING.md)
- [Contributing](https://github.com/nathwn12/puppet/blob/main/CONTRIBUTING.md)
- [Third-party notices](https://github.com/nathwn12/puppet/blob/main/THIRD-PARTY-NOTICES.md)
- [MIT](https://github.com/nathwn12/puppet/blob/main/LICENSE)

<p align="center"><sub>Built by nathwn12</sub></p>