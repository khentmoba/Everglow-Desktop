// Reports what the installer actually ships from vendor/ubol, by top-level area.
// Informational in CI; run locally before vendoring a new uBOL build.
// `--check` gates on a size/file-count budget so bundle growth fails CI
// instead of shipping unnoticed (audit L-2).
//
// Vendoring cadence (audit F5): the bundled uBOL extension is frozen at
// vendoring time — its cosmetic/scriptlet layer only updates when this tree
// is re-vendored, while the native list layer refreshes daily. Re-vendor at
// least with every minor release; `extension.rs` logs the bundled version at
// startup so staleness is diagnosable. Pruning below keeps only the six
// enabled rulesets (Complete mode is the default and there is no UI to
// enable regional lists), `_locales/en|en_GB`, and the filter-lists flag
// assets; never-bundle `_metadata/` (runtime-generated, gitignored).
// Audit D2/D7: this script counts disk files, not shipped resources —
// tauri.conf.json's `resources` allowlist decides what reaches the
// installer, so the budget check alone cannot prove the shipped tree is
// complete (the allowlist must keep the 8 root HTML pages). The retained
// `rulesets/regex/` + `rulesets/scripting/scriptlet/` trees are inert for
// disabled ids (scripting-manager fetches only enabled ids) and are kept
// intentionally rather than enumerated per-file.
//
// Audit follow-up F1: `--check` also verifies that allowlist, so a
// re-vendor adding/renaming a manifest-referenced file fails CI instead of
// shipping an installer whose extension cannot load. The check is rooted in
// `manifest.json` references (declarativeNetRequest rule paths, background
// service worker, popup/options pages, icons, managed schema,
// web_accessible_resources), plus every `js/`/`css/`/`img/` file — they are
// fetched by the background script by path, so one missing file breaks the
// extension the same way. Only `_locales/en|en_GB` and the
// `rulesets/regex`/`scripting/scriptlet` trees keep their directory-glob
// coverage (en locale is load-critical; regional trees are inert).
import { existsSync, readFileSync, readdirSync, statSync } from 'node:fs';
import { join, relative, sep } from 'node:path';

// Budget measured on the pruned bundle (defaults only — audit F4):
// 334 files / 15.99 MB after pruning disabled regional rulesets, non-en
// locales, and flag images (was 867 files / 30.41 MB). Bump only alongside
// a deliberate vendoring change.
const MAX_FILES = 348;
const MAX_BYTES = 17 * 1024 * 1024;

const root = 'vendor/ubol';
if (!existsSync(root)) {
  console.error(`${root} is missing; run from the repository root after checkout.`);
  process.exit(1);
}

const files = [];
const walk = dir => {
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const path = join(dir, entry.name);
    if (entry.isDirectory()) walk(path);
    else if (entry.isFile()) files.push({ path: relative(root, path), size: statSync(path).size });
  }
};
walk(root);

const byTop = new Map();
for (const file of files) {
  const [top] = file.path.split(sep);
  const bucket = byTop.get(top) ?? { bytes: 0, files: 0 };
  bucket.bytes += file.size;
  bucket.files += 1;
  byTop.set(top, bucket);
}
const totalBytes = files.reduce((sum, file) => sum + file.size, 0);
const mb = bytes => (bytes / 1024 / 1024).toFixed(2);
const areas = [...byTop.entries()]
  .map(([name, { bytes, files: count }]) => ({ name, bytes, files: count }))
  .sort((a, b) => b.bytes - a.bytes);
const largest = [...files].sort((a, b) => b.size - a.size).slice(0, 10);
const generatedDir = join(root, '_metadata', 'generated_indexed_rulesets');
const generatedPresent = existsSync(generatedDir);

if (process.argv.includes('--json')) {
  console.log(JSON.stringify({ root, files: files.length, totalBytes, generatedPresent, areas, largest }, null, 2));
} else {
  console.log(`Bundled extension: ${root} (${files.length} files, ${mb(totalBytes)} MB)`);
  for (const area of areas) console.log(`  ${area.name}: ${mb(area.bytes)} MB (${area.files} files)`);
  console.log('Largest files:');
  for (const file of largest) console.log(`  ${mb(file.size)} MB  ${file.path.split(sep).join('/')}`);
  if (generatedPresent) {
    console.log('warning: _metadata/generated_indexed_rulesets is present (runtime-generated cache; gitignored, regenerated on first run).');
  }
}

