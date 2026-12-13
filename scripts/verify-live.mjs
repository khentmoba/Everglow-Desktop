import { spawn } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { resolve } from 'node:path';
import assert from 'node:assert/strict';
const debugPort = Number(process.env.EVERGLOW_VERIFY_DEBUG_PORT || 18766);
const exePath = resolve(process.env.DESKTOP_EXE || 'src-tauri/target/debug/everglow-desktop.exe');
assert(existsSync(exePath), `desktop exe is missing: ${exePath} (set DESKTOP_EXE or build first)`);
// Audit L-3: --verify-live now also requires EVERGLOW_VERIFY_DATA_DIR so the
// argv flag alone cannot expose the debug port. Use an isolated temp dir
// (a live profile still needs a writable data dir).
const verifyDataDir = process.env.EVERGLOW_VERIFY_DATA_DIR || mkdtempSync(resolve(tmpdir(), 'everglow-verify-live-'));
mkdirSync(verifyDataDir, { recursive: true });
// Same guard as test-desktop.mjs: a leftover --verify-live process from a
// killed manual run would answer on this port and get tested instead of the
// one spawned below. Poll until connection-refused (bounded) before spawning.
async function waitForDebuggerExit() {
  // Audit D5: wall-clock deadline like test-desktop.mjs's `until` —
  // iteration counting (100 × up-to-5 s fetch) could burn ~8 minutes.
  const deadline = Date.now() + 10000;
  do {
    try { await fetch(`http://127.0.0.1:${debugPort}/json/version`, { signal: AbortSignal.timeout(5000) }); } catch { return; }
    if (Date.now() >= deadline) break;
    await new Promise(r => setTimeout(r, 100));
  } while (Date.now() < deadline);
  assert.fail(`Verification debug port ${debugPort} is still in use`);
}
await waitForDebuggerExit();
const child = spawn(exePath, ['--verify-live'], { stdio: 'inherit', env: { ...process.env, EVERGLOW_VERIFY_DATA_DIR: verifyDataDir } });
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
  // Audit follow-up: wall-clock deadline like the render poll below — an
  // iteration-count bound (100 × up-to-5 s abort fetches) could burn ~8
  // minutes on a wedged debug endpoint instead of the intended ~20 s.
  const targetDeadline = Date.now() + 20000;
  while (Date.now() < targetDeadline) {
    // Audit F17: mirror test-desktop.mjs — fail fast on a late spawn error
    // instead of burning the full poll budget on a misleading timeout.
    if (spawnError) throw Error(`Cannot launch verification app: ${spawnError.message}`);
    try { target=(await (await fetch(`http://127.0.0.1:${debugPort}/json/list`, { signal: AbortSignal.timeout(5000) })).json()).find(t=>t.type==='page'&&t.url.startsWith('https://everglow-1c6db.web.app/')); if(target)break; }catch{}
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
  // Audit follow-up: wall-clock deadline like test-desktop.mjs's `until` —
  // counting iterations (120 × up-to-20 s CDP timeout) could burn ~40
  // minutes on a hung page instead of the intended ~60 s.
  const renderDeadline = Date.now() + 60000;
  let rendered = false;
  while (Date.now() < renderDeadline) {
    // A poll can land mid-navigation and throw (execution context destroyed);
    // keep waiting instead of failing the smoke on a transient.
    try { if(await evaluate(rootRendered)){ rendered = true; break; } }catch{}
    await delay(500);
  }
  if (!rendered) assert(await evaluate(rootRendered),'React app must render');
  await delay(500);
  // Evidence goes to a temp dir (like test-desktop.mjs), never the repo:
  // tracked evidence/ screenshots must not churn on every local run.
  const evidenceDir = process.env.EVERGLOW_EVIDENCE_DIR || mkdtempSync(resolve(tmpdir(), 'everglow-live-evidence-'));
  mkdirSync(evidenceDir, { recursive: true });
  const shot = await cdp('Page.captureScreenshot', { format: 'png' });
  writeFileSync(resolve(evidenceDir, 'live-login.png'), Buffer.from(shot.data, 'base64'));
  const proof = await evaluate("({url:location.href,rootRendered:!!document.getElementById('root') && !document.querySelector('.eg-boot'),text:document.body.innerText.slice(0,2500)})");
  assert(proof.url.startsWith('https://everglow-1c6db.web.app/'));
  assert(proof.text.trim().length > 0, 'live startup must render visible text');
  writeFileSync(resolve(evidenceDir, 'live-startup.json'), JSON.stringify({ ...proof, errors, checkedAt: new Date().toISOString() }, null, 2));
  // A startup that throws during boot must fail the smoke check, not just be recorded (R7).
  assert(errors.length === 0, `live startup threw ${errors.length} page exception(s): ${errors.join(' | ')}`);
  console.log(JSON.stringify(proof));
} finally {
  ws?.close();
  // Kill first so a spawn error never skips cleanup, then await a short
  // grace period so the SIGKILL escalation cannot be skipped by an empty
  // event loop. A spawn error is reported on stderr afterwards but never
  // rethrown here: throwing inside `finally` would replace (mask) any
  // in-flight assertion failure from the try block.
  try { child.kill(); } catch {}
  await delay(500);
  try { if (child.exitCode === null) child.kill('SIGKILL'); } catch {}
  if (spawnError) console.error(`verify-live: spawn failed: ${spawnError.message}`);
}
