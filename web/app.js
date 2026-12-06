// Demo page controller: official Virtual Calculator skin, real firmware,
// real framebuffer reads. All emulator work happens in machine.js, which
// verify.mjs imports too.
//
// Honesty rules baked in here:
//   * the LCD never shows invented calculator output — with no framebuffer
//     configured it draws an explicit status panel;
//   * a blitted window is labelled "raw RAM", not "the HP Prime screen",
//     because the LCD address is still unconfirmed;
//   * keys are labelled "captured, not yet delivered" until the SoC models a
//     keypad controller the firmware can read.

import {
  FB_FORMAT,
  FB_FORMAT_NAMES,
  FIRMWARE,
  LCD_BYTES_RGB565,
  LCD_HEIGHT,
  LCD_WIDTH,
  bytesPerPixel,
  firmwareFromQuery,
  hex32,
  instantiateWasm,
  parseAddress,
} from './machine.js';

const $ = (id) => document.getElementById(id);
const BODY_W = 381;
const BODY_H = 797;
const SKIN_URL = './assets/skin.primeskin';

const state = {
  machine: null,
  wasmBytes: 0,
  firmware: null,
  firmwareBytes: null,
  running: false,
  fbEnabled: false,
  fbManual: false,
  lcdImage: null,
  lcdSignature: '',
  lastStatsAt: 0,
  lastInstructions: 0,
  lastMipsAt: 0,
  lastBlitInstructions: -1,
  lastBlitConfig: -1,
  fbConfigVersion: 0,
  mips: 0,
};

const fmtBytes = (n) => {
  const units = ['B', 'KB', 'MB', 'GB'];
  let value = n;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) {
    value /= 1024;
    unit += 1;
  }
  return (unit === 0 ? value : value.toFixed(value < 10 ? 2 : 0)) + ' ' + units[unit];
};

function setStatus(text, kind = '') {
  const el = $('status');
  el.textContent = text;
  el.className = 'status' + (kind ? ' ' + kind : '');
}

// ------------------------------------------------------------------ skin / keys

async function loadSkin() {
  const text = await (await fetch(SKIN_URL)).text();
  const doc = new DOMParser().parseFromString(text, 'application/xml');
  const screen = doc.querySelector('screen');
  const calc = $('calc');
  if (screen) {
    const lcd = $('lcd');
    lcd.style.left = (100 * +screen.getAttribute('x') / BODY_W) + '%';
    lcd.style.top = (100 * +screen.getAttribute('y') / BODY_H) + '%';
    lcd.style.width = (100 * +screen.getAttribute('width') / BODY_W) + '%';
    lcd.style.height = (100 * +screen.getAttribute('height') / BODY_H) + '%';
  }
  const keys = [...doc.querySelectorAll('keys > key')];
  for (const key of keys) {
    const x = +key.getAttribute('x');
    const y = +key.getAttribute('y');
    const x2 = +key.getAttribute('x2');
    const y2 = +key.getAttribute('y2');
    const el = document.createElement('div');
    el.className = 'key';
    el.style.left = (100 * x / BODY_W) + '%';
    el.style.top = (100 * y / BODY_H) + '%';
    el.style.width = (100 * (x2 - x) / BODY_W) + '%';
    el.style.height = (100 * (y2 - y) / BODY_H) + '%';
    const main = key.querySelector('main');
    const label = `${key.getAttribute('note') || 'key'}${main ? ' · ' + main.getAttribute('code') : ''}`;
    const code = Number(key.getAttribute('code'));
    el.title = `${label} (matrix code ${code})`;
    el.dataset.code = String(code);
    el.addEventListener('pointerdown', (event) => {
      event.preventDefault();
      pressKey(el, code, label);
    });
    el.addEventListener('pointerup', () => releaseKey(el, code));
    el.addEventListener('pointerleave', () => releaseKey(el, code));
    calc.appendChild(el);
  }
  renderKeys();
  $('keyshint').textContent =
    `${keys.length} keys bound to the 8x8 matrix — captured, not yet delivered to the OS`;
}

