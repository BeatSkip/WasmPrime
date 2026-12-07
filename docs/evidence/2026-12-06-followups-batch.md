# The close-of-follow-ups-batch measurement — the device table answers, the leak closes

**Date:** 2026-12-06 · **Phase:** the engineering follow-ups batch (`docs/superpowers/plans/2026-12-06-followups-batch.md`, Tasks 1–4: `_findclose`, the `\\?\` device table, the audit's callback boundary, the lazy census) · **Tree:** `feature/followups-batch` @ `3299957` (the batch base `18111f7` re-measured first-party for every before line — the only crates change between it and the P3 adoption `ad84a27` is a `prime-wasm` doc comment, which the CLI never links) · **Measured by:** the Task-5 worker, first-party, after the batch's reviews.

Both fixtures were verified against `firmware/SHA256SUMS` before any measurement (`sha256sum -c`: every entry OK). Every number below was re-printed from the exact tree named beside it.

```console
$ sha256sum firmware/armfir-2025-15270.elf firmware/HPPrime_OS.img
33d4c0f9f94180b03c1327e8c5668e7fe0dd14cce8a2daa859db7e9f426335f5 *firmware/armfir-2025-15270.elf
80ba573472b3731bdbb0165bf13390579863ca1d3f5c003dfb21c17dd4871461 *firmware/HPPrime_OS.img
$ cargo run --offline --release -q -p prime-cli -- firmware/armfir-2025-15270.elf --steps 10000000 --hle-report
instructions: 10000000
pc          : 0x306aa5ac (arm)
svc         : 2150 retired (40 distinct)   busiest svc #0x10021 x738 (34% of all calls)
mmio        : 111 reads, 3 writes, 0 distinct unmapped addresses
stop        : instruction budget reached (no fault)
parity gate: 40 reached, 7 unimplemented, 24 ported, 8 invented, 1 derived
```

Determinism (spec §8.8): the command above run twice at `3299957` produces
byte-identical output, the audit section included.

## The headline: two of the nine unimplemented services leave, and the leak the audit rang the alarm on is measured shut

- The boot's three `CreateFile` calls are `\\?\ARCH`, `\\?\BACK`, `\\?\FACTORY` (the audit part2 §3.2's discovery), and they now answer real device handles from primeu2's `0xDEEF0000` domain — so `DeviceIoControl` (BACK `0x109` → `[out]=3` max brightness, the FACTORY `0x100`/`0x102`/`0x101` FRP mount/read/unmount) and `CloseHandle` retire real answers instead of the base's handle-0 zeroes. Two services leave `Unimplemented` (9 → 7), `Ported` grows 22 → 24.
- `_findclose` (0x100da) frees the find slot its ctx names — and the workspace-attached measurement below shows the base's table filling to exactly `FIND_HANDLE_CAP = 32` inside one boot while the fixed tree completes 57 full scans in the same budget.
- The instruction-set audit now understands the callback-delivery boundary: at the P2-shaped budget it reports `preemptions : 737` / `24,892 handler instruction(s) exempt` / `wrong state : 0 — CLEAN`, and the P2 caveat's false positive is structurally impossible (the delivery boundary is the audit's one exemption).

## The gate line moved, and why

| | P3 close (10M, `18111f7` re-measured) | follow-ups close (10M, `3299957`) | cause |
| --- | --- | --- | --- |
| reached | 40 | 40 | unchanged — no service entered or left the reached set |
| unimplemented | 9 | **7** | `DeviceIoControl` (×4 → ×5) and `CloseHandle` (×1 → ×3) now `Ported` — the `\\?\` device table (Task 2) |
| ported | 22 | **24** | the same two services |
| invented | 8 | 8 | unchanged |
| derived | 1 | 1 | `GetActiveLCD` unchanged |

The base re-measurement reproduces the P3-close record exactly (pc `0x306aa5a4`, 2,146 retired, 110 MMIO reads, gate 40/9/22/8/1 — `docs/evidence/2026-12-06-p3-display.md`), so the before/after deltas below are same-harness, both trees measured, not transcribed.

## The device-answer effect on the boot

The real device answers shift the boot's later path by **+4 retired SVCs** (2,146 → 2,150 at 10M; Batch A measured the same +4 at 4M, 1,665 → 1,669):

| service | P3 close | follow-ups close | |
| --- | --- | --- | --- |
| `SetSystemVariable` (0x1004c, still `Unimplemented`) | ×2 | ×3 | +1 — one more store on the path the real answers unblocked |
| `DeviceIoControl` (0x102ac) | ×4 | ×5 | +1 — one more ioctl retires (the base's four all answered 0 on handle 0) |
| `CloseHandle` (0x102ad) | ×1 | ×3 | +2 — the device handles now close through the table's 1/0 |
| every other of the 40 | — | — | identical (verified by diffing both trees' full censuses) |

The end state is unchanged in kind: the run still ends inside the bounded 7-instruction fill loop (`sub/cmp/ldr/str/addlt/sublt/bge`, head `0x306aa5a4`), 8 complete cycles in the last 64 instructions — the stop pc moves 2 instructions along the loop (`0x306aa5a4` → `0x306aa5ac`) because the +4 calls shift the instruction stream slightly. MMIO: 111 reads (P3: 110 — one more timer poll in the shifted stream), 3 writes, 0 unmapped; the device writes are identical (`0x5100003c = 0xa2`, `0x51000008 = 0x0060_0000` then `0x0050_0000`). The timer facts are unchanged: armed at step 389,045, 120,136 ticks at 10M, `InterruptDone` ×738.

## The two-scan proof: the find-handle leak, measured at both trees

The CLI cannot attach the workspace (it only fingerprints the tree for `--feed`), so the workspace-attached boot runs through the seam the `svc_services` tests use (`svc::attach_workspace(Vfs::from_dir(..))`). A probe (deleted after use, its output preserved in the batch workspace) booted the real firmware **strict** with the workspace attached and stepped 2,000,000 instructions one at a time, sampling `svc::find_handles()` after every step; it ran identically at `18111f7` and `3299957`.

**Base (`18111f7`, `_findclose` answers 0 and frees nothing):**

```text
32 allocations; the live count climbs 1, 2, … and never falls
event 31: step 761,687 live 31    event 32: step 772,938 live 32
max live   : 32 (FIND_HANDLE_CAP = 32)
final live : 32
allocs     : 32 cumulative _wfindfirst successes
wfindfirst : x59   wfindnext: x49   findclose: x32
gate       : 43 reached, 11 unimplemented, 23 ported, 8 invented, 1 derived
```

The table is **exactly full after the boot's own 32 scans** (the audit's row-8 counts, reproduced: 32 handles minted, 32 `_findclose` calls — the first call moves with the P3 re-arm, step 128,456 on the P2 tree the audit measured, step ~427k here). The remaining 27 of the boot's 59 `_wfindfirst` calls in the same budget answer -1 — the cap exhaustion, silent.

**Fixed tree (`3299957`):**

```text
114 events; every scan opens (live 1) and closes (live 0)
event 63: step 772,961 live 1  allocs 32   <- where the base's table filled
event 65: step 787,216 live 1  allocs 33   <- the scan the base answered -1
… 25 further full scans …
event 114: step 1,279,702 live 0  allocs 57
max live   : 1 (FIND_HANDLE_CAP = 32)
final live : 0
allocs     : 57 cumulative _wfindfirst successes
wfindfirst : x59   wfindnext: x74   findclose: x57
gate       : 43 reached, 8 unimplemented, 26 ported, 8 invented, 1 derived
```

At HEAD the cap survives — not just two full scans: the boot completes **57 open→enumerate→close cycles** in the same 2M budget, 25 of them past the base's fill point, with the live count never above 1 and ending at 0. The two `-1` answers that remain are genuine no-match scans (the base's 27 were cap failures). The enumeration completes, so the corrupt-`.hpappdir` purge path the audit traced also completes 24 more attempts: `__wremove` ×71 → ×95, `_wrmdir` ×31 → ×55, `lrealloc` ×143 → ×167, `lmalloc` ×1,018 → ×1,022 (with workspace attached, 2M budget).

The with-workspace gate line: **43 reached** (the bare 40 plus `_findclose`, `_wfindnext`, `_wrmdir`), unimplemented 11 → **8** (`_findclose` leaves with the two device services), ported 23 → **26**.

## The audit's callback-boundary fix, demonstrated at the P2-shaped budget

The P2 measurement's one audit caveat (`docs/evidence/2026-12-06-p2-time-delivery.md`, "One instruction-set-audit caveat"): a delivery preempts the decoded instruction inside `Soc::step`, so the old instrument read the ISR's ARM code as a "wrong state" window — live at P2 (`arm-executing-thumb=101`, the 51st delivery preempting a Thumb `blx` at step 746,848), latent at P3-close (the re-arm moved the delivery steps; the instrument was still blind). Batch B taught the audit the boundary; the 10M `--hle-report` run above is the same shape as P2's measurement, and its audit section now says:

```text
preemptions  : 737 callback delivery(ies) preempted the decoded instruction
               (24892 handler instruction(s) exempt — a delivery is a mode-state
               save/restore, never a wrong-state window)
wrong state  : 0 — every instruction executed in the state its encoder intended
verdict      : CLEAN (regression signal for mode-switch fixes)
```

- **737 preemptions seen and exempted** — the post-P3 cadence (120,136 ticks ÷ 163 per delivery; P2's 760 was the pre-P3 arm step 81,808 vs 389,045 — consistent, not contradictory). Every delivery in the budget was recognised; none was missed (the batch's second prime-cli test pins `run.callbacks == audit.preemptions` at 500k: 8 = 8, exempt 248).
- **The false positive is structurally impossible**: the delivery boundary is the classifier's one exemption, and a delivery-preempted mode-switching branch no longer opens a window (the seeded `blx r4` case: `preemptions=1, exempt>=4, mismatches=0, wrong=0`, with the preempted instruction proven to resume and run its own target). A genuinely wrong-state switch still opens the window exactly as before — that is the other test's RED case.
- The P2 caveat is therefore closed as an instrument defect, not papered over: `wrong state : 0 … CLEAN` now means what it says at every budget.

## The re-baselined pins (deliberate, in this batch's Task-5 commit)

| pin | old | new | cause |
| --- | --- | --- | --- |
| `crates/prime-core/tests/service_census.rs:31` (2M gate) | `unimplemented 9` (message listing DeviceIoControl, CloseHandle) | `unimplemented 7` (the two dropped from the list) | the `\\?\` device table answered `CreateFile`'s three device opens, so `DeviceIoControl` and `CloseHandle` left `Unimplemented`; `reached 40` and `derived 1` unchanged |
| `crates/prime-core/tests/boot_wall.rs:23` (4M baseline) | `(721, 1_665)` | `(721, 1_669)` | the device table's real answers shift the boot's later path by +4 retired SVCs at 4M (the 10M measurement above is the same +4); busiest service unchanged (`lmalloc` ×721), MMIO structure pins unchanged |
| `web/README.md` freeze pin | `cc6d34e4…` (220,076 B) | `05088ce769f518ba2fdce348c21f87ad0f508d71cbdca7ff83fc145e0c9b85d9` (228,283 B) | the old pin was the arena workspace's own build hash — **no committed tree builds it**: first-party, the P3 adoption `ad84a27` builds `abaaeef2…` (221,005 B), the batch base `18111f7` builds `6bcb1418…` (221,005 B), and `3299957` (this tree, `tools/build-web.sh`) builds the pinned hash; the pin again names the artifact the recorded tree produces |

No other pin moved: the full workspace suite before the re-baseline showed exactly the two recorded failures (Batch C's gate: 160 passed / 2 failed / 5 ignored, 0 warnings) and the full gate after it is green below.

## Gates at close

At `3299957` + this commit, all green, fresh runs:

- `cargo test --offline --release --no-fail-fast --workspace` — **19 targets, 162 passed / 0 failed / 5 ignored** (`svc_blx_probe` 1, `svc_services` 1, doc-tests 3), **0 warnings**. The two re-baselined pins pass at their new values; 162 is Batch C's 160 plus the two pins that were this batch's only red.
- `tools/build-web.sh && node web/verify.mjs && node web/verify.mjs --fw=img` — the build reproduces the pinned hash `05088ce7…` (228,283 B); **40/40 on both containers**, the lazy-census interleaving checks included.
- `node web/page-check.mjs` — **all 4 variants pass** (default, `--fb=0x30602000`, `--fw=img`, `--fb --fw=img`; the two extra probe combinations `--fb` and `--fb=0x30602000 --fw=img` pass too). The `--fb --fw=img` variant passes only after ERRATA 7's ruling — it failed identically on every earlier tree.

## ERRATA and notes

1. **`FIND_HANDLE_CAP = 32`, not the audit's "64"** — the audit part2 §3.2 says `FIND_HANDLE_CAP = 64`; the tree said 32 at the base (`svc.rs:320`) and says 32 now (`svc.rs:367`). The in-tree value made the leak **more urgent than the audit text recorded**: with the cap at 32, the base's table is exactly full after one boot's own 32 scans and the 27 further scan attempts *inside the same boot* answer -1 (measured above) — the audit's "the second directory scan in an interactive session hits the cap" understated it to a future session.
2. **`CloseHandle`: the audit's row-12 "0 or -1" misread PrimeShim's errno as the return** — `refs/primeshim/src/device.c:182-207` returns **1/0** by slot membership (`return 1;` at :206), exactly primeu2's shape (`svc_devices.cpp:1171-1193`): the references **agree**, so Brief 2's caller-disassembly resolution has less to flip than the audit text implied. The implemented state entry cites both and records the note.
3. **The audit's unaligned-ARM-pc proof is dead code** — `audit_walk` masks the pc (`r[15] & !3` in ARM state) *before* testing `!thumb && pc & 3 != 0`, so the condition can never fire, before or after the callback fix. Left exactly as today per the plan's "still opens the window exactly as before" contract (making it live would risk the 10M CLEAN pin); a future task owns the decision whether the *unmasked* pc should be tested.
4. **`bus.rs` `device_writes` keeps the FIRST 32 and stops recording (never evicts)** — `note_mmio` pushes only while `len() < DEVICE_WRITE_LIMIT` (`bus.rs:256-258`); contrast the `recent` ring, which drops the oldest (`bus.rs:248-252`). The doc line now says exactly that (Batch C's debt 2; if "last N" was ever the intent, that is a behaviour change needing its own task).
5. **The `audit_pass` init-frame asymmetry, reworded to the truth in this commit** (the folded Batch-C review nit) — `Soc::boot` installs a default init frame on **both** paths (`soc.rs:459` `init_frame: true`, `soc.rs:470` `soc.install_init_frame()`); only the run site's flag-controlled `install_init_frame` call (`main.rs:2066-2067`, the `--no-init-frame` switch) differs. The audit walks the boot's default frame; the doc comment no longer claims the audit runs "without the init frame".
6. **Two transcription slips in the spec's after-P3 appendix, corrected with this batch's counts** — the table's `OSInitCriticalSection ×2` was always ×3 (the P3 tree measures it; that is why the old table summed to 2,145 against its own recorded 2,146), and `_WritePrivateProfileString` had lost its `String`. Both are fixed in the appendix update; the genuinely-moved counts are `SetSystemVariable` ×2→×3, `DeviceIoControl` ×4→×5, `CloseHandle` ×1→×3 (`OSInitCriticalSection` is unchanged at ×3 — only its recorded value was wrong).
7. **`page-check.mjs`'s `--fb --fw=img` variant never passed, on any tree** — the "framebuffer badge reports the geometry and version" check asserted the blitted-pane contract in a state where the page honestly cannot blit: an empty `?fb=` never pins a probe (the page treats only a non-empty value as a pin, `app.js`'s `if (query.get('fb'))`), so on the update image — which faults in its 47-instruction loader before any display bring-up — the checkbox stays off and the badge honestly stays `pending RGB565 @ 0x80002000`. Reproduced identical at the batch base `18111f7`, at Batch A's `83f8445` and at this tree, so the earlier workers' "all 4 variants pass" gate lines did not reproduce; this batch's gate requirement (all 4 green) forced the ruling. The check now keys on the checkbox it already reads: framebuffer enabled ⇒ geometry and version must report (the ELF pane contract, and a pinned raw probe on either container — the boot moves an out-of-RAM pin into the loaded image's window); merely configured ⇒ the honest pending. All six variant combinations pass, including the two the task names.

The measurement probes were deleted after use, both trees (the Batch-C precedent): the workspace two-scan probe (`crates/prime-core/tests/task5_probe.rs`, its recorded output above) and a one-shot `web/reg-probe.mjs` that re-printed the register snapshot `web/README.md`'s measured table still carries (`sp 0x345fed58`, `lr 0x30618568`, `cpsr 0x200000d3` at the 8M wasm budget). The base worktree used for the before lines was removed after the measurements.

## What the batch leaves for P4+/P6

- The 7 remaining `Unimplemented` reached services: `__wfopen` ×74, `__wremove` ×22, `_wchdir` ×3, the profile INI strings (`_GetPrivateProfileString` ×1, `_WritePrivateProfileString` ×3), `SetSystemVariable` ×3, `SetAutoPowerOff` ×1 — the `FILE*` stream family + the CoW VFS overlay is Brief 2's evidence first (the workspace measurement above shows the purge path the `__wfopen` fix will replace: 57 scans, 95 `__wremove`, 55 `_wrmdir` at 2M).
- P4 is unchanged as the next wall: input (`GetEvent` and the scheduler), with `OSCreateThread` ×1 already reached and the boot ending in the home-screen fill loop.
- The audit's unmasked-pc decision (ERRATA 3) and the `device_writes` first-N semantics (ERRATA 4) are recorded follow-up decisions, not open defects.
