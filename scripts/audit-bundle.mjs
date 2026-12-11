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
// installer, so a `--check` pass cannot prove the shipped tree is complete
// (the allowlist must keep the 8 root HTML pages). The retained
// `rulesets/regex/` + `rulesets/scripting/scriptlet/` trees are inert for
// disabled ids (scripting-manager fetches only enabled ids) and are kept
// intentionally rather than enumerated per-file.
import { existsSync, readdirSync, statSync } from 'node:fs';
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
}
