// Shared machine flow for the HP Prime demo.
//
// No DOM and no Node-only APIs live here: the pages and the node checks drive
// the emulator through this module, so the headless check exercises the same
// boot/run/framebuffer/scan path the page does.
//
// ABI summary (see crates/prime-wasm/src/lib.rs for the full contract):
//   prime_alloc / prime_dealloc        stage the firmware bytes
//   prime_load(ptr, len)               0 ok — accepts .elf and .img
//   prime_image_kind()                 0 none, 1 img, 2 elf
//   prime_ram_base / prime_ram_ptr / prime_ram_len
//   prime_run(steps)                   0 budget, 1 fault, 2 no machine
//   prime_set_lenient(on)              skip undecodable Thumb-2 words
//   prime_fb_blit(addr, fmt, stride, w, h) -> RGBA in wasm memory
//   prime_fb_version()                 bumps only when pixels changed
//   prime_key_down/up(code)            8x8 matrix of the lab page, not delivered
//   prime_send_key / prime_send_touch  real input, see calculator-runtime.js
//   prime_disk_*                       the calculator's drives
//   prime_usb_*                        the USB port, see calculator-runtime.js
//   prime_set_steps_per_tick(n)        emulated CPU speed
//   prime_run_fast / prime_jit_*       see Translator
//   prime_scan_snapshot/changed/candidates  RAM-change probe

import { decodeInstruction } from './disasm.js';

export const LCD_WIDTH = 320;
export const LCD_HEIGHT = 240;
export const LCD_BYTES_RGB565 = LCD_WIDTH * LCD_HEIGHT * 2; // 153_600
export const LCD_BYTES_RGBA8888 = LCD_WIDTH * LCD_HEIGHT * 4; // 307_200

/** Framebuffer formats understood by prime_fb_blit. */
export const FB_FORMAT = { rgb565: 0, rgba8888: 1, bgra8888: 2 };
export const FB_FORMAT_NAMES = ['RGB565', 'RGBA8888', 'BGRA8888'];

/** Firmware kept in `../firmware/`, one copy for the CLI, the wasm build and the page. */
export const FIRMWARE = {
  elf: { url: '../firmware/armfir-2025-15270.elf', label: 'armfir.elf — PrimeShim 2025-15270 (executes)' },
  img: { url: '../firmware/HPPrime_OS.img', label: 'HPPrime_OS.img — update image (does not execute yet)' },
};

export const KIND_NAMES = ['none', 'img', 'elf'];
export const FAULT_NAMES = ['none', 'undecoded instruction', 'left image', 'no machine'];

export function hex32(value) {
  return '0x' + (value >>> 0).toString(16).padStart(8, '0');
}

/**
 * wasm exports `u32` as a signed i32, so every 32-bit value that crosses the
 * ABI boundary must be normalised — otherwise RAM bases at 0x80000000 arrive as
 * -2147483648 and address arithmetic silently breaks.
 */
export const u32 = (value) => value >>> 0;

/** Instantiate the dependency-free module (plain WebAssembly, no glue). */
export async function instantiateWasm(bytes) {
  const { instance } = await WebAssembly.instantiate(bytes, {});
  return new PrimeMachine(instance.exports);
}

export class PrimeMachine {
  /** @param {WebAssembly.Exports} exports */
  constructor(exports) {
    this.ex = exports;
    this.image = null;
    this.imageName = '';
    this.kind = 0;
    this.base = 0;
    this.entry = 0;
    this._buffer = null;
    this._heap = null;
    this._fbGeometry = null;
    this._fbVersion = 0;
  }

  /** Cached byte view of wasm memory; re-made whenever the buffer grows. */
  heap() {
    const buffer = this.ex.memory.buffer;
    if (buffer !== this._buffer) {
      this._buffer = buffer;
      this._heap = new Uint8Array(buffer);
    }
    return this._heap;
  }

