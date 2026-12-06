//! Task 1: the deterministic timer block (`prime_core::timer`).
//!
//! Pure unit tests — no boot, no firmware. The block's time is its own: it
//! advances only when [`TimerBlock::on_step`] is called (once per executed
//! instruction — Task 2 wires that), so verbatim storage, the synthesized
//! TCNTO4, the steps-per-tick ratio and the stop/one-shot freezes are all
//! testable without a machine. The register contract itself is PrimeShim's
//! (`refs/primeshim/src/timer.c:254-279`): verbatim storage for every write
//! of any width, and one synthesized value — a 32-bit read of `+0x40`.

use prime_core::timer::{
    TimerBlock, TCON, TCON_AUTO_RELOAD, TCON_MANUAL_UPDATE, TCON_START, TCNTB4, TCNTO4,
    DEFAULT_STEPS_PER_TICK,
};

/// Latch `reload` into the counter and start it with auto-reload on — the
/// firmware's own sequence (`0x0060_0000` then `0x0050_0000`,
/// docs/evidence/2026-12-06-p2-timer-research-notes.md §1.2).
fn arm(t: &mut TimerBlock, reload: u32) {
    t.write32(TCNTB4, reload);
    t.write32(TCON, TCON_AUTO_RELOAD | TCON_MANUAL_UPDATE);
    t.write32(TCON, TCON_AUTO_RELOAD | TCON_START);
}

#[test]
fn write_read_back_is_verbatim() {
    let mut t = TimerBlock::new();
    t.write32(0x00, 0x1234_5678);
    assert_eq!(t.read32(0x00), 0x1234_5678);
    // Bytes at odd offsets read back exactly what was written, at any width.
    t.write8(0x01, 0xab);
    assert_eq!(t.read8(0x01), 0xab);
    t.write16(0x03, 0xbeef);
    assert_eq!(t.read16(0x03), 0xbeef);
    assert_eq!(t.read8(0x03), 0xef);
    assert_eq!(t.read8(0x04), 0xbe);
    // The partial writes merged into the word's storage verbatim.
    assert_eq!(t.read32(0x00), 0xef34_ab78);
}

#[test]
fn tcnto4_reads_are_synthesized_not_storage() {
    let mut t = TimerBlock::new();
    arm(&mut t, 0xa2);
    assert_eq!(t.read32(TCNTO4), 0xa2, "the live counter, latched at start");
    t.write32(TCNTO4, 0xdead_beef);
    assert_ne!(t.read32(TCNTO4), 0xdead_beef,
        "a 32-bit read of +0x40 ignores storage (refs/primeshim/src/timer.c:266-268)");
    assert_eq!(t.read32(TCNTO4), 0xa2, "it returns the live counter");
    // Only the 32-bit read synthesizes: other widths of +0x40 are storage
    // (timer.c:269-270) — the deliberate asymmetry Task 2's bus keeps.
    assert_eq!(t.read16(TCNTO4), 0xbeef);
    assert_eq!(t.read8(TCNTO4), 0xef);
}

#[test]
fn the_counter_counts_down_one_per_tick_at_the_ratio() {
    let mut t = TimerBlock::new();
    t.set_steps_per_tick(80);
    arm(&mut t, 162); // the firmware's own reload, 0xa2
    for tick in 1..=162u64 {
        for _ in 0..79 {
            assert!(!t.on_step(), "the first 79 steps of a tick never fire");
        }
        assert!(!t.on_step(), "tick {tick} only decrements the counter");
        assert_eq!(t.ticks(), tick);
        assert_eq!(t.cycles(), 0);
    }
    assert_eq!(t.read32(TCNTO4), 0, "after 162 ticks the counter is at 0");
    // The 163rd tick completes the cycle: 0 -> reload, one callback due.
    for _ in 0..79 {
        assert!(!t.on_step());
    }
    assert!(t.on_step(), "the 163rd tick completes the cycle");
    assert_eq!(t.cycles(), 1);
    assert_eq!(t.ticks(), 163);
    assert_eq!(t.read32(TCNTO4), 162, "auto-reload puts the counter back at the buffer value");
}

#[test]
fn a_stopped_timer_freezes() {
    let mut t = TimerBlock::new();
    t.set_steps_per_tick(1);
    arm(&mut t, 10);
    for _ in 0..3 {
        t.on_step();
    }
    assert_eq!(t.read32(TCNTO4), 7);
    t.write32(TCON, TCON_AUTO_RELOAD); // start bit cleared
    for _ in 0..50 {
        assert!(!t.on_step(), "a stopped timer does not fire");
    }
    assert_eq!(t.ticks(), 3, "a stopped timer does not advance");
    assert_eq!(t.read32(TCNTO4), 7, "TCNTO4 reads back the frozen counter");
}

#[test]
fn one_shot_mode_stops_at_cycle_end() {
    let mut t = TimerBlock::new();
    t.set_steps_per_tick(1);
    t.write32(TCNTB4, 2);
    t.write32(TCON, TCON_MANUAL_UPDATE); // latch, auto-reload off
    t.write32(TCON, TCON_START); // start, auto-reload off
    assert!(!t.on_step()); // 2 -> 1
    assert!(!t.on_step()); // 1 -> 0
    assert!(t.on_step(), "counter at 0 with no reload: the one cycle fires");
    assert_eq!(t.cycles(), 1);
    assert_eq!(t.ticks(), 3);
    assert_eq!(t.read32(TCNTO4), 0);
    for _ in 0..100 {
        assert!(!t.on_step(), "the timer is stopped after its one cycle");
    }
    assert_eq!(t.cycles(), 1);
    assert_eq!(t.ticks(), 3, "no further cycle fires");
}

#[test]
fn manual_update_latches_the_buffer() {
    let mut t = TimerBlock::new();
    t.set_steps_per_tick(1);
    t.write32(TCNTB4, 5);
    assert_eq!(t.read32(TCNTO4), 0, "a bare TCNTB4 write does not move the counter");
    t.write32(TCON, TCON_MANUAL_UPDATE);
    assert_eq!(t.read32(TCNTO4), 5, "manual update latches TCNTB4 into the counter");
    t.write32(TCON, TCON_START);
    for _ in 0..5 {
        t.on_step();
    }
    assert_eq!(t.read32(TCNTO4), 0, "the counter counted down from the latched 5");
    assert!(t.on_step(), "the cycle completes exactly where the latch said");
    assert_eq!(t.cycles(), 1);
}

#[test]
fn the_ratio_is_honoured() {
    let mut t = TimerBlock::new();
    assert_eq!(t.steps_per_tick(), DEFAULT_STEPS_PER_TICK);
    t.set_steps_per_tick(1);
    assert_eq!(t.steps_per_tick(), 1);
    arm(&mut t, 162);
    for step in 1..=163u64 {
        let completed = t.on_step(); // every single step is a tick now
        assert_eq!(t.ticks(), step);
        if step == 163 {
            assert!(completed, "a 163-step cycle at reload 162");
        } else {
            assert!(!completed);
        }
    }
    assert_eq!(t.cycles(), 1);
    // A zero ratio would stop the clock while claiming to run — refused.
    let refused = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        t.set_steps_per_tick(0);
    }));
    assert!(refused.is_err(), "set_steps_per_tick(0) panics");
}