function pressKey(el, code, label) {
  el.classList.add('pressed');
  $('body').src = './assets/prime_med_pressed.png';
  if (!state.machine) return;
  const fresh = state.machine.keyDown(code);
  if (fresh) $('keyLast').textContent = `${label} → code ${code}`;
  renderKeys();
}

function releaseKey(el, code) {
  el.classList.remove('pressed');
  $('body').src = './assets/prime_med.png';
  if (!state.machine) return;
  state.machine.keyUp(code);
  renderKeys();
}

function releaseAllKeys() {
  if (!state.machine) return;
  state.machine.clearKeys();
  document.querySelectorAll('.key.pressed').forEach((el) => el.classList.remove('pressed'));
  $('body').src = './assets/prime_med.png';
  renderKeys();
}

function renderKeys() {
  const machine = state.machine;
  const matrix = machine ? machine.keyMatrix() : new Uint8Array(8);
  const rows = [];
  for (let r = 0; r < 8; r += 1) {
    const bits = matrix[r].toString(2).padStart(8, '0');
    rows.push(`row ${r}: ${bits}`);
  }
  $('keyMatrix').textContent = rows.join('\n');
  const held = machine ? machine.keysPressed() : 0;
  const events = machine ? machine.keyEvents() : 0;
  $('keyStats').textContent = `${held} held · ${events} transitions`;
}

// ------------------------------------------------------------------ LCD

function initLcd() {
  const ctx = $('screen').getContext('2d', { alpha: false });
  state.lcdCtx = ctx;
}

function drawFramebuffer(result) {
  const machine = state.machine;
  if (!machine || result.status !== 0) return;
  const view = machine.framebufferView();
  if (!view || view.length !== result.w * result.h * 4) {
    setStatus(`framebuffer view mismatch (${view ? view.length : 0} bytes)`, 'bad');
    return;
  }
  if (!state.lcdImage || state.lcdImage.width !== result.w || state.lcdImage.height !== result.h) {
    state.lcdImage = state.lcdCtx.createImageData(result.w, result.h);
  }
  // One bulk copy from wasm memory, then a single canvas upload.
  state.lcdImage.data.set(view);
  state.lcdCtx.putImageData(state.lcdImage, 0, 0);
  state.lcdSignature = '';
}

function drawStatusPanel(lines) {
  const signature = lines.join('\n');
  if (signature === state.lcdSignature) return;
  state.lcdSignature = signature;
  const ctx = state.lcdCtx;
  const image = ctx.createImageData(LCD_WIDTH, LCD_HEIGHT);
  const data = image.data;
  for (let y = 0; y < LCD_HEIGHT; y += 1) {
    // Faint power-grid so the panel reads as a display, not a dead black box.
    const v = y % 3 === 0 ? 14 : 10;
    for (let x = 0; x < LCD_WIDTH; x += 1) {
      const i = (y * LCD_WIDTH + x) * 4;
      data[i] = v;
      data[i + 1] = v + 6;
      data[i + 2] = v + 9;
      data[i + 3] = 255;
    }
  }
  ctx.putImageData(image, 0, 0);
  ctx.fillStyle = '#5fd0e8';
  ctx.font = 'bold 14px ui-monospace, SFMono-Regular, Menlo, monospace';
  ctx.fillText('HP Prime G2 · emulator status', 14, 32);
  ctx.fillStyle = '#9fc3d0';
  ctx.font = '12px ui-monospace, SFMono-Regular, Menlo, monospace';
  ctx.fillText('not calculator output — no framebuffer configured', 14, 54);
  ctx.fillStyle = '#c8dbe6';
  lines.forEach((text, index) => ctx.fillText(text, 14, 84 + index * 16));
  ctx.fillStyle = '#6d8f9d';
  ctx.fillText('point the LCD at a RAM address, or run the RAM scan', 14, 222);
}

