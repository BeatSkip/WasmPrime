# P2 Time & Delivery Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Give the emulator a deterministic timer behind `0x51000000` that ticks by executed instructions and delivers the firmware's interrupt callback as an ordinary function call at exact step boundaries, honouring the firmware's mask state, with unsatisfiable waits reported as blocks instead of budget burns.

**Architecture:** `prime-core` gains a `timer` module (register-block storage, a synthesized TCNTO4 down-counter, tick accounting by executed instructions); the `Bus` maps `0x51000000..0x51000043` to it (device traffic, no longer "unmapped"); `Soc::step` advances the timer once per executed instruction and delivers a due callback by saving the machine state, calling the remembered handler with a sentinel return address, and restoring on return — no exception entry, matching the reference's ordinary-call contract. `svc` tracks the timer's enable mask, critical-section depth, and per-object wait statistics; the run report gains ticks, callback counts, and a blocks list. The CLI gains `--steps-per-tick` and strict `--feed` replay semantics; the wasm crate exports the timer stats so native and wasm assert the same delivery numbers.

**Tech Stack:** Rust 2021 (`prime-core`, `prime-cli`, `prime-wasm`), zero dependencies, `wasm32-unknown-unknown`, Node ≥ 22 for `web/verify.mjs` / `web/page-check.mjs`.

**Spec:** `docs/superpowers/specs/2026-12-06-wasm-g2-parity-design.md` (§8.4 Time and interrupts, §8.8 determinism, phase P2) — the plan argues from the spec; the measured grounding is `docs/evidence/2026-12-06-p2-timer-research-notes.md` (referenced below as "the research notes") and `docs/evidence/2026-12-06-boot-after-p1.md` (the wall P1 closed with).

## Global Constraints

- Rust 1.100, edition 2021, **offline** builds (`--offline`); **no new dependencies**, in any crate.
- No wall clock and no host I/O inside `prime-core`: time advances by executed instructions; every host interaction crosses an explicit ABI. `GetSysTime` must never read the host clock.
- Gates run **strict** — `prime-run` without `--lenient`. `--lenient` stays a diagnostic only.
- `refs/primeshim` and `refs/primeu2` are read-only evidence. Never edit them; cite `file:line`.
- Service states: `Derived { evidence }` | `Ported { reference }` | `Invented { reference }` | `Unimplemented { reason }` | `Unreached`. A bare `return 0` reference is `Ported`, never `Derived`.
- Parity gate: **zero `Unimplemented` among services the firmware reaches**, with the `Ported`/`Invented` distribution printed.
- `crates/prime-core/src/*.rs` keep `#![forbid(unsafe_code)]`-style discipline already in place: no `unsafe`, no host pointers written into guest RAM.
- Existing invariants that must stay green after every task: `cargo test --offline --release`, `node web/verify.mjs`, `node web/page-check.mjs`. Pins that P2 moves by design (`boot_wall`, `service_census`) are re-baselined **deliberately, in Task 7's commit, with the move explained in the message** — exactly as Task 9 did for P1.
- Firmware fixture path in tests: `CARGO_MANIFEST_DIR/../../firmware/armfir-2025-15270.elf` (tests skip when absent, and must print `skipping` when they do).

