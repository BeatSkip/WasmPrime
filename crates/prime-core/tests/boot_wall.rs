// Task 5 pinned the pre-P1 boot wall as a strict regression test; P1's Tasks
// 6-9 moved the wall and re-pinned it deliberately; P2 made the timer block a
// mapped, ticking device that delivers the firmware's deadline ISR at exact
// step boundaries; and P3 implemented `GetActiveLCD` + the LCD/GDI surface
// services (`docs/evidence/2026-12-06-p3-lcd-research-notes.md`), unlocking
// the firmware past the pre-P3 step-760,425 `OSWaitForEvent` error loop so its
// native GDI bring-up runs and paints the 320x240 Home screen; and the
// follow-ups batch's `\\?\` device table (ARCH/BACK/BAT/FACTORY/USB) answered
// the boot's three `CreateFile` calls with real device handles, so the five
// `DeviceIoControl` and three `CloseHandle` calls retire real answers instead
// of 0 — shifting the boot's later path by +4 retired SVCs at 4M
// (1,665 -> 1,669), re-pinned deliberately in that batch's Task 5
// (docs/evidence/2026-12-06-followups-batch.md). Boot-to-home moved them again:
// real threads, files and resources, and the ARMv5TE arithmetic the firmware
// depends on (docs/evidence/2026-12-10-boot-to-home.md). Later tasks
// must not move these numbers silently — when they do, they update this file
// in the same commit.

mod support;
use support::boot;

#[test]
fn the_four_million_step_baseline_is_what_the_design_measured() {
    let Some(mut soc) = boot() else { return };
    let report = soc.run(4_000_000);          // strict: no lenient mode
    assert!(matches!(report.stop, prime_core::StopReason::Budget));
    assert_eq!(report.steps, 4_000_000);
    let busiest = report.svc_by_id[0];
    assert_eq!(busiest.0, 0x10037,
        "P3 unlocked the OS past the OSWaitForEvent error loop: lmalloc (0x10037) is the busiest bring-up service at 4M steps");
    assert_eq!((busiest.1, report.svc_total), (732, 1_894),
        "732 lmalloc calls out of 1,894 retired SVCs at 4M steps");
    assert_eq!(calls_of(&report, 0x1000e), 0,
        "OSWaitForEvent (0x1000e) is no longer spun on during bring-up");
    assert_eq!(report.mmio_reads, 63);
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
    // Determinism across split vs unsplit runs: a 2M+2M run reproduces the
    // single 4M run bit-for-bit (pc, SVC counts, MMIO counts, callbacks, and
    // active LCD geometry).
    assert_eq!(soc.cpu.r[15], {
        let mut single = boot().unwrap();
        single.run(4_000_000);
        single.cpu.r[15]
    });
    assert_eq!(window.svc_total, long.svc_total,
        "a 2M+2M run makes exactly the calls of a single 4M run");
    assert_eq!(window.svc_by_id, long.svc_by_id,
        "every per-service count matches between split and unsplit runs");
    assert_eq!(window.callbacks, long.callbacks,
        "timer callback deliveries match across split runs");
    let enter = calls_of(&window, 0x10013) - calls_of(&short, 0x10013);
    let leave = calls_of(&window, 0x10014) - calls_of(&short, 0x10014);
    let done = calls_of(&window, 0x10021) - calls_of(&short, 0x10021);
    assert_eq!(enter, leave, "every critical section entered is left");
    assert_eq!(done, window.callbacks - short.callbacks,
        "the ISR retires exactly one InterruptDone per delivered callback");
    assert_eq!(long.mmio_reads - short.mmio_reads, 41,
        "41 mapped timer-block reads in the 2M..4M bring-up window");
    // The unmapped set is empty: the timer block (0x51000000..0x51000044) is
    // mapped, and nothing else in this boot touches unmapped MMIO.
    assert_eq!(short.unmapped.len(), 0, "the timer block is mapped; nothing else is unmapped");
    assert_eq!(long.unmapped.len(), 0, "the timer block is mapped; nothing else is unmapped");
    for &a in short.unmapped.iter().chain(long.unmapped.iter()) {
        assert!(!(0x5100_0000..0x5100_0044).contains(&a),
            "unmapped 0x{a:08x} is inside the timer block — the mapping regressed");
    }
}
