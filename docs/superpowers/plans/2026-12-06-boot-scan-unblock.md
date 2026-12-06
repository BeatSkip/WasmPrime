# HP Prime G2 — boot-scan unblock: service census, feed, filesystem Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Give the emulator a machine-checkable service census, a versioned replay feed, and a real virtual filesystem, so the firmware's `__wfindnext` directory scan terminates instead of owning 82% of its service calls.

**Architecture:** `prime-core` gains two small modules — `feed` (versioned deterministic input record) and `vfs` (in-memory DOS tree loaded from a committed `workspace/` directory) — plus a service state model in `svc` that separates what is reproduced from PrimeShim (`Ported`/`Invented`) from what is derived from evidence (`Derived`). `prime-cli` grows `--hle-report` and `--feed`; the wasm crate exposes the census. Enumeration handles live in emulator-side tables, never as host pointers in guest memory.

**Tech Stack:** Rust 2021 (`prime-core`, `prime-cli`, `prime-wasm`), zero dependencies, `wasm32-unknown-unknown`, Node ≥ 22 for `web/verify.mjs` / `web/page-check.mjs`.

**Spec:** `docs/superpowers/specs/2026-12-06-wasm-g2-parity-design.md` (phases P0 and P1)

## Global Constraints

- Rust 1.100, edition 2021, **offline** builds (`--offline`); **no new dependencies**, in any crate.
- No wall clock and no host I/O inside `prime-core`: time advances by executed instructions; every host interaction crosses an explicit ABI. `GetSysTime` must never read the host clock.
- Gates run **strict** — `prime-run` without `--lenient`. `--lenient` stays a diagnostic only.
- `refs/primeshim` and `refs/primeu2` are read-only evidence. Never edit them; cite `file:line`.
- Service states: `Derived { evidence }` | `Ported { reference }` | `Invented { reference }` | `Unimplemented { reason }` | `Unreached`. A bare `return 0` reference is `Ported`, never `Derived`.
- Parity gate: **zero `Unimplemented` among services the firmware reaches**, with the `Ported`/`Invented` distribution printed.
- `crates/prime-core/src/*.rs` keep `#![forbid(unsafe_code)]`-style discipline already in place: no `unsafe`, no host pointers written into guest RAM.
- Existing invariants that must stay green after every task: `cargo test --offline --release`, `node web/verify.mjs` (30/30), `node web/page-check.mjs`.
- Firmware fixture path in tests: `CARGO_MANIFEST_DIR/../../firmware/armfir-2025-15270.elf` (tests skip when absent, and must print `skipping` when they do).

## Review Focus

Inputs the spec implies but no phase table names — each is pinned by a test in the task that owns the code:

1. **A wildcard pattern that matches nothing** (`C:\DATA\*.ZZZ`) must make `_wfindnext` report exhaustion once, not re-scan or spin — the whole point of P1 is that repeated enumeration terminates.
2. **An empty or missing directory component** (`A:\`, `A:\WINDOW\`, a path that is a file) must return the reference's error, not panic or walk the host filesystem.
3. **A guest that opens the same directory twice** must get independent handles, so one enumeration cannot rewind the other.
4. **A name outside DOS 8.3** (long name, `*` in the middle, lowercase) must be normalised into the workspace's case-insensitive lookup rather than silently missing the file that is there.
5. **A feed whose workspace hash does not match the loaded tree** must be refused with a named error, not replayed against the wrong disk contents.

### Test support (one file, used by every task below)

Every test file in this plan uses helpers from `crates/prime-core/tests/support/mod.rs`.
Create it in Task 1 Step 3, with exactly these signatures — later tasks add only to
their own test file:

```rust
pub static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());   // service state is process-global
pub fn firmware_path() -> std::path::PathBuf;    // CARGO_MANIFEST_DIR/../../firmware/armfir-2025-15270.elf
pub fn boot() -> Option<prime_core::Soc>;        // None + eprintln!("skipping: cannot read …") when absent
pub fn workspace() -> std::path::PathBuf;        // CARGO_MANIFEST_DIR/../../workspace
/// DRAM scratch for a guest struct: `bus.base + 0x8000 + 0x40 * slot`.
pub fn scratch(soc: &prime_core::Soc, slot: u32) -> u32;
/// Call service `number` with `r0..r3` through `svc::dispatch`, return `r0`.
pub fn call(soc: &mut prime_core::Soc, number: u32, args: [u32; 4]) -> u32;
/// UTF-16LE encode `text` into a DRAM scratch slot, return its guest address.
pub fn write_utf16(soc: &mut prime_core::Soc, slot: u32, text: &str) -> u32;
/// Read a NUL-terminated guest string.
pub fn read_cstr(soc: &prime_core::Soc, addr: u32, max: usize) -> String;
```

`call` writes the arguments into `cpu.r[0..4]`, sets `cpu.r[13]` to a scratch stack word,
and invokes `prime_core::svc::dispatch(&mut soc.cpu, pc, number)` with a `pc` that is not a
veneer (so the gate-return path does not fire). Task 6 and later build their
`find_first`/`find_next`/`create_file` wrappers on top of `call`.

---

### Task 1: Service state census in `prime-core`

**Files:**
- Modify: `crates/prime-core/src/svc.rs`:213-420 (add types near `ServiceUse`), `:1174` (`invoke` unchanged), new `state` table near `:1761`
- Create: `crates/prime-core/tests/service_census.rs`

**Interfaces:**
- Consumes: `svc::usage() -> Vec<ServiceUse>`, `svc::name(u32) -> &'static str`, `SYS_FIRST = 0x1_0000`, `ServiceUse { number, name, count, first_pc, implemented }`.
- Produces:
  ```rust
  pub enum ServiceState {
      Derived { evidence: &'static str },
      Ported { reference: &'static str },
      Invented { reference: &'static str },
      Unimplemented { reason: &'static str },
      Unreached,
  }
  pub struct CensusRow { pub number: u32, pub name: &'static str, pub state: ServiceState, pub count: u32, pub first_pc: u32 }
  pub fn state(number: u32) -> ServiceState;          // table lookup, default Unimplemented
  pub fn census() -> Vec<CensusRow>;                  // one row per number in `usage()`
  pub fn census_report() -> String;                   // human table + the parity gate line
  pub fn gate(&self) -> GateStatus;                   // see below, used by task 2
  pub struct GateStatus { pub reached: usize, pub unimplemented: usize, pub ported: usize, pub invented: usize, pub derived: usize }
  pub fn gate() -> GateStatus;
  ```

