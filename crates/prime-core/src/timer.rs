//! The S3C2416 PWM timer4 register block at `0x5100_0000` — deterministic
//! time for the emulator.
//!
//! # The register contract is PrimeShim's
//!
//! PrimeShim registers the block as `"s3c2416-timer4"`, `0x5100_0000` +
//! `0x44` (`refs/primeshim/src/timer.c:254-257`), backed by
//! `static uint8_t timer_registers[0x44]` (`timer.c:259`):
//!
//! * **writes** — every write of any width is copied verbatim into the
//!   storage, no side effects (`timer4_runtime_write`,
//!   `refs/primeshim/src/timer.c:274-280`);
//! * **reads** — a 32-bit read at `+0x40` (TCNTO4) is synthesized; every
//!   other read — any offset, and non-32-bit reads of `+0x40` — returns the
//!   stored bytes (`timer4_runtime_read`, `refs/primeshim/src/timer.c:266-270`).
//!
//! # The clock is ours, not the host's
//!
//! The reference *synthesizes* `+0x40` from `CLOCK_MONOTONIC`
//! (`calculate_current_timer_value`, `refs/primeshim/src/timer.c:33-47`) and
//! fires its callback from a wall-clock worker thread
//! (`refs/primeshim/src/timer.c:95-101`). `prime-core` has no wall clock and
//! no host I/O: here [`TimerBlock::on_step`] is the only place time passes,
//! called once per executed instruction (Task 2 wires that), and a 32-bit
//! read of `+0x40` returns the live down-counter instead of storage. The
//! TCON timer4 field (`[22:20]`, the bits the firmware's own RMW sequence
//! touches — `0x0060_0000` latch then `0x0050_0000` start, at
//! `0x306c3044..0x306c3080`, see
//! `docs/evidence/2026-12-06-p2-timer-research-notes.md` §1.2) becomes real
//! state: auto-reload, manual update (latch TCNTB4 into the counter), and
//! start/stop.
//!
//! A stopped timer — start bit clear, or a one-shot cycle complete — simply
//! freezes: `on_step` does nothing, `TCNTO4` reads back the latched counter.

/// Base address of the block (`TIMER_REGISTER_BASE`,
/// `refs/primeshim/src/timer.c:254`).
pub const BASE: u32 = 0x5100_0000;
/// Size of the block in bytes (`TIMER_REGISTER_SIZE`,
/// `refs/primeshim/src/timer.c:255`): offsets `0x00..=0x43`, ending one word
/// past `+0x40`.
pub const SIZE: u32 = 0x44;
/// TCON — the timer control register (S3C24xx layout; the firmware RMWs it,
/// `docs/evidence/2026-12-06-p2-timer-research-notes.md` §1.2).
pub const TCON: u32 = 0x08;
/// TCNTB4 — the timer4 reload buffer, written `0xa2` by the firmware.
pub const TCNTB4: u32 = 0x3c;
/// TCNTO4 — the timer4 count observation register (`TIMER4_COUNT_OFFSET`,
/// `refs/primeshim/src/timer.c:256`); its 32-bit reads are synthesized.
pub const TCNTO4: u32 = 0x40;

/// TCON timer4 field bits `[22:20]`.
pub const TCON_T4_MASK: u32 = 0x0070_0000;
/// TCON bit 22: auto-reload the buffer at each cycle end.
pub const TCON_AUTO_RELOAD: u32 = 0x0040_0000;
/// TCON bit 21: manual update — latch TCNTB4 into the counter.
pub const TCON_MANUAL_UPDATE: u32 = 0x0020_0000;
/// TCON bit 20: start/stop counting.
pub const TCON_START: u32 = 0x0010_0000;

/// Executed instructions per timer tick — the deterministic replacement for
/// the reference's 80 µs host-clock tick (`TICK_INTERVAL_NS`,
/// `refs/primeshim/src/timer.c:17`).
///
/// The ratio makes the MMIO timer and `GetSysTime` the same clock: the
/// service handler advances one millisecond per 1000 executed instructions
/// (`crates/prime-core/src/svc.rs:2189-2194`), and 80 steps per tick gives
/// 12,500 ticks per 10⁶ steps — exactly 1,000 ms per 10⁶ steps. One virtual
/// second is 10⁶ steps under both (`docs/evidence/2026-12-06-p2-timer-research-notes.md`
/// §1.4). PrimeShim's own cadence is reproduced with it: `0xa2 + 1` = 163
/// ticks per counter cycle, 13,040 steps per cycle, 76.7 Hz of virtual time
/// (`refs/primeshim/src/timer.c:16-19,143`).
pub const DEFAULT_STEPS_PER_TICK: u32 = 80;