function lcdStatusLines() {
  const machine = state.machine;
  if (!machine) return ['module: loading…'];
  const stats = machine.stats();
  const registers = machine.registers();
  const faultIns = machine.faultInstruction();
  return [
    `firmware: ${machine.imageName} (${stats.kindName})`,
    `pc:       ${hex32(stats.pc)} ${stats.thumb ? 'thumb' : 'arm'}`,
    `entry:    ${hex32(stats.entry)}`,
    `instr:    ${stats.instructions.toLocaleString()}`,
    `wall:     ${stats.faultName}`,
    `at:       ${faultIns ? faultIns.text : '—'}`,
    `sp/lr:    ${hex32(registers[13])} / ${hex32(registers[14])}`,
    `cpsr:     ${hex32(machine.cpsr())}`,
  ];
}

// ------------------------------------------------------------------ machine

function boot() {
  const machine = state.machine;
  const bytes = state.firmwareBytes;
  if (!machine || !bytes) return;
  state.running = false;
  updateRunButton();
  try {
    machine.loadImage(bytes, state.firmware.label);
    machine.setLenient(true);
    state.lcdSignature = '';
    state.lastBlitInstructions = -1;
    if (!state.fbManual) {
      state.fbEnabled = false;
      $('fbOn').checked = false;
      $('fbAddr').disabled = true;
    }
    // The ELF lives at 0x30600000 and the update image at 0x80000000: move the
    // probe address into the new RAM window so a firmware switch does not
    // silently point the LCD outside RAM.
    const base = machine.base;
    const ramLen = machine.ex.prime_ram_len();
    const current = parseAddress($('fbAddr').value);
    if (current === null || current < base || current >= base + ramLen) {
      $('fbAddr').value = hex32((base + 0x2000) >>> 0);
    }
    // Re-apply every boot: a fresh image means the probe geometry (and its
    // version counter) has to be handed to the ABI again.
    applyFramebufferSettings();
    $('boot').disabled = false;
    $('run').disabled = false;
    $('step').disabled = false;
    $('reset').disabled = false;
    $('scan').disabled = false;
    setStatus(`booted ${state.firmware.label} — entry ${hex32(machine.entry)}`, 'ok');
    refreshAll();
    if (autoStart()) startRunning();
  } catch (error) {
    setStatus(String(error.message || error), 'bad');
  }
}

function autoStart() {
  return new URLSearchParams(location.search).get('autostart') === '1';
}

function startRunning() {
  if (!state.machine) return;
  state.running = true;
  updateRunButton();
  state.lastMipsAt = performance.now();
  state.lastInstructions = state.machine.stats().instructions;
}

function stopRunning() {
  state.running = false;
  updateRunButton();
  refreshAll();
}

function updateRunButton() {
  $('run').textContent = state.running ? 'Pause' : 'Run';
}

function refreshAll() {
  const machine = state.machine;
  if (!machine) return;
  const stats = machine.stats();
  $('pc').textContent = `${hex32(stats.pc)} ${stats.thumb ? 'thumb' : 'arm'}`;
  $('instr').textContent = stats.instructions.toLocaleString();
  $('mmio').textContent = `${stats.mmioReads.toLocaleString()} / ${stats.mmioWrites.toLocaleString()}`;
  $('ramBase').textContent = hex32(stats.base);
  $('mips').textContent = state.mips > 0 ? state.mips.toFixed(2) + ' MIPS' : '—';
  $('imageKind').textContent = stats.kindName;
  renderWall();
  renderMmio();
  renderMemory();
  renderKeys();
}

function renderWall() {
  const machine = state.machine;
  if (!machine) return;
  const stats = machine.stats();
  const registers = machine.registers();
  const faultIns = machine.faultInstruction();
  $('wallFault').textContent = stats.faultName;
  $('wallPc').textContent = `${hex32(stats.pc)} ${stats.thumb ? 'thumb' : 'arm'}`;
  $('wallIns').textContent = faultIns
    ? `${hex32(faultIns.pc)} ${faultIns.thumb ? 'T' : 'A'} ${formatWord(faultIns)}`
    : '—';
  $('wallText').textContent = faultIns ? faultIns.text : '—';
  $('wallSource').textContent = pcSource(faultIns);
  $('wallSp').textContent = hex32(registers[13]);
  $('wallLr').textContent = hex32(registers[14]);
  $('wallCpsr').textContent = hex32(machine.cpsr());
  renderRegisters(machine, registers);

  const tail = machine.tail(6);
  $('tail').textContent = tail.length
    ? tail.map((ins) => `${hex32(ins.pc)} ${ins.thumb ? 'T' : 'A'} ${formatWord(ins)}  ${ins.text}`).join('\n')
    : 'no instructions executed yet';

  const skipped = machine.skipped();
  const shown = skipped.slice(0, 10).map((item) => `${hex32(item.pc)} op=${hex32(item.op)}`);
  if (skipped.length > shown.length) shown.push(`… +${skipped.length - shown.length} more`);
  $('skipped').textContent = shown.length ? shown.join('\n') : 'none';
}

