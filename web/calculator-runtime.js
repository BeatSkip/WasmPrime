// The calculator behind the page: real-time pacing, input and statistics.
// No DOM and no Node APIs, so calculator-check.mjs drives the same code.

import { Translator } from './machine.js';

/** One timer tick of the hardware is 80 µs (docs/evidence/2026-12-06-p2-timer-research-notes.md). */
const TICK_MS = 0.08;

/**
 * The real machine, to compare with: a Prime G1 has a 400 MHz ARM926EJ-S. One
 * instruction per clock is that core's ceiling, so percentages of this are an
 * estimate, and a pessimistic one.
 */
export const REAL_MIPS = 400;

/**
 * Below 10 MIPS the firmware is too slow to follow a finger (measured, see
 * docs/evidence/2026-12-10-boot-to-home.md).
 */
export const MIN_MIPS = 10;

/** Speed to start at, before the first measurement. */
const FIRST_MIPS = 30;

/** Share of the measured host speed given to the emulated CPU; the rest is headroom. */
const HOST_SHARE = 0.6;

/** Time the page may fall behind before it gives up catching up. */
const MAX_DEBT_MS = 100;

/** Skin key code -> firmware keycode (refs/primeshim/src/keyboard.c). */
export const KEYCODES = [
  177, 145, 3, 149, 1, 57415, 178, 2, 4, 180, 181, 179, 5, 147, 65, 66, 67, 68, 69, 12,
  70, 71, 72, 73, 74, 75, 76, 77, 78, 79, 13, 80, 81, 82, 83, 84, 182, 85, 86, 87, 88,
  139, 89, 90, 51, 183, 131, 48, 184, 32, 185,
];

export const TOUCH = { begin: 0, move: 1, end: 2 };

/** Bytes in a USB report, both ways. */
export const USB_REPORT = 64;

export class Calculator {
  /** `now` is the host clock in milliseconds. */
  constructor(machine, firmware, now = () => performance.now()) {
    this.machine = machine;
    this.firmware = firmware;
    this.now = now;
    /** Emulated speed chosen by the user, or null to follow the host. */
    this.fixed = null;
    /** What the host turned out to manage, in MIPS; 0 until measured. */
    this.hostMips = 0;
    this.translator = null;
    /** Who is on the other end of the USB cable; see `plug`. */
    this.usb = null;
    this.restart();
  }

  /** Reset the calculator. The disks stay. */
  restart() {
    this.unplugged('The calculator was restarted.');
    this.translator?.stop();
    this.machine.loadImage(this.firmware, 'armfir.elf');
    this.translator = new Translator(this.machine);
    this.setSpeed(this.fixed ?? FIRST_MIPS);
    this.pending = [];
    this.debt = 0;
    this.last = null;
    this.alive = true;
    this.sample = { executed: 0, busy: 0 };
  }

  /** Fix the emulated CPU at `mips`, or pass null to follow the host. */
  chooseSpeed(mips) {
    this.fixed = mips;
    this.setSpeed(mips ?? this.affordable());
  }

  setSpeed(mips) {
    this.mips = Math.max(1, Math.round(mips));
    this.machine.ex.prime_set_steps_per_tick(this.mips * 80);
    this.stepsPerMs = (this.mips * 80) / TICK_MS;
  }

  affordable() {
    if (!this.hostMips) return FIRST_MIPS;
    return Math.min(Math.max(this.hostMips * HOST_SHARE, MIN_MIPS), REAL_MIPS);
  }

  /**
   * Learn from a frame how fast the host is, and follow it. The speed varies
   * with the work and grows while code gets translated.
   */
  learn(executed, busy) {
    const { sample } = this;
    sample.executed += executed;
    sample.busy += busy;
    // Idle frames say nothing; wait for enough real work to time.
    if (executed < 50_000) sample.executed = sample.busy = 0;
    if (sample.busy < 40) return;
    const speed = sample.executed / sample.busy / 1000;
    sample.executed = sample.busy = 0;
    this.hostMips = this.hostMips ? (this.hostMips + speed) / 2 : speed;
    const wanted = this.affordable();
    if (this.fixed === null && Math.abs(wanted / this.mips - 1) > 0.15) this.setSpeed(wanted);
  }

  /** Instructions really executed, without the skipped idle time. */
  executed() {
    const { ex } = this.machine;
    return Number(ex.prime_instructions() - ex.prime_idle_steps());
  }

  key(skinCode, down) {
    this.pending.push(['key', KEYCODES[skinCode], down]);
  }

  touch(x, y, phase) {
    const last = this.pending[this.pending.length - 1];
    const event = ['touch', x, y, phase];
    // Only the newest position of a moving finger matters.
    if (phase === TOUCH.move && last?.[0] === 'touch' && last[3] === TOUCH.move) {
      this.pending[this.pending.length - 1] = event;
    } else {
      this.pending.push(event);
    }
  }

