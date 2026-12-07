// Headless mirror of the demo page: same modules, same boot/run/framebuffer/scan
// flow, no DOM. Run from web/:
//
//   node verify.mjs                              # armfir.elf, local files
//   node verify.mjs --fw=img                     # HPPrime_OS.img
//   node verify.mjs --base=http://127.0.0.1:8123/  # fetch like the browser
//   node verify.mjs --json                       # machine-readable summary
//
// Exit code 1 if an ABI-level expectation fails. Firmware progress (instruction
// count, wall) is reported, not asserted: other workstreams are changing the
// decoder in parallel.

import { readFile, writeFile, readdir, stat } from 'node:fs/promises';
import { fileURLToPath } from 'node:url';
import { join } from 'node:path';
import {
  FB_FORMAT,
  FIRMWARE,
  LCD_BYTES_RGB565,
  LCD_HEIGHT,
  LCD_WIDTH,
  firmwareFromQuery,
  hex32,
  instantiateWasm,
  u32,
} from './machine.js';
import { DECODER_TESTS, decodeInstruction } from './disasm.js';

const here = fileURLToPath(new URL('./', import.meta.url));
const args = new Map(
  process.argv.slice(2).map((arg) => {
    const [key, value = ''] = arg.replace(/^--/, '').split('=');
    return [key, value];
  }),
);
const asJson = args.has('json');
const httpBase = args.get('base') || '';
const fwKey = (args.get('fw') || (args.get('img') ? 'img' : 'elf')).toLowerCase();
const runChunk = Number(args.get('steps') || 200_000);
const maxChunks = Number(args.get('chunks') || 40);

const checks = [];
const log = [];
function check(name, ok, detail = '') {
  checks.push({ name, ok, detail });
  if (!asJson) console.log(`${ok ? 'PASS' : 'FAIL'}  ${name}${detail ? ' — ' + detail : ''}`);
}
function say(...parts) {
  const line = parts.join(' ');
  log.push(line);
  if (!asJson) console.log(line);
}

async function readLocal(relative) {
  return new Uint8Array(await readFile(join(here, relative)));
}

async function fetchHttp(url) {
  const response = await fetch(url);
  if (!response.ok) throw new Error(`${url} -> HTTP ${response.status}`);
  return new Uint8Array(await response.arrayBuffer());
}

async function loadAsset(relative) {
  if (httpBase) {
    const url = new URL(relative, httpBase.endsWith('/') ? httpBase : httpBase + '/').href;
    return { bytes: await fetchHttp(url), source: url };
  }
  return { bytes: await readLocal(relative), source: `file://${join(here, relative)}` };
}

function fileSizeLabel(bytes) {
  if (bytes >= 1024 * 1024) return (bytes / 1024 / 1024).toFixed(2) + ' MB';
  if (bytes >= 1024) return (bytes / 1024).toFixed(1) + ' KB';
  return bytes + ' B';
}