/**
 * Where the pc of the faulting instruction comes from. Answers "which register
 * supplied the target?" without guessing: a plain b/bl encodes it as an
 * immediate, bx/blx names the register, and a pop/ldm into r15 reads the stack.
 */
function pcSource(ins) {
  if (!ins) return 'no instruction yet';
  const text = ins.text;
  if (/^(b|bl)[a-z]*\s+0x/.test(text)) return 'pc-relative immediate (no register)';
  const viaRegister = text.match(/^(?:bx|blx|mov)[a-z]*\s+(?:pc,)?(r\d+|sp|lr|pc)\b/);
  if (viaRegister) return 'register ' + viaRegister[1];
  if (/^(pop|ldmia|ldm)[a-z]*\s.*\br15\b/.test(text)) return 'stack slot (r15 popped)';
  if (/^ldr[a-z]*\s+r15\b/.test(text)) return 'memory (loaded into r15)';
  return 'not a pc-writing instruction';
}

/** 4x4 register dump with sp/lr/pc aliases and pc-value hits flagged. */
function renderRegisters(machine, registers) {
  const stats = machine.stats();
  const lines = [];
  for (let row = 0; row < 4; row += 1) {
    const cells = [];
    for (let col = 0; col < 4; col += 1) {
      const index = row * 4 + col;
      const alias = index === 13 ? '/sp' : index === 14 ? '/lr' : index === 15 ? '/pc' : '';
      const hit = stats.pc !== 0 && registers[index] === stats.pc ? ' *' : '';
      cells.push(`${('r' + index).padEnd(3)}${alias.padEnd(3)}=${hex32(registers[index])}${hit}`);
    }
    lines.push(cells.join(' '));
  }
  $('registers').textContent = lines.join(String.fromCharCode(10));

  const base = stats.base;
  const ramLen = machine.ex.prime_ram_len();
  const sp = registers[13];
  const inDram = sp >= base && sp < base + ramLen;
  const hits = [];
  for (let i = 0; i < 16; i += 1) {
    if (stats.pc !== 0 && registers[i] === stats.pc) hits.push('r' + i);
  }
  $('registerNote').textContent =
    `sp ${inDram ? 'inside' : 'outside'} DRAM (${hex32(base)}..${hex32(base + ramLen)})` +
    (hits.length ? ` · pc ${hex32(stats.pc)} also held in ${hits.join(', ')}` : '') +
    (stats.fault === 0 ? ' · no fault yet' : '');
}

/**
 * One actionable sentence for the status line: fault kind, pc, the decoded
 * instruction that caused it, sp, and whether sp is inside DRAM.
 */
function wallSentence(machine) {
  const stats = machine.stats();
  const faultIns = machine.faultInstruction();
  const registers = machine.registers();
  const sp = registers[13];
  const base = stats.base;
  const ramLen = machine.ex.prime_ram_len();
  const spText = `sp ${hex32(sp)} is ${sp >= base && sp < base + ramLen ? 'inside' : 'outside'} ` +
    `DRAM (${hex32(base)}..${hex32(base + ramLen)})`;
  const detail = faultIns
    ? `after "${faultIns.text}" at ${hex32(faultIns.pc)}`
    : 'before any instruction ran';
  if (stats.fault === 2) {
    return `left image: pc ${hex32(stats.pc)} is outside the image, ${detail}; ${spText}`;
  }
  if (stats.fault === 1) {
    return `undecoded instruction: the decoder stopped at pc ${hex32(stats.pc)}, ${detail}; ${spText}`;
  }
  return `no fault: pc ${hex32(stats.pc)} ${stats.thumb ? 'thumb' : 'arm'}, ${detail}; ${spText}`;
}