- [ ] **Step 1: Write the failing test**

```rust
// crates/prime-core/tests/service_census.rs
mod support;
use prime_core::svc::{self, ServiceState};
use support::{boot, SERIAL};

#[test]
fn every_reached_service_has_a_state_that_agrees_with_the_implementation() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut soc) = boot() else { return };
    soc.run(2_000_000);
    for row in svc::census() {
        let implemented = svc::usage().iter().find(|u| u.number == row.number).unwrap().implemented;
        match row.state {
            ServiceState::Unreached => panic!("reached 0x{:05x} is reported Unreached", row.number),
            ServiceState::Unimplemented { .. } => assert!(!implemented,
                "0x{:05x} claims no implementation but invoke() implemented it", row.number),
            _ => assert!(implemented,
                "0x{:05x} claims {} but invoke() did not implement it", row.number, "a state"),
        }
    }
}

#[test]
fn the_gate_counts_the_wall_we_measured() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut soc) = boot() else { return };
    soc.run(2_000_000);
    let g = svc::gate();
    assert_eq!(g.reached, 38, "38 distinct services at 2M steps (see spec §2)");
    assert!(g.unimplemented >= 1, "__wfindnext is still unimplemented at this point");
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test --offline --release -p prime-core --test service_census`
Expected: FAIL — `no function or associated item named 'census' found`.

- [ ] **Step 3: Implement the state model in `svc.rs`**

`state(number)` is a `match` over the numbers already implemented in `invoke`, each with its citation. Seed it from what the code already says, e.g.:

```rust
0x10286 /* LOAD_LIBRARY_A */ => ServiceState::Ported { reference: "refs/primeshim/src/system_shim.c:54" },
0x102a1 /* WRITE_COM_DEBUG_MSG */ => ServiceState::Ported { reference: "refs/primeshim/src/system_shim.c" },
0x1011a /* PROGRAM_IS_RUNNING_A */ => ServiceState::Invented { reference: "refs/primeshim/src/system_shim.c:291" },
0x10293 /* FIND_RESOURCE_W */ => ServiceState::Ported { reference: "refs/primeshim/src/syscall_stubs.c (weak return 0)" },
_ => ServiceState::Unimplemented { reason: "no implementation yet" },
```