/// `INT_TIMER4` — the irq number the firmware registers its deadline
/// handler against (`InterruptInitialize(14, 0, fn)` at `0x306c3094`,
/// `docs/evidence/2026-12-06-p2-timer-research-notes.md` §1.2).
pub const TIMER_IRQ: u32 = 14;

/// The sentinel return address a delivered callback's `r14` carries.
///
/// A step whose entry pc equals this pops the saved machine context and
/// executes the interrupted instruction as its own step — the ordinary-call
/// contract (spec §8.4; the reference's `timer_expiration_handler` is a
/// plain C call, `refs/primeshim/src/timer.c:53-56`, whose single-CPU
/// adaptation needs a return path the firmware never wrote). The value sits
/// far outside the guest's address space, so the only way this pc appears is
/// the delivery site itself: a firmware branch here would fault
/// `LeftImage`, never silently decode.
pub const TIMER_CALLBACK_RETURN: u32 = 0xFFFF_0000;

/// The timer4 register block: verbatim register storage plus the
/// deterministic counter state behind it.
pub struct TimerBlock {
    /// Verbatim register bytes, `[u8; SIZE]` (`refs/primeshim/src/timer.c:259`).
    storage: [u8; SIZE as usize],
    /// The live down-counter a 32-bit read of `TCNTO4` returns.
    counter: u32,
    /// The latched reload value (TCNTB4 at the last manual update).
    reload: u32,
    /// TCON bit 22.
    auto_reload: bool,
    /// TCON bit 20 (cleared by a one-shot cycle end).
    started: bool,
    steps_per_tick: u32,
    /// Steps accumulated toward the current tick.
    step_acc: u32,
    ticks: u64,
    cycles: u64,
}

impl TimerBlock {
    pub fn new() -> Self {
        Self {
            storage: [0u8; SIZE as usize],
            counter: 0,
            reload: 0,
            auto_reload: false,
            started: false,
            steps_per_tick: DEFAULT_STEPS_PER_TICK,
            step_acc: 0,
            ticks: 0,
            cycles: 0,
        }
    }

    /// Instructions per tick; [`DEFAULT_STEPS_PER_TICK`] until changed.
    ///
    /// `n` must be at least 1: a zero ratio would stop the clock while the
    /// start bit still claims it runs.
    pub fn set_steps_per_tick(&mut self, n: u32) {
        assert!(n >= 1, "steps_per_tick must be >= 1, got {n}");
        self.steps_per_tick = n;
    }

    pub fn steps_per_tick(&self) -> u32 {
        self.steps_per_tick
    }

    /// Load `size` bytes of verbatim storage at `off`; bytes outside the
    /// block read 0.
    fn load(&self, off: u32, size: u32) -> u32 {
        let mut value = 0u32;
        for k in 0..size {
            let a = off.wrapping_add(k);
            if a < SIZE {
                value |= (self.storage[a as usize] as u32) << (k * 8);
            }
        }
        value
    }

    /// Store `size` bytes verbatim at `off`; bytes outside the block are
    /// dropped (`timer4_runtime_write`, `refs/primeshim/src/timer.c:274-280`).
    fn store(&mut self, off: u32, size: u32, value: u32) {
        for k in 0..size {
            let a = off.wrapping_add(k);
            if a < SIZE {
                self.storage[a as usize] = (value >> (k * 8)) as u8;
            }
        }
    }

    /// 32-bit read: the live counter at `TCNTO4`, storage everywhere else
    /// (`refs/primeshim/src/timer.c:266-270`).
    pub fn read32(&self, off: u32) -> u32 {
        if off == TCNTO4 {
            self.counter
        } else {
            self.load(off, 4)
        }
    }

