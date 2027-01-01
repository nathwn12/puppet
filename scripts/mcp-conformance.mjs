#!/usr/bin/env node
import { spawn } from 'node:child_process';
import { readFileSync } from 'node:fs';
import process from 'node:process';

const FORBIDDEN_ROOT = ['oneOf', 'anyOf', 'allOf', 'enum', 'const', 'not'];
const MODERN_META = { _meta: { 'io.modelcontextprotocol/protocolVersion': '2026-07-28' } };
const WANT_TOOLS = ['list_windows', 'elements', 'screenshot', 'do', 'ocr'];

function parseArgs(argv) {
  const opts = { json: false, timeout: 20000 };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === '--json') opts.json = true;
    else if (a === '--node') opts.argv = [process.execPath, argv[++i]];
    else if (a === '--bin') opts.argv = [argv[++i]];
    else if (a === '--cmd-file') {
      const raw = JSON.parse(readFileSync(argv[++i], 'utf8'));
      if (!Array.isArray(raw) || !raw.every((x) => typeof x === 'string')) {
        throw new Error('--cmd-file must contain a JSON array of strings');
      }
      opts.argv = raw;
    } else if (a === '--timeout') opts.timeout = Number(argv[++i]);
    else throw new Error('unknown argument: ' + a);
  }
  if (!opts.argv || opts.argv.length === 0) throw new Error('one of --node/--bin/--cmd-file is required');
  return opts;
}

const findings = [];
const note = (code, detail) => findings.push({ code, detail });

function rpc(child, state, method, params) {
  const id = ++state.nextId;
  const payload = { jsonrpc: '2.0', id, method };
  if (params !== undefined) payload.params = params;
  return new Promise((resolve) => {
    const timer = setTimeout(() => {
      state.pending.delete(id);
      resolve({ error: { code: 'timeout', message: 'no reply to ' + method } });
    }, state.timeout);
    state.pending.set(id, (msg) => {
      clearTimeout(timer);
      resolve(msg);
    });
    child.stdin.write(JSON.stringify(payload) + '\n');
  });
}

function capsAreToolsOnly(result) {
  const caps = result.capabilities || {};
  const keys = Object.keys(caps).sort();
  return keys.length === 1 && keys[0] === 'tools';
}

