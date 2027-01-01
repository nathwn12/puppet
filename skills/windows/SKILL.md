---
name: windows
description: Target and drive Windows windows without stealing focus, moving the pointer, or touching the clipboard; screenshot cropping and scaling rules; cleanup expectations.
---

# Windows targeting and background-safe driving

## Targeting a window

- Every acting or capturing tool takes one `target` selector that resolves exactly one window: `{hwnd,pid,exe,appId,titleContains,className}` (all present fields AND). Sugar strings `hwnd:1234`, `exe:notepad.exe`, `title:...`, `class:...` also work.
- The window is resolved once, then revalidated before every action (`IsWindow`, owner pid, process creation time, image name, class, AppUserModelID). A recycled pid that passes every other check is still `target_gone`.
- An ambiguous or vanished target is a typed error (`ambiguous_target` with candidates, or `target_gone`) and the call does nothing.
- There is no fallback to the foreground window, ever. Without a target, keyboard verbs refuse with `target_required`.

## Never steal focus, move the pointer, or touch the clipboard

- Background-only policy is absolute: `SendInput`, `SetCursorPos`, `SetForegroundWindow`, `BringWindowToTop`, `mouse_event` have zero call sites (pinned by `tests/no_steal.rs`).
- The `allow_foreground`, `allow_cursor` and `allow_clipboard` flags are removed from the schema; a caller that sends them gets a validation error. Nothing enables a foreground, pointer or clipboard act.
- There is no focus verb: removed verbs (`focus_window`, `drag`, `scroll`, `hotkey`, clipboard verbs, `wait`) refuse with `unsupported_verb`. `move_window`/`resize_window` use `SWP_NOACTIVATE`.
- Clipboard verbs are refused (`unsupported_verb`). `type`/`set_value` with an element are refused (`background_unavailable`).
- Every acting/capturing call records `GetForegroundWindow` and `GetCursorPos` before/after and reports `foregroundUnchanged`/`cursorUnchanged`.

## Screenshots: crop and scale

- `screenshot` captures a window (`window=<selector>` or `target={...}`) or a region; it never activates the window. `display` is removed.
- Coordinates under a target are client-area physical pixels; without a target they are virtual-desktop screen pixels. Window/element rects are always screen pixels.
- Image-to-screen formula: `screen_x = source.x + round((img_x + 0.5) * source.w / image.w)` (same for y). The map carries `source{x,y,w,h,kind}`, `scale`, monitors, cursor, window, capture, formula.
- `max_px` defaults to 800 and clamps the long edge, aspect-preserving, never upscales; `null` means the 1280 hard cap. `region` is `[left,top,right,bottom]` virtual-desktop px applied after the window crop.
- `allow_crop_fallback` (default false) permits a foreground-only desktop crop to `dwm_rect` when `PrintWindow` refuses.
- `out` must be an absolute path; an existing file refuses with `bad_out` (left untouched) unless `overwrite:true`. That write is why `screenshot` is annotated non-read-only/destructive-capable, not read-only.

## Cleanup expectations

- `do` runs in the background on the owner's desktop only; `desktop` is removed and no private desktop is created. Never edit owner data to clean up after a run.
- Prefer `dry_run=true` to validate policy without posting anything. Errors are typed; there is no escalation path.

## Tools and coordinates (summary)

- Tools: `list_windows`, `elements`, `screenshot`, `do`, `ocr`. `list_windows` is read-only and never changes focus.
- `ocr` reads a locked window (PrintWindow, no activation) or explicit region with native Windows OCR, and arms per-target watchers only via `action:"watch"` (frame-hash skip, bounded ring, no disk/model downloads). `read|watch|latest|wait_for|stop|list`; typed `ocr_unavailable`/`ocr_language`/`ocr_timeout`.
- Coordinates: under a target, `x`/`y` are client-area physical pixels; without a target they are virtual-desktop screen pixels. Rects from `elements` and `list_windows` are always screen pixels.
- `do` runs an ordered `actions[]` batch against one target via UIA patterns first, then `PostMessage`/`SendMessage`; per-action `ok`, never aborts the rest. `dry_run=true` validates exactly like the live call (every policy refusal included) but posts nothing. Element `invoke`/`click` resolution searches only the first elements page (offset 0, 200-entry cap); a control past it reports `not-found`.
- Undeclared verbs (`move`, `resize`) refuse with `unsupported_verb`; use `move_window`/`resize_window`.
- `elements` is read-only structured UI for a window (zero pixels, no focus change); entries carry `ref`, `fp`, `rect`, `offscreen`, `invokable`.

## Error codes you will see

`no_foreground_policy`, `no_cursor_policy`, `target_required`, `ambiguous_target`, `target_gone`, `background_unavailable`, `ocr_unavailable`, `ocr_language`, `ocr_timeout`, plus capture/input codes (`capture_failed`, `empty_crop`, `bad_coordinates`, etc.).
