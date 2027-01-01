<h1 align="center">puppet-mcp</h1>
<p align="center"><strong>A Windows desktop-control MCP server served over stdio by a pinned native engine.</strong></p>

<p align="center">
  <a href="https://www.npmjs.com/package/puppet-mcp"><img src="https://img.shields.io/npm/v/puppet-mcp" alt="npm version" /></a>
  <img src="https://img.shields.io/badge/platform-windows%20x64-blue" alt="Windows x64" />
  <img src="https://img.shields.io/badge/tools-5-brightgreen" alt="5 tools" />
  <img src="https://img.shields.io/badge/license-MIT-green" alt="MIT licence" />
</p>

**Windows only.** This launcher and its native server drive the Windows desktop; other platforms refuse at startup.

## Install

OpenCode registers this package as a local stdio MCP server in one command:

```sh
opencode mcp add puppet -- npx -y puppet-mcp
```

Everything after `--` is the server command. Add `--global` for OpenCode's global config instead of the project config; add `--env key=value` (repeatable) for variables such as `PUPPET_UIA_TIMEOUT_MS`. OpenCode reloads config on save. Verify with `opencode mcp list` or `npx -y puppet-mcp --doctor` (offline, exits 0).

Or write the same server entry yourself in `%USERPROFILE%\.config\opencode\opencode.jsonc` on Windows (`~/.config/opencode/opencode.jsonc` elsewhere):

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

Config values accept `{env:USERPROFILE}` / `{env:HOME}` expansion; that is config syntax, not shell syntax.

A global npm install is not supported: a global copy on `PATH` could shadow `npx` and run a stale engine. `preinstall` and `postinstall` refuse it; on npm 12 and newer dependency install scripts are blocked by default, so `npm install -g` can still place the files. Use `npx` either way. The `--global` flag above writes OpenCode's global config; it does not npm-install the package globally.

On the first tool call the launcher provisions the pinned server from the runtime zip bundled in this npm tarball (sha256- and size-verified before extraction, the extracted server verified after) into a per-user engine cache, then spawns it with stdio passthrough. npm is the release: there are no published GitHub Releases. Versions published before the tarball carried the zip fall back to the Release URL their manifest pinned. The cache is reused on later runs (re-verified each time); any mismatch refuses and writes nothing. Launcher chatter goes to stderr; stdout belongs to the MCP channel.

## Use it

`npx -y puppet-mcp --doctor` prints the launcher version, the pinned manifest, the resolved engine path, the engine version parsed from the cache directory name, and whether they match; it performs no fetch and exits 0. `--print-manifest` is an alias. `npx -y puppet-mcp --version` prints the package name and the version it is running; pin an exact version with `npx -y puppet-mcp@<version>`.

This package is a dependency-free Node launcher plus a pinned server manifest and the runtime zip it provisions from. A pinned version stays usable because its runtime ships inside that version's tarball. Fresh installs are fully offline: the first serve run provisions from the bundled zip with no network fetch. Redirect the cache with `PUPPET_ENGINE_CACHE`; inspect the pin offline with `--doctor` (`--print-manifest` is an alias).

## Tools

Five tools over one stdio connection: `list_windows`, `elements`, `screenshot`, `do`, and `ocr`. The count is the five `TOOL_*` schemas registered by `src/serve.rs`. `ocr` reads a locked window or explicit region with native Windows OCR and supports explicitly armed per-window watchers (`read`, `watch`, `latest`, `wait_for`, `stop`, `list`) with a bounded in-memory ring, typed `ocr_unavailable`/`ocr_language`/`ocr_timeout` errors, no disk writes, no model downloads, and no foreground fallback.

## Requirements

- Windows 10/11 x86_64. Any other platform refuses at startup (diagnostics-only bypass: `PUPPET_MCP_ALLOW_NON_WINDOWS=1`).
- Node.js >= 22.14.0 (global `fetch` plus `crypto`/`zlib` builtins only; zero dependencies).
- An MCP client that speaks stdio.

No focus steal, no pointer move and no clipboard write: the server refuses those acts by policy. See the [repository README](https://github.com/nathwn12/puppet#readme) for the tool contract and configuration.

## Status

**Active** — maintained, issues welcome.

## Links

- [Repository README](https://github.com/nathwn12/puppet#readme)
- [Issues](https://github.com/nathwn12/puppet/issues)
- [Version tags](https://github.com/nathwn12/puppet/tags) (history markers only; npm is the release)
- [npm package](https://www.npmjs.com/package/puppet-mcp)
- [MIT licence](https://github.com/nathwn12/puppet/blob/main/LICENSE)
