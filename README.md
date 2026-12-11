<p align="center">
  <img src="https://raw.githubusercontent.com/nathwn12/puppet/main/assets/icon.svg" width="120" height="120" alt="puppet icon" />
</p>

<h1 align="center">Puppet Flash</h1>

<p align="center"><strong>Four tools. A 7,172-byte tools/list. A 1,965,056-byte binary. 11.6 ms median startup, measured locally (not a guarantee).</strong></p>

Measured on a release build: 7,172 bytes is the length of the legacy raw JSON-RPC <code>tools/list</code> response line (2025-11-25 negotiated era). 1,965,056 bytes is the file length of <code>target/release/puppet.exe</code> (SHA256 `84B4632E3E69EF339E252BFA110B02597A2A48A210160EBE0409A06939D59BDB`). 11.6 ms is the median of five spawn-to-<code>initialize</code>-reply timings, a local measurement and not a guarantee.

<p align="center">
  <a href="https://www.npmjs.com/package/puppet-mcp"><img src="https://img.shields.io/npm/v/puppet-mcp" alt="npm version" /></a>
  <img src="https://img.shields.io/badge/platform-windows--64bit-2b3137?logo=windows&logoColor=white" alt="Platform" />
  <img src="https://img.shields.io/badge/tools-4-brightgreen" alt="4 tools" />
  <img src="https://img.shields.io/badge/license-MIT-green" alt="MIT" />
</p>

**Windows only.** Puppet Flash drives the Windows desktop and runs on Windows 10/11 x64 - no other platform.

The server name stays `puppet` and the binary stays `puppet.exe`. Only the display title is Puppet Flash.

## Tools

Four tools, each with an input and output schema:

- `list_windows` - visible top-level windows with hwnd, pid, exe, title, rects, and dpi. Read-only.
- `elements` - structured UI elements for one locked window, each with a ref and fingerprint (`fp`) for guarded actions. Optional `role`, `name`, `visible` and `region` filters page the filtered sequence over the unfiltered walk cache. Zero pixels, no focus change.
- `screenshot` - one window or a screen region as jpeg (quality 80, max 800 px by default, hard cap 1280 px) with a compact coordinate map. Optional `element`+`expect_fp` crops to one control and refuses a stale or offscreen one with a typed error. No activation; the pointer is never in the pixels.
- `do` - an ordered batch of lite actions against one locked target: `invoke`, `click`, `type`, `key`, `set_value`, `move_window`, `resize_window`, `wait_for`. Element actions require `expect_fp`; a stale fingerprint refuses with `stale_ref`. `set_value` is in the schema but always refuses with `background_unavailable` naming the element. Its UIA provider may take the foreground. `type` on an element refuses the same way. Optional `compact:true` returns a short confirmation per action and leaves the default output unchanged.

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
npx -y puppet-mcp --doctor         # checks the pin, performs no fetch, exits 0
```

The client spawns npx, which runs the bundled binary and speaks newline-delimited JSON-RPC 2.0 on stdio. stdout carries protocol frames only; diagnostics go to stderr. A global package install is refused on purpose; the server belongs in the client's process tree. The first real call provisions the pinned binary from the runtime zip bundled in the npm package, sha256-verified; npm is the release, so no GitHub Release page is needed.

## Use it

Ask the agent to list the visible windows, read the elements, capture the window, then act on the locked target:

```js
const windows = await list_windows();
await screenshot({ target: { hwnd: windows[0].hwnd } });
const els = await elements({ target: { hwnd: windows[0].hwnd } });
await do({
  target: { hwnd: windows[0].hwnd },
  actions: [{ type: "invoke", element: "Install", expect_fp: els.elements[0].fp }]
});
```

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

Windows support is stated at the top of this file; see the [guide](https://github.com/nathwn12/puppet/blob/main/docs/GUIDE.md) for the tool contract. Development, the test gate and the release lane live in [CONTRIBUTING](https://github.com/nathwn12/puppet/blob/main/CONTRIBUTING.md).

## Status

**Active** - maintained, issues welcome.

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