Pinned timer constants (from the research notes §1 and the firmware's own writes; the spec is the authority, these are its measured values):

- Block: `TIMER_BASE = 0x5100_0000`, `TIMER_SIZE = 0x44`; `TCON = +0x08`, `TCNTB4 = +0x3c`, `TCNTO4 = +0x40`.
- TCON timer4 field bits `[22:20]`, mask `0x0070_0000`: auto-reload `0x0040_0000` (bit 22), manual-update `0x0020_0000` (bit 21), start `0x0010_0000` (bit 20).
- Firmware reload `TCNTB4 = 0xa2` = 162 → one counter cycle = 163 ticks; `DEFAULT_STEPS_PER_TICK = 80` → one cycle = 13,040 steps ≈ 76.7 Hz of virtual time; one virtual second = 10⁶ steps (the same clock `GetSysTime` already uses, research notes §1.4).
- The timer's IRQ number is `TIMER_IRQ = 14` (`INT_TIMER4`; the firmware calls `InterruptInitialize(14, 0, fn)`).
- The callback is delivered as an **ordinary function call** (reference `refs/primeshim/src/timer.c:53-56`): no exception entry, no vector fetch; the spec §8.4 pins the deliberate divergence — the emulator honours the firmware's mask state and reports suppressed deliveries.

## Review Focus

Inputs and failure modes the spec implies but no task's happy path exercises — each pinned by a test in the owning task:

1. **A tick completing while a critical section is held** must be suppressed **and reported** (suppressed count + first suppressed step in the report), never silently dropped — Task 4's test.
2. **A stopped timer** (TCON start bit cleared, or auto-reload off at cycle end) freezes: `TCNTO4` reads return the latched counter, no further cycles fire — Task 1's tests.
3. **The write/read asymmetry at `+0x40`**: writes to TCNTO4 are stored but a later 32-bit read ignores them and returns the synthesized counter — Task 1's test.
4. **A feed recorded with `ticks_per_step N` replays at ratio N** (the recording is adopted, not the default; a ratio change must change the delivery cadence) — Task 5's test.
5. **A callback must not re-enter an active callback**: a cycle completing while the handler is still running defers its delivery until the handler returns, and every completed cycle delivers exactly once — Task 3's test.

---

### Task 1: The timer block module (`timer.rs`)

**Files:**
- Create: `crates/prime-core/src/timer.rs`
- Modify: `crates/prime-core/src/lib.rs` (add `pub mod timer;`)
- Test: `crates/prime-core/tests/timer.rs` (new)

**Interfaces:**
- Produces: `pub const BASE/SIZE/TCON/TCNTB4/TCNTO4/TCON_T4_MASK/TCON_AUTO_RELOAD/TCON_MANUAL_UPDATE/TCON_START/DEFAULT_STEPS_PER_TICK/TIMER_IRQ` as pinned above; `pub struct TimerBlock` with `pub fn new() -> Self`, `pub fn set_steps_per_tick(&mut self, n: u32)` (asserts `n >= 1`), `pub fn steps_per_tick(&self) -> u32`, `pub fn read32(&self, off: u32) -> u32`, `pub fn read16(&self, off: u32) -> u16` / `read8` (storage only), `pub fn write32(&mut self, off: u32, v: u32)`, `pub fn write16/write8` (verbatim bytes), `pub fn on_step(&mut self) -> bool`, `pub fn ticks(&self) -> u64`, `pub fn cycles(&self) -> u64`. Consumes nothing.

- [ ] **Step 1: Write the failing tests** in `crates/prime-core/tests/timer.rs` — pure unit tests over `TimerBlock`, no boot:

1. `write_read_back_is_verbatim`: write `0x12345678` at `+0x00`, read it back (u32); write bytes at odd offsets, read back (u8/u16).
2. `tcnto4_reads_are_synthesized_not_storage`: latch `TCNTB4=0xa2` via a manual-update TCON write, start it; `write32(TCNTO4, 0xdeadbeef)` then `read32(TCNTO4)` never returns `0xdeadbeef` — it returns the live counter.
3. `the_counter_counts_down_one_per_tick_at_the_ratio`: `set_steps_per_tick(80)`; latch reload 162, start; the first 79 `on_step()` calls return false; the 80th advances the tick; after 162 ticks `read32(TCNTO4) == 0`; the 163rd tick completes the cycle: `on_step()` returns **true**, `cycles() == 1`, `ticks() == 163`, and with auto-reload on the counter is back at 162.
4. `a_stopped_timer_freezes`: start, run some ticks, clear the start bit via TCON; further `on_step()` return false, `ticks()` does not advance, `read32(TCNTO4)` returns the frozen value.
5. `one_shot_mode_stops_at_cycle_end`: auto-reload off → the cycle completes once (`on_step()` true), then the timer is stopped and no further cycle fires.
6. `manual_update_latches_the_buffer`: write `TCNTB4=5`, TCON manual-update → `read32(TCNTO4) == 5`; the counter continues from 5.
7. `the_ratio_is honoured`: `set_steps_per_tick(1)` → every `on_step()` advances a tick (163-step cycle at reload 162); `set_steps_per_tick(0)` panics.

- [ ] **Step 2: Run to verify they fail**

Run: `cargo test --offline --release -p prime-core --test timer`
Expected: FAIL — `error[E0433]` / `unresolved module timer` (the module does not exist yet).

- [ ] **Step 3: Implement `TimerBlock` in `crates/prime-core/src/timer.rs`**

Storage `[u8; 0x44]` verbatim for every write (reference `refs/primeshim/src/timer.c:274-280`); `read32(+0x40)` returns the live `counter`, every other read from storage (`timer.c:267-270`). `write32` applies TCON bits when the write covers `+0x08`: auto-reload flag, start flag, and on manual-update `counter = TCNTB4` storage; a `TCNTB4` write only stores. `on_step()` is the only place time passes: `!started` → false; accumulate steps; on each completed `steps_per_tick` do `ticks += 1` and then `if counter == 0 { if auto_reload { counter = reload } else { started = false }; cycles += 1; true } else { counter -= 1; false }`. One doc comment cites the research notes' same-clock argument (80 steps/tick ↔ `GetSysTime`'s 1 ms per 1000 steps — one virtual second = 10⁶ steps).