function formatWord(ins) {
  return '0x' + ins.word.toString(16).padStart(ins.wide ? 8 : 4, '0');
}

function renderMmio() {
  const machine = state.machine;
  const body = $('mmioTable');
  if (!machine) return;
  const touches = machine.mmioTouches();
  if (!touches.length) {
    body.innerHTML = '<tr><td colspan="3" class="muted">none yet</td></tr>';
    return;
  }
  body.innerHTML = touches.map((touch) =>
    `<tr><td>${hex32(touch.addr)}</td><td>${touch.write ? 'write' : 'read'}</td><td>${hex32(touch.pc)}</td></tr>`
  ).join('');
}

function renderMemory() {
  const machine = state.machine;
  if (!machine) return;
  const base = machine.base;
  const ramPtr = machine.ex.prime_ram_ptr();
  const ramLen = machine.ex.prime_ram_len();
  const mem = machine.heap();
  const start = ((machine.stats().pc - 16) & ~0xf) >>> 0;
  const out = [];
  for (let line = 0; line < 5; line += 1) {
    const addr = (start + line * 16) >>> 0;
    const off = addr - base;
    const cells = [];
    for (let i = 0; i < 16; i += 4) {
      const o = off + i;
      const value = (o >= 0 && o + 4 <= ramLen)
        ? (mem[ramPtr + o] | (mem[ramPtr + o + 1] << 8) | (mem[ramPtr + o + 2] << 16) | (mem[ramPtr + o + 3] << 24)) >>> 0
        : 0;
      cells.push(value.toString(16).padStart(8, '0'));
    }
    out.push(`${hex32(addr)}  ${cells.join(' ')}`);
  }
  $('hexPc').textContent = out.join('\n');
}

// ------------------------------------------------------------------ 60 fps loop

function tick(now) {
  requestAnimationFrame(tick);
  const machine = state.machine;
  if (!machine) return;

  if (state.running) {
    // Guard against an empty/zero slider: prime_run(0) returns immediately and
    // the loop would spin without making progress.
    const steps = Math.max(1, Math.floor(Number($('rate').value) || 1));
    const live = machine.run(steps);
    const instructions = machine.stats().instructions;
    const elapsed = now - state.lastMipsAt;
    if (elapsed >= 500) {
      state.mips = (instructions - state.lastInstructions) / (elapsed / 1000) / 1e6;
      state.lastMipsAt = now;
      state.lastInstructions = instructions;
    }
    if (!live) {
      state.running = false;
      updateRunButton();
      setStatus(wallSentence(machine), 'bad');
      refreshAll();
    }
  }

  // Auto-bind to the OS `LCD_MAGIC` active pane once `GetActiveLCD` runs,
  // unless the user explicitly pinned a custom framebuffer probe.
  if (!state.fbManual) {
    const lcd = machine.activeLcd();
    if (lcd && (!state.fbEnabled || machine.framebuffer.addr !== lcd.addr || machine.framebuffer.format !== FB_FORMAT.bgra8888)) {
      machine.syncActiveLcd();
      $('fbAddr').value = hex32(lcd.addr);
      $('fbFormat').value = 'bgra';
      $('fbOn').checked = true;
      $('fbAddr').disabled = false;
      state.fbEnabled = true;
      state.lcdSignature = '';
      state.fbConfigVersion += 1;
      $('fbHint').textContent =
        `OS active LCD pane at ${hex32(lcd.addr)} (LCD_MAGIC ${hex32(lcd.magicAddr)}, BGRA8888, stride ${lcd.stride})`;
    }
  }

  // Framebuffer: convert in wasm, upload only when the emulator advanced or the
  // probe changed — never rebuild pixels the CPU did not touch.
  if (state.fbEnabled) {
    const instructions = machine.stats().instructions;
    const advanced =
      instructions !== state.lastBlitInstructions ||
      state.fbConfigVersion !== state.lastBlitConfig;
    if (advanced) {
      state.lastBlitInstructions = instructions;
      state.lastBlitConfig = state.fbConfigVersion;
      const result = machine.blit();
      if (result.status === 0) {
        if (result.changed) drawFramebuffer(result);
        $('fbStatus').textContent =
          `${FB_FORMAT_NAMES[currentFormat()]} @ ${hex32(machine.framebuffer.addr)} · ` +
          `${result.w}x${result.h} · version ${result.version}`;
      } else if (result.status === 1) {
        $('fbStatus').textContent = 'address window outside RAM';
        state.fbEnabled = false;
        $('fbOn').checked = false;
        setStatus('framebuffer address outside RAM — pick another address', 'bad');
      } else {
        $('fbStatus').textContent = `blit rejected (status ${result.status})`;
      }
    }
  } else {
    drawStatusPanel(lcdStatusLines());
  }

  if (now - state.lastStatsAt > 250) {
    state.lastStatsAt = now;
    refreshAll();
  }
}

