# puppet THIRD-PARTY-NOTICES draft — for puppet RC prep (Task FERN-RC1-REL-02)

Status: DRAFT ONLY. Nothing was written into the puppet repo in RC Phase 1.
Destination at RC prep: `Q:\PROJECTS\PERSONAL\public\puppet\npm\THIRD-PARTY-NOTICES.md`
(copy the block between the markers verbatim, then regenerate/diff per notes below).

Why this file is needed:

- `npm/package.json:22-29` lists `THIRD-PARTY-NOTICES.md` in `files`, but no such file
  exists under `npm/` (verified listing: LICENSE, README.md, engine-manifest.json,
  package.json, signature-glyph.svg, bin/, test/). Phase-0 (`npm-verification.md:64-68`):
  "THIRD-PARTY-NOTICES.md is listed in files but absent from npm/ ... npm silently omits
  the missing entry, so the tarball currently ships without it."
- The release workflow currently stages the repo-root copy into `npm-stage/` and asserts
  its presence (`release.yml:171-175`), and the runtime zip also carries the root file
  (`release.yml:116-117`). So a workflow-built tarball ships the notices while a
  committed-tree `npm pack` does not — the gap Pine assigned to puppet RC prep.
- The repo-root notices (`THIRD-PARTY-NOTICES.md:1-64`) are STALE against today's
  `Cargo.lock` (comparison run this pass, scratch
  `compare_puppet_notices.py`): lock has 44 packages including `puppet` itself
  (`Cargo.lock:147-148`, version 9.0.1); notices list 41 dep rows.
  Corrections applied in the draft below:
  - `serde_json` 1.0.154 (root notices `:46`) -> **1.0.157** (`Cargo.lock:197-198`).
  - `windows` family split old versions (root notices `:51-62`, e.g. windows 0.62.2,
    windows-sys 0.61.2) -> unified **0.101.0** for all 14 crates (`Cargo.lock:246-247`
    for `windows`; `Cargo.toml:13,33` pin `windows-sys`/`windows` `0.101`).
  - Added missing `windows-reference 0.101.0` (`Cargo.lock:330-331`) and
    `windows-time 0.101.0` (`Cargo.lock:376-377`).
  - Result: 43 dep rows = 44 locked packages minus first-party `puppet`.
  - Mid-pass lock move: during this audit another RC1 seat bumped 8 locked deps
    (crc32fast 1.5.6, hashbrown 0.17.2, indexmap 2.15.0, memchr 2.8.4, serde family
    1.0.230, zlib-rs 0.6.10 — re-diffed after the move; license expressions re-verified
    in cached manifests, unchanged). Draft rows above already carry these versions;
    RC prep must still regenerate after its own flip (note 1).
- License expressions for the corrected/added rows were verified this pass in the local
  cargo registry cache manifests (`~/.cargo/registry/src/index.crates.io-*/<crate>-0.101.0/Cargo.toml`
  and `serde_json-1.0.157/Cargo.toml`, `license = "MIT OR Apache-2.0"` for all 14 windows
  crates plus serde_json; likewise the 8 mid-pass-bumped rows above, expressions
  unchanged). All other rows' versions are unchanged from the root notices,
  so their license expressions are carried from `THIRD-PARTY-NOTICES.md:13-18,24-64`.
- Scope basis: the shipped artifact is `puppet.exe` inside the staged runtime zip
  (`release.yml:168-170`; Phase-0 `npm-verification.md:57-63`). Direct dependencies are
  `Cargo.toml:12-45` (windows-sys `:13`, serde_json `:29`, png `:30`, jpeg-encoder
  `:31`, base64 `:32`, windows `:33`); the table includes their locked transitives plus
  build/proc-macro crates exactly as the root notices scoped it (`:3-9`). Puppet itself
  is MIT (`Cargo.toml:5`, `LICENSE:1-3` = `npm/LICENSE:1-3`) and is not a table row.

---

--- COPY FROM HERE ---

# Third-party notices

`puppet` itself is MIT-licensed — see [LICENSE](LICENSE). The crates below are the
dependency graph of the server binary (build-time and proc-macro crates included). Each
crate is redistributed under the terms its own manifest declares, and its full licence
text ships with its source.

The versions are the ones locked in `Cargo.lock`; regenerate this list with
`cargo metadata --format-version 1 --locked`.

## Terms that are not plain MIT/Apache-2.0

- `jpeg-encoder` — `(MIT OR Apache-2.0) AND IJG`: the IJG (Independent JPEG Group)
  terms apply to the quantisation tables it carries.
- `unicode-ident` — `(MIT OR Apache-2.0) AND Unicode-3.0`: the Unicode data files carry
  the Unicode licence.
- `miniz_oxide` — `MIT OR Zlib OR Apache-2.0`; `foldhash` and `zlib-rs` — `Zlib`;
  `adler2` — `0BSD OR MIT OR Apache-2.0`; `memchr` — `Unlicense OR MIT`.

## Crates