- [ ] **Step 4: Run to verify they pass**

Run: `cargo test --offline --release -p prime-core --test timer`
Expected: PASS (7 tests).

- [ ] **Step 5: Commit**

```bash
git add crates/prime-core/src/timer.rs crates/prime-core/src/lib.rs crates/prime-core/tests/timer.rs
git commit -m "feat(core): deterministic timer block ticking by executed instructions"
```

---

### Task 2: Map the block on the bus; advance it per step

**Files:**
- Modify: `crates/prime-core/src/bus.rs` (own the `TimerBlock`, route the range)
- Modify: `crates/prime-core/src/soc.rs` (`step()` advances the timer; `RunReport` carries `ticks`)
- Test: `crates/prime-core/tests/timer.rs` (add integration tests)

**Interfaces:**
- Consumes: `timer::TimerBlock` (Task 1) — `Bus` gains `pub timer: TimerBlock`.
- Produces: `Bus` read/write paths route `BASE..BASE+SIZE` to the timer (u32 reads of `+0x40` synthesized; all other widths from/to storage); device traffic for the range is still counted and logged (`note_mmio` keeps running for it) but **excluded from `unmapped()`** — "still unmapped" stops listing the timer; `RunReport` gains `pub ticks: u64`. `Soc::step` calls `self.cpu.bus.timer.on_step()` exactly once per **executed** instruction (after `result.is_ok()`), recording a completed cycle as a pending callback (`pub timer_pending: u32` field on `Soc`; delivery itself is Task 3).

- [ ] **Step 1: Write the failing tests** (append to `tests/timer.rs`; these boot the real fixture via `support::boot()`, so they skip when it is absent):

1. `the_firmwares_timer_writes_read_back`: boot; write `TCNTB4 = 0xa2` then TCON `0x0060_0000` then `0x0050_0000` through the bus; `read32(+0x08)` returns `0x0050_0000` (the RMW contract), `read32(+0x3c)` returns `0xa2`.
2. `the_block_is_no_longer_unmapped`: boot; run 200,000 steps; the report's `unmapped` list contains **no** address in `0x5100_0000..0x5100_0044`, while `first_mmio`/`device_writes` still show the firmware's real timer traffic (the three writes `0x5100003c = 0xa2`, `0x51000008 = 0x00600000`, `0x00500000`).
3. `ticks_advance_with_executed_instructions`: boot; `set_steps_per_tick(80)` (before any run); run 13,040 steps with the timer latched+started via the bus **before** the run (reload 0xa2); `report.ticks == 163` and `report.timer_pending >= 1` (one cycle completed). With the start bit never set, `report.ticks == 0`.

- [ ] **Step 2: Run to verify they fail**

Run: `cargo test --offline --release -p prime-core --test timer`
Expected: FAIL — the new tests fail (bus returns 0/unmapped; `ticks`/`timer_pending` do not exist → compile error is the expected red).

- [ ] **Step 3: Implement**

`bus.rs`: add `pub timer: TimerBlock` (init `TimerBlock::new()`); in every read/write path, before the Mmio fallthrough, route in-range addresses to it and still call `note_mmio` (counters, per-address map, `device_writes`, `first_touch` all keep working); `unmapped()` filters the range. `soc.rs`: `RunReport { pub ticks: u64, … }` (default 0 via `report()`); `step()` advances the timer once per executed instruction and accumulates `timer_pending` from `on_step()`'s cycle completions; `report()` sets `ticks: self.cpu.bus.timer.ticks()`.

