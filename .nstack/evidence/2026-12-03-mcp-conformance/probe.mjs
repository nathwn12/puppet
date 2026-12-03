import { spawn } from 'node:child_process';
const exe = process.argv[2];
const c = spawn(exe, [], { stdio: ['pipe','pipe','ignore'], windowsHide: true });
let buf=''; const waiters=new Map();
c.stdout.on('data',d=>{buf+=d;let n;while((n=buf.indexOf('\n'))>=0){const l=buf.slice(0,n).trim();buf=buf.slice(n+1);if(!l)continue;let m;try{m=JSON.parse(l)}catch{continue}const w=waiters.get(m.id);if(w){waiters.delete(m.id);w(m)}}});
let id=0;
const send=(method,params)=>new Promise(r=>{const i=++id;waiters.set(i,r);c.stdin.write(JSON.stringify({jsonrpc:'2.0',id:i,method,params})+'\n')});
const META={'io.modelcontextprotocol/protocolVersion':'2026-07-28','io.modelcontextprotocol/clientCapabilities': {}};
const cases=[
 ['initialize',{protocolVersion:'2026-07-28',capabilities:{},clientInfo:{name:'p',version:'1'}}],
 ['ping',{}],
 ['tools/list',{_meta:META}],
 ['tools/list',{}],
 ['tools/call',{name:'cursor',arguments:{}}],
 ['tools/call',{name:'cursor',arguments:{},_meta:META}],
 ['resources/list',{_meta:META}],
 ['resources/read',{uri:'skill://x/SKILL.md',_meta:META}],
 ['skills/list',{_meta:META}],
 ['logging/setLevel',{level:'debug',_meta:META}],
];
for(const [m,p] of cases){const r=await send(m,p);const s=JSON.stringify(r);console.log(m+' '+JSON.stringify(p).slice(0,60)+' => '+s.slice(0,260)+(s.length>260?'...':''))}
c.stdin.end();