| Crate | Version | License (as declared) |
| --- | --- | --- |
| `adler2` | 2.0.1 | 0BSD OR MIT OR Apache-2.0 |
| `base64` | 0.23.1 | MIT OR Apache-2.0 |
| `bitflags` | 2.13.2 | MIT OR Apache-2.0 |
| `cfg-if` | 1.0.5 | MIT OR Apache-2.0 |
| `crc32fast` | 1.5.6 | MIT OR Apache-2.0 |
| `equivalent` | 1.0.3 | Apache-2.0 OR MIT |
| `fdeflate` | 0.3.7 | MIT OR Apache-2.0 |
| `flate2` | 1.1.11 | MIT OR Apache-2.0 |
| `foldhash` | 0.2.0 | Zlib |
| `hashbrown` | 0.17.2 | MIT OR Apache-2.0 |
| `indexmap` | 2.15.0 | Apache-2.0 OR MIT |
| `itoa` | 1.0.19 | MIT OR Apache-2.0 |
| `jpeg-encoder` | 0.7.1 | (MIT OR Apache-2.0) AND IJG |
| `memchr` | 2.8.4 | Unlicense OR MIT |
| `miniz_oxide` | 0.8.9 | MIT OR Zlib OR Apache-2.0 |
| `miniz_oxide` | 0.9.1 | MIT OR Zlib OR Apache-2.0 |
| `png` | 0.18.1 | MIT OR Apache-2.0 |
| `proc-macro2` | 1.0.107 | MIT OR Apache-2.0 |
| `quote` | 1.0.47 | MIT OR Apache-2.0 |
| `serde` | 1.0.230 | MIT OR Apache-2.0 |
| `serde_core` | 1.0.230 | MIT OR Apache-2.0 |
| `serde_derive` | 1.0.230 | MIT OR Apache-2.0 |
| `serde_json` | 1.0.157 | MIT OR Apache-2.0 |
| `simd-adler32` | 0.3.10 | MIT |
| `syn` | 2.0.119 | MIT OR Apache-2.0 |
| `syn` | 3.0.10 | MIT OR Apache-2.0 |
| `unicode-ident` | 1.0.27 | (MIT OR Apache-2.0) AND Unicode-3.0 |
| `windows` | 0.101.0 | MIT OR Apache-2.0 |
| `windows-collections` | 0.101.0 | MIT OR Apache-2.0 |
| `windows-core` | 0.101.0 | MIT OR Apache-2.0 |
| `windows-future` | 0.101.0 | MIT OR Apache-2.0 |
| `windows-implement` | 0.101.0 | MIT OR Apache-2.0 |
| `windows-interface` | 0.101.0 | MIT OR Apache-2.0 |
| `windows-link` | 0.101.0 | MIT OR Apache-2.0 |
| `windows-numerics` | 0.101.0 | MIT OR Apache-2.0 |
| `windows-reference` | 0.101.0 | MIT OR Apache-2.0 |
| `windows-result` | 0.101.0 | MIT OR Apache-2.0 |
| `windows-strings` | 0.101.0 | MIT OR Apache-2.0 |
| `windows-sys` | 0.101.0 | MIT OR Apache-2.0 |
| `windows-threading` | 0.101.0 | MIT OR Apache-2.0 |
| `windows-time` | 0.101.0 | MIT OR Apache-2.0 |
| `zlib-rs` | 0.6.10 | Zlib |
| `zmij` | 1.0.23 | MIT |

--- COPY TO HERE ---

---

## RC-prep notes (do not copy these into `npm/THIRD-PARTY-NOTICES.md`)

1. Regenerate after the version flip. This draft matches `Cargo.lock` at puppet 9.0.1
   (`Cargo.toml:3`). Puppet RC prep bumps to 9.0.2 (`RELEASE-PLAN-puppet.md:4,55`);
   if the bump regenerates any dep version, re-run `cargo metadata --format-version 1
   --locked` and diff the table before packing. UNVERIFIED whether the flip moves any
   dep — no bump was performed in this pass (gate shut).
2. Also fix the root copy or single-source it. Root `THIRD-PARTY-NOTICES.md` carries the
   stale versions listed above and is what `release.yml:116-117,171` stages today. RC
   prep should either update root + copy to `npm/`, or stage from one source — and
   confirm the staged `npm-stage` copy still asserts (`release.yml:172-175`). Choosing
   between "stage a copy into npm/" vs "drop the files entry" was Quartz's open finding
   (`npm-verification.md:67-68`); this draft assumes the stage-a-copy fix Pine pointed to
   RC prep. That choice is Pine/Quartz to confirm, not made here.
3. UNVERIFIED — license texts. The draft (like root `:5-6`) names each crate's license
   expression but does not reproduce full license texts, and the npm tarball does not
   ship crate sources. Whether naming + expression suffices for IJG / Unicode-3.0 /
   Zlib / 0BSD / Unlicense terms in the shipped tarball is a legal/packaging call for
   RC prep — flagged, not decided here.
4. UNVERIFIED — unchanged-row license expressions were carried from root notices
   (`:24-50,63-64`), not re-read from each crate's manifest this pass (only the
   corrected/added/mid-pass-bumped rows were, per header). `cargo metadata --locked` at RC prep is the
   canonical re-check; the duplicate-name rows present in both lockspots are real:
   `syn` (2.0.119 + 3.0.10) and `miniz_oxide` (0.8.9 + 0.9.1) in `Cargo.lock`.
5. No other shipped-binary inputs were found in repo evidence: `engine-manifest.json`
   pins the puppet runtime archive/server hashes the workflow fills
   (`release.yml:152-160`), and Phase-0 records no browser/downloaded binary for puppet
   (`npm-verification.md:61-63`, unlike gladius/hand Chromium provisioning). If a future
   manifest adds a downloaded component, its notices belong in this file too.

