# Advisory environment suites

The `ci` workflow runs a `continue-on-error` job (`env-suites` in hand,
`advisory env-dependent suites` in puppet) that exercises live browser and
desktop behaviour. Its result is reported but never blocks a pull request;
the required checks are `static`/`test` (hand) and `build` (puppet).

## Why a vendor-specific assertion was wrong

A headless Windows runner has no interactive desktop: DXGI Desktop
Duplication cannot acquire an output, and the clipboard has no owner. The
product deliberately falls back to GDI and reports `gdi`; that is correct
behaviour, not a detection bug. Asserting `dxgi` in CI therefore asserted
the runner, not the capture path, and left a permanent red X on every PR.

The live assertion now checks what matters: a capture returns image bytes and
names a backend it supports (`dxgi` or `gdi`). Pure unit tests in
`tests/p4a_monitor.rs` prove the same assertion rejects an unknown backend
and an empty image, so a genuinely broken capture path still fails.

## Real-desktop-only case

`monitor_scope_prefers_dxgi_on_interactive_desktop` keeps the original
vendor-specific assertion because preferring DXGI on an interactive desktop is
a real user-facing property. It prints a named skip reason and does nothing
unless `PUPPET_DESKTOP_DXGI=1` is set on an interactive Windows desktop with
DXGI support. This case is unverified in CI by design: run it on a real
desktop before changing DXGI adapter-selection logic.

This document is the tracking note. The skip is named, printed on every run,
and only runs when explicitly opted into on a real desktop; it is not an
ignored test and never turns a check into "always pass".
