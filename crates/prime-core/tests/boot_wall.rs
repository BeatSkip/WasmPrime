// Task 5 pinned the pre-P1 boot wall as a strict regression test; the
// filesystem work (Tasks 6-8) moved the wall, and Task 9 re-pinned it
// deliberately in the same commit as the docs: the __wfindnext scan is gone,
// and the boot now ends in the OS's event-wait retry, polling a timer that
// never ticks (P2's wall). Later tasks must not move these numbers silently —
// when they do, they update this file (and the design's §2 table) in the same
// commit.

mod support;
use support::boot;

#[test]
fn the_four_million_step_baseline_is_what_the_design_measured() {
    let Some(mut soc) = boot() else { return };
    let report = soc.run(4_000_000);          // strict: no lenient mode
    assert!(matches!(report.stop, prime_core::StopReason::Budget));
    assert_eq!(report.steps, 4_000_000);
    let busiest = report.svc_by_id[0];
    assert_eq!(busiest.0, 0x10013, "the event-wait retry's OSEnterCriticalSection is the busiest service at this wall");
    assert_eq!(busiest.1 * 100 / report.svc_total, 29,
        "30% measured (3,806 of 12,763): a three-service round-robin, no longer a single-service scan");
    assert_eq!(report.mmio_reads, 22_820);
    assert_eq!(report.mmio_writes, 3);
}

/// Calls of service `id` counted in `report` (0 when it was never called).
fn calls_of(report: &prime_core::RunReport, id: u32) -> u64 {
    report.svc_by_id.iter().find(|(n, _)| *n == id).map(|(_, c)| *c).unwrap_or(0)
}

#[test]
fn the_same_pc_and_service_mix_appear_at_twice_the_budget() {
    let Some(mut soc) = boot() else { return };                 // same file, same `mod support`
    let short = soc.run(2_000_000);
    let window = soc.run(2_000_000);          // steps 2M..4M of the same boot
    let Some(mut soc) = boot() else { return };
    let long = soc.run(4_000_000);
    assert_eq!(short.svc_by_id[0].0, long.svc_by_id[0].0, "same busiest service");
    // The plan asserted `short.svc_total * 2 == long.svc_total`, but the call
    // rate is flat only inside a loop. Batch A re-pinned that to the
    // __wfindnext scan; Tasks 6-8 killed the scan, so Task 9 re-pins to what
    // the split run shows now: a run split in half still reproduces the
    // unsplit run exactly, and every call past 2M steps is the event-wait
    // retry — one OSEnterCriticalSection + OSWaitForEvent +
    // OSLeaveCriticalSection round trip per iteration.
    assert_eq!(window.svc_total, long.svc_total,
        "a 2M+2M run makes exactly the calls of a single 4M run");
    let calls_in_window = window.svc_total - short.svc_total;
    let enter = calls_of(&window, 0x10013) - calls_of(&short, 0x10013);
    let leave = calls_of(&window, 0x10014) - calls_of(&short, 0x10014);
    let wait = calls_of(&window, 0x1000e) - calls_of(&short, 0x1000e);
    assert_eq!(calls_in_window, enter + leave + wait,
        "the call rate is flat in the wait loop: every call past 2M steps is the event-wait retry");
    assert_eq!(enter, leave, "every critical section entered is left");
    assert_eq!(enter, wait, "one OSWaitForEvent per round trip");
    // The pre-P1 baseline swept 12,330 unmapped reads out of 0x34600000 at
    // this wall; Task 8's stride fix killed the sweep. What grows now is the
    // timer poll: the only unmapped addresses left are PrimeShim's
    // TIMER_REGISTER_BASE block, read again and again by a firmware waiting
    // on a clock that never ticks — P2's wall, pinned so its growth stays
    // visible.
    assert_eq!(long.mmio_reads - short.mmio_reads, 14_036,
        "the window's MMIO reads are the timer poll");
    assert_eq!(short.unmapped.len(), 3, "three timer-block addresses, nothing else");
    assert_eq!(long.unmapped.len(), 3, "three timer-block addresses, nothing else");
    for &a in short.unmapped.iter().chain(long.unmapped.iter()) {
        assert!((0x5100_0000..0x5100_0100).contains(&a),
            "unmapped 0x{a:08x} is outside the timer block — the 0x34600000 sweep is back");
    }
}