    /// 16-bit read — storage only, even at `TCNTO4`
    /// (`refs/primeshim/src/timer.c:269-270`).
    pub fn read16(&self, off: u32) -> u16 {
        self.load(off, 2) as u16
    }

    /// 8-bit read — storage only (`refs/primeshim/src/timer.c:269-270`).
    pub fn read8(&self, off: u32) -> u8 {
        self.load(off, 1) as u8
    }

    /// 32-bit write: verbatim storage, plus the TCON side effects when the
    /// write is the aligned word store at [`TCON`] (`off == TCON` exactly —
    /// the register path requires that alignment: an unaligned word that
    /// merely straddles the register, like any 16/8-bit store into it, is
    /// verbatim bytes only, no side effects): auto-reload and start flags
    /// follow their bits, and a manual update latches TCNTB4 into the counter
    /// (the firmware's own `0x0060_0000` sequence, §1.2 of the research
    /// notes).
    pub fn write32(&mut self, off: u32, value: u32) {
        self.store(off, 4, value);
        if off == TCON {
            self.apply_tcon(value);
        }
    }

    /// 16-bit write — verbatim bytes, no side effects.
    pub fn write16(&mut self, off: u32, value: u16) {
        self.store(off, 2, value as u32);
    }

    /// 8-bit write — verbatim bytes, no side effects.
    pub fn write8(&mut self, off: u32, value: u8) {
        self.store(off, 1, value as u32);
    }

    /// Apply the timer4 field of a TCON word: bits [22:20] (`[TCON_T4_MASK]`).
    fn apply_tcon(&mut self, tcon: u32) {
        self.auto_reload = tcon & TCON_AUTO_RELOAD != 0;
        self.started = tcon & TCON_START != 0;
        if tcon & TCON_MANUAL_UPDATE != 0 {
            let buffer = self.load(TCNTB4, 4);
            self.counter = buffer;
            self.reload = buffer;
        }
    }

    /// Advance time by one executed instruction — the only place time passes.
    ///
    /// Returns `true` when this step completed a counter cycle: the counter
    /// reached 0 and reloaded (auto-reload) or stopped (one-shot). Callers
    /// treat that as a due timer callback.
    pub fn on_step(&mut self) -> bool {
        if !self.started {
            return false;
        }
        self.step_acc += 1;
        if self.step_acc < self.steps_per_tick {
            return false;
        }
        self.step_acc = 0;
        self.ticks += 1;
        if self.counter == 0 {
            if self.auto_reload {
                self.counter = self.reload;
            } else {
                self.started = false;
            }
            self.cycles += 1;
            true
        } else {
            self.counter -= 1;
            false
        }
    }

    /// How many of `max` steps can pass before the one that makes a tick.
    pub fn room(&self, max: u64) -> u64 {
        if !self.started {
            return max;
        }
        max.min(self.steps_per_tick.saturating_sub(self.step_acc + 1) as u64)
    }

    pub fn started(&self) -> bool {
        self.started
    }

    /// Let `n` steps pass at once, at most [`Self::room`] of them. `started` is
    /// whether the timer was running during them.
    pub fn pass(&mut self, n: u64, started: bool) {
        if started {
            self.step_acc += n as u32;
        }
    }

    /// Let up to `max` steps pass at once, stopping short of the one that
    /// completes the counter's cycle. Returns how many; the same as calling
    /// [`Self::on_step`] that often.
    pub fn skip(&mut self, max: u64) -> u64 {
        let ratio = self.steps_per_tick as u64;
        let steps = self.step_acc as u64;
        if !self.started || steps >= ratio {
            return if self.started { 0 } else { max };
        }
        let n = max.min(ratio * (self.counter as u64 + 1) - steps - 1);
        let ticks = (steps + n) / ratio;
        self.step_acc = ((steps + n) % ratio) as u32;
        self.counter -= ticks as u32;
        self.ticks += ticks;
        n
    }

    /// Ticks elapsed since construction (each tick = `steps_per_tick`
    /// executed instructions while the timer runs).
    pub fn ticks(&self) -> u64 {
        self.ticks
    }

    /// Counter cycles completed — the number of callbacks due.
    pub fn cycles(&self) -> u64 {
        self.cycles
    }
}
