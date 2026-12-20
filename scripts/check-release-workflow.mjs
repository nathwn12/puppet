#!/usr/bin/env node

import { readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const SELF_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const fileArg = process.argv.indexOf("--file");
const file = fileArg >= 0 ? resolve(process.argv[fileArg + 1]) : join(SELF_ROOT, ".github", "workflows", "release.yml");

let text;
try {
  text = readFileSync(file, "utf8");
} catch (err) {
  console.error(`cannot read ${file}: ${err.message}`);
  process.exit(1);
}

const lines = text.split(/\r?\n/);

function jobText(name) {
  const start = lines.findIndex((l) => new RegExp(`^  ${name}:\\s*$`).test(l));
  if (start < 0) return null;
  let end = lines.length;
  for (let i = start + 1; i < lines.length; i += 1) {
    if (/^  [A-Za-z0-9_-]+:\s*$/.test(lines[i])) { end = i; break; }
    if (/^[A-Za-z]/.test(lines[i])) { end = i; break; }
  }
  return lines.slice(start, end).join("\n");
}

function steps(job) {
  if (job === null) return [];
  const out = [];
  const rows = job.split("\n");
  for (let i = 0; i < rows.length; i += 1) {
    const m = /^      - (.*)$/.exec(rows[i]);
    if (!m) continue;
    const body = [m[1]];
    for (let j = i + 1; j < rows.length; j += 1) {
      if (/^      - /.test(rows[j])) break;
      body.push(rows[j]);
    }
    const raw = body.join("\n");
    const name = /^name: (.+)$/m.exec(raw)?.[1]?.trim() ?? null;
    const uses = /^uses: (.+)$/m.exec(raw)?.[1]?.trim() ?? null;
    out.push({ name, uses, raw });
  }
  return out;
}

const release = jobText("release");
const releaseSteps = steps(release);
const names = (list) => list.map((s) => s.name ?? s.uses ?? "(unnamed)");
const indexOf = (list, re) => list.findIndex((s) => (s.name !== null && re.test(s.name)) || (s.uses !== null && re.test(s.uses)));
const at = (list, re) => {
  const i = indexOf(list, re);
  if (i < 0) throw new Error(`release step matching ${re} not found; found: ${names(list).join(" | ")}`);
  return i;
};

const rows = [];
const check = (name, fn) => {
  try {
    const detail = fn();
    rows.push([name, "PASS", detail]);
  } catch (err) {
    rows.push([name, "FAIL", String(err?.message ?? err).split("\n")[0]]);
  }
};
const need = (cond, msg) => { if (!cond) throw new Error(msg); };

check("dispatch-inputs", () => {
  const start = lines.findIndex((l) => /^  workflow_dispatch:\s*$/.test(l));
  need(start >= 0, "workflow_dispatch trigger is missing");
  const inputsAt = lines.findIndex((l, i) => i > start && /^    inputs:\s*$/.test(l));
  need(inputsAt >= 0, "workflow_dispatch has no inputs block");
  const got = [];
  for (let i = inputsAt + 1; i < lines.length; i += 1) {
    if (/^  [A-Za-z0-9_-]+:\s*$/.test(lines[i]) || /^[A-Za-z]/.test(lines[i])) break;
    const m = /^      ([A-Za-z0-9_-]+):\s*$/.exec(lines[i]);
    if (m) got.push(m[1]);
  }
  const sorted = [...got].sort().join(",");
  need(sorted === "commit,dry_run,skip_ci_gate", `dispatch inputs are ${sorted || "(none)"}; expected commit,dry_run,skip_ci_gate (a typed version is the drift this lane removed)`);
  return "commit + dry_run + skip_ci_gate only, no version input";
});

check("trigger-push-tags", () => {
  need(/^  push:\s*$/m.test(text) && /^\s+- 'v\*'\s*$/m.test(text), "push on v* tags is missing (a rerun of an existing release)");
  return "push v* kept for release reruns";
});

check("concurrency", () => {
  const m = /^concurrency:\s*\n\s+group: (.+)$/m.exec(text);
  need(m, "concurrency.group is missing");
  need(m[1].trim() === "release-${{ github.repository }}", `concurrency.group is '${m[1].trim()}'`);
  return "release-${{ github.repository }}";
});

check("checkout-full-history-no-ref", () => {
  const i = at(releaseSteps, /^actions\/checkout/);
  const raw = releaseSteps[i].raw;
  need(/fetch-depth: 0/.test(raw), "checkout lacks fetch-depth: 0 (the derivation needs tags and history)");
  need(!/^\s+ref:/m.test(raw), "checkout sets ref: (the dispatched ref must be the source)");
  return "checkout: fetch-depth 0, no ref:";
});

check("derive-first", () => {
  const derive = at(releaseSteps, /^derive release version$/);
  const refAssert = at(releaseSteps, /^assert the ref names the derived version$/);
  const versionAssert = at(releaseSteps, /^assert versions/);
  const commitAssert = at(releaseSteps, /^assert the commit input/);
  const gate = at(releaseSteps, /^assert a successful CI run exists/);
  const buildStep = at(releaseSteps, /^build$/);
  need(derive < refAssert, `derive (#${derive}) must precede the ref assert (#${refAssert})`);
  need(derive < versionAssert, `derive (#${derive}) must precede the version assert (#${versionAssert})`);
  need(commitAssert < derive, `the commit-input assertion (#${commitAssert}) must precede the derive (#${derive})`);
  need(derive < gate && gate < buildStep, `CI gate (#${gate}) must sit after derive (#${derive}) and before build (#${buildStep})`);
  return `commit-input #${commitAssert} < derive #${derive} < gate #${gate} < build #${buildStep} < versions #${versionAssert}`;
});

check("single-derive", () => {
  need(indexOf(releaseSteps, /^re-derive/) < 0, "a re-derive step exists; the single job derives once on its own checkout");
  need(releaseSteps.filter((s) => s.name === "derive release version").length === 1, "derive release version must appear exactly once");
  return "one derivation on the release commit";
});

check("no-version-writer", () => {
  const all = [...releaseSteps];
  need(indexOf(all, /^apply the derived version$/) < 0, "an 'apply the derived version' step exists; this lane asserts, never writes");
  for (const s of all) {
    need(!/derive-release\.mjs\s*$/m.test(s.raw), `step '${s.name}' runs derive-release.mjs with no mode: that is the writer path, and this lane has none`);
  }
  return "no apply step, no bare (writer) derive-release invocation";
});

check("manifest-asserts-present", () => {
  const versions = at(releaseSteps, /^assert versions/);
  const raw = releaseSteps[versions].raw;
  for (const f of ["Cargo.toml", "npm/package.json", "npm/engine-manifest.json"]) {
    need(raw.includes(f), `the version assert does not check ${f}`);
  }
  need(/DERIVED_VERSION:\s*\$\{\{ steps\.derive\.outputs\.version \}\}/.test(raw), "the version assert does not lift the derived version into env");
  need(/\$ver\s*=\s*\$env:DERIVED_VERSION/.test(raw), "the version assert does not read the lifted derived version");
  return "Cargo.toml + npm/package.json + npm/engine-manifest.json asserted against the derivation, version lifted through env";
});

check("changelog-after-test", () => {
  const test = at(releaseSteps, /^test$/);
  const close = at(releaseSteps, /^close the changelog section$/);
  need(test < close, `the changelog closes (#${close}) before the test (#${test}); a red build must not close a section`);
  return `test #${test} < close #${close}`;
});

check("changelog-before-tag", () => {
  const close = at(releaseSteps, /^close the changelog section$/);
  const tag = at(releaseSteps, /^create the release tag$/);
  need(close < tag, `the changelog closes (#${close}) after the tag (#${tag})`);
  return `close #${close} < tag #${tag}`;
});

check("npm-creates-no-github-release", () => {
  need(!/softprops\/action-gh-release/.test(text), "the workflow attaches assets with softprops/action-gh-release");
  need(!/\bgh release (?:create|edit|upload|delete)\b/.test(text), "the npm workflow creates, amends or deletes a GitHub Release page; the CI workflow owns it");
  return "no GitHub Release page from the npm workflow";
});

check("tag-guarded", () => {
  const tag = at(releaseSteps, /^create the release tag$/);
  const pub = at(releaseSteps, /^publish to npm/);
  need(tag < pub, `the tag (#${tag}) must precede npm publish (#${pub})`);
  const raw = releaseSteps[tag].raw;
  need(/release_mode\.outputs\.current/.test(raw), "the tag step is not guarded by the stale-tag check");
  need(/inputs\.dry_run == false/.test(raw), "the tag step is not guarded by dry_run");
  const pubRaw = releaseSteps[pub].raw;
  need(/registry_check\.outputs\.skip_publish/.test(pubRaw), "npm publish is not guarded by the registry idempotency check");
  return `tag #${tag} before npm publish #${pub}, guarded by stale check + dry_run + registry state`;
});

check("derived-tag-env", () => {
  const derive = at(releaseSteps, /^derive release version$/);
  need(/RELEASE_TAG=v/.test(releaseSteps[derive].raw), "derive does not publish RELEASE_TAG=v<version>");
  need(!/inputs\.version/.test(text), "the workflow still references inputs.version");
  need(!/needs\./.test(text), "the workflow still reads another job's outputs via needs.");
  return "RELEASE_TAG=v${{ steps.derive.outputs.version }} via GITHUB_ENV, no needs";
});

check("runtime-ships-in-npm", () => {
  const stage = at(releaseSteps, /^stage npm package from the filled manifest$/);
  const raw = releaseSteps[stage].raw;
  need(/npm-stage\\bin/.test(raw), "the built runtime zip is not copied into npm-stage/bin");
  need(/dist\\/.test(raw) && /bundle/.test(raw), "the staged zip is not sourced from the built archive");
  need(/stageFiles/.test(raw), "the staged runtime zip is not covered by the stage-file assertions");
  need(indexOf(releaseSteps, /^assert runtime bundle rides in the npm tarball$/) >= 0, "the release job does not assert the runtime zip is inside the tarball");
  const clean = releaseSteps[at(releaseSteps, /^cleanroom check/)].raw;
  need(!/--bundle/.test(clean), "the cleanroom is still fed an external bundle instead of the tarball's own");
  return "built zip staged into npm-stage/bin, asserted before publish, cleanroom installs the tarball as-is";
});

check("single-job-no-needs", () => {
  need(release !== null, "the release job is missing");
  need(jobText("build") === null && jobText("publish") === null, "a build or publish job remains; the lane is one job");
  need(!/^\s+needs:/m.test(text), "a needs: line remains; the solo job must not depend on CI or any other job");
  return "exactly one job (release), no needs";
});

check("ci-gate", () => {
  const gate = at(releaseSteps, /^assert a successful CI run exists/);
  const raw = releaseSteps[gate].raw;
  need(/check-runs/.test(raw), "the CI gate does not query check-runs for the commit");
  need(/GH_TOKEN/.test(raw), "the CI gate does not pass GH_TOKEN");
  need(/inputs\.skip_ci_gate != true/.test(raw), "the CI gate is not overridable by skip_ci_gate alone");
  need(!/uses:.*\bci\b/.test(raw), "the gate reruns CI instead of reading its existing check-run");
  return "gh api check-runs for the SHA, build conclusion success, skip_ci_gate is the only override";
});

check("registry-idempotent", () => {
  const reg = at(releaseSteps, /^check registry publication state$/);
  const raw = releaseSteps[reg].raw;
  need(/npm view/.test(raw) && /gitHead/.test(raw), "the registry check does not read gitHead");
  need(/skip_publish=true/.test(raw), "a same-SHA publication is not a resumable skip");
  need(/already published from/.test(raw) && /exit 1/.test(raw), "a different-SHA publication is not a fatal conflict");
  return "gitHead == HEAD skips as success; different gitHead fails as conflict";
});

check("publish-command", () => {
  const pub = at(releaseSteps, /^publish to npm/);
  const raw = releaseSteps[pub].raw;
  need(/npm publish \.\/npm-stage --access public/.test(raw), "publish is not `npm publish ./npm-stage --access public` over OIDC");
  need(!/--provenance/.test(raw), "an explicit --provenance flag appeared; provenance stays automatic over OIDC");
  need(/id-token: write/.test(release), "the job lacks id-token: write for OIDC trusted publishing");
  return "npm publish ./npm-stage --access public, OIDC automatic provenance, no token";
});

check("readback-githead", () => {
  const verify = at(releaseSteps, /^verify published gitHead$/);
  const raw = releaseSteps[verify].raw;
  need(/seq 1 72/.test(raw) && /sleep 5/.test(raw), "read-back is not the 72 attempts x 5s poll");
  need(/gitHead/.test(raw), "read-back does not verify gitHead");
  need(/registry_check\.outputs\.skip_publish/.test(raw), "read-back is not conditioned on the publish step");
  return "72 attempts x 5s until npm view gitHead == HEAD";
});

const w = (s, n) => s.padEnd(n);
console.log(`${w("INVARIANT", 30)}${w("RESULT", 8)}DETAIL`);
for (const [name, ok, detail] of rows) console.log(`${w(name, 30)}${w(ok, 8)}${detail}`);
const failed = rows.filter(([, r]) => r === "FAIL").length;
console.log(`\n${rows.length - failed}/${rows.length} invariants hold (${file})`);
process.exitCode = failed === 0 ? 0 : 1;