- [ ] **Step 4: Run to verify they pass**

Run: `cargo test --offline --release -p prime-core --test timer && cargo test --offline --release -p prime-core --test boot_wall`
Expected: timer PASS (10 tests). `boot_wall` fails **exactly** on its unmapped-set pins (the timer addresses left the unmapped list by design — Task 7 re-baselines; do not patch it here) — record the exact failing assertion for the Task 7 dispatch. All other suites stay green.

- [ ] **Step 5: Commit**

```bash
git add crates/prime-core/src/bus.rs crates/prime-core/src/soc.rs crates/prime-core/tests/timer.rs
git commit -m "feat(core): map the s3c2416 timer4 block; ticks follow executed instructions"
```

---

### Task 3: Deliver the callback as an ordinary call at the step boundary

**Files:**
- Modify: `crates/prime-core/src/soc.rs` (delivery state machine, `RunReport` fields)
- Modify: `crates/prime-core/src/svc.rs` (accessors: `timer_handler()`, `timer_enabled()`; the `INTERRUPT_*` arms set the enable mask)
- Test: `crates/prime-core/tests/callback.rs` (new)

**Interfaces:**
- Consumes: `Soc.timer_pending` (Task 2); `svc::State.irq_handlers` (the remembered `InterruptInitialize` handler for irq 14) — expose `pub fn timer_handler() -> Option<u32>` and `pub fn timer_enabled() -> bool` (new `State.timer_enabled: bool`, default false).
- Produces: `Soc` fields `pub callback_delivered: u64`, `pub callback_suppressed: u64`, `pub callback_first_suppressed: Option<u64>`, `callback_frames: Vec<CallbackFrame>`; `pub const TIMER_CALLBACK_RETURN: u32 = 0xFFFF_0000` in `timer.rs`; `RunReport { pub callbacks: u64, pub callbacks_suppressed: u64, … }`. `INTERRUPT_INITIALIZE`/`INTERRUPT_ENABLE` set `timer_enabled = true` when `a0 == TIMER_IRQ`, `INTERRUPT_DISABLE` clears it (reference `refs/primeshim/src/timer.c:174,178-186`); the state entries move to `Ported` citing those lines.

Delivery model (pinned; the ordinary-call contract, research notes §1.3):

- At `step()` entry, before fetching: if `pc == TIMER_CALLBACK_RETURN` and a frame is stacked → pop it, restore `r[0..16]` + `cpsr`, continue the interrupted instruction as this step.
- Else if `timer_pending > 0` and no frame is stacked (no re-entrancy): consult `svc::timer_handler()`/`svc::timer_enabled()`; if enabled with a handler → push a `CallbackFrame { r: [u32; 16], cpsr: u32 }`, set `r14 = TIMER_CALLBACK_RETURN`, `pc = handler`, `pending -= 1`, `delivered += 1`. If not enabled (or masked — Task 4) → `suppressed += 1`, `pending -= 1`, record the first suppressed step. A cycle completing **while a frame is stacked** leaves its pending intact — it is delivered at the first boundary after the handler returns (each completed cycle delivers exactly once).
- The callback's instructions are ordinary steps (they count in `instructions` and appear in the census — the reference's deadline handlers call SDKLIB services the same way).

- [ ] **Step 1: Write the failing tests** in `tests/callback.rs` (boot the real fixture; skip when absent):