// Audit follow-up F1: manifest-rooted coverage of the tauri.conf.json
// `resources` allowlist. Every path the manifest references (plus every
// js/css/img file the background fetches by path) must resolve through the
// allowlist to a file that exists on disk — otherwise the shipped tree is
// incomplete even when the budget above passes. Directory globs expand
// against the paths actually on disk (the same set `files` holds), so the
// check is exact, not an approximation of Tauri's glob semantics. The one
// simplification: `*` matches a single path segment only, never spanning
// `/`, which is the shape every glob here takes.
function expandPattern(pattern, corpus) {
  const segments = pattern.split('/');
  const matchFrom = (pathSegments, pi) => {
    if (pi === segments.length) return pathSegments.length === 0;
    const head = segments[pi];
    if (pi === segments.length - 1 && head === '**') return true;
    if (head === '**') {
      for (let skip = 0; skip <= pathSegments.length; skip++) {
        if (matchFrom(pathSegments.slice(skip), pi + 1)) return true;
      }
      return false;
    }
    if (pathSegments.length === 0) return false;
    if (!head.includes('*')) return head === pathSegments[0] && matchFrom(pathSegments.slice(1), pi + 1);
    const regex = new RegExp('^' + head.split('*').map(part => part.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')).join('[^/]*') + '$');
    return regex.test(pathSegments[0]) && matchFrom(pathSegments.slice(1), pi + 1);
  };
  return corpus.filter(path => matchFrom(path.split('/'), 0));
}

function manifestRequiredFiles() {
  const manifest = JSON.parse(readFileSync(join(root, 'manifest.json'), 'utf8'));
  const required = new Set();
  const add = path => {
    if (typeof path === 'string' && path) required.add(path.replace(/^\//, ''));
  };
  for (const rule of manifest.declarative_net_request?.rule_resources ?? []) add(rule.path);
  add(manifest.background?.service_worker);
  add(manifest.action?.default_popup);
  add(manifest.options_page);
  add(manifest.storage?.managed_schema);
  for (const icon of Object.values(manifest.icons ?? {})) add(icon);
  for (const icon of Object.values(manifest.action?.default_icon ?? {})) add(icon);
  for (const entry of manifest.web_accessible_resources ?? []) {
    for (const resource of entry.resources ?? []) add(resource);
  }
  // Runtime-fetched asset trees (review D3): the background loads these by
  // path, so a missing file under them breaks the extension exactly like a
  // missing manifest path. `lib/` is imported by `js/` by relative path
  // (e.g. `js/static-filtering-parser.js` -> `../lib/csstree/css-tree.js`),
  // so it is load-critical too. `desktop-ready.html`/`desktop-ready.js` are
  // not manifest-referenced either, but the Rust protection handshake
  // navigates to them (`extension.rs` wait_for_protection), so they are
  // required as well.
  add('desktop-ready.html');
  add('desktop-ready.js');
  for (const file of files) {
    const [top] = file.path.split(sep);
    if (top === 'js' || top === 'css' || top === 'img' || top === 'lib') required.add(file.path.split(sep).join('/'));
  }
  return [...required];
}

function checkManifestCoverage() {
  const config = JSON.parse(readFileSync('src-tauri/tauri.conf.json', 'utf8'));
  const resources = config.bundle?.resources ?? {};
  const corpus = files.map(file => file.path.split(sep).join('/'));
  const shipped = new Set();
  // Extension-relative form: drop the `ubol/` tree prefix and trailing `/`.
  const stripTree = path => path.replace(/^ubol\//, '').replace(/\/$/, '');
  // Bundler semantics (tauri-utils `resources.rs`, `resource_from_path`):
  // a directory source preserves the tail under the destination; a glob
  // source lands by basename under the destination; a LITERAL FILE source
  // treats the destination as the COMPLETE target path — the bundler does
  // NOT append the basename. (Its own source TODO calls the directory form
  // a confusing special case: `{ "README.md": "./folder/" }` copies to
  // `$RESOURCE/folder`, not `$RESOURCE/folder/README.md`.) Modeling literal
  // destinations as directories masked a real defect: six `rulesets/main/*`
  // entries all targeted `ubol/rulesets/main/`, so NSIS placed one file
  // named `main` and the other five never shipped. Track collisions: two
  // entries landing on one target is the defect class, not coverage luck.
  const collisions = [];
  const addShipped = (target, source) => {
    if (shipped.has(target)) collisions.push(`${target} (from ${source})`);
    shipped.add(target);
  };
  for (const [source, destination] of Object.entries(resources)) {
    // Keys are relative to src-tauri/: `../vendor/ubol/...` -> `...`
    // relative to vendor/ubol (the corpus root).
    const src = source.replace(/^\.\.\//, '').replace(/^vendor\/ubol\//, '');
    const rawDest = destination ?? '';
    const dest = stripTree(rawDest);
    if (src.endsWith('/')) {
      // Directory entry: every file below it ships, tail preserved
      // (`js/` -> `ubol/js/` keeps `js/<tail>`).
      for (const path of corpus) {
        if (path.startsWith(src)) {
          const tail = path.slice(src.length);
          addShipped(dest ? `${dest}/${tail}` : tail, src);
        }
      }
    } else if (src.includes('*')) {
      // Glob into a directory destination (`rulesets/*.json` ->
      // `ubol/rulesets/`): matched files land flat by basename.
      for (const matched of expandPattern(src, corpus)) {
        const tail = matched.split('/').pop();
        addShipped(dest ? `${dest}/${tail}` : tail, src);
      }
    } else if (corpus.includes(src)) {
      // Literal file: the destination IS the target path. A trailing `/`
      // makes every sibling collide on one path — fail loudly below.
      addShipped(dest, src);
    } else {
      // Review F8: a literal (non-glob, non-directory) entry whose source
      // is not on disk used to add nothing and raise nothing — a typo'd
      // literal for a non-manifest file shipped nothing while `--check`
      // passed. Fail loudly here; the installer test's full-tree compare
      // is a backstop, not the gate.
      console.error(
        `Bundled extension resource source does not exist (audit F8): ${source} (resolved: ${src}). ` +
          'Fix the entry in src-tauri/tauri.conf.json or remove it — a literal resource that is not on disk ships nothing.'
      );
      process.exit(1);
    }
  }
  if (collisions.length > 0) {
    console.error(
      `Bundled extension resources collide on the same bundle target (audit F1): ${collisions.join(', ')}. ` +
        'Tauri copies a literal-file resource to its destination verbatim (no basename appended), so each literal entry needs its full target path in tauri.conf.json.'
    );
    process.exit(1);
  }
  const required = manifestRequiredFiles();
  const missing = required.filter(path => !shipped.has(path));
  if (missing.length > 0) {
    console.error(
      `Bundled extension resources are not covered by tauri.conf.json (audit F1): ${missing.join(', ')}. ` +
        'Add them to the `resources` allowlist in src-tauri/tauri.conf.json with the vendoring change.'
    );
    process.exit(1);
  }
  console.log(`Bundle resources cover all ${required.length} manifest-required files.`);
}

if (process.argv.includes('--check')) {
  // Review D2: the gitignored, runtime-generated
  // `_metadata/generated_indexed_rulesets` is not shipped (regenerated on
  // first run from the tracked rulesets), so it must not count against the
  // budget — otherwise --check false-trips on any dev machine that has run
  // the app. The informational warning above still flags its presence.
  const generatedPrefix = ['_metadata', 'generated_indexed_rulesets'].join(sep) + sep;
  const shipped = files.filter(file => !file.path.startsWith(generatedPrefix));
  const shippedBytes = shipped.reduce((sum, file) => sum + file.size, 0);
  const overFiles = shipped.length > MAX_FILES;
  const overBytes = shippedBytes > MAX_BYTES;
  if (overFiles || overBytes) {
    console.error(
      `Bundle budget exceeded: ${shipped.length} files (max ${MAX_FILES}), ${mb(shippedBytes)} MB (max ${mb(MAX_BYTES)} MB). ` +
        'Prune unneeded rulesets or raise the budget in scripts/audit-bundle.mjs with the vendoring change.'
    );
    process.exit(1);
  }
  console.log(`Bundle within budget: ${shipped.length} files, ${mb(shippedBytes)} MB.`);
  checkManifestCoverage();
}