  /**
   * Plug in a USB cable. `onReport(bytes)` gets every report the firmware
   * sends, `onReady()` is called once it listens, `onClose(reason)` when the
   * connection ends without `unplug`.
   */
  plug({ onReport, onReady = () => {}, onClose = () => {} }) {
    this.unplugged('Another connection took over.');
    this.usb = { onReport, onReady, onClose, ready: false, outgoing: [] };
    // Always a fresh connection for the firmware, also after a takeover.
    this.pending.push(['usb', 0], ['usb', 1]);
  }

  unplug() {
    if (!this.usb) return;
    this.usb = null;
    this.pending.push(['usb', 0]);
  }

  unplugged(reason) {
    const { usb } = this;
    this.usb = null;
    usb?.onClose(reason);
  }

  /** Send one report to the firmware, in order, as soon as it can take it. */
  sendReport(report) {
    if (!(report.length > 0 && report.length <= USB_REPORT)) throw new Error('a USB report has 1 to 64 bytes');
    this.usb?.outgoing.push(report);
  }

  /** Move USB reports in both directions. */
  exchange() {
    const { machine, usb } = this;
    if (!usb) return;
    const state = machine.ex.prime_usb_state();
    // Not before the plug-in queued by `plug` was delivered.
    if (this.pending.some(([kind]) => kind === 'usb') || state === 0) return;
    if (state === 2 && !usb.ready) {
      usb.ready = true;
      usb.onReady();
    }
    let sent = 0;
    while (sent < usb.outgoing.length && machine.usbSend(usb.outgoing[sent])) sent += 1;
    usb.outgoing.splice(0, sent);
    for (let report = machine.usbReceive(); report && this.usb === usb; report = machine.usbReceive()) usb.onReport(report);
  }

  /** Hand over what fits in the firmware's queue; the rest waits its turn. */
  deliver() {
    const { ex } = this.machine;
    while (this.pending.length) {
      const [kind, a, b, c] = this.pending[0];
      const taken = kind === 'key' ? ex.prime_send_key(a, b ? 1 : 0)
        : kind === 'usb' ? ex.prime_usb_plug(a) : ex.prime_send_touch(a, b, c);
      if (!taken) return;
      this.pending.shift();
    }
  }

  /** Run `ms` of the calculator's time. */
  advance(ms) {
    this.deliver();
    if (this.machine.ex.prime_run_fast(Math.round(ms * this.stepsPerMs)) !== 0) {
      this.alive = false;
      this.unplugged('The calculator crashed.');
    }
    this.exchange();
    return this.alive;
  }

  /**
   * Catch up with the host clock, spending at most `budget` ms on it. Returns
   * what happened, for the statistics.
   */
  frame(budget = 12) {
    const start = this.now();
    const elapsed = this.last === null ? 0 : start - this.last;
    this.last = start;
    this.debt = Math.min(this.debt + elapsed, MAX_DEBT_MS);
    const before = this.executed();
    let ran = 0;
    let busy = 0;
    while (this.alive && this.debt >= 1 && busy < budget) {
      this.advance(1);
      this.debt -= 1;
      ran += 1;
      busy = this.now() - start;
    }
    const executed = this.executed() - before;
    const steps = ran * this.stepsPerMs;
    this.learn(executed, busy);
    this.translator.poll();
    return { elapsed, ran, busy, executed, steps };
  }
}

/** Sums frames and turns them into the numbers of the debug panel. */
export class Statistics {
  constructor() {
    this.clear();
  }

  clear() {
    this.frames = 0;
    this.repaints = 0;
    this.elapsed = 0;
    this.ran = 0;
    this.steps = 0;
    this.busy = 0;
    this.executed = 0;
    this.worst = 0;
  }

  add(frame, repainted) {
    this.frames += 1;
    this.repaints += repainted ? 1 : 0;
    this.elapsed += frame.elapsed;
    this.ran += frame.ran;
    this.steps += frame.steps;
    this.busy += frame.busy;
    this.executed += frame.executed;
    this.worst = Math.max(this.worst, frame.busy);
  }

  /** Averages since the last call. */
  take() {
    const seconds = Math.max(this.elapsed, 1) / 1000;
    const result = {
      fps: this.frames / seconds,
      repaints: this.repaints / seconds,
      /** Calculator time per host time; 1 is real time. */
      clock: this.ran / Math.max(this.elapsed, 1),
      /** Share of the emulated CPU's time the firmware was working. */
      load: this.steps ? Math.min(this.executed / this.steps, 1) : 0,
      /** Instructions executed per second of host time, in millions. */
      executedMips: this.executed / seconds / 1e6,
      frameMs: this.busy / Math.max(this.frames, 1),
      worstMs: this.worst,
    };
    this.clear();
    return result;
  }
}
