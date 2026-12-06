//! Task 4: honour the firmware's mask state; report suppressed deliveries
//! and blocked waits (spec §8.4).
//!
//! The reference's *only* delivery gate is `g_irq_enabled`
//! (`refs/primeshim/src/timer.c:28`), and its worker thread fires the
//! callback **inside** critical sections — host pthread mutexes do not mask
//! it (`timer.c:53-56`, and the notes' §1.3 verdict). That is the spec's
//! flagged divergence, and the contract here: the emulator honours the
//! firmware's mask state — the irq disabled **or** a critical section
//! held — and *reports* the suppression (counters + first suppressed step
//! in the report), never silently dropping a tick.
//!
//! The second half is the wait census: a serial core answers every wait at
//! once (`WAIT_TIMEOUT` when the object cannot satisfy it), so a wait that
//! nothing ever sets is *reported as a block* — object, kind, first step,
//! waiter pc, and the wait count — instead of burning budget invisibly.

mod support;

use prime_core::timer::{
    BASE, TCON, TCON_AUTO_RELOAD, TCON_MANUAL_UPDATE, TCON_START, TCNTB4, TIMER_IRQ,
};
use prime_core::{svc, StopReason};
use support::{boot, call, scratch, SERIAL};

// Service numbers (`refs/primeshim/tools/interruptmap.txt:21-33`).
const OS_CREATE_SEMAPHORE: u32 = 0x10009;
const OS_WAIT_SEMAPHORE: u32 = 0x1000a;
const OS_RELEASE_SEMAPHORE: u32 = 0x1000b;
const OS_CREATE_EVENT: u32 = 0x1000d;
const OS_WAIT_EVENT: u32 = 0x1000e;
const OS_SET_EVENT: u32 = 0x1000f;
const OS_INIT_CRITICAL: u32 = 0x10012;
const OS_ENTER_CRITICAL: u32 = 0x10013;
const OS_LEAVE_CRITICAL: u32 = 0x10014;
const INTERRUPT_INITIALIZE: u32 = 0x1001e;

/// `wait_result_t`: 0x82 timed out, 0x83 resolved
/// (`refs/primeu2/PrimU/svc_thread.cpp:328,407`).
const WAIT_TIMEOUT: u32 = 0x82;

