// Reports what the installer actually ships from vendor/ubol, by top-level area.
// Informational in CI; run locally before vendoring a new uBOL build.
import { existsSync, readdirSync, statSync } from 'node:fs';
import { join, relative, sep } from 'node:path';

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