1. `a_stub_handler_is_delivered_at_the_exact_step`: boot; write this 5-word stub into a `scratch` slot (literal = a second scratch address): `e59f0008` (`ldr r0,[pc,#8]`), `e3a01001` (`mov r1,#1`), `e5801000` (`str r1,[r0]`), `e1a0f00e` (`mov pc,lr`), marker-address literal; register it via `support::call(soc, INTERRUPT_INITIALIZE, [14, 0, stub_addr])` (save/restore machine state around the call, the identity-test precedent); arm the timer by bus writes with **reload 1** (`TCNTB4=1`, TCON latch+start, ratio 80 → cycle = 160 steps); `run(160)` → `callback_delivered == 0`, `timer_pending == 1`; `run(6)` → `callback_delivered == 1`, the marker word reads 1, no fault, and the interrupted flow resumed (the next `run(…)` continues the boot normally).
2. `the_firmware_isr_runs_and_advances_the_os_tick`: boot (ratio 80, the firmware arms the real timer and registers its own ISR at `0x306073d0`); run 2,000,000 steps; `callback_delivered >= 100` (the bring-up precedes the first cycle; 2M steps hold ~153 cycles); the guest OS tick global at `0x30d57a2c` (the ISR adds 10 per delivery, research notes §1.2) equals `10 * callback_delivered` — read through the DRAM vec (the `read_cstr`/`peek32` precedent), not `Bus::read32`.
3. `callbacks_suppressed_when_the_irq_is_disabled`: register the stub, arm the timer, then `support::call(soc, INTERRUPT_DISABLE, [14,0,0])`; run past a cycle boundary; `callback_suppressed >= 1`, `callback_delivered == 0`, and the report records the first suppressed step.
4. `native_delivery_count_at_two_million`: boot, run exactly 2,000,000 steps, record `callback_delivered` — this test pins the measured constant **N** (fill it from the run) so `web/verify.mjs` can assert the same number in Task 6 — the spec's "same step in native and wasm".

- [ ] **Step 2: Run to verify they fail**

Run: `cargo test --offline --release -p prime-core --test callback`
Expected: FAIL — `timer_handler`/`timer_enabled`/`callback_delivered` do not exist (compile red), then behavioural red on delivery.

- [ ] **Step 3: Implement** the delivery state machine and the svc accessors per the Interfaces block. `INTERRUPT_DONE` stays a no-op (reference `timer.c:188-193`).

- [ ] **Step 4: Run to verify they pass**

Run: `cargo test --offline --release -p prime-core --test callback && cargo test --offline --release -p prime-core`
Expected: callback PASS (4 tests); full suite green except the Task-2-noted `boot_wall` pins (unchanged from Task 2 — delivery does not move them further; record if it does).

- [ ] **Step 5: Commit**

```bash
git add crates/prime-core/src/soc.rs crates/prime-core/src/svc.rs crates/prime-core/tests/callback.rs
git commit -m "feat(core): deliver the timer callback as an ordinary call at exact step boundaries"
```

---

### Task 4: Honour the mask state; report suppressed deliveries and blocked waits

**Files:**
- Modify: `crates/prime-core/src/svc.rs` (`critical_depth()`, wait/set statistics, the `OS_*_CRITICAL_SECTION` arms maintain a depth counter, block stats accessor)
- Modify: `crates/prime-core/src/soc.rs` (mask check at delivery; `RunReport.blocks`)
- Test: `crates/prime-core/tests/wait_blocks.rs` (new)

**Interfaces:**
- Consumes: the delivery site (Task 3).
- Produces: `svc::State` gains `cs_depth: u32` (enter +1 / leave saturating-sub-1) and `wait_stats: Vec<WaitStat>`; `pub struct WaitStat { pub object: u32, pub kind: &'static str, /* "event" | "semaphore" */ pub waits: u64, pub sets: u64, pub first_step: u64, pub waiter_pc: u32 }`; accessors `pub fn critical_depth() -> u32`, `pub fn wait_blocks() -> Vec<WaitStat>` (objects with `waits > 0 && sets == 0`, in first-hit order). The `OS_WAIT_EVENT` timeout path and `OS_WAIT_SEMAPHORE` timeout path record a wait (`first_step` from a step counter the arms can reach — `cpu.instructions`); `OS_SET_EVENT` and `OS_RELEASE_SEMAPHORE` record a set on the object. `RunReport` gains `pub blocks: Vec<WaitStat>`; the delivery site's mask now also includes `critical_depth() > 0` → suppress + report (the `callbacks_suppressed` counter and `callback_first_suppressed` field are Task 3's).
- `first_step` needs the executed-instruction count at the call: the arms already receive `cpu` — use `cpu.instructions`.

- [ ] **Step 1: Write the failing tests** in `tests/wait_blocks.rs`:

1. `a_never_set_event_wait_is_reported_as_a_block`: boot; create an event (`OS_CREATE_EVENT` via `support::call`), wait on it (timeout path) 3×; `svc::wait_blocks()` has exactly one entry for that object: kind `"event"`, `waits == 3`, `sets == 0`, `first_step` == the instruction count at the first wait, `waiter_pc` == the call's pc. After `OS_SET_EVENT` on it, the object leaves `wait_blocks()`.
2. `a_released_semaphore_is_not_a_block`: same shape through `OS_WAIT_SEMAPHORE` / `OS_RELEASE_SEMAPHORE`.
3. `a_tick_inside_a_critical_section_is_suppressed_and_reported`: boot; register the Task-3 stub, arm the timer (reload 1, ratio 80); enter a critical section (`OS_ENTER_CRITICAL_SECTION` via `support::call`, creating the object first) and hold it across the cycle boundary; `callback_suppressed >= 1` with `callback_first_suppressed` recorded, `callback_delivered == 0`; leave the section → the next cycle delivers.
4. `the_report_carries_blocks_and_suppressions`: run 2,000,000 steps of the plain boot; the report's `blocks` and `callbacks_suppressed` fields are populated from the live state (assert non-empty/zero exactly as measured — the real boot's mix is whatever it is; this test pins the plumbing, and Task 7 re-measures the mix).

- [ ] **Step 2: Run to verify they fail**

Run: `cargo test --offline --release -p prime-core --test wait_blocks`
Expected: FAIL — `critical_depth`/`wait_blocks`/`WaitStat` do not exist.

- [ ] **Step 3: Implement** per the Interfaces block. The spec §8.4's divergence is the contract: the reference's only mask is `g_irq_enabled` and it fires inside critical sections (`refs/primeshim/src/timer.c:28,53-56`); we honour the firmware's mask state (irq disabled **or** a critical section held) and **report** the suppression — cite both in the module docs.

- [ ] **Step 4: Run to verify they pass**

Run: `cargo test --offline --release -p prime-core --test wait_blocks && cargo test --offline --release`
Expected: wait_blocks PASS (4 tests); full suite as after Task 3.

- [ ] **Step 5: Commit**

```bash
git add crates/prime-core/src/svc.rs crates/prime-core/src/soc.rs crates/prime-core/tests/wait_blocks.rs
git commit -m "feat(core): honour the interrupt mask; report suppressed deliveries and blocked waits"
```

---

### Task 5: Feed replay semantics, refusal tests, and the recorded ratio