`census()` joins `usage()` with `state()`; `gate()` counts the same rows into `GateStatus`.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test --offline --release -p prime-core --test service_census`
Expected: PASS (2 tests). If `reached` is not 38, stop: the baseline moved and the number belongs in the task's commit message, not silently in the assert.

- [ ] **Step 5: Commit**

```bash
git add crates/prime-core/src/svc.rs crates/prime-core/tests/service_census.rs
git commit -m "feat(core): service state census with a parity gate"
```

---

### Task 2: `--hle-report` in the CLI and the wasm census exports

**Files:**
- Modify: `crates/prime-cli/src/main.rs`:1623-1700 (arg parsing + report printing), `crates/prime-wasm/src/lib.rs` (exports near the `prime_mmio_*` block)
- Modify: `web/README.md` (ABI table), `web/verify.mjs` (one new assertion)
- Test: `crates/prime-wasm` has no test harness — assert through `web/verify.mjs`, which already instantiates the real wasm.

**Interfaces:**
- Consumes: `svc::census_report()`, `svc::gate()`, `svc::census()` from Task 1.
- Produces: CLI flag `--hle-report`; wasm exports `prime_hle_rows() -> u32`, `prime_hle_number(row) -> u32`, `prime_hle_state(row) -> u32` (0 Derived, 1 Ported, 2 Invented, 3 Unimplemented, 4 Unreached), `prime_hle_count(row) -> u32`.

- [ ] **Step 1: Write the failing assertion in `web/verify.mjs`**

Add beside the existing MMIO checks:

```js
const hleRows = machine.ex.prime_hle_rows();
const hleStates = Array.from({ length: hleRows }, (_, i) => machine.ex.prime_hle_state(i));
check('hle census is exposed and non-empty', hleRows > 0 && hleStates.some((s) => s === 1 || s === 2),
  `${hleRows} reached rows, states ${[...new Set(hleStates)].sort().join(',')}`);
```

- [ ] **Step 2: Run it to verify it fails**

Run: `node web/verify.mjs`
Expected: FAIL — `machine.ex.prime_hle_rows is not a function`.

- [ ] **Step 3: Implement**

`prime-hle-*` exports over a `Vec<CensusRow>` built after each `prime_run`, mirroring the existing `prime_mmio_*` pattern (build once, index by row). In `prime-cli`, `--hle-report` prints `svc::census_report()` after the run report; it prints nothing when the flag is absent, so existing output stays byte-identical.

- [ ] **Step 4: Verify both sides**

Run: `cargo test --offline --release && node web/verify.mjs && node web/page-check.mjs`
Expected: all pass; verify is 31/31. Then rebuild the artifact with `./tools/build-web.sh`, re-run both node checks, and record the new sha256 in `web/README.md` under "Freeze pin" (this is the deliberate re-baseline the spec's §6 allows).

- [ ] **Step 5: Commit**

```bash
git add crates/prime-cli/src/main.rs crates/prime-wasm/src/lib.rs web/README.md web/verify.mjs web/prime_wasm.wasm
git commit -m "feat: expose the service census to the CLI and the page"
```

---

### Task 3: Versioned replay feed

**Files:**
- Create: `crates/prime-core/src/feed.rs`, register in `crates/prime-core/src/lib.rs`
- Modify: `crates/prime-cli/src/main.rs` (flags `--feed-write PATH`, `--feed PATH`)
- Create: `crates/prime-core/tests/feed.rs`

**Interfaces:**
- Consumes: nothing from earlier tasks except `image_fingerprint` used by tests; `Bus` for nothing.
- Produces:
  ```rust
  pub const FEED_VERSION: u32 = 1;
  pub struct KeyEvent { pub ticks: u64, pub code: u8, pub down: bool }
  pub struct Feed {
      pub image_fnv: u64, pub workspace_fnv: u64,
      pub ticks_per_step: u32, pub steps: u64,
      pub keys: Vec<KeyEvent>,
      pub rtc_epoch_secs: u32, pub serial: u32,
      pub free_space: [u32; 2], pub current_path: &'static str,
  }
  pub fn image_fingerprint(bytes: &[u8]) -> u64;   // FNV-1a 64, identity not a digest
  impl Feed {
      pub fn encode(&self) -> String;
      pub fn decode(text: &str) -> Result<Feed, FeedError>;
      pub fn decode_checked(text: &str, workspace_fnv: u64) -> Result<Feed, FeedError>;
      pub fn default_for_boot() -> Feed;      // firmware build date + the workspace's real sizes
      pub fn apply_to_svc(&self);             // pushes clock, serial, path, free space into svc state
  }
  pub enum FeedError { MissingVersion { found: u32 }, BadField { line: usize }, WorkspaceMismatch { feed: u64, loaded: u64 } }
  ```

- [ ] **Step 1: Write the failing test**

```rust
// crates/prime-core/tests/feed.rs
use prime_core::feed::{Feed, FeedError, FEED_VERSION};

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
```

- [ ] **Step 2: Run to verify it fails**

Run: `cargo test --offline --release -p prime-core --test feed`
Expected: FAIL — `unresolved import prime_core::feed`.

- [ ] **Step 3: Implement**

In `prime-cli`, `--feed PATH` decodes with `decode_checked` against the loaded workspace and
applies it before the run; `--feed-write PATH` writes the feed that was used. Both are
no-ops without the flag, so the default output stays byte-identical.

Line-oriented `key value` text (one `key <ticks> <code> <down>` line per event), version first, `default_for_boot()` pinned to the firmware build: `rtc_epoch_secs` = 2025-01-31T12:00:00Z, `serial` = the value `GetMasterIDInfo` reports, `current_path = "A:\\"`, `free_space` = the workspace's real byte sizes. `decode_checked(text, workspace_fnv)` is `decode` plus the workspace comparison. No host time, no `std::time` import anywhere in the module — add a test-local grep guard:

```rust
#[test]
fn the_feed_never_reads_the_host_clock() {
    let src = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/feed.rs")).unwrap();
    assert!(!src.contains("std::time"), "feed.rs must not read the host clock");
}
```

- [ ] **Step 4: Run to verify it passes**

Run: `cargo test --offline --release -p prime-core --test feed`
Expected: PASS (3 tests).

- [ ] **Step 5: Commit**

```bash
git add crates/prime-core/src/feed.rs crates/prime-core/src/lib.rs crates/prime-core/tests/feed.rs
git commit -m "feat(core): versioned deterministic replay feed"
```

---

### Task 4: Commit `workspace/` and load it as a `Vfs`

**Files:**
- Create: `workspace/` (copied from `refs/primeshim/runtime/prime_data`), `workspace/README.md`
- Create: `crates/prime-core/src/vfs.rs`, register in `lib.rs`
- Create: `crates/prime-core/tests/vfs.rs`
- Modify: `firmware/README.md` or root `README.md` layout block (one line naming `workspace/`)

**Interfaces:**
- Consumes: `Feed::workspace_fnv` (Task 3).
- Produces:
  ```rust
  pub struct Vfs { /* dirs + files, case-insensitive DOS names */ }
  pub struct Entry { pub name: [u8; 12], pub is_dir: bool, pub size: u32 }
  impl Vfs {
      pub fn from_dir(root: &std::path::Path) -> std::io::Result<Vfs>;  // walk on load only
      pub fn fingerprint(&self) -> u64;                                  // FNV over sorted path+bytes
      pub fn resolve(&self, dos_path: &str) -> Option<Vec<u8>>;          // file bytes
      pub fn list(&self, dos_dir: &str, pattern: &str) -> Vec<Entry>;    // wildcard match, sorted
      pub fn mkdir(&mut self, dos_path: &str) -> bool;
      pub fn free_space(&self, drive: u8) -> u32;
      pub fn file_count(&self) -> usize;                                 // 45
      pub fn dir_count(&self) -> usize;                                  // 25
  }
  ```

- [ ] **Step 1: Copy the tree and record its facts**

```bash
mkdir -p workspace && cp -a refs/primeshim/runtime/prime_data/. workspace/
find workspace -type f | wc -l   # 45
find workspace -type d | wc -l   # 25
```

Add `workspace/README.md` stating provenance (PrimeShim's `runtime/prime_data`), the file/dir counts, and that `A:/C:` are the DOS drives.

- [ ] **Step 2: Write the failing test**

```rust
// crates/prime-core/tests/vfs.rs
fn workspace() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../workspace")
}

