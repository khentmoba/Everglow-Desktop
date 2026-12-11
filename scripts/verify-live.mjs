import { spawn } from 'node:child_process';
import { existsSync, mkdirSync, writeFileSync } from 'node:fs';
import { resolve } from 'node:path';
import assert from 'node:assert/strict';
const debugPort = Number(process.env.EVERGLOW_VERIFY_DEBUG_PORT || 18766);
const exePath = resolve(process.env.DESKTOP_EXE || 'src-tauri/target/debug/everglow-desktop.exe');
assert(existsSync(exePath), `desktop exe is missing: ${exePath} (set DESKTOP_EXE or build first)`);
const child = spawn(exePath, ['--verify-live'], { stdio: 'inherit' });
// A spawn failure (missing DLL, AV block) must surface as a clean assertion
// failure after cleanup, not as an unhandled 'error' event crash.
let spawnError = null;
child.on('error', err => { spawnError = err; });
const delay = ms => new Promise(r => setTimeout(r, ms));
let ws, id = 0;
const waiting = new Map(), errors = [];
function cdp(method, params = {}) {
  return new Promise((resolve,reject) => {
    const n = ++id;
    const timer = setTimeout(()=>{waiting.delete(n); reject(Error(method+' timed out'));},20000);
    waiting.set(n,{resolve,reject,timer}); ws.send(JSON.stringify({id:n,method,params}));
  });
}
async function evaluate(expression) {
  const r = await cdp('Runtime.evaluate',{expression,returnByValue:true,awaitPromise:true});
  if (r.exceptionDetails) throw Error(JSON.stringify(r.exceptionDetails));
  return r.result.value;
}
try {
  let target;
  for(let n=0;n<100;n++) {
    try { target=(await (await fetch(`http://127.0.0.1:${debugPort}/json/list`)).json()).find(t=>t.type==='page'&&t.url.startsWith('https://everglow-1c6db.web.app/')); if(target)break; }catch{}
    await delay(200);
  }
  assert(target,'live Everglow must open');
  ws = new WebSocket(target.webSocketDebuggerUrl);
  await new Promise((r,j)=>{
    const timer=setTimeout(()=>j(Error('WebSocket connect timed out')),10000);
    ws.addEventListener('open',()=>{clearTimeout(timer);r();},{once:true});
    ws.addEventListener('error',e=>{clearTimeout(timer);j(e.error||Error('WebSocket error'));},{once:true});
  });
  ws.addEventListener('message', e=>{
    const m=JSON.parse(e.data), w=waiting.get(m.id);
    if(m.method==='Runtime.exceptionThrown')errors.push(m.params.exceptionDetails.text);
    if(w){clearTimeout(w.timer);waiting.delete(m.id);m.error?w.reject(Error(JSON.stringify(m.error))):w.resolve(m.result);}
  });
  await cdp('Runtime.enable');
  await cdp('Page.enable');
  // The live app is React (Vite): #root shows a boot splash until the bundle mounts.
  const rootRendered = "!!document.getElementById('root') && !document.querySelector('.eg-boot') && document.getElementById('root').childElementCount > 0";
  for(let n=0;n<120;n++) {
    if(await evaluate(rootRendered))break;
    await delay(500);
  }
  assert(await evaluate(rootRendered),'React app must render');
  await delay(500);
  mkdirSync('evidence',{recursive:true});
  const shot=await cdp('Page.captureScreenshot',{format:'png'});
  writeFileSync('evidence/live-login.png',Buffer.from(shot.data,'base64'));
  const proof=await evaluate("({url:location.href,rootRendered:!!document.getElementById('root') && !document.querySelector('.eg-boot'),text:document.body.innerText.slice(0,2500)})");
  assert(proof.url.startsWith('https://everglow-1c6db.web.app/'));
  assert(proof.text.trim().length > 0, 'live startup must render visible text');
  writeFileSync('evidence/live-startup.json',JSON.stringify({...proof,errors,checkedAt:new Date().toISOString()},null,2));
  console.log(JSON.stringify(proof));
}finally{
  ws?.close();
  if (spawnError) throw spawnError;
  child.kill();
  // Escalate if the app ignores termination so a hung child never holds CI.
  const killTimer = setTimeout(() => { try { child.kill('SIGKILL'); } catch {} }, 5000);
  killTimer.unref?.();
}