**Files:**
- Modify: `crates/prime-core/src/feed.rs` (`ticks_per_step` default 1 → `DEFAULT_STEPS_PER_TICK`, doc updates, duplicate-field refusal)
- Modify: `crates/prime-cli/src/main.rs` (`--steps-per-tick`, adopt-or-warn on `--feed`, the `image_fnv` refusal)
- Modify: `crates/prime-core/src/svc.rs` (the `state()` doc's stale `__wfindnext` example line — a live reached-but-unimplemented number instead)
- Modify: `docs/superpowers/specs/2026-12-06-wasm-g2-parity-design.md` (§10's `cmp` item marked done — `239db9a`/`45c5581` fixed it)
- Test: `crates/prime-core/tests/feed.rs` (extend), `crates/prime-cli/src/main.rs` test module (extend)

**Interfaces:**
- Consumes: `Feed` v1 as committed (`ticks_per_step` u32, semantics "instructions per tick"); `image_fingerprint`; `timer::TimerBlock::set_steps_per_tick`.
- Produces: `Feed::default_for_boot()` records `ticks_per_step = DEFAULT_STEPS_PER_TICK` (80) — the field keeps its v1 name and semantics (no format bump: a value change, not a schema change; feeds recorded with 1 replay at ratio 1, honestly). `decode` refuses a duplicate non-version field line (new `FeedError::DuplicateField { line }`); CLI: `--steps-per-tick N` (u32 ≥ 1) overrides the feed's ratio, applied via `soc.cpu.bus.timer.set_steps_per_tick` before the run and recorded by `--feed-write`; `--feed` **adopts** the recorded `steps` when `--steps` is absent and the record is nonzero (eprintln says so), **warns** when `--steps` overrides a recorded nonzero budget, and **refuses** (the same failure path as the workspace mismatch) when `feed.image_fnv != 0 && feed.image_fnv != image_fingerprint(&image)`.
- **Naming call (controller's, flagged for review):** the spec §8.4 says the ratio is "exposed as `--ticks-per-step`"; this plan names the flag `--steps-per-tick N` because the ratio's honest integer form is *instructions per tick* (80), and the feed's committed v1 field already carries that semantic under its `ticks_per_step` name. A literal `--ticks-per-step` flag would take the reciprocal (1/80) as a rational — worse for a CLI. The spec's intent (the ratio is a recorded, overridable input) is unchanged.

- [ ] **Step 1: Write the failing tests**

`tests/feed.rs` — refusal paths, one test each (the decoder's contract is already "strict"; these pin it): unknown key; unparsable value; missing field (truncated text); unknown `feed_version`; a second `feed_version` line; **duplicate non-version field** (now refused); plus re-pin the round-trip default (`ticks_per_step == 80`) and a replay-cadence test: a feed with `ticks_per_step = 160` decoded and applied halves the callback cadence (boot, apply, run one cycle worth of steps, assert `ticks` matches ratio 160 — consumes Task 2's interface).

`main.rs` tests: `--steps-per-tick` parses and rejects 0; the image-refusal helper returns the mismatch error for a nonzero wrong `image_fnv` and passes for 0 or the matching one (pure-function shape, like the decoder tests).

- [ ] **Step 2: Run to verify they fail**

Run: `cargo test --offline --release -p prime-core --test feed && cargo test --offline --release -p prime-cli`
Expected: FAIL — duplicate-field test fails (decode currently last-wins); the new CLI helpers do not exist.

- [ ] **Step 3: Implement** per the Interfaces block. Usage string gains `[--steps-per-tick N]`.

- [ ] **Step 4: Run to verify they pass**

Run: `cargo test --offline --release -p prime-core --test feed && cargo test --offline --release`
Expected: feed PASS; full suite as after Task 4.

- [ ] **Step 5: Commit**

```bash
git add crates/prime-core/src/feed.rs crates/prime-cli/src/main.rs crates/prime-core/src/svc.rs docs/superpowers/specs/2026-12-06-wasm-g2-parity-design.md crates/prime-core/tests/feed.rs
git commit -m "feat(cli): strict feed replay (ratio, budget, image) and the live tick ratio"
```

---

### Task 6: Wasm parity exports and the page's checks

**Files:**
- Modify: `crates/prime-wasm/src/lib.rs` (timer/block stats exports; apply the default ratio)
- Modify: `web/verify.mjs` (new checks; the DECODER_TESTS format-2 case)
- Modify: `web/README.md` (ABI table + check count)
- Test: `web/verify.mjs` itself (the crate has no harness — assert through it, the Task-2 precedent)

**Interfaces:**
- Consumes: `RunReport`'s new fields (Tasks 2-4); the native pinned delivery constant **N** from `tests/callback.rs::native_delivery_count_at_two_million`.
- Produces: `prime_ticks() -> u64`, `prime_callbacks() -> u64`, `prime_callbacks_suppressed() -> u64`, `prime_unmapped_count() -> u32`, `prime_blocks_count() -> u32` and, per row `i`, `prime_blocks_object(i)`, `prime_blocks_kind(i)`, `prime_blocks_first_step(i)`, `prime_blocks_waiter_pc(i)`, `prime_blocks_waits(i)` — rebuilt after each `prime_run` beside the census (the existing rebuild pattern); all values from the last run, integers only (the `prime_instructions` 64-bit BigInt precedent). The wasm boot uses `TimerBlock::new()`'s default ratio (80) — no new page knob (YAGNI; the page's "wall clock" panel stays a host-side measurement, spec §8.4).

- [ ] **Step 1: Add the failing checks in `web/verify.mjs`**

1. `timer ticks advance with steps` — after the default-budget run, `prime_ticks()` equals the **measured deterministic constant** for that budget (the firmware starts the timer at its own bring-up step, so the count is not `steps ÷ 80`; it is exact and reproducible — pin the measured number and note the start step).
2. `timer callbacks land on the same steps as native` — `prime_callbacks()` equals the native constant **N** at the same budget (the spec's cross-parity assertion).
3. `the timer block is mapped, not unmapped` — `prime_unmapped_count()` excludes `0x5100_0000..0x5100_0044` (assert the count that remains, measured).
4. `blocked-wait report is exposed` — `prime_blocks_count()` returns and its first row's fields are readable (kind/object/first_step/waiter_pc/waits).
5. `DECODER_TESTS` gains `0x2b10 → 'cmp r3,#16'` (the format-2 regression case the final review deferred; the check count moves — update `web/README.md`'s "31 checks" line to the new count everywhere it appears).

- [ ] **Step 2: Run to verify they fail**

Run: `tools/build-web.sh && node web/verify.mjs`
Expected: FAIL — the exports do not exist (the wasm rejects the calls) / DECODER_TESTS case missing.

- [ ] **Step 3: Implement** the exports and the checks per the Interfaces block.

- [ ] **Step 4: Run to verify they pass**

Run: `tools/build-web.sh && node web/verify.mjs && node web/verify.mjs --fw=img && node web/page-check.mjs`
Expected: verify PASS on both containers (all checks, new count); page-check PASS (if a pinned expectation moved because the boot pattern changed with a live timer, re-baseline it **here** with the reason recorded — the Task-2 precedent; the artifact is rebuilt in Task 7 anyway).

- [ ] **Step 5: Commit**

```bash
git add crates/prime-wasm/src/lib.rs web/verify.mjs web/README.md
git commit -m "feat(wasm): timer parity exports; verify pins the native delivery count"
```

---

### Task 7: Measure the timed boot and re-baseline the pins

**Files:**
- Create: `docs/evidence/2026-12-06-p2-time-delivery.md`
- Modify: `docs/evidence/README.md` (index row), `docs/superpowers/specs/2026-12-06-wasm-g2-parity-design.md` (§2 table + appendix), `README.md` ("What runs today"), `web/README.md` (measured table, freeze pin), `crates/prime-core/tests/boot_wall.rs`, `crates/prime-core/tests/service_census.rs`, `web/page-check.mjs` (only if a pinned expectation moved)

**Interfaces:**
- Consumes: everything above. Produces: nothing imported — the recorded measurement the P3 plan argues from.

- [ ] **Step 1: Run the strict measurement**

```bash
cargo run --offline --release -q -p prime-cli -- firmware/armfir-2025-15270.elf --steps 10000000 --hle-report
```

Record: instructions, stop reason, gate line, ticks, callbacks delivered/suppressed (+ first suppressed step), blocks (object/kind/first step/waits), the service mix, unmapped set (expect: no timer addresses; whatever else the timed boot touches, if anything), and **the end-state classification**: did the run end on budget while blocked (name the block), on a fault (name it), or still working (say so plainly — a run that ends on budget with no block and no fault is an honest outcome, not a failure to hide).

- [ ] **Step 2: Write the evidence file** with command, date, image hash, and the numbers above; state whether the `OSWaitForEvent` retry loop exited (the ISR's deadline handlers post events — if the boot walked past it, name the first service reached that P1's boot never reached).

- [ ] **Step 3: Update the tables** (spec §2 + appendix, root README, `web/README.md`), each line with its command and date. Rebuild the wasm (`tools/build-web.sh`), re-pin the sha256 in the freeze pin, re-run `verify` and `page-check` against the new artifact.

- [ ] **Step 4: Full gate**

```bash
cargo test --offline --release && node web/verify.mjs && node web/page-check.mjs
```

Expected: all green after re-pinning `boot_wall` (the unmapped-set pin: the timer block is mapped now; the event-wait-retry pin: whatever the timed boot actually does; mmio pins) and `service_census` (reached may move again with the boot walking further) **deliberately, in this commit, with the move explained in the message**.

- [ ] **Step 5: Commit**

```bash
git add docs README.md web crates/prime-core/tests/boot_wall.rs crates/prime-core/tests/service_census.rs web/page-check.mjs
git commit -m "docs: re-baseline the boot measurement after time & delivery"
```

---

## Follow-on plans (not detailed here)

| plan | goal | first blocking unknown |
| --- | --- | --- |
| P3 display | `LCD_MAGIC` + LCD services put the OS framebuffer on the page canvas | answered: `docs/evidence/2026-12-06-p3-lcd-research-notes.md` |
| P4 input | `GetEvent` delivers key packets and the 1 Hz indicator | the block-report shape P2 just pinned (this plan, Task 4) |
| P5 threads | coroutine scheduler with tick-granular preemption | whether the guest supplies thread stacks (spec §8.5) |
