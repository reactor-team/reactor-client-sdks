#!/usr/bin/env node
// Type-checks every project under examples/ against the SDK built in this
// checkout. Each example is its own Vite app with its own package.json and
// tsconfig.json, which the SDK's `type-check` never reads, so without this a
// renamed or removed public API would leave the examples broken unnoticed.
//
// Every example depends on `@reactor-team/js-sdk` as `file:../..`, so `npm ci`
// links it to this package rather than installing a release from npm, and the
// types it sees are this checkout's `dist/index.d.ts`. Build the SDK first
// (`mise run build:js`); without `dist/` every example fails to resolve it.
//
// Runs every example even after one fails, then names each one that failed.
import { existsSync, readdirSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const sdkRoot = join(dirname(fileURLToPath(import.meta.url)), '..');
const examplesRoot = join(sdkRoot, 'examples');

if (!existsSync(join(sdkRoot, 'dist', 'index.d.ts'))) {
  console.error('sdks/js/dist/index.d.ts is missing: run `mise run build:wasm` and `mise run build:js` first.');
  process.exit(1);
}

const examples = readdirSync(examplesRoot, { withFileTypes: true })
  .filter((entry) => entry.isDirectory() && existsSync(join(examplesRoot, entry.name, 'tsconfig.json')))
  .map((entry) => entry.name)
  .sort();

if (examples.length === 0) {
  console.error(`no example with a tsconfig.json under ${examplesRoot}`);
  process.exit(1);
}

/** Runs `command` in `cwd`, streaming its output, and reports whether it passed. */
function run(cwd, command, args) {
  const result = spawnSync(command, args, { cwd, stdio: 'inherit' });

  if (result.error) {
    console.error(`could not run ${command}: ${result.error.message}`);
  } else if (result.signal) {
    console.error(`${command} was killed by ${result.signal}`);
  }

  return result.status === 0;
}

const failed = [];

for (const name of examples) {
  const dir = join(examplesRoot, name);

  console.log(`\n── examples/${name}`);
  const ok =
    run(dir, 'npm', ['ci', '--no-audit', '--no-fund', '--loglevel=error']) &&
    run(dir, 'npx', ['--no-install', 'tsc', '--noEmit', '-p', '.']);

  if (!ok) {
    failed.push(name);
  }
}

if (failed.length > 0) {
  console.error(`\n${failed.length} of ${examples.length} examples failed the type check:`);
  for (const name of failed) {
    console.error(`  examples/${name}`);
  }
  process.exit(1);
}

console.log(`\nAll ${examples.length} examples type-check against this SDK build.`);