function currentFormat() {
  const val = $('fbFormat').value;
  if (val === 'bgra') return FB_FORMAT.bgra8888;
  return val === 'rgba' ? FB_FORMAT.rgba8888 : FB_FORMAT.rgb565;
}

function applyFramebufferSettings() {
  const addr = parseAddress($('fbAddr').value);
  if (addr === null) {
    setStatus('framebuffer address is not a 32-bit number', 'bad');
    return;
  }
  if (!state.machine) return;
  const lcd = state.machine.activeLcd();
  const stride = lcd && lcd.addr === addr && currentFormat() === FB_FORMAT.bgra8888 ? lcd.stride : 0;
  state.machine.setFramebuffer({ addr, format: currentFormat(), stride });
  state.lcdSignature = '';
  state.fbConfigVersion += 1;
  $('fbStatus').textContent = `pending ${FB_FORMAT_NAMES[currentFormat()]} @ ${hex32(addr)}`;
  $('fbHint').textContent =
    `raw RAM window at ${hex32(addr)} rendered as ${FB_FORMAT_NAMES[currentFormat()]} — ` +
    'unverified until the OS writes it';
}

// ------------------------------------------------------------------ RAM scan

function runScan() {
  const machine = state.machine;
  if (!machine) return;
  const wasRunning = state.running;
  state.running = false;
  updateRunButton();
  const format = currentFormat();
  const windowBytes = bytesPerPixel(format) * LCD_WIDTH * LCD_HEIGHT;
  const chunks = Number($('scanChunks').value) || 5;
  const result = machine.scanForFramebuffer({
    windowBytes,
    stepBytes: 1024,
    max: 10,
    runSteps: Number($('rate').value) || 200_000,
    chunks,
  });
  const body = $('scanTable');
  if (!result.candidates.length) {
    body.innerHTML =
      `<tr><td colspan="4" class="muted">no RAM window changed in ${result.chunks} chunk(s) ` +
      `(${result.changedBytes.toLocaleString()} bytes of RAM moved) — the OS is not drawing yet</td></tr>`;
  } else {
    body.innerHTML = result.candidates.map((candidate, index) => `
      <tr>
        <td>${hex32(candidate.addr)}</td>
        <td>${candidate.changed.toLocaleString()}</td>
        <td>${(candidate.permille / 10).toFixed(1)}%</td>
        <td><button data-use="${index}">use</button></td>
      </tr>`).join('');
    body.querySelectorAll('button[data-use]').forEach((button) => {
      button.addEventListener('click', () => {
        const candidate = result.candidates[Number(button.dataset.use)];
        $('fbAddr').value = hex32(candidate.addr);
        $('fbOn').checked = true;
        state.fbEnabled = true;
        applyFramebufferSettings();
      });
    });
  }
  $('scanInfo').textContent =
    `${result.blocks.toLocaleString()} blocks snapshotted · ${result.chunks} chunk(s) · ` +
    `${result.changedBytes.toLocaleString()} RAM bytes changed · ` +
    `pc ${hex32(result.pc)} · ${result.faultName}` +
    (result.fault === 0 ? '' : ' (firmware already stopped — Reset, then scan)');
  refreshAll();
  if (wasRunning) startRunning();
}

