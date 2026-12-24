# Puppet Flash

Puppet Flash is a Windows MCP server that lets an agent list windows, read their controls, take screenshots, and act on one locked window, all in the background.

[![npm version](https://img.shields.io/npm/v/puppet-mcp)](https://www.npmjs.com/package/puppet-mcp)
[![license: MIT](https://img.shields.io/badge/license-MIT-green)](LICENSE)
![platform: windows x64](https://img.shields.io/badge/platform-windows--x64-2b3137?logo=windows&logoColor=white)

**Windows only.** It runs on Windows 10/11 x64 and nowhere else. The server name stays `puppet` and the binary stays `puppet.exe`; only the display title is Puppet Flash.

## Quickstart

Check the launcher (Node 22.14 or newer required):

```sh
npx -y puppet-mcp@9.0.2 --version
```

```
puppet-mcp 9.0.2
```

Check the pin without fetching anything:

```sh
npx -y puppet-mcp@9.0.2 --doctor
```

This prints the pinned manifest as JSON with `versionsMatch: true` and exits 0.

Connect it to OpenCode:

```sh
opencode mcp add puppet -- npx -y puppet-mcp
```

Everything after `--` is the server command. Add `--global` for the global config instead of the project config, or `--env key=value` (repeatable) for variables such as `PUPPET_UIA_TIMEOUT_MS`. OpenCode reloads config on save, so no restart is needed. Any MCP client that speaks stdio can host the server the same way.

## Example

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

Every argument and typed error is in the [guide](docs/GUIDE.md).

## Tools

Four tools, each with an input and output schema:

| Tool | What it does |
| --- | --- |
| `list_windows` | Visible top-level windows with hwnd, pid, exe, title, rects, and dpi. Read-only. |
| `elements` | UI elements for one locked window, each with a ref and fingerprint (`fp`) for guarded actions. Zero pixels, no focus change. |
| `screenshot` | One window or a screen region as JPEG with a coordinate map. The pointer is never in the pixels. |
| `do` | Ordered batch of actions on one locked target: `invoke`, `click`, `type`, `key`, `set_value`, `move_window`, `resize_window`, `wait_for`. Element actions require `expect_fp`. |

## Guarantees

- **Background only.** The pointer never moves, the owner window never activates, and the clipboard is never touched. `SendInput`, `SetCursorPos`, `SetForegroundWindow`, and `mouse_event` have no call sites; `tests/no_steal.rs` pins that with a source scan.
- **One locked target.** Acting tools resolve exactly one window and revalidate it before every action. An elevated window is refused with `uipi_blocked`, a vanished one with `target_gone`, a stale element with `stale_ref`. Nothing falls back to the foreground window.
- **Clean stdio.** stdout carries protocol frames only; diagnostics go to stderr. The first real call provisions the pinned binary from the runtime zip bundled in the npm package, sha256-verified. A global package install is refused on purpose.

## Proof

| Check | Result | Reproduce |
| --- | --- | --- |
| npm package `puppet-mcp@9.0.2` | 630,447 bytes unpacked, 8 files | `npm view puppet-mcp@9.0.2 dist.unpackedSize dist.fileCount` |
| `npx -y puppet-mcp@9.0.2 --version` | `puppet-mcp 9.0.2`, exit 0 | run it |
| `npx -y puppet-mcp@9.0.2 --doctor` | `versionsMatch: true`, exit 0, no network | run it |

## Layout

- `src/` — the Rust server (`puppet.exe`): serving, target lock, UIA reads, capture.
- `npm/` — the Node launcher (`bin/puppet-mcp.js`) and the pinned `engine-manifest.json`.
- `docs/GUIDE.md` — the full tool contract: selectors, actions, caps, and errors.
- `tests/` — conformance tests and the no-steal source scan.

## Development

Rust 1.87 is pinned by `rust-toolchain.toml`; Node 22.14 or newer runs the npm launcher and the docs gate. Run `cargo test --locked` for the inner loop and `node docs-check.mjs --strict` for the docs gate. The full local gate, build commands, and release lane live in [CONTRIBUTING](CONTRIBUTING.md).

## Requirements

- Windows 10/11 x64.
- Node 22.14 or newer, for the `npx` launcher.
- An MCP client that speaks stdio.
- The server cannot drive an elevated window, reach a UAC prompt, or restore a minimized one; each is a typed error.

<details>
<summary>Install by writing the config file yourself</summary>

Edit `~/.config/opencode/opencode.jsonc` (Windows, macOS and Linux):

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

</details>

<details>
<summary>Configuration</summary>

No flag serves MCP over stdio. The launcher also takes `--doctor`, `--print-manifest`, `--version`, and `--help`.

| Variable | Default | Effect |
| --- | --- | --- |
| `PUPPET_ENGINE_CACHE` | the engine's own leaf under the per-user cache | Absolute cache directory for the pinned binary. |
| `PUPPET_UIA_TIMEOUT_MS` | `5000` | Deadline for one bounded UIA operation, clamped to 50..120000. |
| `PUPPET_CAPTURE_TIMEOUT_MS` | `10000` | Deadline for one `PrintWindow` capture, clamped to 50..120000. |

To raise the UIA deadline for a slow target, add `"environment": { "PUPPET_UIA_TIMEOUT_MS": "15000" }` to the `puppet` entry, or pass `--env PUPPET_UIA_TIMEOUT_MS=15000` to `opencode mcp add`.

</details>

<details>
<summary>Compatibility</summary>

- Dual-era MCP: legacy `initialize` (2025-11-25 and 2025-06-18) keeps working. Modern clients use per-request `_meta` version 2026-07-28 with `server/discover`; an unknown modern version returns `-32022` with the supported and requested versions.
- Capabilities advertise tools only. There are no prompts, resources, logging, roots, sampling, or elicitation capabilities; those methods return `-32601`.
- The `do` batch uses UIA patterns first, then posted window messages, so it works with controls that expose automation patterns and windows that accept only messages.
- UIA reads fall back to Win32 child enumeration when automation is unavailable.

</details>

<details>
<summary>Breaking changes in the Puppet Flash stripdown</summary>

Removed: the `cursor`, `window`, and `diff` tools; the hidden-desktop mode (`desktop:"hidden"`, `background`, `background_args`); the skills extension (`skills/list`, `skills/get`, `resources/list`, `resources/read`) and the `resources` capability; the `do` verbs `drag`, `scroll`, `down`, `up`, `hotkey`, `focus_window`, `wait`, `clipboard_get`, and `clipboard_set`, plus `wait_for` kinds `pixel` and `stable` (removed verbs refuse with `unsupported_verb`); the `screenshot` arguments `display` and `elements` (a bare screenshot now needs a `window`, `target`, or `region`); and the `list_windows` argument `include_app_ids` (window entries no longer carry `appId` or `elevated`).

Migrations: coordinates come from the screenshot coordinate map (`source` + `scale`) or from `elements` rects; move or resize a window with the `do` actions `move_window` and `resize_window` on a locked target; compare two frames with two screenshots and compare them yourself.

</details>

## Links

- [Issues](https://github.com/nathwn12/puppet/issues)
- [Releases](https://github.com/nathwn12/puppet/releases)
- [Guide](docs/GUIDE.md)
- [Publishing](docs/PUBLISHING.md)
- [Contributing](CONTRIBUTING.md)
- [Third-party notices](THIRD-PARTY-NOTICES.md)

MIT — see [LICENSE](LICENSE). Built by nathwn12.
