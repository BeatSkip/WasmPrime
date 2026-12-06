//! Task 3: the timer callback is an ordinary function call delivered at an
//! exact step boundary (spec §8.4).
//!
//! The reference's contract is a plain C call — `if (g_irq_enabled &&
//! g_callback_fun != NULL) g_callback_fun();` (`refs/primeshim/src/timer.c:53-56`)
//! — with no exception entry and no vector fetch. The single-CPU adaptation
//! (the research notes' §1.3 verdict) calls the remembered handler in the
//! interrupted context at a step boundary:
//!
//! * a completed counter cycle is a **due** callback — `Soc::timer_pending`
//!   (Task 2) — and the boundary consumes exactly one of them;
//! * delivery saves the whole machine, points `r14` at
//!   [`prime_core::timer::TIMER_CALLBACK_RETURN`] and pc at the handler; the
//!   handler's instructions are ordinary steps (they count in `instructions`
//!   and appear in the census, as the reference's deadline handlers do);
//! * the step whose entry pc is the sentinel pops the frame and executes the
//!   interrupted instruction as its own step — delivery and return cost no
//!   instruction of their own, so the arithmetic of a delivered callback is
//!   exact;
//! * a cycle completing while a frame is stacked stays pending — no
//!   re-entrancy; every completed cycle delivers exactly once;
//! * the firmware's mask state decides delivery vs. **reported** suppression
//!   (`InterruptInitialize`/`InterruptEnable` arm the mask,
//!   `InterruptDisable` clears it, `refs/primeshim/src/timer.c:174,178-186`).

mod support;

use prime_core::timer::{
    BASE, TCON, TCON_AUTO_RELOAD, TCON_MANUAL_UPDATE, TCON_START, TCNTB4, TIMER_IRQ,
};
use prime_core::{svc, StopReason};
use support::{boot, call, scratch, SERIAL};

/// `SDKLIB_InterruptInitialize` = 0x1001e (`refs/primeshim/tools/interruptmap.txt:31`).
const INTERRUPT_INITIALIZE: u32 = 0x1001e;
/// `SDKLIB_InterruptDisable` = 0x10020 (`interruptmap.txt:33`).
const INTERRUPT_DISABLE: u32 = 0x10020;

/// The guest's OS tick global: the firmware's deadline ISR adds 10 to it per
/// delivered callback (`add r0,r0,#0xa` at `0x306073dc`, research notes §1.2);
/// it starts at 0 in the image.
const OS_TICK_GLOBAL: u32 = 0x30d5_7a2c;