// ------------------------------------------------------------------ wiring

async function loadFirmware(source) {
  setStatus(`fetching ${source.url}…`);
  const response = await fetch(source.url);
  if (!response.ok) throw new Error(`${source.url} → HTTP ${response.status}`);
  const bytes = new Uint8Array(await response.arrayBuffer());
  state.firmware = source;
  state.firmwareBytes = bytes;
  $('firmwareName').textContent = source.label;
  $('firmwareSize').textContent = fmtBytes(bytes.length);
  if (source.key === 'elf' || source.key === 'img') $('firmwarePick').value = source.key;
  boot();
}

async function main() {
  initLcd();
  drawStatusPanel(['module: loading…']);
  await loadSkin();

  try {
    const wasmResponse = await fetch('./prime_wasm.wasm');
    if (!wasmResponse.ok) throw new Error(`prime_wasm.wasm → HTTP ${wasmResponse.status}`);
    const wasmBytes = await wasmResponse.arrayBuffer();
    state.wasmBytes = wasmBytes.byteLength;
    $('wasmSize').textContent = fmtBytes(wasmBytes.byteLength) + ' wasm';
    const query = new URLSearchParams(location.search);
    state.machine = await instantiateWasm(wasmBytes);
    $('boot').disabled = false;
    $('pick').disabled = false;
    $('keyClear').disabled = false;

    const initial = firmwareFromQuery(location.search);
    if (query.get('fb')) $('fbAddr').value = query.get('fb');
    if (query.get('format') === 'rgba' || query.get('format') === 'rgba8888') $('fbFormat').value = 'rgba';
    if (query.get('format') === 'bgra' || query.get('format') === 'bgra8888') $('fbFormat').value = 'bgra';
    if (query.get('fb')) {
      $('fbOn').checked = true;
      state.fbEnabled = true;
      state.fbManual = true;
    }
    applyFramebufferSettings();

    try {
      await loadFirmware(initial);
    } catch (error) {
      // No silent substitution: armfir.elf is the default because it is the
      // container that actually executes. If it is missing, say so and let the
      // user pick HPPrime_OS.img (which stops in its loader) explicitly.
      const other = initial.key === 'elf' ? 'HPPrime_OS.img' : 'armfir.elf';
      setStatus(
        `could not load ${initial.url}: ${error.message} — ` +
        `pick ${other} in the Machine panel if you want to boot that container instead`,
        'bad',
      );
    }
  } catch (error) {
    setStatus('failed to load wasm: ' + error.message, 'bad');
  }
}