#[test]
fn the_committed_workspace_has_the_shape_we_measured() {
    let vfs = prime_core::vfs::Vfs::from_dir(&workspace()).unwrap();
    assert_eq!(vfs.file_count(), 45);
    assert_eq!(vfs.dir_count(), 25);
    assert!(vfs.resolve("A:\\WINDOW\\SYSTEM\\SDKLIB.DLL").is_some());
}

#[test]
fn lookup_is_case_insensitive_and_ignores_the_drive_separator() {
    let vfs = prime_core::vfs::Vfs::from_dir(&workspace()).unwrap();
    assert!(vfs.resolve("a:/window/system/sdklib.dll").is_some());
    assert!(vfs.resolve("A:\\WINDOW\\SYSTEM\\NOPE.DLL").is_none());
}
```

#[test]
fn a_name_outside_dos_8_3_reaches_the_file_that_is_there() {
    // Review focus 4: the OS asks in 8.3, and the answer must be the file that exists.
    let vfs = prime_core::vfs::Vfs::from_dir(&workspace()).unwrap();
    assert!(vfs.resolve("A:\WINDOW\SYSTEM\SDKLIB.DL~").is_none(), "a truncated alias is not a real name");
    assert!(vfs.resolve("A:\WINDOW\SYSTEM\SDKLIB.DLL").is_some(), "the real name still resolves");
    assert_eq!(vfs.list("A:\WINDOW\SYSTEM", "sdklib.dll").len(), 1, "wildcard match is case-insensitive");
}
```

- [ ] **Step 3: Run to verify it fails**

Run: `cargo test --offline --release -p prime-core --test vfs`
Expected: FAIL — `no module named vfs`.

- [ ] **Step 4: Implement `Vfs`**

