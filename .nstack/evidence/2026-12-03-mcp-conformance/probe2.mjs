import { spawn } from 'node:child_process';
const exe = process.argv[2];
const c = spawn(exe, [], { stdio: ['pipe','pipe','ignore'], windowsHide: true });
let buf=''; const w=new Map();
c.stdout.on('data',d=>{buf+=d;let n;while((n=buf.indexOf('\n'))>=0){const l=buf.slice(0,n).trim();buf=buf.slice(n+1);if(!l)continue;let m;try{m=JSON.parse(l)}catch{continue}const f=w.get(m.id);if(f){w.delete(m.id);f(m)}}});
let id=0; const send=(method,params)=>new Promise(r=>{const i=++id;w.set(i,r);c.stdin.write(JSON.stringify({jsonrpc:'2.0',id:i,method,params})+'\n')});
const META={'io.modelcontextprotocol/protocolVersion':'2026-07-28','io.modelcontextprotocol/clientCapabilities': {}};
const rr=await send('resources/read',{uri:'skill://windows/SKILL.md',_meta:META});
console.log('resources/read valid => '+JSON.stringify(rr).slice(0,200));
const tl=await send('tools/list',{_meta:META});
for(const t of tl.result.tools){const s=t.inputSchema||{};const keys=Object.keys(s);console.log(t.name+' schema root keys='+keys.join(',')+' type='+JSON.stringify(s.type)+' hasOneOf='+('oneOf' in s));}
const sl=await send('skills/list',{_meta:META});
console.log('skills/list keys='+Object.keys(sl.result||{}).join(','));
const sg=await send('skills/get',{uri:'skill://windows/SKILL.md',_meta:META});
console.log('skills/get keys='+Object.keys(sg.result||{}).join(','));
c.stdin.end();
