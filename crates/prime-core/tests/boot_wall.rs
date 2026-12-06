// Task 5: today's boot wall, pinned as a strict regression test. The later
// filesystem tasks must not move these numbers silently — when they do,
// they update this file (and the design's §2 table) in the same commit.

mod support;
use support::boot;

#[test]
fn the_four_million_step_baseline_is_what_the_design_measured() {
    let Some(mut soc) = boot() else { return };
    let report = soc.run(4_000_000);          // strict: no lenient mode
    assert!(matches!(report.stop, prime_core::StopReason::Budget));
    assert_eq!(report.steps, 4_000_000);
    let busiest = report.svc_by_id[0];
    assert_eq!(busiest.0, 0x10271, "__wfindnext is the busiest service at this wall");
    assert!(busiest.1 * 100 / report.svc_total >= 75, "82% measured; floor at 75% to absorb drift");
    assert_eq!(report.mmio_reads, 12_330);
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
    // rate is flat only *inside* the scan: the first 2M steps still carry the
    // boot work (2,507 calls), while the 2M..4M window is pure __wfindnext
    // (13,158 calls, ~152 instructions each). The measured facts pin the same
    // conclusion: a run split in half reproduces the unsplit run exactly, and
    // every call past 2M steps is the scan.
    assert_eq!(window.svc_total, long.svc_total,
        "a 2M+2M run makes exactly the calls of a single 4M run");
    let calls_in_window = window.svc_total - short.svc_total;
    let findnext_in_window = calls_of(&window, 0x10271) - calls_of(&short, 0x10271);
    assert_eq!(calls_in_window, findnext_in_window,
        "the call rate is flat in the scan: every call past 2M steps is __wfindnext");
    assert_eq!(short.mmio_reads, long.mmio_reads,
        "the peripheral sweep is finished before 2M steps and never grows");
}