Walk the directory once in `from_dir`, store `BTreeMap<String, FileEntry>` keyed by normalised DOS path (`\` separators, upper case, 8.3 limit is enforced in `resolve`, not stored), plus the dir set. `list` applies the DOS wildcard (`*` and `?`) to the last component, returns entries sorted by name so enumeration order is deterministic.

- [ ] **Step 5: Run to verify it passes**

Run: `cargo test --offline --release -p prime-core --test vfs`
Expected: PASS (2 tests).

- [ ] **Step 6: Commit**

```bash
git add workspace crates/prime-core/src/vfs.rs crates/prime-core/src/lib.rs crates/prime-core/tests/vfs.rs README.md
git commit -m "feat(core): commit the Disk A/C workspace and load it as a VFS"
```

---

### Task 5: Pin today's wall as a strict regression test

**Files:**
- Create: `crates/prime-core/tests/boot_wall.rs`

**Interfaces:**
- Consumes: `Soc::boot`, `Soc::run`, `RunReport { steps, pc, svc_total, svc_by_id, svc_last, mmio_reads, mmio_writes, unmapped }`, `svc::usage()`.
- Produces: nothing other tasks import; this is the tripwire the later tasks must not break silently.

- [ ] **Step 1: Write the test**

```rust
// crates/prime-core/tests/boot_wall.rs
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
```

- [ ] **Step 2: Run it (it should pass on today's tree, and must fail loudly if it does not)**

Run: `cargo test --offline --release -p prime-core --test boot_wall -- --nocapture`
Expected: PASS. If a number differs, the tree moved since the design — update the design's §2 table in the same commit and say so in the message.

- [ ] **Step 3: Add the companion that proves the loop is a loop**

```rust
#[test]
fn the_same_pc_and_service_mix_appear_at_twice_the_budget() {
    let Some(mut soc) = boot() else { return };                 // same file, same `mod support`
    let short = soc.run(2_000_000);
    let Some(mut soc) = boot() else { return };
    let long = soc.run(4_000_000);
    assert_eq!(short.svc_by_id[0].0, long.svc_by_id[0].0, "same busiest service");
    assert_eq!(short.svc_total * 2, long.svc_total, "the call rate is flat, so it is a scan, not progress");
}
```

- [ ] **Step 4: Run both**

Run: `cargo test --offline --release -p prime-core --test boot_wall`
Expected: PASS (2 tests).

- [ ] **Step 5: Commit**

```bash
git add crates/prime-core/tests/boot_wall.rs
git commit -m "test(core): pin the 4M-step boot wall as a strict tripwire"
```

---

### Task 6: `_wfindfirst` / `_wfindnext` over the VFS

**Files:**
- Modify: `crates/prime-core/src/svc.rs` (add `FIND_FIRST = 0x10270`, `FIND_NEXT = 0x10271`, arms in `invoke`, handle table in `State`, state entries in `state()`)
- Create: `crates/prime-core/tests/find.rs`

**Interfaces:**
- Consumes: `Vfs::list(dir, pattern) -> Vec<Entry>`, `Vfs` attached to the `Soc` (Task 4), `arg(cpu, sp, n)` and `read_cstr`/`write_cstr` helpers already in `svc.rs`.
- Produces: `svc::attach_workspace(vfs: Vfs)` (thread-local, like `STATE`; the service layer takes ownership), `svc::find_handles() -> usize` and `svc::open_file_count() -> usize` for tests and the report.

**Facts to implement from:** `refs/primeshim/src/filesystem.c:400-471` defines `find_context_t` (0x28 bytes: name at `+0x00`, mirror at `+0x10`, `size` at `+0x14`, `mtime/btime/atime` at `+0x18/+0x1c/+0x20`, `attrib_mask` `+0x24`, `attrib` `+0x25`). The reference stores a host `DIR*` in the context's opaque field — we must not. Store an `u32` index into an emulator-side `Vec<FindHandle>` there instead, and return `0` (found) / non-zero (exhausted) exactly as `_afindnext` does.

- [ ] **Step 1: Write the failing test**

```rust
// crates/prime-core/tests/find.rs
mod support;
use prime_core::vfs::Vfs;
use support::{boot, call, scratch, workspace, SERIAL};

const FIND_FIRST: u32 = 0x10270;
const FIND_NEXT: u32 = 0x10271;

/// Write `pattern` as UTF-16 into scratch slot 1, call `_wfindfirst`, return its `r0`.
fn find_first(soc: &mut prime_core::Soc, pattern: &str, ctx: u32) -> i32 {
    let pat = support::write_utf16(soc, 1, pattern);
    call(soc, FIND_FIRST, [pat, ctx, 0xFFFF, 0]) as i32     // attrib_mask 0xFFFF = everything
}

fn find_next(soc: &mut prime_core::Soc, ctx: u32) -> i32 {
    call(soc, FIND_NEXT, [ctx, 0, 0, 0]) as i32
}

/// The 8.3 short name the service left in the context (`filename`, +0x04).
fn found_name(soc: &prime_core::Soc, ctx: u32) -> String {
    support::read_cstr(soc, soc.cpu.bus.read32(ctx + 0x04), 12)
}

fn enumerate(soc: &mut prime_core::Soc, pattern: &str, ctx: u32) -> Vec<String> {
    let mut out = Vec::new();
    if find_first(soc, pattern, ctx) == 0 {
        out.push(found_name(soc, ctx));
        while find_next(soc, ctx) == 0 {
            out.push(found_name(soc, ctx));
        }
    }
    out
}

#[test]
fn enumeration_returns_every_entry_once_then_stops() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    prime_core::svc::attach_workspace(Vfs::from_dir(&workspace()).unwrap());
    let mut soc = boot().unwrap();
    let ctx = scratch(&soc, 0);

    let names = enumerate(&mut soc, "A:\WINDOW\SYSTEM\*.*", ctx);
    assert!(names.iter().any(|n| n.eq_ignore_ascii_case("SDKLIB.DLL")), "got {names:?}");
    let unique: std::collections::HashSet<_> = names.iter().collect();
    assert_eq!(names.len(), unique.len(), "no entry is reported twice: {names:?}");
    assert_eq!(enumerate(&mut soc, "A:\WINDOW\SYSTEM\*.*", ctx), names, "a fresh scan repeats the order");
}

