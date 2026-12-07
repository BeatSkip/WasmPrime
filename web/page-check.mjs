// Headless DOM harness: runs the real page module (app.js) with minimal DOM,
// canvas and fetch stubs, then drives animation frames and inspects what the
// page produced. This is not a browser — WebAssembly, the skin XML parsing and
// the LCD upload are stubbed — but it executes every line of page wiring, which
// is far more than a syntax check.
//
//   node page-check.mjs              # boot armfir.elf, framebuffer off
//   node page-check.mjs --fb=0x30602000   # with the RAM framebuffer probe on
//   node page-check.mjs --fw=img

import { readFile } from 'node:fs/promises';
import { fileURLToPath } from 'node:url';
import { join } from 'node:path';

const here = fileURLToPath(new URL('./', import.meta.url));
const args = new Map(process.argv.slice(2).map((arg) => {
  const [key, value = ''] = arg.replace(/^--/, '').split('=');
  return [key, value];
}));
const search = new URLSearchParams();
if (args.has('fb')) search.set('fb', args.get('fb'));
if (args.has('format')) search.set('format', args.get('format'));
if (args.has('fw')) search.set('fw', args.get('fw'));
const query = search.toString();

const failures = [];
const check = (name, ok, detail = '') => {
  console.log(`${ok ? 'PASS' : 'FAIL'}  ${name}${detail ? ' — ' + detail : ''}`);
  if (!ok) failures.push(name);
};

// ---------------------------------------------------------------- DOM stubs

class ClassList {
  constructor() { this.set = new Set(); }
  add(name) { this.set.add(name); }
  remove(name) { this.set.delete(name); }
  contains(name) { return this.set.has(name); }
}

class Element {
  constructor(tag, id = '') {
    this.tagName = tag;
    this.id = id;
    this.textContent = '';
    this.innerHTML = '';
    this.className = '';
    this.classList = new ClassList();
    this.style = {};
    this.dataset = {};
    this.disabled = false;
    this.checked = false;
    this.value = '';
    this.title = '';
    this.src = '';
    this.children = [];
    this.listeners = new Map();
  }
  appendChild(child) { this.children.push(child); return child; }
  addEventListener(type, handler) {
    if (!this.listeners.has(type)) this.listeners.set(type, []);
    this.listeners.get(type).push(handler);
  }
  dispatch(type, event = {}) {
    for (const handler of this.listeners.get(type) ?? []) handler({ preventDefault() {}, ...event });
  }
  querySelectorAll() { return []; }
}

const byId = new Map();
const pressedKeys = [];
function getElementById(id) {
  if (!byId.has(id)) byId.set(id, new Element('div', id));
  return byId.get(id);
}

const lcd = {
  uploads: 0,
  lastWidth: 0,
  lastHeight: 0,
  lastData: null,
  texts: [],
  context: {
    fillStyle: '', font: '',
    createImageData(w, h) {
      return { width: w, height: h, data: new Uint8ClampedArray(w * h * 4) };
    },
    putImageData(image) {
      lcd.uploads += 1;
      lcd.lastWidth = image.width;
      lcd.lastHeight = image.height;
      lcd.lastData = image.data;
    },
    fillText(text) { lcd.texts.push(text); },
  },
};
const screen = getElementById('screen');
screen.getContext = () => lcd.context;
// Seed the control defaults the real HTML ships in its value="" attributes.
getElementById('rate').value = '20000';
getElementById('fbFormat').value = 'rgb565';
getElementById('fbAddr').value = '0x30602000';
getElementById('scanChunks').value = '5';

