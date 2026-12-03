// Evidence-only stub: proves mcp-conformance.mjs accepts well-formed root 2020-12
// keywords and still rejects malformed ones. Speaks NDJSON-RPC on stdio.
const bad = process.env.STUB_BAD === '1';
const rootSchema = bad
  ? { type: 'object', oneOf: 'not-an-array', properties: {} }
  : { type: 'object', oneOf: [{ type: 'object' }, { type: 'string' }], properties: {} };
process.stdin.setEncoding('utf8');
let buf = '';
process.stdin.on('data', (d) => {
  buf += d;
  let n;
  while ((n = buf.indexOf('\n')) >= 0) {
    const line = buf.slice(0, n).trim();
    buf = buf.slice(n + 1);
    if (!line) continue;
    let m;
    try { m = JSON.parse(line); } catch { continue; }
    const r = (result) => process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id: m.id, result }) + '\n');
    switch (m.method) {
      case 'server/discover':
        r({ supportedVersions: ['2026-07-28'], capabilities: { tools: {}, resources: {}, extensions: { 'io.modelcontextprotocol/skills': {} } }, serverInfo: { name: 'stub', version: '0' } });
        break;
      case 'tools/list':
        r({ tools: [{ name: 'root_combinator', description: '', inputSchema: rootSchema, outputSchema: { type: 'object', properties: {} } }] });
        break;
      case 'resources/list': r({ resources: [] }); break;
      case 'skills/list': r({ skills: [{ uri: 'skill://stub/SKILL.md', name: 'stub' }], resultType: 'complete', ttlMs: 0, cacheScope: 'private' }); break;
      case 'skills/get': r({ skill: { uri: 'skill://stub/SKILL.md', name: 'stub' }, resultType: 'complete' }); break;
      case 'resources/read': r({ contents: [] }); break;
      default: process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id: m.id, error: { code: -32601, message: 'Method not found' } }) + '\n');
    }
  }
});