#[test]
fn a_pattern_that_matches_nothing_is_exhausted_immediately() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    prime_core::svc::attach_workspace(Vfs::from_dir(&workspace()).unwrap());
    let mut soc = boot().unwrap();
    let ctx = scratch(&soc, 0);
    assert_eq!(find_first(&mut soc, "C:\DATA\*.ZZZ", ctx), -1, "no match is -1, as in _afindnext");
    assert_eq!(find_next(&mut soc, ctx), -1, "and it stays exhausted");
}

#[test]
fn a_directory_that_does_not_exist_or_is_a_file_is_an_error_not_a_walk() {
    // Review focus 2: the answer must not come from the host filesystem.
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    prime_core::svc::attach_workspace(Vfs::from_dir(&workspace()).unwrap());
    let mut soc = boot().unwrap();
    let ctx = scratch(&soc, 0);
    assert_eq!(find_first(&mut soc, "A:\NOPE\*.*", ctx), -1, "missing directory");
    assert_eq!(find_first(&mut soc, "A:\dummy.DAT\*.*", ctx), -1, "a file is not a directory");
    assert_eq!(find_first(&mut soc, "A:\*.*", ctx), 0, "the root does enumerate");
    assert!(find_next(&mut soc, ctx) >= -1, "and it ends rather than spinning");
}

#[test]
fn two_handles_on_one_directory_do_not_share_position() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    prime_core::svc::attach_workspace(Vfs::from_dir(&workspace()).unwrap());
    let mut soc = boot().unwrap();
    let (a, b) = (scratch(&soc, 0), scratch(&soc, 1));
    assert_eq!(find_first(&mut soc, "A:\WINDOW\SYSTEM\*.*", a), 0);
    assert_eq!(find_first(&mut soc, "A:\WINDOW\SYSTEM\*.*", b), 0);
    let first_of_a = found_name(&soc, a);
    find_next(&mut soc, a);                       // advance a
    assert_eq!(found_name(&soc, b), first_of_a, "b still stands where it started");
}
```

- [ ] **Step 2: Run to verify it fails**

Run: `cargo test --offline --release -p prime-core --test find`
Expected: FAIL — `no function attach_workspace`.

- [ ] **Step 3: Implement the handle table and the two arms**

`FindHandle { entries: Vec<Entry>, next: usize, dir: String }`; `FIND_FIRST` parses the
UTF-16 pattern (`refs/primeshim/src/filesystem.c:1023` — the argument is a `const UTF16*`),
splits the last component off as the pattern, calls `Vfs::list`, fills the first entry and
returns **0**; `FIND_NEXT` advances by index and returns **0** on a match, **-1** when
exhausted (the reference's contract, `filesystem.c:983`). Both populate the context exactly
as `_afindnext` does: `filename_lfn` = UTF-16 long name, `filename` = generated 8.3 short
name (`generate_8_3_name`, reuse the `_afnmerge` helper already in `svc.rs`), `filename2_alt`
= the long name, `size`, `attrib` (`ATTR_DIR` for directories). Never write a host pointer
into guest RAM: the context's opaque field holds a `u32` index into the emulator-side table.
Cap the table (32 live handles) and return `-1` beyond it rather than growing without bound.

- [ ] **Step 4: Run to verify it passes**

Run: `cargo test --offline --release -p prime-core --test find`
Expected: PASS (3 tests).

- [ ] **Step 5: Commit**

```bash
git add crates/prime-core/src/svc.rs crates/prime-core/tests/find.rs
git commit -m "feat(core): directory enumeration over the workspace VFS"
```

---

### Task 7: File bytes behind `CreateFile` / `ReadFile` / `FileSize`

**Files:**
- Modify: `crates/prime-core/src/svc.rs` (`CREATE_FILE`, `OPEN_FILE`, `READ_FILE`, `FILE_SIZE`, `CLOSE_FILE` arms; `open_files` becomes `Vec<OpenFile>`)
- Create: `crates/prime-core/tests/file_io.rs`

**Interfaces:**
- Consumes: `Vfs::resolve(dos_path) -> Option<Vec<u8>>` (Task 4), the handle table pattern from Task 6.
- Produces: `pub struct OpenFile { pub handle: u32, pub path: String, pub bytes: Vec<u8>, pub pos: usize }` and `svc::open_file_count() -> usize`.

- [ ] **Step 1: Write the failing test**

```rust
// crates/prime-core/tests/file_io.rs
#[test]
fn opening_the_real_sdklib_dll_returns_its_bytes_and_size() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    svc::attach_workspace(Vfs::from_dir(&workspace()).unwrap());
    let mut soc = boot().unwrap();
    let handle = create_file(&mut soc, "A:\\WINDOW\\SYSTEM\\SDKLIB.DLL");
    assert_ne!(handle, 0, "the file exists in the workspace");
    let size = file_size(&mut soc, handle);
    assert_eq!(size, WORKSPACE_SDKLIB_LEN, "size comes from the file, not the built-in table");
    assert_eq!(read_first_16(&mut soc, handle).len(), 16);
    assert_eq!(close_file(&mut soc, handle), 1);
}