  /** Call `fn(ptr, len)` with a temporary copy of `bytes` in wasm memory. */
  staged(bytes, fn) {
    const ptr = this.ex.prime_alloc(bytes.length);
    if (!ptr) throw new Error('prime_alloc returned null (out of wasm memory?)');
    this.heap().set(bytes, ptr);
    const rc = fn(ptr, bytes.length);
    this.ex.prime_dealloc(ptr, bytes.length);
    return rc;
  }

  // ------------------------------------------------------------ disks

  /** Attach the disk archive made by `prime-run --pack-disk`. */
  attachDisk(archive) {
    if (this.staged(archive, this.ex.prime_disk_attach) !== 0) throw new Error('not a disk archive');
  }

  /** Put back a drive saved by `saveDisk`; false when the archive is damaged. */
  restoreDisk(archive) {
    return archive.length > 0 && this.staged(archive, this.ex.prime_disk_restore) === 0;
  }

  /** The user's drive (C:) as an archive. */
  saveDisk() {
    const len = this.ex.prime_disk_save();
    const ptr = this.ex.prime_disk_ptr();
    return this.heap().slice(ptr, ptr + len);
  }

  // ------------------------------------------------------------ USB

  /** Send one report of at most 64 bytes; false when the queue is full. */
  usbSend(report) {
    this.heap().set(report, this.ex.prime_usb_ptr());
    return this.ex.prime_usb_send(report.length) === 1;
  }

  /** The next report from the calculator, or null. */
  usbReceive() {
    const len = this.ex.prime_usb_receive();
    const ptr = this.ex.prime_usb_ptr();
    return len ? this.heap().slice(ptr, ptr + len) : null;
  }

  /**
   * Copy firmware bytes into wasm memory and boot.
   * Accepts the PrimeShim ELF and the update image.
   */
  loadImage(bytes, name = 'firmware') {
    const rc = this.staged(bytes, this.ex.prime_load);
    if (rc !== 0) throw new Error(`prime_load rejected ${name} (rc=${rc})`);
    this.image = bytes;
    this.imageName = name;
    this.kind = this.ex.prime_image_kind();
    this.base = u32(this.ex.prime_ram_base());
    this.entry = u32(this.ex.prime_entry_pc());
    this._fbGeometry = null;
    this._fbVersion = this.ex.prime_fb_version();
    return this.stats();
  }

  /** Run up to `maxSteps` instructions; true when the machine is still live. */
  run(maxSteps) {
    return this.ex.prime_run(maxSteps) === 0;
  }

  /** Run until the machine stops or the chunk budget is exhausted. */
  runUntilStop({ chunk = 200_000, maxChunks = 40 } = {}) {
    let chunks = 0;
    let live = true;
    while (chunks < maxChunks) {
      live = this.run(chunk);
      chunks += 1;
      if (!live) break;
    }
    return { chunks, live, ...this.stats() };
  }

  stats() {
    const ex = this.ex;
    const instructions = Number(ex.prime_instructions());
    const fault = ex.prime_last_fault();
    return {
      instructions,
      pc: u32(ex.prime_pc()),
      thumb: ex.prime_thumb() === 1,
      fault,
      faultName: FAULT_NAMES[fault] ?? 'unknown',
      mmioReads: u32(ex.prime_mmio_reads()),
      mmioWrites: u32(ex.prime_mmio_writes()),
      base: u32(ex.prime_ram_base()),
      entry: this.entry,
      kind: this.kind,
      kindName: KIND_NAMES[this.kind] ?? 'unknown',
    };
  }

  /** Recorded MMIO first touches, normalised for the UI. */
  mmioTouches(limit = 128) {
    const count = Math.min(u32(this.ex.prime_mmio_count()), limit);
    const out = [];
    for (let i = 0; i < count; i += 1) {
      out.push({
        addr: u32(this.ex.prime_mmio_addr(i)),
        write: this.ex.prime_mmio_kind(i) === 1,
        pc: u32(this.ex.prime_mmio_pc(i)),
      });
    }
    return out;
  }

  /** All 16 registers, normalised. */
  registers() {
    const out = new Array(16);
    for (let i = 0; i < 16; i += 1) out[i] = u32(this.ex.prime_reg(i));
    return out;
  }