/// Read a guest word through the DRAM vec (the `read_cstr` precedent): a test
/// reading back data the guest wrote must not create device traffic through
/// `Bus::read32`.
fn peek32(soc: &prime_core::Soc, addr: u32) -> u32 {
    let off = (addr - soc.cpu.bus.base) as usize;
    let b = &soc.cpu.bus.ram[off..off + 4];
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

/// Write the controller-decoded 5-word stub into a scratch slot: it loads its
/// literal (a second scratch address), stores 1 through it, and returns via
/// `mov pc,lr` to the sentinel `r14`. Returns `(stub address, marker address)`.
///
/// ```text
/// e59f0008  ldr r0,[pc,#8]   ; the literal at +0x10
/// e3a01001  mov r1,#1
/// e5801000  str r1,[r0]      ; *marker = 1
/// e1a0f00e  mov pc,lr        ; return to TIMER_CALLBACK_RETURN
/// <marker address>
/// ```
fn write_stub(soc: &mut prime_core::Soc, stub_slot: u32, marker_slot: u32) -> (u32, u32) {
    let stub = scratch(soc, stub_slot);
    let marker = scratch(soc, marker_slot);
    for (i, word) in [
        0xe59f_0008u32, // ldr r0,[pc,#8]
        0xe3a0_1001,    // mov r1,#1
        0xe580_1000,    // str r1,[r0]
        0xe1a0_f00e,    // mov pc,lr
        marker,         // the marker's address
    ]
    .iter()
    .enumerate()
    {
        soc.cpu.bus.write32(stub + 4 * i as u32, *word);
    }
    (stub, marker)
}

/// Register `handler` for the timer's irq without moving the boot: the direct
/// call clobbers the guest registers (`sp` included), so the machine state is
/// saved around it (the identity-test precedent).
fn register_handler(soc: &mut prime_core::Soc, handler: u32) {
    let saved_r = soc.cpu.r;
    let saved_cpsr = soc.cpu.cpsr;
    let ret = call(soc, INTERRUPT_INITIALIZE, [TIMER_IRQ, 0, handler, 0]);
    assert_eq!(ret, 1, "InterruptInitialize answers true (timer.c:175)");
    soc.cpu.r = saved_r;
    soc.cpu.cpsr = saved_cpsr;
}

/// Arm timer4 through the bus with `reload`, auto-reload on — the firmware's
/// own two-TCON-write sequence (research notes §1.2) with a test reload.
fn arm(soc: &mut prime_core::Soc, reload: u32) {
    soc.cpu.bus.write32(BASE + TCNTB4, reload);
    soc.cpu.bus.write32(BASE + TCON, TCON_AUTO_RELOAD | TCON_MANUAL_UPDATE);
    soc.cpu.bus.write32(BASE + TCON, TCON_AUTO_RELOAD | TCON_START);
}

#[test]
fn a_stub_handler_is_delivered_at_the_exact_step() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    svc::reset();
    let Some(mut soc) = boot() else { return };
    soc.cpu.bus.timer.set_steps_per_tick(80);
    let (stub, marker) = write_stub(&mut soc, 0, 1);
    register_handler(&mut soc, stub);
    assert_eq!(svc::timer_handler(), Some(stub), "the remembered handler");
    assert!(svc::timer_enabled(), "Initialize implies enable (timer.c:174)");

    // Reload 1 at 80 steps/tick: tick 1 (step 80) counts 1 -> 0, tick 2
    // (step 160) completes the cycle. The boundary that would deliver it is
    // the entry of step 161 — outside this run, so nothing has been delivered.
    // The scratch slots sit inside the loaded image, so the marker word's
    // "untouched" value is the image's own code byte there — captured now,
    // compared after the run.
    let marker_before = peek32(&soc, marker);
    arm(&mut soc, 1);
    let report = soc.run(160);
    assert_eq!(report.steps, 160);
    assert_eq!(report.callbacks, 0, "no boundary inside the run delivers");
    assert_eq!(soc.timer_pending, 1, "one completed cycle is due");
    assert_eq!(peek32(&soc, marker), marker_before, "the stub has not run");

    // The next six steps: the entry boundary delivers (this step executes the
    // stub's first instruction), the stub's other three instructions run, the
    // `mov pc,lr` lands on the sentinel, and the pop boundary executes the
    // interrupted instruction as its own step. Delivery and return cost no
    // instruction of their own, so the marker is written and the interrupted
    // flow is resumed inside the six.
    let report = soc.run(6);
    assert_eq!(report.steps, 166);
    assert_eq!(report.callbacks, 1, "delivered exactly once");
    assert_eq!(soc.timer_pending, 0, "the due cycle was consumed");
    assert!(soc.callback_frames.is_empty(), "the frame was popped on return");
    assert_eq!(peek32(&soc, marker), 1, "the stub wrote its marker");
    assert!(matches!(report.stop, StopReason::Budget), "no fault: {:?}", report.stop);

    // The interrupted flow resumed: the boot continues normally past the
    // delivered callback (each further cycle delivers again — the stub's
    // marker keeps the value, the count keeps growing, no frame is left).
    let report = soc.run(10_000);
    assert!(matches!(report.stop, StopReason::Budget), "the boot continues: {:?}", report.stop);
    assert!(soc.callback_frames.is_empty(), "every delivery returned");
    assert!(report.callbacks > 1, "the armed timer keeps delivering: {}", report.callbacks);
}

