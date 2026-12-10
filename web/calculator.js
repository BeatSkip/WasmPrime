// The calculator page: skin, screen, keyboard, saved disk and debug panel.
// Everything about the emulated machine is in calculator-runtime.js.

import { FIRMWARE, LCD_HEIGHT, LCD_WIDTH, hex32, instantiateWasm } from './machine.js';
import { Calculator, MIN_MIPS, REAL_MIPS, Statistics, TOUCH } from './calculator-runtime.js';

const $ = (id) => document.getElementById(id);

/** Share of the measured host speed given to the emulated CPU; the rest is headroom. */
const HOST_SHARE = 0.5;

let calc = null;
let hostMips = 0;
let freshDisk = null;

function message(text, bad = false) {
  $('message').hidden = !text;
  $('message').textContent = text;
  $('message').classList.toggle('bad', bad);
}

// ------------------------------------------------------------------ settings

/** Per-browser conveniences; the page works the same without them. */
const remember = {
  get(key) {
    try { return localStorage.getItem(`prime.${key}`); } catch { return null; }
  },
  set(key, value) {
    try { localStorage.setItem(`prime.${key}`, value); } catch { /* private window */ }
  },
};

/** The calculator's C: drive, kept in IndexedDB. */
const storage = {
  async run(mode, action) {
    const db = await new Promise((resolve, reject) => {
      const open = indexedDB.open('hp-prime', 1);
      open.onupgradeneeded = () => open.result.createObjectStore('disk');
      open.onsuccess = () => resolve(open.result);
      open.onerror = () => reject(open.error);
    });
    try {
      return await new Promise((resolve, reject) => {
        const transaction = db.transaction('disk', mode);
        const request = action(transaction.objectStore('disk'));
        transaction.oncomplete = () => resolve(request.result);
        transaction.onabort = () => reject(transaction.error);
      });
    } finally {
      db.close();
    }
  },
  load: () => storage.run('readonly', (disk) => disk.get('C')),
  save: (bytes) => storage.run('readwrite', (disk) => disk.put(bytes, 'C')),
  clear: () => storage.run('readwrite', (disk) => disk.delete('C')),
};

let savedVersion = 0n;

async function saveDisk() {
  if (!calc?.alive) return;
  const version = calc.machine.ex.prime_disk_version();
  if (version === savedVersion) return;
  savedVersion = version;
  try {
    await storage.save(calc.machine.saveDisk());
  } catch (error) {
    console.warn('The calculator could not be saved in this browser:', error);
  }
}

// ------------------------------------------------------------------ input

const keyElements = new Map();
const held = new Set();

function setKey(code, down) {
  if (!calc || held.has(code) === down) return;
  if (down) held.add(code); else held.delete(code);
  keyElements.get(code)?.classList.toggle('down', down);
  calc.key(code, down);
}

function releaseKeys() {
  for (const code of [...held]) setKey(code, false);
}

async function buildKeys() {
  const text = await (await download('./assets/skin.primeskin')).text();
  const skin = new DOMParser().parseFromString(text, 'application/xml');
  const keys = skin.querySelector('keys');
  const number = (element, name) => Number(element.getAttribute(name));
  for (const key of skin.querySelectorAll('keys > key')) {
    const code = number(key, 'code');
    const button = document.createElement('button');
    button.type = 'button';
    button.className = 'key';
    button.tabIndex = -1; // the computer's keyboard types directly
    button.setAttribute('aria-label', key.getAttribute('note'));
    const x = number(key, 'x');
    const y = number(key, 'y');
    button.style.left = `${((x + number(keys, 'xoffset')) / 381) * 100}%`;
    button.style.top = `${((y + number(keys, 'yoffset')) / 797) * 100}%`;
    button.style.width = `${((number(key, 'x2') - x) / 381) * 100}%`;
    button.style.height = `${((number(key, 'y2') - y) / 797) * 100}%`;
    button.addEventListener('pointerdown', (event) => {
      if (event.button !== 0) return;
      event.preventDefault();
      button.setPointerCapture(event.pointerId);
      setKey(code, true);
    });
    button.addEventListener('lostpointercapture', () => setKey(code, false));
    $('calc').append(button);
    keyElements.set(code, button);
  }
}

