//! The replay feed: one text record that fully determines a run.
//!
//! These tests hold the two properties the rest of the plan depends on — a
//! recorded feed round-trips through its own text form, and a feed recorded
//! against a different workspace image is refused *by name* instead of being
//! replayed against the wrong disk contents (review focus 5).

use prime_core::feed::{image_fingerprint, Feed, FeedError, FEED_VERSION};

#[test]
fn a_feed_round_trips_through_text() {
    let feed = Feed::default_for_boot();
    let text = feed.encode();
    assert!(text.starts_with(&format!("feed_version {FEED_VERSION}")));
    assert_eq!(Feed::decode(&text).unwrap(), feed);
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