/** Tiny attribute-soup XML stand-in: enough for skin.primeskin. */
class MiniDoc {
  constructor(text) { this.text = text; }
  querySelector(selector) {
    if (selector !== 'screen') return null;
    const match = this.text.match(/<screen\b([^>]*)\/>/);
    if (!match) return null;
    const attrs = new Attrs(match[1]);
    return { getAttribute: (name) => attrs.get(name) };
  }
  querySelectorAll(selector) {
    if (selector !== 'keys > key') return [];
    const out = [];
    const keyRe = /<key\b([^>]*)>([\s\S]*?)<\/key>/g;
    let match;
    while ((match = keyRe.exec(this.text))) {
      const attrs = new Attrs(match[1]);
      const mainMatch = match[2].match(/<main\b([^>]*)\/>/);
      out.push({
        getAttribute: (name) => attrs.get(name),
        querySelector: (sel) => {
          if (sel !== 'main' || !mainMatch) return null;
          const mainAttrs = new Attrs(mainMatch[1]);
          return { getAttribute: (name) => mainAttrs.get(name) };
        },
      });
    }
    return out;
  }
}
class Attrs {
  constructor(text) { this.text = text; }
  get(name) {
    const match = this.text.match(new RegExp(`\\b${name}="([^"]*)"`));
    return match ? match[1] : null;
  }
}

globalThis.document = {
  getElementById,
  createElement: (tag) => new Element(tag),
  querySelectorAll: () => pressedKeys.filter((el) => el.classList.contains('pressed')),
};
globalThis.window = { addEventListener() {} };
globalThis.DOMParser = class { parseFromString(text) { return new MiniDoc(text); } };
globalThis.location = { search: query ? `?${query}` : '' };

let rafCallback = null;
globalThis.requestAnimationFrame = (callback) => { rafCallback = callback; return 1; };
globalThis.performance = { now: () => now };

