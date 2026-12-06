//! The replay feed: one text record that fully determines a run.
//!
//! These tests hold the properties the rest of the plan depends on — a recorded
//! feed round-trips through its own text form, a feed recorded against a
//! different workspace is refused *by name* instead of being replayed against the
//! wrong disk contents (review focus 5), the decoder accepts exactly one line per
//! field so a hand-edited record cannot half-apply, and the recorded ratio is the
//! one the run replays at (P2 Task 5).

mod support;

use prime_core::feed::{image_fingerprint, Feed, FeedError, KeyEvent, FEED_VERSION};
use prime_core::timer::{BASE, DEFAULT_STEPS_PER_TICK, TCNTB4, TCON, TCNTO4};
use support::{boot, SERIAL};

#[test]
fn a_feed_round_trips_through_text() {
    let feed = Feed::default_for_boot();
    let text = feed.encode();
    assert!(text.starts_with(&format!("feed_version {FEED_VERSION}")));
    assert_eq!(Feed::decode(&text).unwrap(), feed);
    // The recorded ratio is the timer's pinned one, not the identity ratio: a
    // feed written today replays at 80 instructions per tick (Task 5 moved the
    // default; the field's name and semantics are unchanged).
    assert_eq!(feed.ticks_per_step, 80, "a recorded feed carries DEFAULT_STEPS_PER_TICK");
    assert_eq!(Feed::decode(&text).unwrap().ticks_per_step, 80);
}

#[test]
fn a_foreign_workspace_hash_is_refused_by_name() {
    let mut feed = Feed::default_for_boot();
    feed.workspace_fnv = 0xdead_beef;
    let err = Feed::decode_checked(&feed.encode(), 0x1234_5678).unwrap_err();
    assert!(matches!(err, FeedError::WorkspaceMismatch { .. }), "got {err:?}");
}

#[test]
fn the_feed_never_reads_the_host_clock() {
    let src = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/feed.rs")).unwrap();
    assert!(!src.contains("std::time"), "feed.rs must not read the host clock");
}

#[test]
fn the_fingerprint_is_fnv_1a_64_and_not_a_digest() {
    // The published FNV-1a 64 vectors: an identity hash, so the workspace
    // fingerprint and the image fingerprint are the same function over bytes.
    assert_eq!(image_fingerprint(b""), 0xcbf2_9ce4_8422_2325);
    assert_eq!(image_fingerprint(b"a"), 0xaf63_dc4c_8601_ec8c);
    assert_eq!(image_fingerprint(b"foobar"), 0x8594_4171_f739_67e8);
}

// ---- the decoder's strictness: one refusal path per test -------------------
//
// The fixture is hand-written rather than encoded, so these tests pin the *text
// format* itself and not just our encoder's round trip: every required field
// appears exactly once, the two `key` lines show a list is a list, and each test
// below edits one line.

const VALID: &str = r"feed_version 1
image_fnv 7
workspace_fnv 9
ticks_per_step 80
steps 1000
rtc_epoch_secs 1738324800
serial 0
free_space 8926720 33578
current_path A:\
key 5 42 1
key 6 42 0
";

/// `VALID` with `from` replaced by `to`, asserting the fixture still has the
/// text so a typo in a test fails here rather than as a puzzling refusal.
fn edit(from: &str, to: &str) -> String {
    assert!(VALID.contains(from), "the fixture has no {from:?}");
    VALID.replace(from, to)
}

#[test]
fn a_hand_written_feed_decodes_field_by_field() {
    let feed = Feed::decode(VALID).unwrap();
    assert_eq!(feed.image_fnv, 7);
    assert_eq!(feed.workspace_fnv, 9);
    assert_eq!(feed.ticks_per_step, 80);
    assert_eq!(feed.steps, 1000);
    assert_eq!(feed.rtc_epoch_secs, 1_738_324_800);
    assert_eq!(feed.serial, 0);
    assert_eq!(feed.free_space, [8_926_720, 33_578]);
    assert_eq!(feed.current_path, "A:\\");
    assert_eq!(
        feed.keys,
        [
            KeyEvent { ticks: 5, code: 42, down: true },
            KeyEvent { ticks: 6, code: 42, down: false },
        ],
        "key lines are a list: pressing twice is not a duplicate field"
    );
}

#[test]
fn an_unknown_key_is_refused_by_line() {
    // A field feed_version 1 does not define. Ignoring it would half-replay a
    // record written by a later format.
    let text = edit("serial 0", "serial 0\nlocale 5");
    assert_eq!(Feed::decode(&text).unwrap_err(), FeedError::BadField { line: 8 });
}