async function main() {
  const firmware = fwKey === 'img' ? FIRMWARE.img : FIRMWARE.elf;
  const firmwareName = fwKey === 'img' ? 'HPPrime_OS.img' : 'armfir.elf';
  const expectedKind = fwKey === 'img' ? 1 : 2;

  say(`# HP Prime wasm verification — ${httpBase ? 'HTTP ' + httpBase : 'local files'}`);
  say(`# firmware: ${firmwareName} (${firmware.url})`);

  const wasm = await loadAsset('prime_wasm.wasm');
  const fw = await loadAsset(firmware.url);
  say(`# wasm ${fileSizeLabel(wasm.bytes.length)} from ${wasm.source}`);
  say(`# firmware ${fileSizeLabel(fw.bytes.length)} (${fw.bytes.length} bytes)`);

  const machine = await instantiateWasm(wasm.bytes);
  check('wasm instantiates with plain WebAssembly.instantiate', true);

  const bootStats = machine.loadImage(fw.bytes, firmwareName);
  check('prime_load accepts the firmware', true, `kind=${bootStats.kindName} base=${hex32(bootStats.base)} entry=${hex32(bootStats.entry)}`);
  check('image kind matches the container', bootStats.kind === expectedKind, `expected ${expectedKind}, got ${bootStats.kind}`);
  check('ram is mapped', machine.ex.prime_ram_len() > 0, `${machine.ex.prime_ram_len()} bytes at ${hex32(machine.ex.prime_ram_base())}`);

  const queryCases = [
    ['?elf=/fw/custom.elf', 'elf', '/fw/custom.elf'],
    ['?img=/fw/custom.img', 'img', '/fw/custom.img'],
    ['?fw=img', 'img', '../firmware/HPPrime_OS.img'],
    ['?fw=elf', 'elf', '../firmware/armfir-2025-15270.elf'],
    ['', 'elf', '../firmware/armfir-2025-15270.elf'],
  ];
  const queryFailures = queryCases.filter(([search, key, url]) => {
    const picked = firmwareFromQuery(search);
    return picked.key !== key || picked.url !== url;
  });
  check('URL query switches firmware source (?elf= / ?img= / ?fw=)',
    queryFailures.length === 0,
    queryFailures.length ? queryFailures.map(([search]) => search || '(none)').join(', ') : `${queryCases.length} cases`);

  machine.setLenient(true);
  const t0 = performance.now();
  const run = machine.runUntilStop({ chunk: runChunk, maxChunks });
  const runMs = performance.now() - t0;
  const mips = run.instructions > 0 && runMs > 0 ? run.instructions / (runMs / 1000) / 1e6 : 0;

  say('');
  say(`instructions : ${run.instructions.toLocaleString()}  (${run.chunks} chunk(s), ${runMs.toFixed(1)} ms)`);
  say(`pc           : ${hex32(run.pc)} ${run.thumb ? 'thumb' : 'arm'}`);
  say(`stop         : ${run.faultName}`);
  say(`wall opcode  : ${run.fault === 1 ? hex32(machine.wallOpcode()) + ' (word at pc-4)' : 'n/a (left image; see skipped words / branch source)'}`);
  const wallIns = machine.faultInstruction();
  if (wallIns) {
    say(`wall ins     : ${hex32(wallIns.pc)} ${wallIns.thumb ? 'T' : 'A'} ${hex32(wallIns.word)}  ${wallIns.text}`);
  }
  const regs = machine.registers();
  say(`sp/lr/cpsr   : ${hex32(regs[13])} / ${hex32(regs[14])} / ${hex32(machine.cpsr())}`);
  say(`mmio r/w     : ${run.mmioReads} / ${run.mmioWrites}`);
  const hleRows = machine.ex.prime_hle_rows();
  const hleStates = Array.from({ length: hleRows }, (_, i) => machine.ex.prime_hle_state(i));
  // The update image faults in its loader before any BESTA service call, so its
  // census is honestly empty — the export must work and report zero rows there.
  // The ELF, the container that actually executes, must have reached rows with
  // Ported/Invented states.
  if (fwKey === 'img') {
    check('hle census export works and is honestly empty on the loader-only image',
      hleRows === 0,
      `${hleRows} reached rows (the image faults in its loader, before any service call)`);
  } else {
    check('hle census is exposed and non-empty', hleRows > 0 && hleStates.some((s) => s === 1 || s === 2),
      `${hleRows} reached rows, states ${[...new Set(hleStates)].sort().join(',')}`);
  }
  say(`throughput   : ${mips.toFixed(2)} MIPS wasm (node, single ${run.instructions.toLocaleString()}-instruction run — warm-up dominated)`);
  const skipped = machine.skipped();
  say(`skipped words: ${skipped.length}`);
  for (const item of skipped.slice(0, 8)) say(`  pc=${hex32(item.pc)} op=${hex32(item.op)}`);
  check('lenient log is reachable over the ABI', skipped.length >= 0, `${skipped.length} word(s)`);
  check('frozen decode leaves no skipped words on the ELF target',
    fwKey !== 'elf' || skipped.length === 0,
    fwKey === 'elf'
      ? `${skipped.length} skipped`
      : `${skipped.length} skipped on the update-image path (not the frozen target)`);

  const decoderFailures = DECODER_TESTS.filter(
    (test) => decodeInstruction(test.word, test.pc, test.mode) !== test.expect,
  );
  check('local disassembly matches the CLI text',
    decoderFailures.length === 0,
    decoderFailures.length
      ? decoderFailures.map((t) => hex32(t.word)).join(', ')
      : `${DECODER_TESTS.length} known words`);
  check('wall instruction is identifiable', wallIns !== null && wallIns.pc === (machine.describeTail(Math.max(0, machine.ex.prime_tail_len() - 1)).pc >>> 0),
    wallIns ? wallIns.text : 'none');

  // ---------------------------------------------------------------- timer (P2)
  // The timer block at 0x51000000 is a mapped device now, so the page reads the
  // same timer facts the CLI reports. All values here are from the run above
  // (the default-budget run) — the ticks number is the measured deterministic
  // constant for that budget, not steps/80: the firmware arms the timer at its
  // own bring-up step (81,808), so the count is exact and reproducible.
  say('');
  const elfTarget = fwKey === 'elf';
  const timerTicks = Number(machine.ex.prime_ticks());
  const timerDelivered = Number(machine.ex.prime_callbacks());
  const timerSuppressed = Number(machine.ex.prime_callbacks_suppressed());
  const unmappedCount = Number(machine.ex.prime_unmapped_count());
  const blocksCount = Number(machine.ex.prime_blocks_count());
  say(`timer       : ${timerTicks.toLocaleString()} ticks, ${timerDelivered} delivered / ${timerSuppressed} suppressed, ${unmappedCount} unmapped address(es), ${blocksCount} block(s)`);
  // The tick count is pinned through the measured arm step: after P3,
  // `GetActiveLCD` hands out a zeroed 320x240x4 pane during early bring-up,
  // so the firmware's TCON start write arms the timer at step 389,045 (up
  // from 81,808 pre-P3), and from there on ticks = (instructions - 389,045) / 80.
  const expectedTicks = Math.max(0, Math.floor((run.instructions - 389_045) / 80));
  check('timer ticks advance with steps',
    elfTarget ? timerTicks === expectedTicks : timerTicks === 0,
    elfTarget
      ? `${timerTicks.toLocaleString()} ticks after the ${run.instructions.toLocaleString()}-instruction budget — the firmware arms the timer at step 389,045, so this is the measured constant (not steps ÷ 80)`
      : `${timerTicks} — the update image faults in its loader before timer bring-up`);
  check('the timer block is mapped, not unmapped',
    elfTarget ? unmappedCount === 0 : unmappedCount === 1,
    elfTarget
      ? `${unmappedCount} unmapped address(es) remain — 0x51000000..0x51000043 is mapped device traffic, no longer "unmapped"`
      : `${unmappedCount} unmapped address(es) — the loader's one device write 0xfc07e060, outside the timer block (the loader faults before any timer traffic)`);
  const blockRow = {
    object: Number(machine.ex.prime_blocks_object(0)),
    kind: Number(machine.ex.prime_blocks_kind(0)),
    firstStep: Number(machine.ex.prime_blocks_first_step(0)),
    waiterPc: Number(machine.ex.prime_blocks_waiter_pc(0)),
    waits: Number(machine.ex.prime_blocks_waits(0)),
  };
  check('blocked-wait report is exposed',
    blocksCount === 0,
    elfTarget
      ? `${blocksCount} block(s) — P3 GetActiveLCD unlocked the boot past the pre-display step-760,425 OSWaitForEvent error loop`
      : `${blocksCount} block(s) — the loader faults before any wait`);

  // ---------------------------------------------------------------- census laziness
  // The served census rebuilds lazily: prime_run marks it stale and the first
  // prime_hle_* query after the run rebuilds it once, so later queries serve
  // the cached rows. The ABI contract is identical data, only the timing moves
  // — so this section drives the interleaved shape on a fresh boot: query
  // once, query twice, run again, query again. A broken lazy rebuild serves
  // either the previous run's rows (stale) or, after a re-load, the previous
  // boot's rows (the core's per-boot accounting holds them until this
  // machine's first service call) — and both must fail here.
  say('');
  const censusRows = () => {
    const rows = [];
    for (let i = 0; i < 742; i += 1) { // the SDKLIB table size: the census's hard bound
      const number = u32(machine.ex.prime_hle_number(i));
      if (number === 0) break; // the ABI's out-of-range sentinel (real numbers are >= 0x10000)
      rows.push({ number, state: machine.ex.prime_hle_state(i), count: machine.ex.prime_hle_count(i) });
    }
    return rows;
  };
  const censusKey = (rows) => rows.map((r) => `${r.number}:${r.state}:${r.count}`).join(',');
  const censusTotalCalls = (rows) => rows.reduce((sum, r) => sum + r.count, 0);
  {
    machine.loadImage(fw.bytes, firmwareName);
    machine.setLenient(true);
    // Before any run the served census is the pre-boot one: empty. A rebuild
    // here would serve the previous boot's rows (they are still in the
    // core's per-boot accounting until this machine's first dispatch), so
    // the load must clear the served copy, not just mark it.
    const preBootRows = machine.ex.prime_hle_rows();
    const preBootFirst = {
      number: u32(machine.ex.prime_hle_number(0)),
      state: machine.ex.prime_hle_state(0),
      count: machine.ex.prime_hle_count(0),
    };
    check('hle census before any run serves the pre-boot (empty) census',
      preBootRows === 0 && preBootFirst.number === 0 && preBootFirst.state === 4 && preBootFirst.count === 0,
      `${preBootRows} row(s) after a load — an out-of-range row reads number 0, state 4 (Unreached), count 0`);

    machine.ex.prime_run(200_000);
    // Read through the row readers first, then ask prime_hle_rows(): every
    // reader must agree on one rebuild, and the count must match what the
    // readers discovered without it.
    const once = censusRows();
    const rowsAfterOnce = machine.ex.prime_hle_rows();
    const twice = censusRows();
    check('hle census reads are stable across repeated queries after a run',
      rowsAfterOnce === once.length && censusKey(once) === censusKey(twice),
      `${once.length} row(s) read twice, then rows() = ${rowsAfterOnce} — the cached rows, no rebuild drift`);

    machine.ex.prime_run(200_000);
    // Again readers first: after the second run the served census must
    // reflect that run — new rows may appear, counts only grow, and no row
    // may go backwards. A stale path serves the first run's rows verbatim.
    const afterSecondRun = censusRows();
    const rowsAfterSecondRun = machine.ex.prime_hle_rows();
    const firstRunCounts = new Map(once.map((r) => [r.number, r.count]));
    const wentBackwards = afterSecondRun.some((r) => r.count < (firstRunCounts.get(r.number) ?? 0));
    const grew = censusTotalCalls(afterSecondRun) > censusTotalCalls(once);
    const statesValid = afterSecondRun.every((r) => r.state >= 0 && r.state <= 3);
    check('hle census after a second run reflects that run through every reader',
      elfTarget
        ? rowsAfterSecondRun === afterSecondRun.length
          && afterSecondRun.length >= once.length
          && grew
          && !wentBackwards
          && statesValid
        : rowsAfterSecondRun === 0 && afterSecondRun.length === 0,
      elfTarget
        ? `${once.length} -> ${afterSecondRun.length} row(s), ${censusTotalCalls(once)} -> ${censusTotalCalls(afterSecondRun)} calls — the second run's calls are served, no row went backwards, rows() = ${rowsAfterSecondRun}`
        : `${afterSecondRun.length} row(s) — the loader faults before any service call, so the census stays honestly empty`);
  }

  // Cross-parity with the native CLI — the spec's "ticks and deliveries land
  // on the same step in native and wasm": the native run pins N = 123
  // delivered callbacks at exactly 2,000,000 steps
  // (crates/prime-core/tests/callback.rs::native_delivery_count_at_two_million),
  // so a fresh wasm boot run to the same budget must deliver the same
  // integer on the same steps.
  machine.loadImage(fw.bytes, firmwareName);
  machine.setLenient(true);
  const parity = machine.runUntilStop({ chunk: 200_000, maxChunks: 10 });
  const parityCallbacks = Number(machine.ex.prime_callbacks());
  const parityTicks = Number(machine.ex.prime_ticks());
  const paritySuppressed = Number(machine.ex.prime_callbacks_suppressed());
  check('timer callbacks land on the same steps as native',
    elfTarget
      ? parity.instructions === 2_000_000 && parityCallbacks === 123
      : parityCallbacks === 0,
    elfTarget
      ? `${parityCallbacks} delivered over ${parity.instructions.toLocaleString()} instructions — the native constant N=123 at the same budget (${parityTicks.toLocaleString()} ticks, ${paritySuppressed} suppressed)`
      : `${parityCallbacks} — the loader faults at ${parity.instructions} instructions, before the timer exists`);
  const activeLcd = machine.activeLcd();
  check('active LCD pane address comes from GetActiveLCD',
    elfTarget
      ? Boolean(activeLcd && activeLcd.addr > machine.base && activeLcd.width === 320 && activeLcd.height === 240 && activeLcd.stride === 1280)
      : activeLcd === null,
    elfTarget && activeLcd
      ? `window1_bufferstart ${hex32(activeLcd.addr)} (LCD_MAGIC ${hex32(activeLcd.magicAddr)}, ${activeLcd.width}x${activeLcd.height} stride ${activeLcd.stride})`
      : 'null (loader faults before GetActiveLCD)');

  // A 1.4k-instruction run is all warm-up, so measure sustained interpreter
  // throughput over repeated boots, timing only prime_run (load is untimed).
  const boots = Number(args.get('boots') || 25);
  let sustainedInstructions = 0;
  let sustainedMs = 0;
  for (let i = 0; i < boots; i += 1) {
    machine.loadImage(fw.bytes, firmwareName);
    machine.setLenient(true);
    const started = performance.now();
    const pass = machine.runUntilStop({ chunk: runChunk, maxChunks });
    sustainedMs += performance.now() - started;
    sustainedInstructions += pass.instructions;
  }
  const sustainedMips = sustainedMs > 0 ? sustainedInstructions / (sustainedMs / 1000) / 1e6 : 0;
  say(`steady state : ${sustainedMips.toFixed(2)} MIPS wasm over ${boots} boots ` +
    `(${(sustainedInstructions / boots).toFixed(0)} instructions/boot, ${(sustainedMs / boots).toFixed(2)} ms/boot)`);
  check('steady-state throughput is measurable', sustainedMips > 0, `${sustainedMips.toFixed(2)} MIPS`);

  // ---------------------------------------------------------------- framebuffer
  say('');
  const base = machine.base;
  const ramLen = machine.ex.prime_ram_len();
  const probeAddr = (base + 0x2000) >>> 0;
  machine.setFramebuffer({ addr: probeAddr, format: FB_FORMAT.rgb565 });
  const first = machine.blit();
  check('RGB565 blit inside RAM succeeds', first.status === 0, `status=${first.status} ${first.w}x${first.h} len=${first.len}`);
  check('RGBA buffer has the full 320x240 payload', first.len === LCD_WIDTH * LCD_HEIGHT * 4, `${first.len} bytes`);
  const versionAfterFirst = first.version;
  const second = machine.blit();
  check('identical frame does not bump prime_fb_version', second.version === versionAfterFirst && second.changed === false, `version ${second.version}`);

  machine.setFramebuffer({ addr: (base + ramLen - 8) >>> 0, format: FB_FORMAT.rgb565 });
  const outside = machine.blit();
  check('window past the end of RAM is rejected', outside.status === 1, `status=${outside.status}`);
  machine.setFramebuffer({ addr: 0x100, format: FB_FORMAT.rgb565 });
  check('address below RAM base is rejected', machine.blit().status === 1);
  machine.setFramebuffer({ addr: probeAddr, format: FB_FORMAT.rgba8888, stride: 0 });
  const rgba = machine.blit();
  check('RGBA8888 blit succeeds', rgba.status === 0, `status=${rgba.status}`);
  {
    const heap = machine.heap();
    const off = machine.ex.prime_ram_ptr() + (probeAddr - base);
    // Guest 32bpp little-endian [B=0x11, G=0x22, R=0x33, A=0x00] -> RGBA [0x33, 0x22, 0x11, 0xff].
    heap[off] = 0x11;
    heap[off + 1] = 0x22;
    heap[off + 2] = 0x33;
    heap[off + 3] = 0x00;
    machine.setFramebuffer({ addr: probeAddr, format: FB_FORMAT.bgra8888, stride: 1280 });
    const bgra = machine.blit();
    const out = machine.framebufferView();
    check('BGRA8888 blit converts guest 0x00RRGGBB to opaque RGBA',
      bgra.status === 0 && out[0] === 0x33 && out[1] === 0x22 && out[2] === 0x11 && out[3] === 0xff,
      `status=${bgra.status} px=[0x${out[0].toString(16)},0x${out[1].toString(16)},0x${out[2].toString(16)},0x${out[3].toString(16)}]`);
  }
  machine.setFramebuffer({ addr: probeAddr, format: FB_FORMAT.rgb565 });
  machine.blit();

  // 60 fps headroom: conversion cost only, canvas upload excluded.
  const blitStart = performance.now();
  const blits = 60;
  for (let i = 0; i < blits; i += 1) machine.blit();
  const blitMs = (performance.now() - blitStart) / blits;
  say(`blit cost    : ${blitMs.toFixed(3)} ms/frame (320x240 RGB565 → RGBA, wasm)`);
  say(`fps headroom : ${(1000 / Math.max(blitMs, 0.0001)).toFixed(0)} fps on conversion alone`);
  check('60 fps conversion budget', blitMs < 16.6, `${blitMs.toFixed(3)} ms`);

  // PPM artifact: raw RAM, not the OS screen.
  const view = machine.framebufferView();
  const header = new TextEncoder().encode(`P6\n# raw wasm RAM at ${hex32(probeAddr)} — not confirmed LCD\n${LCD_WIDTH} ${LCD_HEIGHT}\n255\n`);
  const ppm = new Uint8Array(header.length + LCD_WIDTH * LCD_HEIGHT * 3);
  ppm.set(header, 0);
  let out = header.length;
  for (let i = 0; i < LCD_WIDTH * LCD_HEIGHT; i += 1) {
    ppm[out] = view[i * 4];
    ppm[out + 1] = view[i * 4 + 1];
    ppm[out + 2] = view[i * 4 + 2];
    out += 3;
  }
  let ppmPath = null;
  if (args.has('ppm')) {
    ppmPath = join(here, 'verify-fb.ppm');
    await writeFile(ppmPath, ppm);
    say(`artifact     : ${ppmPath} (${fileSizeLabel(ppm.length)}, raw RAM — open with an image viewer)`);
  } else {
    say('artifact     : skipped (pass --ppm to dump the raw RAM window)');
  }

  // ---------------------------------------------------------------- keys
  say('');
  machine.clearKeys();
  const pressed = machine.keyDown(3);
  const again = machine.keyDown(3);
  check('prime_key_down records a press', pressed === true);
  check('repeated press is not a new transition', again === false);
  check('matrix byte reflects the press', machine.keyMatrix()[0] === 0b0000_1000, `row0=0b${machine.keyMatrix()[0].toString(2).padStart(8, '0')}`);
  const released = machine.keyUp(3);
  check('prime_key_up records a release', released === true);
  check('matrix is clear again', machine.keysPressed() === 0, `${machine.keysPressed()} held`);
  machine.keyDown(63);
  check('code 63 maps to row 7 bit 7', machine.keyMatrix()[7] === 0x80, `row7=0x${machine.keyMatrix()[7].toString(16)}`);
  machine.clearKeys();
  say(`key events   : ${machine.keyEvents()} transitions total (captured, not delivered — the OS cannot read these)`);

  // ---------------------------------------------------------------- RAM scan
  say('');
  const blocks = machine.snapshotScan();
  check('scan snapshot captures RAM blocks', blocks > 0, `${blocks.toLocaleString()} blocks of 64 bytes`);
  // Self-test of the diff math, explicitly not firmware activity: poke RAM and
  // confirm the helper sees exactly that window move.
  const pokeAddr = (base + 0x40000) >>> 0;
  const pokeBytes = 16 * 1024;
  const pokeOffset = pokeAddr - base;
  const heap = machine.heap();
  for (let i = 0; i < pokeBytes; i += 1) heap[machine.ex.prime_ram_ptr() + pokeOffset + i] = (i * 37) & 0xff;
  const changedSelfTest = machine.scanChangedBytes();
  const selfCandidates = machine.scanCandidates({ windowBytes: pokeBytes, stepBytes: 1024, max: 5 });
  const foundPoke = selfCandidates.some((candidate) => candidate.addr === pokeAddr);
  check('scan diff self-test sees the poked window', changedSelfTest >= pokeBytes, `${changedSelfTest} bytes changed`);
  check('scan ranks the poked window', foundPoke, selfCandidates.map((c) => `${hex32(c.addr)}:${c.changed}`).join(' ') || 'none');

  const scan = machine.scanForFramebuffer({
    windowBytes: LCD_BYTES_RGB565,
    stepBytes: 1024,
    max: 8,
    runSteps: runChunk,
    chunks: 3,
  });
  say(`scan         : ${scan.changedBytes.toLocaleString()} RAM bytes changed over ${scan.chunks} chunk(s); ` +
    `${scan.candidates.length} LCD-sized window(s) above zero`);
  if (scan.candidates.length) {
    for (const candidate of scan.candidates) {
      say(`  ${hex32(candidate.addr)}  ${candidate.changed} bytes  ${(candidate.permille / 10).toFixed(1)}%`);
    }
  } else {
    say('  none — the firmware stops before drawing, so no RAM window moves (expected at the current wall)');
  }
  check('framebuffer scan returns a ranked list', Array.isArray(scan.candidates));

  // ---------------------------------------------------------------- page wiring
  // Cheap static mirror of "does the page have what app.js expects": every
  // $('id') in app.js must exist in index.html, and every local asset URL the
  // page or skin references must be on disk.
  say('');
  const [appSource, machineSource, htmlSource, skinSource] = await Promise.all([
    readFile(join(here, 'app.js'), 'utf8'),
    readFile(join(here, 'machine.js'), 'utf8'),
    readFile(join(here, 'index.html'), 'utf8'),
    readFile(join(here, 'assets/skin.primeskin'), 'utf8'),
  ]);
  const usedIds = [...new Set([...appSource.matchAll(/\$\('([A-Za-z0-9_]+)'\)/g)].map((m) => m[1]))];
  const declaredIds = new Set([...htmlSource.matchAll(/id="([A-Za-z0-9_]+)"/g)].map((m) => m[1]));
  const missingIds = usedIds.filter((id) => !declaredIds.has(id));
  check('every element app.js touches exists in index.html', missingIds.length === 0,
    missingIds.length ? `missing: ${missingIds.join(', ')}` : `${usedIds.length} ids bound`);

  const referenced = new Set();
  for (const match of htmlSource.matchAll(/(?:src|href)="(\.\/[^"]+)"/g)) referenced.add(match[1]);
  for (const source of [appSource, machineSource]) {
    for (const match of source.matchAll(/'(\.\.?\/[^']+)'/g)) referenced.add(match[1]);
  }
  for (const match of skinSource.matchAll(/file="([^"]+)"/g)) referenced.add('./assets/' + match[1]);
  for (const match of appSource.matchAll(/prime_wasm\.wasm/g)) referenced.add('./prime_wasm.wasm');
  const missingFiles = [];
  for (const url of referenced) {
    try { await stat(join(here, url.replace(/^\.\//, ''))); } catch { missingFiles.push(url); }
  }
  check('every asset the page references exists', missingFiles.length === 0,
    missingFiles.length ? `missing: ${missingFiles.join(', ')}` : `${referenced.size} files`);
  check('both firmware containers ship with the page',
    referenced.has(FIRMWARE.elf.url) && referenced.has(FIRMWARE.img.url),
    `${FIRMWARE.elf.url} (executes) + ${FIRMWARE.img.url} (update image)`);

  // ---------------------------------------------------------------- inventory
  say('');
  const inventory = [];
  for (const relative of ['prime_wasm.wasm', FIRMWARE.elf.url, FIRMWARE.img.url, 'index.html', 'app.js', 'machine.js', 'verify.mjs', 'assets/prime_med.png', 'assets/prime_med_pressed.png', 'assets/skin.primeskin']) {
    try {
      const info = await stat(join(here, relative));
      inventory.push({ file: relative, bytes: info.size });
    } catch {
      inventory.push({ file: relative, bytes: null });
    }
  }
  if (!asJson) {
    console.log('assets       :');
    for (const item of inventory) {
      console.log(`  ${item.file.padEnd(28)} ${item.bytes === null ? 'missing' : fileSizeLabel(item.bytes)}`);
    }
  }

  const failed = checks.filter((c) => !c.ok);
  if (asJson) {
    console.log(JSON.stringify({
      httpBase: httpBase || null,
      firmware: firmwareName,
      run: { ...run, mips, sustainedMips, boots, ms: runMs, wallOpcode: machine.wallOpcode(), skipped },
      framebuffer: { probeAddr, blitMs, fpsHeadroom: 1000 / Math.max(blitMs, 0.0001), ppm: ppmPath },
      scan: { blocks, changedBytes: scan.changedBytes, candidates: scan.candidates },
      inventory,
      checks,
      ok: failed.length === 0,
    }, null, 2));
  } else {
    say('');
    say(`${checks.length - failed.length}/${checks.length} checks passed`);
    if (failed.length) {
      for (const item of failed) console.log(`  FAILED: ${item.name} — ${item.detail}`);
    }
  }
  if (failed.length) process.exitCode = 1;
}

main().catch((error) => {
  console.error('verification crashed:', error);
  process.exitCode = 1;
});