/// Read a guest word through the DRAM vec (the `read_cstr` precedent).
fn peek32(soc: &prime_core::Soc, addr: u32) -> u32 {
    let off = (addr - soc.cpu.bus.base) as usize;
    let b = &soc.cpu.bus.ram[off..off + 4];
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

/// The Task-3 5-word stub: `*marker = 1`, return to the sentinel `r14`.
fn write_stub(soc: &mut prime_core::Soc, stub_slot: u32, marker_slot: u32) -> (u32, u32) {
    let stub = scratch(soc, stub_slot);
    let marker = scratch(soc, marker_slot);
    for (i, word) in
        [0xe59f_0008u32, 0xe3a0_1001, 0xe580_1000, 0xe1a0_f00e, marker].iter().enumerate()
    {
        soc.cpu.bus.write32(stub + 4 * i as u32, *word);
    }
    (stub, marker)
}

/// Register `handler` for the timer's irq without moving the machine
/// (registers saved around the call — the identity-test precedent).
fn register_handler(soc: &mut prime_core::Soc, handler: u32) {
    let saved_r = soc.cpu.r;
    let saved_cpsr = soc.cpu.cpsr;
    call(soc, INTERRUPT_INITIALIZE, [TIMER_IRQ, 0, handler, 0]);
    soc.cpu.r = saved_r;
    soc.cpu.cpsr = saved_cpsr;
}

/// Arm timer4 through the bus with `reload`, auto-reload on.
fn arm(soc: &mut prime_core::Soc, reload: u32) {
    soc.cpu.bus.write32(BASE + TCNTB4, reload);
    soc.cpu.bus.write32(BASE + TCON, TCON_AUTO_RELOAD | TCON_MANUAL_UPDATE);
    soc.cpu.bus.write32(BASE + TCON, TCON_AUTO_RELOAD | TCON_START);
}

/// A guest address in free DRAM, above the image and far below the stacks.
///
/// The `support::scratch` slots sit *inside* the loaded image, which is fine
/// for a buffer handed to one call but not for an object that must survive
/// alongside a running boot: measured on this fixture, the boot executes
/// scratch slot 2's bytes as code around instruction 237, so a critical
/// section parked there derails it (a `LeftImage` fault at pc 0x1A010004).
/// The stub and marker stay in slots 0/1 — the callback tests measured the
/// boot never touching those in the first 10,166 steps — and the persistent
/// section object goes 32 MiB up, where no early boot allocation reaches.
fn free_dram(soc: &prime_core::Soc, off: u32) -> u32 {
    soc.cpu.bus.base + 0x0200_0000 + off
}

/// Call a service without moving the machine: the direct call clobbers the
/// guest registers (`sp` included — the boot's early code reads its initial
/// sp), so the machine state is saved around it (the identity-test
/// precedent). The service layer's own state (the section depth, the wait
/// census) is host-side and unaffected.
fn call_fixed(soc: &mut prime_core::Soc, number: u32, args: [u32; 4]) -> u32 {
    let saved_r = soc.cpu.r;
    let saved_cpsr = soc.cpu.cpsr;
    let ret = call(soc, number, args);
    soc.cpu.r = saved_r;
    soc.cpu.cpsr = saved_cpsr;
    ret
}

#[test]
fn a_never_set_event_wait_is_reported_as_a_block() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    svc::reset();
    let Some(mut soc) = boot() else { return };
    let ev = call(&mut soc, OS_CREATE_EVENT, [0, 0, 0, 0]);
    assert!(ev != 0, "the event descriptor is a real guest address");
    // Three waits on an event nobody sets — the serial core answers the
    // timeout path each time.
    let first_step = soc.cpu.instructions;
    for _ in 0..3 {
        assert_eq!(
            call(&mut soc, OS_WAIT_EVENT, [ev, 1000, 0, 0]),
            WAIT_TIMEOUT,
            "an unset event answers WAIT_TIMEOUT at once"
        );
    }
    let blocks = svc::wait_blocks();
    assert_eq!(blocks.len(), 1, "exactly one block: {:?}", blocks);
    let row = &blocks[0];
    assert_eq!(row.object, ev, "the block names the event object");
    assert_eq!(row.kind, "event");
    assert_eq!(row.waits, 3, "one wait per timeout-path call");
    assert_eq!(row.sets, 0, "nobody ever set it");
    assert_eq!(row.first_step, first_step, "the executed-instruction count at the first wait");
    assert_eq!(row.waiter_pc, 0,
        "the dispatcher's call-site pc — 0 through the direct support ABI (below the veneer guard); a real gate call records its svc pc");
    // A set closes the block: the object leaves the list.
    call(&mut soc, OS_SET_EVENT, [ev, 0, 0, 0]);
    assert!(svc::wait_blocks().is_empty(), "a set event is not a block");
}

#[test]
fn a_released_semaphore_is_not_a_block() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    svc::reset();
    let Some(mut soc) = boot() else { return };
    let sem = call(&mut soc, OS_CREATE_SEMAPHORE, [0, 0, 0, 0]);
    assert!(sem != 0, "the semaphore descriptor is a real guest address");
    let first_step = soc.cpu.instructions;
    for _ in 0..3 {
        assert_eq!(
            call(&mut soc, OS_WAIT_SEMAPHORE, [sem, 1000, 0, 0]),
            WAIT_TIMEOUT,
            "a zero-count semaphore answers WAIT_TIMEOUT at once"
        );
    }
    let blocks = svc::wait_blocks();
    assert_eq!(blocks.len(), 1, "exactly one block: {:?}", blocks);
    let row = &blocks[0];
    assert_eq!(row.object, sem);
    assert_eq!(row.kind, "semaphore");
    assert_eq!(row.waits, 3);
    assert_eq!(row.sets, 0);
    assert_eq!(row.first_step, first_step);
    // A release closes the block, same as a set closes an event.
    call(&mut soc, OS_RELEASE_SEMAPHORE, [sem, 0, 0, 0]);
    assert!(svc::wait_blocks().is_empty(), "a released semaphore is not a block");
}