function wireTouch() {
  const screen = $('screen');
  let finger = null;
  let at = [0, 0];
  const locate = (event) => {
    const box = screen.getBoundingClientRect();
    const scale = (value, size, limit) => Math.max(0, Math.min(limit - 1, Math.floor((value / size) * limit)));
    at = [scale(event.clientX - box.left, box.width, LCD_WIDTH), scale(event.clientY - box.top, box.height, LCD_HEIGHT)];
  };
  screen.addEventListener('pointerdown', (event) => {
    if (!calc || finger !== null || event.button !== 0) return;
    finger = event.pointerId;
    screen.setPointerCapture(finger);
    locate(event);
    calc.touch(...at, TOUCH.begin);
  });
  screen.addEventListener('pointermove', (event) => {
    if (event.pointerId !== finger) return;
    locate(event);
    calc.touch(...at, TOUCH.move);
  });
  screen.addEventListener('lostpointercapture', (event) => {
    if (event.pointerId !== finger) return;
    finger = null;
    calc.touch(...at, TOUCH.end);
  });
}

const ALPHA = 36;
const SHIFT = 41;
const PC_KEYS = {
  ArrowUp: 2, ArrowLeft: 7, ArrowRight: 8, ArrowDown: 12, Escape: 4, Home: 5, Backspace: 19, Delete: 19, Enter: 30,
  0: 47, 1: 42, 2: 43, 3: 44, 4: 37, 5: 38, 6: 39, 7: 32, 8: 33, 9: 34,
  '+': 50, '-': 45, '*': 40, '/': 35, '.': 48, ',': 29, '^': 20, '(': 28, ' ': 49,
};
/** Skin keys that carry A to Z. */
const LETTERS = [14, 15, 16, 17, 18, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 31, 32, 33, 34, 35, 37, 38, 39, 40, 42, 43];

function wireKeyboard() {
  const down = new Map(); // physical key -> skin key, as Shift may change `key` before release
  const tap = (code) => { calc.key(code, true); calc.key(code, false); };
  addEventListener('keydown', (event) => {
    if (!calc || event.ctrlKey || event.metaKey || event.altKey) return;
    if (event.target.closest?.('.bar, #debug')) return;
    const letter = /^[a-z]$/i.test(event.key) ? LETTERS[event.key.toUpperCase().charCodeAt(0) - 65] : undefined;
    const code = Object.hasOwn(PC_KEYS, event.key) ? PC_KEYS[event.key] : undefined;
    if (letter === undefined && code === undefined && event.key !== '=') return;
    event.preventDefault();
    if (letter !== undefined) {
      tap(ALPHA);
      tap(letter);
    } else if (event.key === '=') {
      tap(SHIFT);
      tap(PC_KEYS['.']);
    } else if (!event.repeat) {
      down.set(event.code, code);
      setKey(code, true);
    }
  });
  addEventListener('keyup', (event) => {
    if (!down.has(event.code)) return;
    setKey(down.get(event.code), false);
    down.delete(event.code);
  });
  addEventListener('blur', () => { down.clear(); releaseKeys(); });
}

// ------------------------------------------------------------------ running

const stats = new Statistics();
let image = null;

function paint() {
  const { machine } = calc;
  if (!machine.syncActiveLcd()) return false;
  const frame = machine.blit();
  if (!frame.changed) return false;
  if (image?.width !== frame.w || image.height !== frame.h) image = new ImageData(frame.w, frame.h);
  image.data.set(machine.framebufferView());
  $('screen').getContext('2d').putImageData(image, 0, 0);
  return true;
}

function animate() {
  requestAnimationFrame(animate);
  if (!calc.alive) return;
  try {
    const frame = calc.frame();
    stats.add(frame, paint());
  } catch (error) {
    calc.alive = false;
    console.error(error);
  }
  if (!calc.alive) {
    const pc = hex32(calc.machine.ex.prime_pc());
    message(`The calculator crashed at ${pc}. Press Restart to continue.`, true);
  }
}

