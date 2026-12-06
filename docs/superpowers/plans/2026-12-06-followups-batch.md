# The Engineering Follow-Ups Batch — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Land the working list the arena hand-off explicitly reserves for the main line (`docs/arena-development.md`, "Deliberately NOT outsourced"): `_findclose` (the find-slot handle leak), the `\\?\ARCH/BACK/BAT/FACTORY/USB` device table (which resolves `DeviceIoControl` + `CloseHandle` — two of the nine reached-`Unimplemented` services), the instruction-set audit's preemption-awareness fix, the lazy census rebuild, and the recorded debts — so the tree is clean and instrumented before the P4+P5 scheduler lands on the arena's Brief-1 evidence.

**Architecture:** All four work items are `svc`/CLI/wasm-local with no ABI break and no new dependency: `_findclose` (0x100da) frees the `FindHandle` slot its `ctx` names, zeroing the guest's 0x28-byte context per the reference; `CreateFile` learns the five deterministic device names *before* the workspace lookup, handing out a device-handle namespace that `DeviceIoControl` (0x102ac) and `CloseHandle` (0x102ad) resolve by kind; the CLI's `audit_pass` learns the callback-delivery boundary (a delivery preempts the decoded instruction at step entry — never a wrong-state window); `prime-wasm` rebuilds its served census only when queried after a run. The debts sweep removes the two test-target warnings and corrects the two stale doc lines.

**Tech Stack:** Rust 1.100, edition 2021, `--offline`, zero new dependencies; `wasm32-unknown-unknown`; Node ≥ 22 for the web checks.