const files = new Map();
async function serveFetch(url) {
  const relative = String(url).replace(/^\.\//, '').replace(/^\//, '');
  if (!files.has(relative)) {
    try { files.set(relative, new Uint8Array(await readFile(join(here, relative)))); }
    catch { files.set(relative, null); }
  }
  const bytes = files.get(relative);
  if (!bytes) return { ok: false, status: 404, async text() { return ''; }, async arrayBuffer() { return new ArrayBuffer(0); } };
  return {
    ok: true,
    status: 200,
    async text() { return new TextDecoder().decode(bytes); },
    async arrayBuffer() { return bytes.slice().buffer; },
  };
}
globalThis.fetch = serveFetch;

// ---------------------------------------------------------------- drive frames

let now = 0;
const frame = () => {
  now += 16.7;
  const callback = rafCallback;
  rafCallback = null;
  if (callback) callback(now);
};

const status = () => getElementById('status').textContent;
const text = (id) => getElementById(id).textContent;

await import('./app.js');

// app.js kicks off main() without awaiting it; give it a few event-loop turns
// plus frames so wasm loads, the skin binds and the first ticks run.
for (let i = 0; i < 60; i += 1) {
  await new Promise((resolve) => setTimeout(resolve, 10));
  frame();
  if (status().startsWith('booted')) break;
}
frame();

console.log('# headless page run' + (query ? ` (?${query})` : ''));
check('page reached a booted state', status().startsWith('booted'), status().slice(0, 120));
check('firmware label is shown', /armfir\.elf|HPPrime_OS\.img/.test(text('firmwareName')), text('firmwareName'));
check('instruction counter starts at zero before Run', Number(text('instr').replace(/,/g, '')) === 0, text('instr'));
check('pc panel is filled', /^0x[0-9a-f]{8}/.test(text('pc')), text('pc'));
check('ram base panel is filled', /^0x[0-9a-f]{8}/.test(text('ramBase')), text('ramBase'));
check('key matrices are rendered', text('keyMatrix').split('\n').length === 8);

// Press Run like a user would, then let the animation loop hit the wall.
getElementById('run').dispatch('click');
for (let i = 0; i < 40; i += 1) {
  frame();
  if (/^(left image|undecoded instruction): /.test(status())) break;
}
// The status line is now the wall sentence itself (fault kind first).
const stopped = /^(left image|undecoded instruction): /.test(status());
check('run loop executes instructions', Number(text('instr').replace(/,/g, '')) > 0, text('instr'));
check('fault panel matches the loop state',
  stopped ? text('wallFault') !== 'none' && text('wallFault') !== '—' : text('wallFault') === 'none',
  text('wallFault'));
check('status line states the wall in one actionable sentence',
  !stopped || /^(left image|undecoded instruction|no fault): .*pc 0x[0-9a-f]{8}.*sp 0x[0-9a-f]{8} is (inside|outside) DRAM/.test(status()),
  status());
check('skipped-word panel is populated or explicitly none',
  text('skipped') === 'none' || /^0x[0-9a-f]{8} op=0x[0-9a-f]{8}/.test(text('skipped')),
  text('skipped').split('\n')[0]);

// Wall panel: fault, faulting instruction, registers, tail.
check('wall panel names the fault', /left image|undecoded|none/.test(text('wallFault')), text('wallFault'));
check('wall panel identifies the faulting instruction',
  /^0x[0-9a-f]{8} [TA] 0x[0-9a-f]{4,8}/.test(text('wallIns')), text('wallIns'));
check('wall panel decodes the instruction', text('wallText').length > 0 && text('wallText') !== '—',
  text('wallText'));
check('wall panel shows sp, lr and cpsr',
  /^0x[0-9a-f]{8}$/.test(text('wallSp')) && /^0x[0-9a-f]{8}$/.test(text('wallLr')) && /^0x[0-9a-f]{8}$/.test(text('wallCpsr')),
  `${text('wallSp')} / ${text('wallLr')} / ${text('wallCpsr')}`);
check('wall panel names where the pc came from',
  /pc-relative immediate|register |stack slot|memory \(|not a pc-writing/.test(text('wallSource')),
  text('wallSource'));

// A register-sourced wall must name that register and show its value.
const regBranch = text('wallText').match(/^(?:bx|blx) (r\d+|sp|lr|pc)$/);
check('pc source names the register for a register-sourced wall',
  !regBranch || text('wallSource') === 'register ' + regBranch[1],
  text('wallText') + ' -> ' + text('wallSource'));
// Re-baselined core (web/README.md "Freeze pin"): the ELF no longer walls at
// `blx r2` with r2 = 0 — it runs into the __wfindnext scan and the frame
// burst ends on the instruction budget. The old frozen-wall assertion became
// its inverse: if this fires, an artifact older than the re-baseline is back.
const frozenTarget = text('firmwareName').includes('armfir.elf');
check('re-baselined core no longer walls at blx r2',
  !frozenTarget || (text('wallFault') === 'none' && text('wallText') !== 'blx r2'),
  text('wallFault') + ' | ' + text('wallText'));
check('register dump lists r0..r15 with aliases',
  ['r0 ', 'r7 ', 'r13/sp', 'r14/lr', 'r15/pc'].every((token) => text('registers').includes(token)) &&
    (text('registers').match(/0x[0-9a-f]{8}/g) || []).length === 16,
  text('registers').split(String.fromCharCode(10))[3] || text('registers'));
check('register dump reports sp placement',
  /^sp (inside|outside) DRAM \(0x[0-9a-f]{8}\.\.0x[0-9a-f]{8}\)/.test(text('registerNote')),
  text('registerNote'));
check('register dump agrees with the wall sp row', text('registers').includes(text('wallSp')), text('wallSp'));
check('tail panel lists retained instructions',
  /^0x[0-9a-f]{8} [TA] 0x[0-9a-f]{4,8}/.test(text('tail')),
  text('tail').split(String.fromCharCode(10)).pop());

// Key hitboxes: the skin builder must have created 51 of them.
const calc = getElementById('calc');
check('skin bound 51 key hitboxes', calc.children.length === 51, `${calc.children.length} hitboxes`);
const keyZero = calc.children.find((el) => el.dataset.code === '0');
check('key code 0 is wired to the ABI', Boolean(keyZero));
if (keyZero) {
  keyZero.dispatch('pointerdown');
  check('pressing a skin key updates the matrix panel',
    text('keyMatrix').split(String.fromCharCode(10))[0] !== 'row 0: 00000000' || text('keyStats').startsWith('1 held'),
    text('keyStats'));
  check('key label says captured, not delivered', /captured, not yet delivered/.test(getElementById('keyshint').textContent),
    getElementById('keyshint').textContent);
  keyZero.dispatch('pointerup');
}

check('LCD received at least one upload', lcd.uploads > 0, `${lcd.uploads} uploads`);
check('LCD canvas is 320x240', lcd.lastWidth === 320 && lcd.lastHeight === 240, `${lcd.lastWidth}x${lcd.lastHeight}`);
if (query.includes('fb=') || getElementById('fbOn').checked) {
  check('framebuffer badge reports an address', /@ 0x[0-9a-f]{8}/.test(text('fbStatus')), text('fbStatus'));
  // The badge's two honest states. With the framebuffer enabled the blit
  // pipeline must report geometry and version — the ELF pane via
  // `GetActiveLCD`, a pinned raw probe on either container (the boot moves an
  // out-of-RAM pin into the loaded image's window first). With it merely
  // configured — an empty `?fb=` never pins one, so the checkbox stays off on
  // the update image, which faults in its 47-instruction loader before any
  // display bring-up — the badge honestly stays "pending". Asserting the
  // geometry contract in that state is what made `--fb --fw=img` fail on every
  // tree since the check existed
  // (docs/evidence/2026-12-06-followups-batch.md, ERRATA 7).
  check('framebuffer badge reports the geometry and version',
    getElementById('fbOn').checked
      ? /320x240 · version \d+/.test(text('fbStatus'))
      : /pending RGB565 @ 0x[0-9a-f]{8}/.test(text('fbStatus')),
    text('fbStatus'));
  // With the loop stopped, further frames must not re-upload pixels.
  if (stopped) {
    const uploadsBefore = lcd.uploads;
    for (let i = 0; i < 10; i += 1) frame();
    check('a stopped machine repaints nothing', lcd.uploads === uploadsBefore,
      `${lcd.uploads - uploadsBefore} extra upload(s)`);
  } else {
    const instrText = () => Number(text('instr').replace(/,/g, ''));
    const beforePause = instrText();
    for (let i = 0; i < 20 && instrText() === beforePause; i += 1) frame();
    check('machine is live before the pause', instrText() > beforePause,
      `${beforePause.toLocaleString()} -> ${instrText().toLocaleString()}`);
    getElementById('run').dispatch('click');
    const uploadsBefore = lcd.uploads;
    for (let i = 0; i < 10; i += 1) frame();
    check('a paused machine repaints nothing', lcd.uploads === uploadsBefore,
      `${lcd.uploads - uploadsBefore} extra upload(s)`);
  }
} else {
  check('status placeholder names the panel as non-output',
    lcd.texts.some((line) => line.includes('not calculator output')), lcd.texts[0] || '');
  // Review ruling: "not redrawn when nothing changed" is only half of the
  // drawStatusPanel guard, and half a guard is structurally vacuous — a panel
  // that never draws at all would pass it. Prove both edges, on a machine that
  // is demonstrably live first: unchanged lines mean no upload, changed lines
  // (one step, or a re-boot when the machine already faulted) mean an upload.
  const instrText = () => Number(text('instr').replace(/,/g, ''));
  if (!stopped) {
    const beforePause = instrText();
    for (let i = 0; i < 20 && instrText() === beforePause; i += 1) frame();
    check('machine is live before the pause', instrText() > beforePause,
      `${beforePause.toLocaleString()} -> ${instrText().toLocaleString()}`);
    getElementById('run').dispatch('click');
  }
  const uploadsBefore = lcd.uploads;
  for (let i = 0; i < 10; i += 1) frame();
  check('status panel is not redrawn when nothing changed', lcd.uploads === uploadsBefore,
    `${lcd.uploads - uploadsBefore} extra upload(s)`);
  if (stopped) getElementById('reset').dispatch('click');
  else getElementById('step').dispatch('click');
  frame();
  check('status panel redraws when the content changes', lcd.uploads > uploadsBefore,
    `${lcd.uploads - uploadsBefore} upload(s) after the change`);
}

// Pause/resume and scan buttons must not throw.
for (const id of ['run', 'scan', 'scnapshot', 'scanRank', 'fbApply', 'keyClear', 'step']) {
  try {
    getElementById(id).dispatch('click');
  } catch (error) {
    check(`${id} handler runs`, false, error.message);
  }
}
frame();
frame();
check('interactive handlers ran without throwing', true, 'run, scan, snapshot, rank, apply, keys, step');

console.log(`\n${failures.length ? 'FAILED: ' + failures.join(', ') : 'all page checks passed'}`);
if (failures.length) process.exitCode = 1;