  /** CPSR at the last step. */
  cpsr() {
    return u32(this.ex.prime_cpsr());
  }

  /** Little-endian word from emulated RAM (0 outside), no MMIO side effects. */
  peek32(addr) {
    return u32(this.ex.prime_peek32(addr >>> 0));
  }

  /**
   * The word at an undecoded-instruction wall: pc-4 in Thumb mode is the
   * encoding that stopped the CPU. Returns 0 for "left image" faults, where
   * the interesting evidence is `skipped()` / the branch, not an opcode.
   */
  wallOpcode() {
    if (this.ex.prime_last_fault() !== 1) return 0;
    return this.peek32((u32(this.ex.prime_pc()) - 4) >>> 0);
  }

  /**
   * Describe retained tail record `i` (the core keeps the last 64 attempted
   * instructions: full word for ARM, first halfword for Thumb). The width is
   * recovered by comparing the record with memory at its pc, exactly like the
   * CLI does, then decoded by disasm.js.
   */
  describeTail(i) {
    const pc = u32(this.ex.prime_tail_pc(i));
    const stored = u32(this.ex.prime_tail_op(i));
    const word32 = this.peek32(pc);
    const hw1 = word32 & 0xffff;
    const looksThumb32 = ((hw1 >>> 11) & 0x1f) >= 0x1d;
    const armMatch = stored === word32;
    const thumbMatch = stored === hw1;
    let thumb;
    let wide;
    let word;
    if (thumbMatch && (looksThumb32 || !armMatch)) {
      thumb = true;
      wide = looksThumb32;
      word = wide ? word32 : hw1;
    } else if (armMatch) {
      thumb = false;
      wide = true;
      word = word32;
    } else {
      // Neither comparison matched (pc outside RAM): trust what the core stored.
      thumb = true;
      wide = false;
      word = stored;
    }
    return { pc, stored, word, thumb, wide, text: decodeInstruction(word, pc, { thumb, wide }) };
  }

  /** Last `limit` attempted instructions, oldest first. */
  tail(limit = 6) {
    const count = u32(this.ex.prime_tail_len());
    const start = Math.max(0, count - limit);
    const out = [];
    for (let i = start; i < count; i += 1) out.push(this.describeTail(i));
    return out;
  }

  /**
   * The instruction at the wall: the core pushes a tail record before it
   * executes, so the last record is the one that faulted or branched out of the
   * image. Returns null before anything has run.
   */
  faultInstruction() {
    const count = u32(this.ex.prime_tail_len());
    if (!count) return null;
    return this.describeTail(count - 1);
  }

  /** Words lenient mode skipped (firmware's real decode gaps). */
  skipped() {
    const count = this.ex.prime_skipped_count();
    const out = [];
    for (let i = 0; i < count; i += 1) {
      out.push({ pc: u32(this.ex.prime_skipped_pc(i)), op: u32(this.ex.prime_skipped_op(i)) });
    }
    return out;
  }

  setLenient(on) {
    return this.ex.prime_set_lenient(on ? 1 : 0) === 1;
  }

  // ------------------------------------------------------------ framebuffer

  /**
   * Point the LCD at an emulated address.
   * `format` is FB_FORMAT.rgb565 or FB_FORMAT.rgba8888; `stride` 0 means tight.
   */
  setFramebuffer({ addr, format = FB_FORMAT.rgb565, stride = 0, width = LCD_WIDTH, height = LCD_HEIGHT }) {
    this._fbGeometry = { addr: u32(addr), format, stride, width, height };
    return this._fbGeometry;
  }

  get framebuffer() {
    return this._fbGeometry;
  }