**Spec & brief material:** `docs/superpowers/specs/2026-12-06-wasm-g2-parity-design.md` (§9 P6's sweep begins here for three services; §8.8 determinism, additive ABI), the adopted agenda's working list (`docs/superpowers/research-agenda.md`, follow-ups 2/3/6/8), the audit's per-service table (`docs/evidence/2026-12-06-research-agenda-part2.md` §3.1 rows 8/11/12, §3.2), and the P2 audit caveat (`docs/evidence/2026-12-06-p2-time-delivery.md`, "One instruction-set-audit caveat"). The `FILE*` stream family + the CoW VFS overlay are deliberately OUT of this batch (Brief 2's evidence first); so are the Tier-1 `Derived` upgrades (Brief 2's).

## Global Constraints

- Rust 1.100, edition 2021, **offline** builds; **no new dependencies**, in any crate.
- No wall clock and no host I/O inside `prime-core`: the device answers are pure constants in guest RAM; two identical boots must stay byte-identical (spec §8.8).
- Gates **strict**; `--lenient` stays diagnostic. `refs/` read-only, cite `file:line`.
- Service states: `Derived { evidence } | Ported { reference } | Invented { reference } | Unimplemented { reason } | Unreached`; a bare `return 0` reference is `Ported`. Where the references **disagree** (`CloseHandle`: PrimeShim 0/-1 vs PrimeU2 1/0), implement PrimeU2's shape (the richer device reference), cite **both** lines in the state entry, and note the disagreement for Brief 2's caller-disassembly resolution.
- The wasm ABI grows only additively: `prime_hle_rows/number/state/count` keep their exact semantics (the rebuild becomes lazy; the served data must be identical after every run). `verify.mjs`'s existing checks stay green unchanged.
- The census invariant: every implemented arm has a `state()` entry and vice versa.
- Existing invariants after every task: `cargo test --offline --release --no-fail-fast --workspace`, `node web/verify.mjs` (both containers), `node web/page-check.mjs` (all variants). Pins this batch moves by design are re-baselined **deliberately, in Task 5's commit**; workers record the exact failing assertions and do not patch them.
- Firmware fixture path in tests: `CARGO_MANIFEST_DIR/../../firmware/armfir-2025-15270.elf` (skip when absent, print `skipping`); verify both fixtures against `firmware/SHA256SUMS` before any measurement (the PR-#1 errata lesson).

**Erratum to carry (recorded in Task 5's evidence):** the audit's §3.2 says `FIND_HANDLE_CAP = 64`; the tree's `svc.rs:320` says **32** — and a boot's 32 live handles already fill it, so the second workspace scan fails its *first* `_wfindfirst`. The leak is more urgent than the audit text states.

## Review Focus

1. **The find-slot lifecycle:** `_findclose(ctx)` frees exactly the slot that ctx names (the audit: ctx values are the handles `_wfindfirst` handed out), makes the slot reusable (close → open again succeeds), and answers the reference's error on an unknown or double ctx — never panics, never frees a wrong index.
2. **The device-handle namespace:** device handles must never collide with `next_open_handle` file handles or find handles; `DeviceIoControl`/`CloseHandle` resolve them by kind unambiguously; a garbage handle answers the reference's error.
3. **The audit fix must not weaken detection:** the delivery boundary is the *only* exemption — a genuinely wrong-state switch still opens the window; the decoder's existing mode-switch regression cases keep their meaning.
4. **The lazy census keeps the ABI:** `prime_hle_rows()` after a run serves exactly what the eager rebuild served; `verify.mjs`'s census checks pass unchanged.
5. **Determinism:** all device answers are constants (`[out]=3` brightness, `4×3.0f` battery, the zero-filled 1250-byte FRP read); no host state leaks into guest-visible answers.

---

### Task 1: `_findclose` (0x100da) — free the find slot

**Files:**
- Modify: `crates/prime-core/src/svc.rs` (the arm + a `state()` entry; `FindHandle` grows whatever identity the reference's ctx needs)
- Test: `crates/prime-core/tests/svc_services.rs` (append; also drop the unused `StopReason` import — the T4 debt, do it here since you touch the file)

**Interfaces:**
- Consumes: the existing `_wfindfirst`/`_wfindnext` handle model (`svc.rs` `FIND_FIRST`/`FIND_NEXT` arms, `FindHandle`, `FIND_HANDLE_CAP = 32`); the audit's row 8: called ×32 at 100M with VFS, `ctx = 0x345fef0c` pattern, frees the slot, zeroes the 0x28-byte guest ctx.
- Produces: `s::_FIND_CLOSE` arm (number `0x100da`): resolve the ctx → the `FindHandle`, remove it from `st.find_handles`, zero the guest's 0x28-byte context buffer at `ctx`, return the reference's shape — PrimeShim `filesystem.c:1047-1064` (0, or −1 if the ctx is null/unknown) and PrimeU2 `svc_filesystem.cpp:803-808` (0); read both, pick with citation, say which in the state entry.

- [ ] **Step 1: Write the failing tests** (the workspace-attached boot where the real cadence matters; skip-print when absent):
  1. `findclose_frees_the_slot_and_makes_it_reusable`: attach the workspace VFS (the existing test seam), run a `_wfindfirst` scan until the cap is near-exhausted, `_findclose` one ctx, then `_wfindfirst` succeeds again where it would have hit the cap.
  2. `findclose_on_unknown_or_null_ctx_answers_the_reference_error`: the reference's error path, no panic, no slot lost.
  3. `findclose_is_deterministic`: the same drive twice gives byte-identical handle sequences.
- [ ] **Step 2: Run to verify they fail**

Run: `cargo test --offline --release -p prime-core --test svc_services`
Expected: FAIL — the number answers the unknown-service 0 today.

- [ ] **Step 3: Implement** per the Interfaces block; add the `state()` entry (`Ported`, both references cited); the `WFindClose` name-table row if the numbers table needs it.
- [ ] **Step 4: Run to verify they pass**

Run: `cargo test --offline --release -p prime-core --test svc_services && cargo test --offline --release`
Expected: svc_services green; the full suite green except recorded pins (none should move yet — `_findclose` is `Unreached` in the bare 10M boot).

- [ ] **Step 5: Commit**

```bash
git add crates/prime-core/src/svc.rs crates/prime-core/tests/svc_services.rs
git commit -m "feat(core): _findclose frees the find slot — the handle leak closes"
```

---

### Task 2: The `\\?\` device table — `CreateFile` routing + `DeviceIoControl` + `CloseHandle`

**Files:**
- Modify: `crates/prime-core/src/svc.rs` (the device table + three arms' routing + `state()` entries for `DeviceIoControl` 0x102ac and `CloseHandle` 0x102ad; `CreateFile`'s entry updated for the device path)
- Test: `crates/prime-core/tests/svc_services.rs` (append)

**Interfaces:**
- Consumes: the audit's rows 11-12 + §3.2 side-discovery 3: all three `CreateFile` calls at 100M were `\\?\ARCH`, `\\?\BACK`, `\\?\FACTORY` — currently resolved against the workspace → 0 → the four `DeviceIoControl` calls pass `handle=0`. PrimeShim `system_shim.c:1022-1043` (ARCH `[out]=0`; BAT `4×3.0f`; BACK/FACTORY compat returns 1; `device_close` 0/−1), PrimeU2 `svc_devices.cpp:630-1197` (BACK `0x109` → `[out]=3` max brightness, ret 1; FACTORY `0x100` mount ret 1, `0x102` zero-fill 1250B FRP ret 1, `0x101` unmount ret 1; `CloseHandle` 1 valid / 0 invalid).
- Produces: a deterministic device kind enum (`Arch`, `Back`, `Bat`, `Factory`, `Usb`) + a device-handle range that cannot collide with file or find handles (reserve a high bit or a disjoint base — pick one, cite the reservation in the doc comment); `CREATE_FILE` checks the five device names **before** the workspace lookup and answers a device handle (the workspace path for a non-device name is unchanged); `DEVICE_IO_CONTROL` resolves the handle's kind and answers the table above (unknown request → the reference's error, `st.last_error` set honestly); `CLOSE_HANDLE` resolves device vs file handles (device → PrimeU2's 1/0 with the disagreement noted; file handles → the existing open-file bookkeeping), never panics on garbage.

- [ ] **Step 1: Write the failing tests:**
  1. `createfile_on_devices_hands_out_device_handles`: `\\?\ARCH`, `\\?\BACK`, `\\?\FACTORY`, `\\?\BAT`, `\\?\USB` each answer a distinct non-zero handle; a workspace file name still answers the file path (unchanged); the device handles never equal a file handle.
  2. `deviceiocontrol_answers_the_measured_shapes`: BACK `0x109` writes 3 into the 4-byte out buffer, ret 1; FACTORY `0x100` ret 1, `0x102` writes 1250 zero bytes ret 1, `0x101` ret 1; ARCH writes 0; BAT writes `4×3.0f`; an unknown request answers the reference's error.
  3. `closehandle_answers_primeu2s_shape`: valid device handle → 1, garbage → 0, no panic; a file handle closes through the file bookkeeping.
  4. `the_device_table_is_deterministic`: two identical drives give byte-identical guest answers.
- [ ] **Step 2: Run to verify they fail** — `DeviceIoControl`/`CloseHandle` answer 0 today (unimplemented).
- [ ] **Step 3: Implement** per the Interfaces block; the two arms move `Unimplemented → Ported` with both references cited (`CloseHandle`'s entry notes the PrimeShim disagreement for Brief 2).
- [ ] **Step 4: Run to verify they pass** — svc_services green; full suite: the bare-boot pins will now move (`DeviceIoControl` ×4, `CloseHandle` ×1 leave the unimplemented set; the real device answers may shift the boot's later path — record any further pin movement verbatim, do not patch).
- [ ] **Step 5: Commit**

```bash
git add crates/prime-core/src/svc.rs crates/prime-core/tests/svc_services.rs
git commit -m "feat(core): the device table for ARCH/BACK/BAT/FACTORY/USB — CreateFile, DeviceIoControl, CloseHandle"
```

---

### Task 3: The instruction-set audit learns the callback boundary

**Files:**
- Modify: `crates/prime-cli/src/main.rs` (`audit_pass`, ~line 862)
- Test: where the worker can drive it deterministically (see Interfaces) — likely a new `crates/prime-cli/tests/` target or an extracted, unit-testable classifier; the worker picks the seam and says so

**Interfaces:**
- Consumes: the P2 caveat verbatim (`2026-12-06-p2-time-delivery.md`): a delivery preempts the decoded instruction *inside* `Soc::step`, at its entry — the ISR runs ~100 ARM instructions under a stacked `CallbackFrame` with `lr = TIMER_CALLBACK_RETURN (0xFFFF_0000)`, and the sentinel at a later step's entry restores the preempted context. The audit decoded Thumb `blx` at the boundary pc, then read the ISR's ARM instructions as a "wrong state" window (`arm-executing-thumb=101` at P2, currently latent — the P3 re-arm moved the delivery steps; the instrument is still blind, and P4/P5's scheduler will multiply preemption points).
- Produces: a preemption-aware `audit_pass`: while a callback frame is open (the machine is inside a delivery), the audit neither opens a wrong-state window nor counts the ISR's instructions as wrong-state — the delivery boundary is a legitimate mode-state save/restore; after the sentinel return the classification resumes on the preempted instruction. Genuine wrong-state switches (a branch whose encoding demands a mode the core did not enter, an unaligned ARM pc) still open the window exactly as today. The fix's own test drives a delivery onto a mode-switching instruction deterministically (the callback-delivery step boundaries are pinned in `tests/callback.rs` — reuse that machinery) and asserts: no wrong-state window opens, and a synthetic genuine wrong-state case still does.

- [ ] **Step 1: Write the failing test** (deterministic; the exact seam is the worker's call — extract the classification core if that is what testability needs, keeping the CLI's output contract identical).
- [ ] **Step 2: Run to verify it fails** — today's audit opens the window on the delivery-preempted `blx`.
- [ ] **Step 3: Implement**; the `--hle-report` audit section's wording stays honest ("wrong state: 0 … CLEAN" must mean what it says).
- [ ] **Step 4: Run to verify they pass** + the full gates: `cargo test --offline --release --no-fail-fast --workspace`, `node web/verify.mjs` (both containers), `node web/page-check.mjs` (all variants).
- [ ] **Step 5: Commit**

```bash
git add crates/prime-cli crates/prime-core 2>/dev/null; git commit -m "fix(cli): the instruction-set audit understands the callback-delivery boundary"
```

---

### Task 4: The lazy census rebuild + the debts sweep

**Files:**
- Modify: `crates/prime-wasm/src/lib.rs` (the served census becomes lazy)
- Modify: `crates/prime-core/src/bus.rs` (the `device_writes` doc line — the P2 final-review minor), `crates/prime-core/src/timer.rs` (the aligned-only TCON doc line — the P2 minor)
- Test: `crates/prime-core/tests/decoder.rs` (drop the dead `FLAG_F` — if the arena's SWP tests use it, wire it instead of deleting; check first)

**Interfaces:**
- Consumes: `prime-wasm/src/lib.rs:322-327` — today every `prime_run` ends with `st.hle = prime_core::svc::census()`. The agenda's item 8: make it lazy.
- Produces: a dirty-flag rebuild — `prime_run` marks the served census stale; `prime_hle_rows()` (and the other `prime_hle_*` readers) rebuild once when queried after a run, then serve the cached rows; the served data is byte-identical to the eager rebuild after every run (the ABI is unchanged, only the timing moves). `prime_hle_rows` before any run still serves the pre-boot census as today. The debts: the unused `StopReason` import is Task 1's (it touches that file); `FLAG_F` and the two doc lines land here with their meaning corrected, not just silenced.

- [ ] **Step 1: Write the failing checks** — a wasm-side test is not available (prime-wasm has no test target; `verify.mjs` is the contract): add to `web/verify.mjs` a check that the census rows served after a run are identical whether queried once, twice, or interleaved with a second run (the lazy path must not serve stale or double-rebuilt rows).
- [ ] **Step 2: Run to verify it fails** (the eager path passes it trivially — make the check also exercise the interleaved second-run shape so the lazy path can genuinely fail).
- [ ] **Step 3: Implement**; sweep the debts; re-run the gates.
- [ ] **Step 4: Run to verify they pass** — `tools/build-web.sh && node web/verify.mjs && node web/verify.mjs --fw=img && node web/page-check.mjs`; update the check count in `web/README.md` if it grew.
- [ ] **Step 5: Commit**

```bash
git add crates/prime-wasm/src/lib.rs crates/prime-core/src/bus.rs crates/prime-core/src/timer.rs crates/prime-core/tests/decoder.rs web/verify.mjs web/README.md
git commit -m "perf(wasm): the served census rebuilds lazily; the recorded debts swept"
```

---

### Task 5: Measure and re-baseline

**Files:**
- Create: `docs/evidence/2026-12-06-followups-batch.md`
- Modify: `docs/evidence/README.md`, `docs/superpowers/specs/2026-12-06-wasm-g2-parity-design.md` (§2 rows + the appendix), `README.md`, `web/README.md`, the pin files that moved (`service_census.rs` at minimum; others as recorded by Tasks 1-4)

- [ ] **Step 1: Run the measurements** (fixture hashes verified first, gate line re-printed from the exact tree):
  1. Bare 10M strict `--hle-report` (the P3-close command): the gate line moves — `DeviceIoControl` and `CloseHandle` leave `Unimplemented` (9 → 7); check whether the now-real device answers (`[out]=3` brightness, the FRP read) changed the boot's later path; record the new end state (still the bounded fill loop? further?).
  2. The workspace-attached run (the `--feed`/workspace seam the tests use): `_findclose`'s first call lands early with the VFS (the audit: ×32 by 100M, first at step 128,456) — verify the cap no longer exhausts across **two** full scans (the leak's proof).
  3. The audit pass at a P2-shaped budget: wrong-state stays 0 (the latent false-positive now structurally impossible).
- [ ] **Step 2: Write the evidence file** — the two gate lines, the device-answer effect on the boot, the `_findclose` two-scan proof, the audit fix's demonstration, the `FIND_HANDLE_CAP=32` erratum, and the pins this batch moved (old → new, with the cause).
- [ ] **Step 3: Update the tables** (spec §2 + appendix, root README, `web/README.md`); rebuild the wasm, re-pin the freeze pin if the artifact changed.
- [ ] **Step 4: Full gate** — all green after the deliberate re-pins.
- [ ] **Step 5: Commit**

```bash
git add docs README.md web crates
git commit -m "docs: re-baseline after the follow-ups batch — the device table answers, the leak closes"
```

---

## Batching

| Batch | Tasks | Worker | Tree | Why |
| --- | --- | --- | --- | --- |
| A | T1 + T2 | impl-glm | main | both touch `svc.rs` + `svc_services.rs` — one worker, sequential |
| B | T3 | impl-ds | worktree `feature/followups-audit` (off the same base) | `prime-cli` only — disjoint files from A, runs in parallel |
| C | T4 | impl-glm | main (after A merges) | small; touches `prime-wasm`/docs/tests, no svc arms |
| D | T5 | impl-glm | main (after B merges + C) | measurement + re-baseline, alone |

Reviews: a fresh `reviewer-ml` seat per batch (A and B can share one reviewer sequentially — they are disjoint diffs), plus the final whole-branch review reusing the last seat. B merges into the main-tree branch after its review is clean (the P2 worktree pattern).