#[test]
fn an_unparsable_value_is_refused_by_line() {
    let text = edit("ticks_per_step 80", "ticks_per_step eighty");
    assert_eq!(Feed::decode(&text).unwrap_err(), FeedError::BadField { line: 4 });
}

#[test]
fn a_missing_field_is_refused_as_truncated() {
    // The encoder always writes all eight required fields, so a gap means the
    // text was cut short or edited; `line: 0` is the "absent" case.
    let text = edit("steps 1000\n", "");
    assert_eq!(Feed::decode(&text).unwrap_err(), FeedError::BadField { line: 0 });
}

#[test]
fn an_unknown_feed_version_is_refused_by_name() {
    let text = edit("feed_version 1", "feed_version 2");
    assert_eq!(Feed::decode(&text).unwrap_err(), FeedError::MissingVersion { found: 2 });
}

#[test]
fn a_second_feed_version_line_is_refused() {
    // The version is the first line by construction; a second one is two
    // records concatenated, not a longer one.
    let text = edit("key 6 42 0\n", "key 6 42 0\nfeed_version 1\n");
    assert_eq!(Feed::decode(&text).unwrap_err(), FeedError::BadField { line: 12 });
}

#[test]
fn a_zero_timer_ratio_is_refused_by_line() {
    // A tick needs at least one instruction: that is the timer block's own
    // contract (`TimerBlock::set_steps_per_tick` asserts `n >= 1`), so a record
    // saying otherwise describes a run this build cannot perform. Refusing it
    // here makes the CLI say `feed refused:` and exit 2 like every sibling
    // refusal, instead of panicking at apply time (and aborting in wasm).
    let text = edit("ticks_per_step 80", "ticks_per_step 0");
    assert_eq!(Feed::decode(&text).unwrap_err(), FeedError::ZeroRatio { line: 4 });
}

#[test]
fn a_duplicate_field_is_refused_by_line() {
    // Two ratios in one record. Last-wins would replay 160 while the first line
    // says 80 — exactly the silent half-apply the strict decoder exists to stop.
    let text = edit("ticks_per_step 80", "ticks_per_step 80\nticks_per_step 160");
    assert_eq!(Feed::decode(&text).unwrap_err(), FeedError::DuplicateField { line: 5 });
    // It is every non-version field, not just the ratio: the same rule catches a
    // repeated budget, a repeated identity, a repeated path.
    let text = edit("key 6 42 0\n", "key 6 42 0\nserial 0\n");
    assert_eq!(Feed::decode(&text).unwrap_err(), FeedError::DuplicateField { line: 12 });
}

// ---- the recorded ratio is the one the run replays at ----------------------

/// Arm the timer through the bus the way the firmware does (reload 0xa2,
/// auto-reload + manual update, then auto-reload + start) — the same sequence
/// `tests/timer.rs` measures, so a cycle is 163 ticks / 13,040 steps.
fn arm_through_the_bus(soc: &mut prime_core::Soc) {
    soc.cpu.bus.write32(BASE + TCNTB4, 0xa2);
    soc.cpu.bus.write32(BASE + TCON, 0x0060_0000);
    soc.cpu.bus.write32(BASE + TCON, 0x0050_0000);
}

#[test]
fn the_recorded_ratio_replays_the_delivery_cadence() {
    // The service layer's settings are process-global (`tests/support/mod.rs`).
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut soc) = boot() else { return };
    // A feed recorded at twice the pinned ratio: 160 instructions per tick.
    let mut recorded = Feed::default_for_boot();
    recorded.ticks_per_step = 2 * DEFAULT_STEPS_PER_TICK;
    let feed = Feed::decode(&recorded.encode()).unwrap();
    // "Applied" is what the CLI does before the first instruction: the identity
    // goes into the service layer, the ratio into the timer block.
    feed.apply_to_svc();
    soc.cpu.bus.timer.set_steps_per_tick(feed.ticks_per_step);
    arm_through_the_bus(&mut soc);
    let report = soc.run(13_040);
    assert_eq!(report.steps, 13_040, "the run ends on the budget, not a fault");
    // At the pinned ratio these 13,040 steps are exactly the 163-tick cycle
    // (`tests/timer.rs::ticks_advance_with_executed_instructions`). At the
    // recorded 160 they are half as many ticks, and the cycle no longer closes.
    assert_eq!(report.ticks, 81, "160 steps per tick halves 13,040 steps to 81 ticks");
    assert_eq!(
        soc.cpu.bus.timer.read32(TCNTO4),
        81,
        "half the countdown was consumed, so the reload of 162 has 81 left"
    );
    assert_eq!(report.timer_pending, 0, "and no callback came due inside the budget");
}