function serverInfoOk(result) {
  const si = result.serverInfo || {};
  return si.name === 'puppet' && si.title === 'Puppet Flash' && typeof si.version === 'string' && si.version.length > 0;
}

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  const [cmd, ...args] = opts.argv;
  const child = spawn(cmd, args, { stdio: ['pipe', 'pipe', 'pipe'] });
  const state = { nextId: 0, timeout: opts.timeout, pending: new Map() };
  let buf = '';
  let stderr = '';

  child.stdout.on('data', (d) => {
    buf += d.toString();
    let nl;
    while ((nl = buf.indexOf('\n')) >= 0) {
      const line = buf.slice(0, nl);
      buf = buf.slice(nl + 1);
      if (!line.trim()) continue;
      let msg;
      try { msg = JSON.parse(line); } catch { continue; }
      if (msg.id !== undefined && state.pending.has(msg.id)) {
        const resolve = state.pending.get(msg.id);
        state.pending.delete(msg.id);
        resolve(msg);
      }
    }
  });
  child.stderr.on('data', (d) => { stderr += d.toString(); });

  const exited = new Promise((resolve) => child.on('exit', (code) => resolve(code)));

  try {
    const init = await rpc(child, state, 'initialize', {
      protocolVersion: '2025-11-25',
      capabilities: {},
      clientInfo: { name: 'mcp-conformance', version: '1.0.0' },
    });
    if (init.error) {
      note('initialize-failed', JSON.stringify(init.error));
      return finish(opts, null);
    }
    const initResult = init.result || {};
    if (initResult.protocolVersion !== '2025-11-25') note('legacy-version', 'initialize must echo 2025-11-25, got ' + initResult.protocolVersion);
    if (!capsAreToolsOnly(initResult)) note('legacy-caps', 'legacy capabilities must be tools only, got ' + JSON.stringify(initResult.capabilities));
    if (!serverInfoOk(initResult)) note('legacy-serverinfo', 'legacy serverInfo mismatch: ' + JSON.stringify(initResult.serverInfo));
    if (initResult.resultType !== undefined) note('legacy-resulttype', 'legacy initialize must not carry resultType');

    child.stdin.write(JSON.stringify({ jsonrpc: '2.0', method: 'notifications/initialized' }) + '\n');

    const discover = await rpc(child, state, 'server/discover', { ...MODERN_META });
    if (discover.error) {
      note('discover-failed', JSON.stringify(discover.error));
    } else {
      const r = discover.result || {};
      const supported = r.supportedVersions || [];
      if (!supported.includes('2025-11-25') || !supported.includes('2026-07-28')) note('discover-versions', 'supportedVersions must include legacy and modern: ' + JSON.stringify(supported));
      if (!capsAreToolsOnly(r)) note('discover-caps', 'discover capabilities must be tools only, got ' + JSON.stringify(r.capabilities));
      if (!serverInfoOk(r)) note('discover-serverinfo', 'discover serverInfo mismatch: ' + JSON.stringify(r.serverInfo));
      if (r.resultType !== 'complete') note('discover-resulttype', 'discover resultType must be complete');
      if (typeof r.ttlMs !== 'number') note('discover-ttl', 'discover ttlMs must be a number');
      if (typeof r.cacheScope !== 'string') note('discover-cache', 'discover cacheScope must be a string');
    }

    const tools = await rpc(child, state, 'tools/list', { ...MODERN_META });
    const toolList = (tools.result && tools.result.tools) || [];
    const tr = tools.result || {};
    if (tr.resultType !== 'complete') note('tools-resulttype', 'modern tools/list resultType must be complete');
    if (typeof tr.ttlMs !== 'number') note('tools-ttl', 'modern tools/list ttlMs must be a number');
    if (typeof tr.cacheScope !== 'string') note('tools-cache', 'modern tools/list cacheScope must be a string');
    const names = toolList.map((t) => t.name).sort();
    const want = [...WANT_TOOLS].sort();
    if (JSON.stringify(names) !== JSON.stringify(want)) note('tool-surface', 'tools must be exactly ' + want.join(',') + ', got ' + names.join(','));
    for (const tool of toolList) {
      const schema = tool.inputSchema || {};
      if (schema.type !== 'object') note('tool-schema-root', tool.name + ': root type must be object');
      for (const key of FORBIDDEN_ROOT) {
        if (Object.prototype.hasOwnProperty.call(schema, key)) note('tool-schema-combinator', tool.name + ': root carries ' + key);
      }
      const desc = tool.description || '';
      if (!desc.endsWith('.') || (desc.match(/\./g) || []).length !== 1) note('tool-description', tool.name + ': description must be one sentence, got ' + JSON.stringify(desc));
    }

    const unknownVersion = await rpc(child, state, 'tools/list', { _meta: { 'io.modelcontextprotocol/protocolVersion': '2099-01-01' } });
    if (!unknownVersion.error || unknownVersion.error.code !== -32022) {
      note('unknown-version', 'unknown modern version must be -32022, got ' + JSON.stringify(unknownVersion.error || unknownVersion.result));
    } else {
      const data = unknownVersion.error.data || {};
      if (data.requested !== '2099-01-01' || !Array.isArray(data.supported) || data.supported.length === 0) note('unknown-version-data', 'error data must carry supported/requested: ' + JSON.stringify(data));
    }

    for (const method of ['prompts/list', 'resources/list', 'logging/setLevel', 'sampling/createMessage']) {
      const resp = await rpc(child, state, method, {});
      if (!resp.error || resp.error.code !== -32601) note('unknown-method', method + ' must be -32601, got ' + JSON.stringify(resp.error || resp.result));
    }

    const modernErr = await rpc(child, state, 'tools/call', { ...MODERN_META, name: 'list_windows', arguments: { unexpected: 1 } });
    const mr = modernErr.result || {};
    if (modernErr.error || mr.isError !== true) {
      note('modern-tool-error', 'modern validation failure must be an isError result: ' + JSON.stringify(modernErr));
    } else {
      const sc = mr.structuredContent || {};
      if (sc.ok !== false || typeof sc.error !== 'string' || !Array.isArray(sc.windows)) note('modern-tool-error-schema', 'modern structuredContent must satisfy list_windows outputSchema: ' + JSON.stringify(sc));
      const duplicated = (mr.content || []).some((b) => {
        if (typeof b.text !== 'string') return false;
        try { const parsed = JSON.parse(b.text); return parsed && typeof parsed === 'object' && 'windows' in parsed; } catch { return false; }
      });
      if (duplicated) note('modern-tool-error-duplication', 'modern error must not duplicate the JSON payload as a text block');
      if (mr.resultType === undefined) note('modern-tool-error-resulttype', 'modern tools/call must carry resultType');
    }

    const legacyErr = await rpc(child, state, 'tools/call', { name: 'list_windows', arguments: { unexpected: 1 } });
    const lr = legacyErr.result || {};
    if (legacyErr.error || lr.isError !== true) {
      note('legacy-tool-error', 'legacy validation failure must be an isError result: ' + JSON.stringify(legacyErr));
    } else {
      const sc = lr.structuredContent || {};
      if (sc.ok !== false || !Array.isArray(sc.windows)) note('legacy-tool-error-schema', 'legacy structuredContent must satisfy list_windows outputSchema: ' + JSON.stringify(sc));
      const text = (lr.content || []).find((b) => typeof b.text === 'string');
      if (!text || text.text !== sc.error) note('legacy-tool-error-text', 'legacy error must keep the text copy matching structuredContent.error');
    }

    return finish(opts, { tools: toolList.length, protocolVersion: initResult.protocolVersion });
  } finally {
    child.stdin.end();
    const code = await Promise.race([exited, new Promise((r) => setTimeout(() => r('timeout'), 3000))]);
    try { child.kill(); } catch {}
    if (code === 'timeout') note('did-not-exit', 'server did not exit within 3s of stdin close');
    if (stderr.trim() && findings.length) note('stderr', stderr.trim().split('\n').slice(0, 3).join(' | '));
  }
}

function finish(opts, info) {
  if (opts.json) {
    console.log(JSON.stringify({ ok: findings.length === 0, info, findings }, null, 2));
  } else if (findings.length === 0) {
    console.log('mcp-conformance: OK (' + (info ? info.tools + ' tools, protocol ' + info.protocolVersion : 'no info') + ')');
  } else {
    console.log('mcp-conformance: ' + findings.length + ' finding(s)');
    for (const f of findings) console.log('  [' + f.code + '] ' + f.detail);
  }
  process.exitCode = findings.length === 0 ? 0 : 1;
}

main().catch((e) => {
  console.log('mcp-conformance: usage error: ' + (e && e.message ? e.message : e));
  process.exitCode = 2;
});