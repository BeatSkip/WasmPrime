// Task 5 pinned the pre-P1 boot wall as a strict regression test; P1's Tasks
// 6-9 moved the wall and re-pinned it deliberately (the __wfindnext scan gone,
// the boot in the OS's event-wait retry polling a never-ticking timer); P2
// made the timer block a mapped, ticking device that delivers the firmware's
// deadline ISR at exact step boundaries, and this file re-pins to the timed
// boot's measured truth in the same commit as the docs
// (docs/evidence/2026-12-06-p2-time-delivery.md). Later tasks must not move
// these numbers silently — when they do, they update this file (and the
// design's §2 table) in the same commit.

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
    // 28% measured (2,745 of 9,879): the round-robin is flanked by the ISR's
    // per-delivery InterruptDone (301 at 4M = 300 deliveries + the bring-up
    // call), which adds retired calls without touching the busiest service —
    // the P1 pin was 29% (3,806 of 12,763) before delivery ran the ISR.
    assert_eq!(busiest.1 * 100 / report.svc_total, 27,
        "28% measured (2,745 of 9,879): a three-service round-robin plus the ISR's InterruptDone");
    // The timer block is mapped device traffic now, and with delivery live
    // the wait loop polls a ticking TCNTO4 and retires fewer polls per
    // budget than the P1 boot's poll of a frozen zero (22,820 then; Batch A's
    // mid-P2 23,333 was pre-delivery, the race-free reader re-reading a live
    // counter before the ISR consumed budget inside the loop).
    assert_eq!(report.mmio_reads, 17_617);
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
    // A run split in half still reproduces the unsplit run exactly, and
    // every call past 2M steps is the event-wait retry — one
    // OSEnterCriticalSection + OSWaitForEvent + OSLeaveCriticalSection round
    // trip per iteration — PLUS the deadline ISR's one InterruptDone per
    // delivered callback (153 in this window = the window's 300 − 147
    // deliveries), because the ISR's instructions are ordinary steps that
    // retire ordinary services (spec §8.4).
    assert_eq!(window.svc_total, long.svc_total,
        "a 2M+2M run makes exactly the calls of a single 4M run");
    let calls_in_window = window.svc_total - short.svc_total;
    let enter = calls_of(&window, 0x10013) - calls_of(&short, 0x10013);
    let leave = calls_of(&window, 0x10014) - calls_of(&short, 0x10014);
    let wait = calls_of(&window, 0x1000e) - calls_of(&short, 0x1000e);
    let done = calls_of(&window, 0x10021) - calls_of(&short, 0x10021);
    assert_eq!(calls_in_window, enter + leave + wait + done,
        "the call rate is flat in the wait loop: every call past 2M steps is the event-wait retry or the ISR's InterruptDone");
    assert_eq!(enter, leave, "every critical section entered is left");
    assert_eq!(enter, wait, "one OSWaitForEvent per round trip");
    assert_eq!(done, window.callbacks - short.callbacks,
        "the ISR retires exactly one InterruptDone per delivered callback");
    // The timer poll is the window's MMIO: the timer block became a mapped
    // device (Task 2), so its reads are device traffic, not unmapped reads —
    // and with the counter live the loop's shape differs from the P1 poll of
    // a frozen zero (14,036 then). What grows here is still the boot waiting
    // on its event, now a reported block rather than a budget burn.
    assert_eq!(long.mmio_reads - short.mmio_reads, 10_811,
        "the window's MMIO reads are the timer poll");
    // The unmapped set is empty at this wall: the timer block
    // (0x51000000..0x51000044) is mapped, and nothing else in this boot
    // touches unmapped MMIO. The guard below still trips if the pre-P1
    // 0x34600000 sweep ever comes back.
    assert_eq!(short.unmapped.len(), 0, "the timer block is mapped; nothing else is unmapped");
    assert_eq!(long.unmapped.len(), 0, "the timer block is mapped; nothing else is unmapped");
    for &a in short.unmapped.iter().chain(long.unmapped.iter()) {
        assert!(!(0x5100_0000..0x5100_0044).contains(&a),
            "unmapped 0x{a:08x} is inside the timer block — the mapping regressed");
    }
}
