// The calculator behind the page: real-time pacing, input and statistics.
// No DOM and no Node APIs, so calculator-check.mjs drives the same code.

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

/** Time the page may fall behind before it gives up catching up. */
const MAX_DEBT_MS = 100;

/** Skin key code -> firmware keycode (refs/primeshim/src/keyboard.c). */
export const KEYCODES = [
  177, 145, 3, 149, 1, 57415, 178, 2, 4, 180, 181, 179, 5, 147, 65, 66, 67, 68, 69, 12,
  70, 71, 72, 73, 74, 75, 76, 77, 78, 79, 13, 80, 81, 82, 83, 84, 182, 85, 86, 87, 88,
  139, 89, 90, 51, 183, 131, 48, 184, 32, 185,
];

export const TOUCH = { begin: 0, move: 1, end: 2 };

export class Calculator {
  /** `now` is the host clock in milliseconds. */
  constructor(machine, firmware, now = () => performance.now()) {
    this.machine = machine;
    this.firmware = firmware;
    this.now = now;
    this.mips = MIN_MIPS;
    this.restart(MIN_MIPS);
  }

  /**
   * Reset the calculator with an emulated CPU of `mips`. The disks stay. The
   * speed cannot change while running: the firmware's clock counts instructions.
   */
  restart(mips = this.mips) {
    this.mips = Math.max(1, Math.round(mips));
    this.machine.loadImage(this.firmware, 'armfir.elf');
    this.machine.ex.prime_set_steps_per_tick(this.mips * 80);
    this.stepsPerMs = (this.mips * 80) / TICK_MS;
    this.pending = [];
    this.debt = 0;
    this.last = null;
    this.alive = true;
  }

  /**
   * Time the start of the firmware for `ms` and return the host's speed in
   * MIPS. Leaves the machine part-way through a boot: call `restart` after it.
   */
  measureHost(ms = 250) {
    const { ex } = this.machine;
    let mips = 0;
    const end = this.now() + ms;
    // The wasm compiler needs a moment to reach full speed, so the last,
    // longest-warmed chunks count.
    while (this.now() < end) {
      const executed = this.executed();
      const start = this.now();
      if (ex.prime_run(500_000) !== 0) break;
      const took = this.now() - start;
      const ran = this.executed() - executed;
      if (ran < 100_000) {
        this.restart(this.mips); // booted already, now idle: go again
      } else if (took > 0) {
        const speed = ran / took / 1000;
        mips = mips ? mips * 0.7 + speed * 0.3 : speed;
      }
    }
    return mips;
  }

  /** Instructions really interpreted, without the skipped idle time. */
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

  /** Hand over what fits in the firmware's queue; the rest waits its turn. */
  deliver() {
    const { ex } = this.machine;
    while (this.pending.length) {
      const [kind, a, b, c] = this.pending[0];
      const taken = kind === 'key' ? ex.prime_send_key(a, b ? 1 : 0) : ex.prime_send_touch(a, b, c);
      if (!taken) return;
      this.pending.shift();
    }
  }

  /** Run `ms` of the calculator's time. */
  advance(ms) {
    this.deliver();
    if (this.machine.ex.prime_run(Math.round(ms * this.stepsPerMs)) !== 0) this.alive = false;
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
    return { elapsed, ran, busy, executed: this.executed() - before };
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
    this.busy = 0;
    this.executed = 0;
    this.worst = 0;
  }

  add(frame, repainted) {
    this.frames += 1;
    this.repaints += repainted ? 1 : 0;
    this.elapsed += frame.elapsed;
    this.ran += frame.ran;
    this.busy += frame.busy;
    this.executed += frame.executed;
    this.worst = Math.max(this.worst, frame.busy);
  }

  /** Averages since the last call. `mips` is the emulated CPU's speed. */
  take(mips) {
    const seconds = Math.max(this.elapsed, 1) / 1000;
    const steps = this.ran * mips * 1000;
    const result = {
      fps: this.frames / seconds,
      repaints: this.repaints / seconds,
      /** Calculator time per host time; 1 is real time. */
      clock: this.ran / Math.max(this.elapsed, 1),
      /** Share of the emulated CPU's time the firmware was working. */
      load: steps ? Math.min(this.executed / steps, 1) : 0,
      /** Instructions interpreted per second of host time, in millions. */
      executedMips: this.executed / seconds / 1e6,
      /** The same per second spent emulating; null when there was too little to time. */
      hostMips: this.executed > 1e6 && this.busy > 5 ? this.executed / this.busy / 1000 : null,
      frameMs: this.busy / Math.max(this.frames, 1),
      worstMs: this.worst,
    };
    this.clear();
    return result;
  }
}