$('boot').addEventListener('click', boot);
$('run').addEventListener('click', () => {
  if (!state.machine) return;
  if (state.running) stopRunning();
  else startRunning();
});
$('step').addEventListener('click', () => {
  if (!state.machine) return;
  state.running = false;
  updateRunButton();
  state.machine.run(1);
  refreshAll();
  if (state.machine.stats().fault !== 0) setStatus(wallSentence(state.machine), 'bad');
});
$('reset').addEventListener('click', () => {
  if (state.firmwareBytes) {
    releaseAllKeys();
    boot();
  }
});
$('pick').addEventListener('click', () => $('file').click());
$('file').addEventListener('change', async (event) => {
  const file = event.target.files[0];
  if (!file) return;
  const bytes = new Uint8Array(await file.arrayBuffer());
  state.firmware = { key: 'file', url: file.name, label: file.name };
  state.firmwareBytes = bytes;
  $('firmwareName').textContent = file.name;
  $('firmwareSize').textContent = fmtBytes(bytes.length);
  boot();
});
$('firmwarePick').addEventListener('change', async (event) => {
  const choice = event.target.value;
  if (choice === 'file') {
    $('file').click();
    return;
  }
  try {
    await loadFirmware({ key: choice, ...FIRMWARE[choice] });
  } catch (error) {
    setStatus(error.message, 'bad');
  }
});
$('fbOn').addEventListener('change', () => {
  state.fbEnabled = $('fbOn').checked;
  state.fbManual = true;
  $('fbAddr').disabled = !state.fbEnabled;
  state.lcdSignature = '';
  if (state.fbEnabled) applyFramebufferSettings();
});
$('fbAddr').addEventListener('change', () => {
  state.fbManual = true;
  applyFramebufferSettings();
});
$('fbFormat').addEventListener('change', () => {
  state.fbManual = true;
  applyFramebufferSettings();
});
$('fbApply').addEventListener('click', () => {
  state.fbManual = true;
  applyFramebufferSettings();
});
if ($('fbAuto')) {
  $('fbAuto').addEventListener('click', () => {
    state.fbManual = false;
    if (!state.machine) return;
    const lcd = state.machine.activeLcd();
    if (lcd) {
      state.machine.syncActiveLcd();
      $('fbAddr').value = hex32(lcd.addr);
      $('fbFormat').value = 'bgra';
      $('fbOn').checked = true;
      $('fbAddr').disabled = false;
      state.fbEnabled = true;
      state.lcdSignature = '';
      state.fbConfigVersion += 1;
      $('fbHint').textContent =
        `OS active LCD pane at ${hex32(lcd.addr)} (LCD_MAGIC ${hex32(lcd.magicAddr)}, BGRA8888, stride ${lcd.stride})`;
    } else {
      $('fbHint').textContent = 'waiting for OS GetActiveLCD…';
    }
  });
}
$('scnapshot').addEventListener('click', () => {
  if (!state.machine) return;
  const blocks = state.machine.snapshotScan();
  $('scanInfo').textContent = `${blocks.toLocaleString()} RAM blocks snapshotted — run, then rank windows`;
});
$('scanRank').addEventListener('click', () => {
  if (!state.machine) return;
  const format = currentFormat();
  const windowBytes = bytesPerPixel(format) * LCD_WIDTH * LCD_HEIGHT;
  const changed = state.machine.scanChangedBytes();
  const candidates = state.machine.scanCandidates({ windowBytes, stepBytes: 1024, max: 10 });
  const body = $('scanTable');
  if (!candidates.length) {
    body.innerHTML = `<tr><td colspan="4" class="muted">no window moved (${changed.toLocaleString()} RAM bytes changed)</td></tr>`;
  } else {
    body.innerHTML = candidates.map((candidate) => `
      <tr><td>${hex32(candidate.addr)}</td><td>${candidate.changed.toLocaleString()}</td>
      <td>${(candidate.permille / 10).toFixed(1)}%</td><td>${bytesPerPixel(format)} bpp</td></tr>`).join('');
  }
  $('scanInfo').textContent = `${changed.toLocaleString()} RAM bytes changed since the snapshot`;
});
$('scan').addEventListener('click', runScan);
$('keyClear').addEventListener('click', releaseAllKeys);
window.addEventListener('blur', releaseAllKeys);
$('rate').addEventListener('input', () => {
  $('rateLabel').textContent = Number($('rate').value).toLocaleString();
});

// Console hook: once the OS draws, `primeDemo.framebuffer('0x80012345')` puts
// the LCD on that address without touching code. Nothing here invents pixels —
// it only configures the same probe the UI uses.
globalThis.primeDemo = {
  get machine() { return state.machine; },
  framebuffer(addr, format = 'rgb565') {
    const parsed = typeof addr === 'string' ? parseAddress(addr) : parseAddress('0x' + Number(addr).toString(16));
    if (parsed === null) return 'address must be 0..0xffffffff (number or hex string)';
    $('fbAddr').value = hex32(parsed);
    if (format === 'bgra' || format === 2 || format === 'bgra8888') $('fbFormat').value = 'bgra';
    else if (format === 'rgba' || format === 1 || format === 'rgba8888') $('fbFormat').value = 'rgba';
    else $('fbFormat').value = 'rgb565';
    $('fbOn').checked = true;
    state.fbEnabled = true;
    state.fbManual = true;
    applyFramebufferSettings();
    return { addr: parsed, format: FB_FORMAT_NAMES[currentFormat()] };
  },
  scan(options = {}) {
    return state.machine ? state.machine.scanForFramebuffer(options) : null;
  },
};

main().catch((error) => {
  setStatus('page failed to start: ' + (error.message || error), 'bad');
});
requestAnimationFrame(tick);