  /**
   * Read the active LCD pane geometry reported by the guest's `GetActiveLCD`
   * service (`null` until the OS calls `GetActiveLCD`).
   */
  activeLcd() {
    if (typeof this.ex.prime_lcd_active_addr !== 'function') return null;
    const addr = u32(this.ex.prime_lcd_active_addr());
    if (!addr) return null;
    return {
      addr,
      magicAddr: u32(this.ex.prime_lcd_magic_addr()),
      stride: u32(this.ex.prime_lcd_stride()),
      width: u32(this.ex.prime_lcd_w()),
      height: u32(this.ex.prime_lcd_h()),
      format: FB_FORMAT.bgra8888,
    };
  }

  /**
   * Point the framebuffer blit at the active OS LCD pane (`window1_bufferstart`
   * + `BGRA8888` + `bytes_per_line`), returning the geometry or `null` if the
   * OS has not initialised `GetActiveLCD` yet.
   */
  syncActiveLcd() {
    const lcd = this.activeLcd();
    if (!lcd || !lcd.width || !lcd.height) return null;
    return this.setFramebuffer({
      addr: lcd.addr,
      format: FB_FORMAT.bgra8888,
      stride: lcd.stride,
      width: lcd.width,
      height: lcd.height,
    });
  }

  /**
   * Convert the configured window into RGBA inside wasm memory.
   * Returns { status, version, changed, w, h, ptr, len }.
   * status: 0 ok, 1 outside RAM, 2 no machine, 3 bad format/geometry.
   */
  blit() {
    const geometry = this._fbGeometry;
    if (!geometry) return { status: 3, version: this._fbVersion, changed: false, w: 0, h: 0, ptr: 0, len: 0 };
    const { addr, format, stride, width, height } = geometry;
    const status = this.ex.prime_fb_blit(addr, format, stride, width, height);
    const version = this.ex.prime_fb_version();
    const changed = status === 0 && version !== this._fbVersion;
    this._fbVersion = version;
    return {
      status,
      version,
      changed,
      w: status === 0 ? u32(this.ex.prime_fb_w()) : 0,
      h: status === 0 ? u32(this.ex.prime_fb_h()) : 0,
      ptr: u32(this.ex.prime_fb_ptr()),
      len: this.ex.prime_fb_len(),
    };
  }

  /** Zero-copy view of the last blit's RGBA8888 pixels. */
  framebufferView() {
    const ptr = this.ex.prime_fb_ptr();
    const len = this.ex.prime_fb_len();
    if (!ptr || !len) return null;
    return new Uint8ClampedArray(this.ex.memory.buffer, ptr, len);
  }

  // ------------------------------------------------------------ key matrix

  /** Press matrix cell `code` (0..63). Captured, not yet delivered to the OS. */
  keyDown(code) {
    return this.ex.prime_key_down(code) === 1;
  }

  /** Release matrix cell `code`. Captured, not yet delivered to the OS. */
  keyUp(code) {
    return this.ex.prime_key_up(code) === 1;
  }

  clearKeys() {
    this.ex.prime_key_clear();
  }

  /** 8 bytes: row r, bit c = key code r*8+c. */
  keyMatrix() {
    const ptr = this.ex.prime_key_matrix_ptr();
    return new Uint8Array(this.ex.memory.buffer, ptr, 8).slice();
  }

  keysPressed() {
    return this.ex.prime_keys_pressed();
  }

  keyEvents() {
    return this.ex.prime_key_events();
  }

  // ------------------------------------------------------------ RAM scan

  /** Capture per-64-byte-block checksums; returns the block count. */
  snapshotScan() {
    return this.ex.prime_scan_snapshot();
  }

  scanChangedBytes() {
    return this.ex.prime_scan_changed_bytes();
  }

  /**
   * Rank RAM windows by changed bytes since the snapshot.
   * Returns [{ addr, changed, permille }] best first.
   */
  scanCandidates({ windowBytes = LCD_BYTES_RGB565, stepBytes = 1024, max = 8 } = {}) {
    const count = this.ex.prime_scan_candidates(windowBytes, stepBytes, max);
    const out = [];
    for (let i = 0; i < count; i += 1) {
      out.push({
        addr: u32(this.ex.prime_scan_cand_addr(i)),
        changed: this.ex.prime_scan_cand_changed(i),
        permille: this.ex.prime_scan_cand_permille(i),
      });
    }
    return out;
  }

