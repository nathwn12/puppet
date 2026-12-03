#!/usr/bin/env node
// Same harness on both trees. NDJSON-RPC over stdio against the real binary.
// Usage: node perf.mjs --exe <path> --iters <n> --label <name>
import { spawn } from 'node:child_process';

const argv = process.argv.slice(2);
const arg = (k, d) => { const i = argv.indexOf(k); return i < 0 ? d : argv[i + 1]; };
const exe = arg('--exe', null);
const iters = Number(arg('--iters', '24'));
const label = arg('--label', 'run');
if (!exe) { console.error('need --exe'); process.exit(2); }

const META = { 'io.modelcontextprotocol/protocolVersion': '2026-07-28', 'io.modelcontextprotocol/clientCapabilities': {} };
const frame = (id, method, params) => JSON.stringify({ jsonrpc: '2.0', id, method, params });
const now = () => Number(process.hrtime.bigint() / 1000n) / 1000; // ms, float

function session() {
  const child = spawn(exe, [], { stdio: ['pipe', 'pipe', 'ignore'], windowsHide: true });
  let buf = '';
  const waiters = new Map();
  child.stdout.on('data', (d) => {
    buf += d.toString();
    let nl;
    while ((nl = buf.indexOf('\n')) >= 0) {
      const line = buf.slice(0, nl).trim();
      buf = buf.slice(nl + 1);
      if (!line) continue;
      let msg;
      try { msg = JSON.parse(line); } catch { continue; }
      const w = waiters.get(msg.id);
      if (w) { waiters.delete(msg.id); w(msg); }
    }
  });
  let id = 0;
  const send = (method, params) => new Promise((resolve, reject) => {
    const mid = ++id;
    const t = setTimeout(() => { waiters.delete(mid); reject(new Error(method + ' timeout')); }, 15000);
    waiters.set(mid, (msg) => { clearTimeout(t); resolve(msg); });
    child.stdin.write(frame(mid, method, params) + '\n');
  });
  return { send, close() { try { child.stdin.end(); } catch {} try { child.kill(); } catch {} } };
}

const pct = (sorted, q) => {
  if (!sorted.length) return null;
  const pos = (sorted.length - 1) * q;
  const lo = Math.floor(pos), hi = Math.ceil(pos);
  if (lo === hi) return sorted[lo];
  return sorted[lo] + (sorted[hi] - sorted[lo]) * (pos - lo);
};
const summarize = (xs) => {
  const s = [...xs].sort((a, b) => a - b);
  return { n: s.length, min: s[0], p50: pct(s, 0.5), p95: pct(s, 0.95), max: s[s.length - 1] };
};
const round2 = (o) => Object.fromEntries(Object.entries(o).map(([k, v]) => [k, typeof v === 'number' ? Math.round(v * 100) / 100 : v]));

async function main() {
  const out = { label, exe, iters, at: new Date().toISOString() };

  const cold = [];
  for (let i = 0; i < iters; i++) {
    const s = session();
    const t0 = now();
    const m = await s.send('tools/list', { _meta: META });
    cold.push(now() - t0);
    if (!m.result || !Array.isArray(m.result.tools)) throw new Error('no tools in cold tools/list: ' + JSON.stringify(m));
    s.close();
  }
  out.cold_spawn_tools_list_ms = round2(summarize(cold));
  out.cold_spawn_tools_list_raw = cold.map((x) => Math.round(x * 100) / 100);

  const s = session();
  await s.send('tools/list', { _meta: META });
  await s.send('tools/call', { name: 'cursor', arguments: {}, _meta: META });

  const cached = [];
  for (let i = 0; i < iters; i++) {
    const t0 = now();
    const m = await s.send('tools/list', { _meta: META });
    cached.push(now() - t0);
    if (!m.result || !Array.isArray(m.result.tools)) throw new Error('no tools in cached tools/list: ' + JSON.stringify(m));
  }
  out.cached_tools_list_ms = round2(summarize(cached));
  out.cached_tools_list_raw = cached.map((x) => Math.round(x * 100) / 100);

  const toolcall = [];
  for (let i = 0; i < iters; i++) {
    const t0 = now();
    const m = await s.send('tools/call', { name: 'cursor', arguments: {}, _meta: META });
    toolcall.push(now() - t0);
    if (!m.result) throw new Error('no result for cursor tools/call: ' + JSON.stringify(m));
  }
  out.cached_tool_call_cursor_ms = round2(summarize(toolcall));
  out.cached_tool_call_cursor_raw = toolcall.map((x) => Math.round(x * 100) / 100);
  s.close();

  console.log(JSON.stringify(out, null, 2));
}
main().catch((e) => { console.error('perf: ' + e.message); process.exit(1); });
