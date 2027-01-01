# Contributing

puppet is a native Rust Windows server plus a dependency-free npm launcher. This file owns repository process. Install, configuration, tools and platform limits live in the [README](README.md); the tool contract lives in [docs/GUIDE.md](docs/GUIDE.md).

## Change control

- One fact has one home. Cite or generate it; never retype it.
- Change runs in order: plan, spec, decision record, code.
- Superseded decisions stay visible and are marked, never silently removed.
- A worker changes only files inside its own seam.
- A claim without a command is unverified; report the command and its exit beside every result.
- Phase 1 is report-only; strict mode is earned by a clean report, per repository.
- Archives are frozen and are not migration targets.

## Development

The toolchain is pinned by `rust-toolchain.toml` (Rust 1.87). The local gate mirrors CI:

```sh
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --profile ci --locked -- --skip shot::tests::live_ --skip burst::tests::live_ --skip target::tests::live_ --skip serve::tests::elements_live_
node docs-check.mjs --strict
node scripts/mcp-conformance.mjs --bin target/ci/puppet.exe
node scripts/conformance-check.mjs --exe target/ci/puppet.exe
```

`cargo test --locked` is the shorter inner loop. `PUPPET_LIVE_DESKTOP=1` enables the live-gated tests, which skip cleanly without it. The hidden-desktop mode was removed; [docs/HEADLESS.md](docs/HEADLESS.md) keeps a removal note.

The release lane and its invariants live in [docs/PUBLISHING.md](docs/PUBLISHING.md), `scripts/derive-release.mjs` and `.github/workflows/release.yml`:

```sh
node scripts/derive-release.mjs --check
node scripts/check-release-workflow.mjs
```

## CI

CI runs `fmt`, `clippy`, `docs-check`, `gitleaks`, the `ci` profile blocking test suite and the MCP protocol conformance script on a Windows runner. A change that only touches Markdown, `docs/` or `LICEN[CS]E` skips the compile steps but still reports green. The env-dependent suites are advisory on pull requests and never block a merge.
