// Headless check of the calculator page's engine: the wasm build must walk
// through the first-run setup and land on exactly the pixels the native build
// is pinned to (crates/prime-core/tests/calculator.rs), then compute 1+2, keep
// its disk, and hold real time.
//
//   node web/calculator-check.mjs [--shots=DIR]

import { readFile, writeFile } from 'node:fs/promises';
import { instantiateWasm } from './machine.js';
import { Calculator, KEYCODES, Statistics, TOUCH } from './calculator-runtime.js';

const file = async (path) => new Uint8Array(await readFile(new URL(path, import.meta.url)));
const shots = process.argv.find((a) => a.startsWith('--shots='))?.slice(8);
let failed = 0;
function check(name, ok, detail = '') {
  console.log(`${ok ? 'ok    ' : 'FAILED'} ${name}${detail ? ` — ${detail}` : ''}`);
  if (!ok) failed += 1;
}

const native = await readFile(new URL('../crates/prime-core/tests/calculator.rs', import.meta.url), 'utf8');
const runtime = await readFile(new URL('./calculator.js', import.meta.url), 'utf8');
const html = await readFile(new URL('./index.html', import.meta.url), 'utf8');
const ids = [...runtime.matchAll(/\$\('([A-Za-z0-9_]+)'\)/g)].map((m) => m[1]);
const missing = ids.filter((id) => !html.includes(`id="${id}"`));
check('index.html has every element calculator.js uses', ids.length > 0 && !missing.length, missing.join(', '));
const skin = await readFile(new URL('./assets/skin.primeskin', import.meta.url), 'utf8');
const skinCodes = [...skin.matchAll(/<key code="(\d+)"/g)].map((m) => Number(m[1]));
check('every skin key has a firmware keycode',
  skinCodes.length === KEYCODES.length && skinCodes.every((c) => KEYCODES[c] > 0) && new Set(KEYCODES).size === KEYCODES.length,
  `${skinCodes.length} keys`);

const machine = await instantiateWasm(await file('./prime_wasm.wasm'));
machine.attachDisk(await file('./disk.bin'));
const calc = new Calculator(machine, await file('../firmware/armfir-2025-15270.elf'));
const { ex } = machine;
// The native screens are pinned at 10 MIPS. Translated code must land on them too.
calc.chooseSpeed(10);
const advance = (ms) => { calc.advance(ms); calc.translator.compileNow(); };

/** Same hash as `screen()` in the native test: FNV-1a 64 below the title bar. */
async function screen(name) {
  const lcd = machine.syncActiveLcd();
  const start = ex.prime_ram_ptr() + (lcd.addr - machine.base);
  const pixels = machine.heap().slice(start, start + 320 * 240 * 4);
  if (shots) await writeFile(`${shots}/${name}.raw`, pixels);
  let hash = 0xcbf29ce484222325n;
  for (const byte of pixels.subarray(20 * 320 * 4)) hash = BigInt.asUintN(64, (hash ^ BigInt(byte)) * 0x100000001b3n);
  return hash;
}
const touch = (x, y, phase, ms) => { calc.touch(x, y, phase); advance(ms); };
const press = (code) => { calc.key(code, true); advance(100); calc.key(code, false); advance(100); };

advance(3000);
for (let i = 0; i <= 10; i += 1) touch(160 + 15 * i, 120, i ? TOUCH.move : TOUCH.begin, 30);
touch(310, 120, TOUCH.end, 100);
advance(1000);
const language = await screen('language');
for (let i = 0; i < 4; i += 1) {
  touch(295, 230, TOUCH.begin, 30);
  touch(295, 230, TOUCH.end, 100);
  advance(1000);
}
const home = await screen('home');
check('first-run setup ends on the native screens', native.includes(`${language}`) && native.includes(`${home}`),
  `${language}, ${home}`);
check('it got there with translated code', ex.prime_jit_regions() > 100, `${ex.prime_jit_regions()} pieces`);

const version = ex.prime_disk_version();
for (const key of [42, 50, 43, 30]) press(key); // 1 + 2 Enter
advance(1000);
check('1+2 changes the screen', (await screen('sum')) !== home);

// A saved drive must bring the calculator back without the setup.
press(5);
const saved = machine.saveDisk();
console.log(`disk   : version ${version} -> ${ex.prime_disk_version()}, drive C ${saved.length} bytes`);
check('a damaged save is refused', !machine.restoreDisk(saved.slice(0, -1)) && !machine.restoreDisk(new Uint8Array()));
check('a save is accepted', machine.restoreDisk(saved));
calc.restart();
calc.advance(3000);
check('after a reset it skips the setup and is still in English', (await screen('after-reset')) === home);

const clock = () => Number(ex.prime_clock_ms());
let jump = 0;
for (const mips of [400, 25, 200, 10]) {
  const before = clock();
  calc.chooseSpeed(mips);
  jump = Math.max(jump, Math.abs(clock() - before));
  advance(500);
  jump = Math.max(jump, Math.abs(clock() - before - 500));
}
check('the clock runs evenly through speed changes', jump <= 2, `off by at most ${jump} ms`);

calc.chooseSpeed(null);
calc.restart();
const stats = new Statistics();
const until = performance.now() + 3000;
while (performance.now() < until) {
  stats.add(calc.frame(), false);
  await new Promise((done) => setTimeout(done, 4));
}
const result = stats.take();
check('it runs in real time', result.clock > 0.9,
  `host ${calc.hostMips.toFixed(1)} MIPS, emulated ${calc.mips} MIPS, clock ${(result.clock * 100).toFixed(0)}%`);
check('the machine is alive', calc.alive);
process.exitCode = failed ? 1 : 0;