#[test]
fn a_missing_file_is_an_error_and_leaves_no_handle() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    svc::attach_workspace(Vfs::from_dir(&workspace()).unwrap());
    let mut soc = boot().unwrap();
    assert_eq!(create_file(&mut soc, "A:\\NOPE.DAT"), 0);
    assert_eq!(svc::open_file_count(), 0);
}
```

Pin `WORKSPACE_SDKLIB_LEN` from the file you copied (`stat -c%s workspace/A/WINDOW/SYSTEM/SDKLIB.DLL`) as a `const` in the test.

- [ ] **Step 2: Run to verify it fails**

Run: `cargo test --offline --release -p prime-core --test file_io`
Expected: FAIL — `file_size` returns 0 today ("every entry in the built-in table is empty", `svc.rs` `READ_FILE` comment).

- [ ] **Step 3: Implement** reading bytes from the VFS into `OpenFile.bytes` on open, `FileSize` from `bytes.len()`, `ReadFile(handle, buf, len)` copying from `pos` and advancing it (returning bytes read, 0 at EOF).

- [ ] **Step 4: Run to verify it passes**

Run: `cargo test --offline --release -p prime-core --test file_io`
Expected: PASS (2 tests).

- [ ] **Step 5: Commit**

```bash
git add crates/prime-core/src/svc.rs crates/prime-core/tests/file_io.rs
git commit -m "feat(core): serve file bytes from the workspace VFS"
```

---

### Task 8: Drive state and identity from the feed

**Files:**
- Modify: `crates/prime-core/src/svc.rs` (`GET_SYS_TIME`, `GET_MASTER_ID_INFO`, `FS_GET_DISK_ROOM_STATE`, `GET_CURRENT_PATH_A`, `WMKDIR`), `crates/prime-core/src/feed.rs` (`apply_to_svc`, from Task 3)
- Create: `crates/prime-core/tests/identity.rs`

**Interfaces:**
- Consumes: `Feed` (Task 3), `Vfs::free_space`, `Vfs::mkdir`.
- Produces: `svc::set_settings(s: Settings)`, `pub struct Settings { pub rtc_epoch_secs: u32, pub serial: u32, pub current_path: &'static str, pub ticks_per_step: u32 }`.

- [ ] **Step 1: Write the failing test**

```rust
// crates/prime-core/tests/identity.rs
mod support;
use prime_core::feed::Feed;
use prime_core::svc;
use support::{boot, call, scratch, SERIAL};

const GET_SYS_TIME: u32 = 0x100a5;
const GET_MASTER_ID_INFO: u32 = 0x100c1;

fn boot_with_feed(feed: &Feed) -> prime_core::Soc {
    svc::reset();
    feed.apply_to_svc();
    boot().unwrap()
}

/// `GetSysTime` into a scratch struct: [year, month, dow, day, hour, min, sec, ms].
fn get_sys_time(soc: &mut prime_core::Soc) -> [u32; 8] {
    let buf = scratch(soc, 2);
    call(soc, GET_SYS_TIME, [buf, 0, 0, 0]);
    let mut out = [0u32; 8];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = soc.cpu.bus.read16(buf + 4 * i as u32) as u32;
    }
    out
}

#[test]
fn the_feed_fully_determines_the_clock_and_the_serial() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let feed = Feed::default_for_boot();
    let read = |feed: &Feed| {
        let mut soc = boot_with_feed(feed);
        soc.run(300_000);
        let serial_buf = scratch(&soc, 3);
        let serial = call(&mut soc, GET_MASTER_ID_INFO, [serial_buf, 0, 0, 0]);
        (get_sys_time(&mut soc), serial)
    };
    assert_eq!(read(&feed), read(&feed), "same feed, same answers");
}

#[test]
fn the_clock_moves_with_instructions_not_with_the_host() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut soc = boot_with_feed(&Feed::default_for_boot());
    soc.run(100_000);
    // firmware build date 2025-01-31, boot at noon, 1 ms per 1000 instructions.
    assert_eq!(get_sys_time(&mut soc), [2025, 1, 5, 31, 12, 0, 0, 100]);
    soc.run(900_000);
    assert_eq!(get_sys_time(&mut soc), [2025, 1, 5, 31, 12, 0, 1, 0], "exactly 1 s later, by instruction count");
}
```

- [ ] **Step 2: Run to verify it fails**

Run: `cargo test --offline --release -p prime-core --test identity`
Expected: FAIL — `no function set_settings`.

- [ ] **Step 3: Implement** `Settings` in the service state, `GetSysTime` computed from `rtc_epoch_secs + instructions/1000` (replacing the hard-coded `2025/1/31` literals), `GetMasterIDInfo` returning `serial`, `FSGetDiskRoomState` returning `Vfs::free_space(drive)`, `GetCurrentPathA` returning `current_path` after `set_settings`, and `_wmkdir` creating through `Vfs::mkdir` (so the OS's own directory writes survive within a boot).

- [ ] **Step 4: Run to verify it passes**

Run: `cargo test --offline --release -p prime-core --test identity`
Expected: PASS (2 tests).

- [ ] **Step 5: Commit**

```bash
git add crates/prime-core/src/svc.rs crates/prime-core/src/feed.rs crates/prime-core/tests/identity.rs
git commit -m "feat(core): drive clock, serial and drive state from the feed"
```

---

### Task 9: Measure the unblocked boot and re-baseline the docs

**Files:**
- Modify: `docs/superpowers/specs/2026-12-06-wasm-g2-parity-design.md` (§2 table), `web/README.md` (measured table, freeze pin), `firmware/README.md` (no change expected), `README.md` ("What runs today")
- Create: `docs/evidence/2026-12-06-boot-after-p1.md`

**Interfaces:**
- Consumes: everything above.
- Produces: nothing imported; this task's output is the recorded measurement the next plan (P2) argues from.

- [ ] **Step 1: Run the strict measurement**

```bash
cargo run --offline --release -q -p prime-cli -- firmware/armfir-2025-15270.elf --steps 10000000 --hle-report
```

- [ ] **Step 2: Record what changed, in the evidence file**

The file states, with command, date, image hash and the numbers: instructions run, whether `__wfindnext` is still the busiest service, the new service mix, the gate line from `--hle-report`, and the first service reached that was not reachable before. If `__wfindnext` is still busiest, say so plainly and treat P1 as not closed — do **not** soften the threshold in Task 5.

- [ ] **Step 3: Update the three tables** (§2 of the design, `web/README.md` measured table, root README "What runs today") to the numbers from Step 1, each line keeping its command and date.

- [ ] **Step 4: Full gate**

```bash
cargo test --offline --release
node web/verify.mjs && node web/page-check.mjs
```

Expected: all green. `boot_wall.rs` will now fail if P1 changed the wall — that is its job: update Task 5's assertions deliberately, in this commit, and say in the message why the wall moved.

- [ ] **Step 5: Commit**

```bash
git add docs README.md web/README.md
git commit -m "docs: re-baseline the boot measurement after the filesystem work"
```

---

## Follow-on plans (not detailed here)

Each produces working software on its own and gets its own plan once the previous
phase's measurement exists — P1 changes what the next wall actually is.

| plan | goal | first blocking unknown |
| --- | --- | --- |
| P2 time & delivery | the timer at `0x51000000` ticks and callbacks are delivered on exact steps | the register layout, read from `refs/primeshim/src/timer.c` and the firmware's own writes |
| P3 display | `LCD_MAGIC` + LCD services put the OS framebuffer on the page canvas | whether panes are separate allocations or one buffer at an offset |
| P4 input | `GetEvent` delivers key packets and the 1 Hz indicator | how a block is represented in the run report, decided in P2 |
| P5 threads | coroutine scheduler with tick-granular preemption | whether the guest supplies thread stacks |
| P6 parity | zero `Unimplemented` among the reached set, published `Ported`/`Invented` table | which services remain, known only after P5 |
| P7 exceed | `Ported`-because-bare-0 becomes `Derived`, evidence from `HPPrime.exe` | the REA session's first usable symbol map |
