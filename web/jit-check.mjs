// Translated code against the reference interpreter, on random programs that
// do what compilers do not: every shift and flag combination, unaligned and
// wild addresses, stack pointers that need repair, stores into code.
//
//   node web/jit-check.mjs [PROGRAMS] [SEED]

import { readFile } from 'node:fs/promises';
import { Translator, instantiateWasm } from './machine.js';

const programs = Number(process.argv[2] ?? 300);
const firstSeed = Number(process.argv[3] ?? 1);
const BASE = 0x30600000;
const DATA = 16 << 20; // offset of the data the programs work on
const AL = 0xe;

/** Small deterministic generator (mulberry32). */
function random(seed) {
  let a = seed * 0x9e3779b9;
  const next = () => {
    a = (a + 0x6d2b79f5) | 0;
    let t = Math.imul(a ^ (a >>> 15), 1 | a);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return (t ^ (t >>> 14)) >>> 0;
  };
  const below = (n) => next() % n;
  return { next, below, chance: (p) => below(1000) < p * 1000, pick: (list) => list[below(list.length)] };
}

/**
 * One random instruction. r0 to r9 and r14 are fair game, r10 and r11 point at
 * data, r12 counts the loop, r13 is the stack.
 */
function instruction({ next, below, chance, pick }) {
  const cond = (chance(0.3) ? below(14) : AL) << 28;
  const target = () => (chance(0.05) ? 14 : below(10));
  const source = () => (chance(0.05) ? pick([13, 14, 15]) : below(13));
  const plain = () => below(13);
  const pointer = () => pick([10, 11]);
  const flag = (bit, p = 0.5) => (chance(p) ? 1 << bit : 0);
  switch (pick(['data', 'data', 'data', 'data', 'mul', 'long', 'misc', 'word', 'word', 'half', 'half', 'block', 'stack', 'status'])) {
    case 'data': {
      const opcode = below(16);
      const compare = opcode >> 2 === 2;
      const head = cond | (opcode << 21) | (compare ? 1 << 20 : flag(20)) | (source() << 16) | (target() << 12);
      const form = below(3);
      if (form === 0) return head | (1 << 25) | below(4096);
      if (form === 1) return head | (below(32) << 7) | (below(4) << 5) | source();
      return head | (plain() << 8) | (below(4) << 5) | 0x10 | source();
    }
    case 'mul':
      return cond | flag(21) | flag(20) | (target() << 16) | (plain() << 12) | (plain() << 8) | 0x90 | plain();
    case 'long': {
      const lo = below(10);
      return cond | (1 << 23) | flag(22) | flag(21) | flag(20) | (((lo + 1 + below(9)) % 10) << 16) | (lo << 12)
        | (plain() << 8) | 0x90 | plain();
    }
    case 'misc':
      if (chance(0.5)) return cond | 0x016f0f10 | (target() << 12) | plain();
      return cond | 0x01600080 | (target() << 16) | (plain() << 8) | (below(4) << 5) | plain();
    case 'word': {
      const wild = chance(0.1);
      const byRegister = chance(0.3);
      const rn = wild ? below(10) : chance(0.1) ? 15 : pointer();
      const literal = rn === 15;
      const pre = literal ? 1 << 24 : flag(24, 0.7);
      const load = literal ? 1 << 20 : flag(20, 0.6);
      // A register offset: mostly the loop counter, shifted a little.
      const offset = byRegister ? (1 << 25) | (chance(0.1) ? (below(32) << 7) | (below(4) << 5) | below(13) : (below(3) << 7) | 12)
        : below(literal ? 64 : 256);
      return cond | (1 << 26) | pre | flag(23) | flag(22, 0.3) | (literal ? 0 : flag(21, 0.3)) | load | (rn << 16)
        | (target() << 12) | offset;
    }
    case 'half': {
      const kind = 1 + below(3);
      const load = flag(20, 0.6);
      const pair = !load && kind > 1;
      const offset = chance(0.7) ? (1 << 22) | (below(8) << 8) | below(16) : 12;
      return cond | flag(24, 0.7) | flag(23) | flag(21, 0.3) | load | (pointer() << 16)
        | ((pair ? below(5) * 2 : below(10)) << 12) | (kind << 5) | 0x90 | offset;
    }
    case 'block':
      return cond | (4 << 25) | flag(24) | flag(23) | flag(21) | flag(20) | (pointer() << 16) | (next() & 0x43ff) | 1;
    case 'stack':
      if (chance(0.1)) return cond | 0x01a0d000 | plain(); // mov sp, rN
      if (chance(0.1)) return cond | 0x0280d000 | (13 << 16) | below(256); // add sp, sp, #n
      if (chance(0.5)) return cond | 0x052d0004 | (below(10) << 12); // push one
      return cond | 0x049d0004 | (below(10) << 12); // pop one
    default:
      return cond | 0x010f0000 | (below(10) << 12); // mrs rN, cpsr: left to the interpreter
  }
}