  /**
   * One-shot probe: snapshot, run the firmware, rank windows.
   * This finds RAM that moves, not proven pixels — blitting a candidate still
   * has to be eyeballed.
   */
  scanForFramebuffer({ windowBytes = LCD_BYTES_RGB565, stepBytes = 1024, max = 8, runSteps = 200_000, chunks = 5 } = {}) {
    const blocks = this.snapshotScan();
    const { chunks: taken, live } = this.runUntilStop({ chunk: runSteps, maxChunks: chunks });
    const changedBytes = this.scanChangedBytes();
    const candidates = this.scanCandidates({ windowBytes, stepBytes, max });
    return { blocks, chunks: taken, live, changedBytes, candidates, ...this.stats() };
  }
}

/**
 * Compiles the firmware code the core translated to wasm (prime-core's jit.rs).
 * Create one after each `loadImage`; only `prime_run_fast` uses the result.
 */
export class Translator {
  constructor(machine) {
    this.machine = machine;
    this.table = machine.ex.__indirect_function_table;
    /** First table index for translated code; a later machine reuses it. */
    machine.tableStart ??= this.table.length;
    machine.ex.prime_jit_enable(machine.tableStart);
    /** Bytes of wasm compiled so far. */
    this.bytes = 0;
    this.compiling = false;
    this.stopped = false;
  }

  /** Call before loading another machine: its table indices get reused. */
  stop() {
    this.stopped = true;
  }

  /** The next module, or null; makes room for it in the table. */
  next() {
    const { ex } = this.machine;
    const len = ex.prime_jit_build();
    if (!len) return null;
    const missing = ex.prime_jit_table_end() - this.table.length;
    if (missing > 0) this.table.grow(missing + 256);
    this.bytes += len;
    const ptr = ex.prime_jit_ptr();
    return this.machine.heap().slice(ptr, ptr + len);
  }

  /** Compile what is waiting in the background, one module at a time. */
  poll() {
    if (this.compiling || this.stopped) return;
    const bytes = this.next();
    if (!bytes) return;
    this.compiling = true;
    WebAssembly.compile(bytes).then((module) => {
      if (!this.stopped) this.install(module);
    }).catch((error) => {
      // Not fatal: the core keeps interpreting what it never gets.
      console.warn('Translated code was refused:', error);
      this.stopped = true;
    }).finally(() => { this.compiling = false; });
  }

  install(module) {
    new WebAssembly.Instance(module, { e: { m: this.machine.ex.memory, t: this.table } });
    this.machine.ex.prime_jit_install();
  }

  /** Compile everything that is waiting, blocking. */
  compileNow() {
    for (let bytes = this.next(); bytes; bytes = this.next()) this.install(new WebAssembly.Module(bytes));
  }
}

/** Parse "0x80002000" / "80002000" into an unsigned 32-bit address. */
export function parseAddress(text) {
  const trimmed = String(text).trim();
  if (!trimmed) return null;
  const value = Number(trimmed);
  if (!Number.isFinite(value) || value < 0 || value > 0xffffffff) return null;
  return value >>> 0;
}

/** Query-string firmware switch: ?elf=<url>, ?img=<url> or ?fw=elf|img. */
export function firmwareFromQuery(search) {
  const params = new URLSearchParams(search ?? '');
  const elf = params.get('elf');
  const img = params.get('img');
  const fw = (params.get('fw') || '').toLowerCase();
  if (elf) return { key: 'elf', url: elf, label: `armfir.elf — ${elf}` };
  if (img) return { key: 'img', url: img, label: `HPPrime_OS.img — ${img}` };
  if (fw === 'img') return { key: 'img', ...FIRMWARE.img };
  return { key: 'elf', ...FIRMWARE.elf };
}

/** Bytes-per-pixel for a format id. */
export function bytesPerPixel(format) {
  return format === FB_FORMAT.rgba8888 || format === FB_FORMAT.bgra8888 ? 4 : 2;
}
