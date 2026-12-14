import { spawn, execFileSync } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { resolve } from 'node:path';
import assert from 'node:assert/strict';
const debugPort = Number(process.env.EVERGLOW_VERIFY_DEBUG_PORT || 18766);
const exePath = resolve(process.env.DESKTOP_EXE || 'src-tauri/target/debug/everglow-desktop.exe');
assert(existsSync(exePath), `desktop exe is missing: ${exePath} (set DESKTOP_EXE or build first)`);
// Audit L-3: --verify-live now also requires EVERGLOW_VERIFY_DATA_DIR so the
// argv flag alone cannot expose the debug port. Use an isolated temp dir
// (a live profile still needs a writable data dir).
const harnessCreatedVerifyDir = !process.env.EVERGLOW_VERIFY_DATA_DIR;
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
  // Audit F2: wall-clock deadline like `waitForDebuggerExit` above — the
  // old 100-iteration count could burn ~12 minutes against a wedged
  // endpoint. ~20 s nominal budget (100 × 200 ms pacing), unchanged when
  // healthy.
  const targetDeadline = Date.now() + 20000;
  do {
    // Audit F17: mirror test-desktop.mjs — fail fast on a late spawn error
    // instead of burning the full poll budget on a misleading timeout.
    if (spawnError) throw Error(`Cannot launch verification app: ${spawnError.message}`);
    try { target=(await (await fetch(`http://127.0.0.1:${debugPort}/json/list`, { signal: AbortSignal.timeout(5000) })).json()).find(t=>t.type==='page'&&t.url.startsWith('https://everglow-1c6db.web.app/')); if(target)break; }catch{}
    if (Date.now() >= targetDeadline) break;
    await delay(200);
  } while (Date.now() < targetDeadline);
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
  // Audit F2: wall-clock deadline — the old 120-iteration count could burn
  // ~41 minutes (120 × up-to-20 s CDP timeouts), exceeding the 20-minute
  // `desktop-live` job timeout. ~60 s nominal budget (120 × 500 ms pacing),
  // unchanged when healthy.
  const renderDeadline = Date.now() + 60000;
  do {
    // A poll can land mid-navigation and throw (execution context destroyed);
    // keep waiting instead of failing the smoke on a transient.
    try { if(await evaluate(rootRendered))break; }catch{}
    if (Date.now() >= renderDeadline) break;
    await delay(500);
  } while (Date.now() < renderDeadline);
  // Review F11: a final poll landing mid-navigation can throw a raw CDP
  // "context destroyed" instead of the intended assertion — wrap it so a
  // wedged page fails with the render diagnosis, not a transport error.
  let rendered = false;
  try { rendered = await evaluate(rootRendered); } catch {}
  assert(rendered,'React app must render');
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
  // Review F11: clear outstanding CDP timers so a wedged page cannot keep
  // the process alive until they fire (the 20 s CDP timeouts otherwise
  // pin the harness after cleanup).
  for (const waiter of waiting.values()) clearTimeout(waiter.timer);
  waiting.clear();
  ws?.close();
  // Kill first so a spawn error never skips cleanup. Audit P2 follow-up:
  // tree-kill the whole WebView2 process tree (like test-desktop.mjs)
  // instead of killing only the parent — grandchildren used to rely on
  // parent-death cleanup and could linger. Then await a short grace
  // period so the taskkill cannot be skipped by an empty event loop.
  // A spawn error is reported on stderr afterwards but never rethrown
  // here: throwing inside `finally` would replace (mask) any in-flight
  // assertion failure from the try block.
  try {
    if (child.exitCode === null && child.pid !== undefined) {
      execFileSync('taskkill', ['/PID', String(child.pid), '/T', '/F'], { windowsHide: true, stdio: 'ignore', timeout: 30_000 });
    }
  } catch {}
  await delay(500);
  try { if (child.exitCode === null) child.kill('SIGKILL'); } catch {}
  // Audit P2 follow-up: remove the harness-created temp profile dir
  // (an env-provided dir is the caller's to keep). Wrapped so a locked
  // file (antivirus/module unloading) never throws inside `finally`.
  if (harnessCreatedVerifyDir) {
    try { rmSync(verifyDataDir, { recursive: true, force: true }); } catch (err) { console.error(`cleanup: could not remove ${verifyDataDir}: ${err.message}`); }
  }
  if (spawnError) console.error(`verify-live: spawn failed: ${spawnError.message}`);
}
