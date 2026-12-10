// Speed of the wasm build on the same work as the native benchmark, with the
// same fingerprint of the complete machine after each phase:
//
//   cargo run --offline --release -p prime-core --example bench
//   node web/bench.mjs [--reference | --interpret]
//
// --reference uses prime_run, --interpret prime_run_fast without translation.

import { readFile, readdir } from 'node:fs/promises';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { instantiateWasm, Translator } from './machine.js';

const here = fileURLToPath(new URL('.', import.meta.url));

/** The committed disk with its settings, which disk.bin leaves out. */
async function packDisk(root) {
  const parts = [Buffer.from('PRIMEDSK')];
  const size = (n) => { const b = Buffer.alloc(4); b.writeUInt32LE(n); return b; };
  async function add(folder, path) {
    const entries = await readdir(folder, { withFileTypes: true });
    for (const entry of entries) {
      if (!path && (!entry.isDirectory() || entry.name.length > 2)) continue;
      const name = path ? `${path}\\${entry.name}` : `${entry.name[0]}:`;
      const bytes = entry.isDirectory() ? Buffer.alloc(0) : await readFile(join(folder, entry.name));
      const encoded = Buffer.from(name);
      parts.push(Buffer.from([entry.isDirectory() ? 0 : 1]), size(encoded.length), encoded, size(bytes.length), bytes);
      if (entry.isDirectory()) await add(join(folder, entry.name), name);
    }
  }
  await add(root, '');
  return new Uint8Array(Buffer.concat(parts));
}

const STEPS_PER_MS = 20_000;
const machine = await instantiateWasm(await readFile(join(here, 'prime_wasm.wasm')));
const { ex } = machine;
machine.attachDisk(await packDisk(join(here, '../workspace')));
machine.loadImage(await readFile(join(here, '../firmware/armfir-2025-15270.elf')));
ex.prime_set_steps_per_tick(1600);
const reference = process.argv.includes('--reference');
const translator = reference || process.argv.includes('--interpret') ? null : new Translator(machine);
const step = reference ? ex.prime_run : ex.prime_run_fast;

let compiling = 0;
function run(ms) {
  for (let i = 0; i < ms; i += 10) {
    if (step(10 * STEPS_PER_MS) !== 0) throw new Error(`fault at ${(ex.prime_pc() >>> 0).toString(16)}`);
    if (translator) {
      const start = performance.now();
      translator.compileNow();
      compiling += performance.now() - start;
    }
  }
}
function press(keys) {
  for (const key of keys) {
    for (const down of [1, 0]) {
      if (!ex.prime_send_key(key, down)) throw new Error('queue full');
      run(100);
    }
  }
  run(2000);
}

const phases = [
  ['boot', () => run(3000)],
  ['2^9999 in CAS', () => press([181, 90, 70, 83, 83, 83, 83, 13])],
  ['library', () => press([177])],
  ['function app', () => press([13, 145, 71, 68, 13])],
  ['plot and zoom', () => { for (const key of [178, 185, 185, 183, 183, 185, 183]) press([key]); }],
];
if (process.argv.includes('--again')) for (let i = 2; i < (process.argv.includes("--long") ? 30 : 6); i += 1) phases.push([`zoom ${i}`, phases[4][1]]);
const busy = () => Number(ex.prime_instructions() - ex.prime_idle_steps());
let total = 0;
let time = 0;
for (const [name, phase] of phases) {
  const before = busy();
  const start = performance.now();
  compiling = 0;
  phase();
  const ms = performance.now() - start;
  const ran = busy() - before;
  total += ran;
  time += ms;
  const hash = BigInt.asUintN(64, ex.prime_fingerprint()).toString(16).padStart(16, '0');
  console.log(`${name.padEnd(14)} ${(ran / 1e6).toFixed(1).padStart(7)} M  ${ms.toFixed(0).padStart(6)} ms  ${(ran / ms / 1000).toFixed(1).padStart(6)} MIPS  ${hash}`
    + (translator ? `  ${ex.prime_jit_regions()} regions, ${(translator.bytes / 1024).toFixed(0)} KB, ${compiling.toFixed(0)} ms compiling` : ''));
}
console.log(`total          ${(total / 1e6).toFixed(1).padStart(7)} M  ${time.toFixed(0).padStart(6)} ms  ${(total / time / 1000).toFixed(1).padStart(6)} MIPS`);