#[test]
fn a_tick_inside_a_critical_section_is_suppressed_and_reported() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    svc::reset();
    let Some(mut soc) = boot() else { return };
    soc.cpu.bus.timer.set_steps_per_tick(80);
    let (stub, marker) = write_stub(&mut soc, 0, 1);
    let marker_before = peek32(&soc, marker);
    register_handler(&mut soc, stub);
    arm(&mut soc, 1); // cycle completes at step 160
    // Hold a critical section across the cycle boundary: the section is a
    // guest object (create it first), and its depth is the delivery mask's
    // second half. Every call keeps the machine fixed (`call_fixed`).
    let cs = free_dram(&soc, 0);
    call_fixed(&mut soc, OS_INIT_CRITICAL, [cs, 0, 0, 0]);
    call_fixed(&mut soc, OS_ENTER_CRITICAL, [cs, 0, 0, 0]);
    assert_eq!(svc::critical_depth(), 1, "the depth counts the held section");
    let report = soc.run(200); // the boundary at step 161 falls inside the section
    assert_eq!(report.callbacks, 0, "a tick inside a critical section delivers nothing");
    assert!(
        report.callbacks_suppressed >= 1,
        "the suppressed tick is reported: {}",
        report.callbacks_suppressed
    );
    assert!(
        report.callback_first_suppressed.is_some(),
        "the first suppressed step is recorded"
    );
    assert_eq!(peek32(&soc, marker), marker_before, "the stub has not run");
    // Leave the section: the *next* cycle (step 320) delivers at its boundary.
    call_fixed(&mut soc, OS_LEAVE_CRITICAL, [cs, 0, 0, 0]);
    assert_eq!(svc::critical_depth(), 0, "the depth is back to zero");
    let report = soc.run(200);
    assert_eq!(report.callbacks, 1, "the next cycle delivers once the section is left");
    assert_eq!(peek32(&soc, marker), 1, "the stub ran");
    assert!(matches!(report.stop, StopReason::Budget), "no fault: {:?}", report.stop);
}

#[test]
fn the_report_carries_blocks_and_suppressions() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    svc::reset();
    let Some(mut soc) = boot() else { return };
    soc.cpu.bus.timer.set_steps_per_tick(80);
    // P3: with `GetActiveLCD` handing out a real `LCD_MAGIC**` cell, the
    // firmware no longer falls into the pre-P3 step-760,425 `OSWaitForEvent`
    // error loop (`blocks` is empty on a healthy 2M boot). Verify both:
    //   1. the clean 2M boot reports 0 blocks and 0 suppressions, and
    //   2. an explicit blocked guest wait is carried into `RunReport.blocks`.
    let report = soc.run(2_000_000);
    eprintln!(
        "2M plain boot: blocks={:?}, suppressed={} (first {:?}), callbacks={}",
        report.blocks, report.callbacks_suppressed, report.callback_first_suppressed, report.callbacks
    );
    assert!(
        report.blocks.is_empty(),
        "P3 boot no longer blocks on the pre-display OSWaitForEvent error loop: {:?}",
        report.blocks
    );
    assert_eq!(report.callbacks_suppressed, 0, "the measured suppression count");

    let ev = call_fixed(&mut soc, OS_CREATE_EVENT, [0, 0, 0, 0]);
    assert_eq!(call_fixed(&mut soc, OS_WAIT_EVENT, [ev, 1000, 0, 0]), WAIT_TIMEOUT);
    let after_wait = soc.run(1);
    assert_eq!(after_wait.blocks.len(), 1, "RunReport carries the live wait_blocks() list");
    assert_eq!(after_wait.blocks[0].object, ev);
}