function restart() {
  releaseKeys();
  const chosen = $('speed').value;
  calc.restart(chosen === 'auto' ? Math.max(MIN_MIPS, hostMips * HOST_SHARE) : Number(chosen));
  stats.clear();
  message('');
}

// ------------------------------------------------------------------ debug panel

const percent = (value) => `${(value * 100).toFixed(value < 0.1 ? 1 : 0)}%`;

function missingServices(ex) {
  let count = 0;
  for (let i = ex.prime_hle_rows() - 1; i >= 0; i -= 1) count += ex.prime_hle_state(i) === 3 ? 1 : 0;
  return count;
}

function updateDebug() {
  const now = stats.take(calc.mips);
  if ($('debug').hidden || !calc.alive) return;
  const { ex } = calc.machine;
  if (now.hostMips) hostMips = now.hostMips;
  const steps = Number(ex.prime_instructions());
  $('clock').textContent = `${percent(now.clock)} of real time`;
  $('cpu').textContent = `${calc.mips} MIPS`;
  $('versus').textContent = `about ${percent(calc.mips / REAL_MIPS)} of its speed`;
  $('load').textContent = `${percent(now.load)} (${now.executedMips.toFixed(1)} MIPS)`;
  $('host').textContent = `${hostMips.toFixed(0)} MIPS`;
  $('fps').textContent = `${now.fps.toFixed(0)} fps`;
  $('repaints').textContent = `${now.repaints.toFixed(1)} per second`;
  $('frameTime').textContent = `${now.frameMs.toFixed(1)} ms, worst ${now.worstMs.toFixed(1)} ms`;
  $('uptime').textContent = `${(steps / calc.stepsPerMs / 1000).toFixed(0)} s`;
  $('instructions').textContent = `${(calc.executed() / 1e6).toFixed(1)} M`;
  $('pc').textContent = hex32(ex.prime_pc());
  $('missing').textContent = `${missingServices(ex)}`;
}

function showDebug(on) {
  $('debug').hidden = !on;
  $('debugToggle').setAttribute('aria-expanded', `${on}`);
  remember.set('debug', on ? '1' : '');
}

// ------------------------------------------------------------------ start

async function download(url) {
  const response = await fetch(url);
  if (!response.ok) throw new Error(`${url} is missing (${response.status}). Start the page with run.cmd.`);
  return response;
}
const bytes = async (url) => new Uint8Array(await (await download(url)).arrayBuffer());

async function start() {
  const speed = remember.get('speed');
  if ([...$('speed').options].some((option) => option.value === speed)) $('speed').value = speed;
  showDebug(remember.get('debug') === '1' || new URLSearchParams(location.search).has('debug'));
  $('debugToggle').addEventListener('click', () => showDebug($('debug').hidden));

  const [wasm, disk, firmware] = await Promise.all([
    bytes('./prime_wasm.wasm'), bytes('./disk.bin'), bytes(FIRMWARE.elf.url), buildKeys(),
  ]);
  freshDisk = disk;
  const machine = await instantiateWasm(wasm);
  machine.attachDisk(freshDisk);
  const ready = new Calculator(machine, firmware);
  hostMips = ready.measureHost();
  // The measurement ran the firmware, so start again from a clean disk.
  machine.attachDisk(freshDisk);
  const saved = await storage.load().catch(() => null);
  if (saved && !machine.restoreDisk(saved)) console.warn('The saved calculator is damaged; starting fresh.');
  savedVersion = machine.ex.prime_disk_version();
  calc = ready;
  restart();

  wireTouch();
  wireKeyboard();
  $('restart').addEventListener('click', restart);
  $('reset').addEventListener('click', async () => {
    if (!confirm('Erase everything stored on this calculator and start over?')) return;
    machine.attachDisk(freshDisk);
    savedVersion = machine.ex.prime_disk_version();
    restart();
    await storage.clear().catch(() => {});
  });
  $('speed').addEventListener('change', () => {
    remember.set('speed', $('speed').value);
    restart();
  });
  setInterval(updateDebug, 500);
  setInterval(saveDisk, 1000);
  requestAnimationFrame(animate);
}

start().catch((error) => {
  console.error(error);
  message(`Could not start: ${error.message}`, true);
});