#[test]
fn the_firmware_isr_runs_and_advances_the_os_tick() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    svc::reset();
    let Some(mut soc) = boot() else { return };
    soc.cpu.bus.timer.set_steps_per_tick(80);
    // The firmware arms the real timer and registers its own deadline ISR at
    // 0x306073d0 during bring-up (research notes §1.2); every cycle the boot
    // completes after that is delivered to it.
    //
    // The tick global's base is captured from the machine before the run:
    // the image ships it at 10 (measured: file offset 0x757a60 in the
    // PT_LOAD at vaddr 0x30600000+p_offset 0x34), so the brief's literal
    // `word == 10 * delivered` never holds — the ISR's +10-per-delivery
    // starts from that base. The assertion below is the exact measured
    // relation and is *stronger* than the literal form: anything that
    // re-based the global mid-window would break it.
    let tick_base = peek32(&soc, OS_TICK_GLOBAL);
    let report = soc.run(2_000_000);
    eprintln!(
        "stop: {:?}, callbacks: {}, suppressed: {}, tick_base: {}",
        report.stop, report.callbacks, report.callbacks_suppressed, tick_base
    );
    assert!(
        report.callbacks >= 100,
        "the bring-up precedes the first cycle; 2M steps hold ~153 cycles, got {}",
        report.callbacks
    );
    // The ISR adds 10 per delivery to the OS tick global (0x306073dc) and
    // nothing else writes it: the guest word is the image's base plus exactly
    // 10 x the deliveries.
    assert_eq!(
        peek32(&soc, OS_TICK_GLOBAL),
        tick_base + 10 * report.callbacks as u32,
        "the OS tick global advanced by 10 per delivered callback (base {tick_base})"
    );
}

#[test]
fn callbacks_suppressed_when_the_irq_is_disabled() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    svc::reset();
    let Some(mut soc) = boot() else { return };
    soc.cpu.bus.timer.set_steps_per_tick(80);
    let (stub, marker) = write_stub(&mut soc, 0, 1);
    register_handler(&mut soc, stub);
    let marker_before = peek32(&soc, marker);
    arm(&mut soc, 1);
    // Disable the irq (the mask state is honoured — spec §8.4's deliberate
    // divergence from the reference, which has no per-irq mask): the due
    // cycle is suppressed at the boundary and *reported*, never silently
    // dropped.
    let saved_r = soc.cpu.r;
    let saved_cpsr = soc.cpu.cpsr;
    let ret = call(&mut soc, INTERRUPT_DISABLE, [TIMER_IRQ, 0, 0, 0]);
    assert_eq!(ret, 1, "InterruptDisable answers true (timer.c:186)");
    assert!(!svc::timer_enabled(), "Disable clears the mask (timer.c:183-186)");
    soc.cpu.r = saved_r;
    soc.cpu.cpsr = saved_cpsr;

    let report = soc.run(200); // past the 160-step cycle boundary
    assert_eq!(report.callbacks, 0, "a masked irq delivers nothing");
    assert!(
        report.callbacks_suppressed >= 1,
        "the due cycle was suppressed and reported"
    );
    assert!(
        report.callback_first_suppressed.is_some(),
        "the first suppressed step is recorded"
    );
    assert_eq!(soc.timer_pending, 0, "the suppression consumed the due cycle");
    assert!(soc.callback_frames.is_empty());
    assert_eq!(peek32(&soc, marker), marker_before, "the stub never ran");
}

/// The measured native delivery constant at the 2,000,000-step budget: the
/// firmware starts the timer at its own bring-up step, so the count is not
/// `steps / 13_040` — it is exact and reproducible, and Task 6 asserts the
/// same number in wasm (the spec's cross-parity "same step in native and
/// wasm").
///
/// N = 123, measured on this fixture after P3: `GetActiveLCD` hands out the
/// real 320x240x4 pane during early bring-up, shifting the firmware's timer
/// start write from step 81,808 to step 389,045 (`(2,000,000 − 389,045) ÷ 80
/// = 20,136` ticks elapsed by 2M, and `20,136 ÷ 163 = 123` completed
/// 13,040-step cycles).
#[test]
fn native_delivery_count_at_two_million() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    svc::reset();
    let Some(mut soc) = boot() else { return };
    soc.cpu.bus.timer.set_steps_per_tick(80);
    let report = soc.run(2_000_000);
    assert_eq!(report.steps, 2_000_000, "the timed boot runs to the budget");
    assert_eq!(report.callbacks, 123, "N: the measured native delivery count");
    eprintln!(
        "N measurement: callbacks={}, first_suppressed={:?}, ticks={}, pending={}",
        report.callbacks, report.callback_first_suppressed, report.ticks, report.timer_pending
    );
}