function program(seed) {
  const r = random(seed);
  const code = [];
  const branch = (cond, from, to, link = 0) => ((cond << 28) | (5 << 25) | (link << 24) | ((to - from - 2) & 0xffffff)) >>> 0;
  // Registers start from literals behind the code; patched below.
  for (let reg = 0; reg < 13; reg += 1) code.push(0);
  const loop = code.length;
  const size = 8 + r.below(90);
  const calls = [];
  while (code.length < loop + size) {
    if (r.chance(0.06)) {
      code.push((r.below(15) << 28) | (5 << 25) | (1 + r.below(6))); // a short jump forward
    } else if (r.chance(0.04)) {
      calls.push(code.length);
      code.push(0);
    } else {
      code.push(instruction(r));
    }
  }
  for (let i = 0; i < 9; i += 1) code.push(0xe1a00000); // where the jumps land
  code.push(0xe25cc001); // subs r12, r12, #1
  code.push(branch(1, code.length, loop)); // bne loop
  code.push(branch(AL, code.length, code.length)); // b .
  const leaf = code.length; // a function with a loop of its own
  code.push(0xe92d4010, 0xe3a04005); // push {r4, lr}; mov r4, #5
  const inner = code.length;
  for (let i = 0; i < 4; i += 1) code.push(instruction({ ...r, pick: () => 'data' }) & ~0xf000 | 0x1000);
  code.push(0xe2544001, branch(1, code.length + 1, inner)); // subs r4, r4, #1; bne inner
  code.push(r.chance(0.5) ? 0xe8bd8010 : 0xe8bd4010, 0xe12fff1e); // pop {r4, pc} | pop {r4, lr}; bx lr
  for (const at of calls) code[at] = branch(r.chance(0.3) ? r.below(14) : AL, at, leaf, 1);
  const interesting = [0, 1, 31, 32, 33, 255, 0x7fffffff, 0x80000000, 0xffffffff];
  for (let reg = 0; reg < 13; reg += 1) {
    code[reg] = (0xe59f0000 | (reg << 12) | ((code.length - reg - 2) * 4)) >>> 0; // ldr rN, [pc, #..]
    if (reg === 12) code.push(1500);
    else if (reg >= 10) code.push(BASE + DATA + (reg << 12));
    else code.push(r.chance(0.5) ? r.pick(interesting) : r.next());
  }
  return new Uint32Array(code);
}

/** A minimal ELF with the code in one read-only executable section. */
function elf(code) {
  const size = 256 + code.byteLength;
  const bytes = new Uint8Array(size);
  const view = new DataView(bytes.buffer);
  const word = (at, ...values) => values.forEach((v, i) => view.setUint32(at + 4 * i, v, true));
  const half = (at, ...values) => values.forEach((v, i) => view.setUint16(at + 2 * i, v, true));
  bytes.set([0x7f, 0x45, 0x4c, 0x46, 1, 1, 1]);
  half(16, 2, 40);
  word(20, 1, BASE, 52, 84, 0);
  half(40, 52, 32, 1, 40, 2, 0);
  word(52, 1, 256, BASE, BASE, code.byteLength, code.byteLength, 7, 4);
  word(84 + 40, 0, 1, 6, BASE, 256, code.byteLength);
  bytes.set(new Uint8Array(code.buffer), 256);
  return bytes;
}

const wasm = await readFile(new URL('./prime_wasm.wasm', import.meta.url));
const machines = [await instantiateWasm(wasm), await instantiateWasm(wasm)];

function state(machine) {
  const { ex } = machine;
  return [...machine.registers(), machine.cpsr(), Number(ex.prime_instructions()), ex.prime_last_fault(),
    Number(ex.prime_mmio_reads()), Number(ex.prime_mmio_writes())];
}
const names = [...Array(16).keys()].map((i) => `r${i}`).concat('cpsr', 'instructions', 'fault', 'mmio reads', 'mmio writes');

let translated = 0;
let failed = 0;
for (let seed = firstSeed; seed < firstSeed + programs && failed < 5; seed += 1) {
  const code = program(seed);
  const image = elf(code);
  const [reference, fast] = machines;
  for (const machine of machines) machine.loadImage(image, `program ${seed}`);
  const translator = new Translator(fast);
  const r = random(seed + 1e6);
  let problem = '';
  for (let total = 0; total < 150_000 && !problem;) {
    const steps = 1 + r.below(9000);
    total += steps;
    const results = [reference.ex.prime_run(steps), fast.ex.prime_run_fast(steps)];
    const [a, b] = machines.map(state);
    const wrong = a.findIndex((value, i) => value !== b[i]);
    if (wrong >= 0) problem = `${names[wrong]} is ${b[wrong].toString(16)}, should be ${a[wrong].toString(16)}`;
    else if (results[0] !== results[1]) problem = 'only one of them stopped';
    translator.compileNow();
    if (results[0]) break;
  }
  if (!problem && reference.ex.prime_fingerprint() !== fast.ex.prime_fingerprint()) problem = 'memory differs';
  translated += fast.ex.prime_jit_regions() > 0 ? 1 : 0;
  if (problem) {
    failed += 1;
    console.log(`FAILED seed ${seed}: ${problem}`);
  }
}
console.log(`${failed ? 'FAILED' : 'ok    '} ${programs} random programs, ${translated} of them translated`);
process.exitCode = failed || translated < programs / 2 ? 1 : 0;
