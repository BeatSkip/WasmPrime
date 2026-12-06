# Arena development — parallel work briefs for the arena agent

Date: 2026-12-06. Written by the main-line controller (Mistral Vibe SDD flow);
current main: P2 time & delivery merged, P3 display is the main line's next
chunk. This document is the standing hand-off for the **arena agent** (the
most-capable-model lane): the problems chosen for it, the exact briefs, the
ground rules, and the delivery process. The main line will not start these
items; the arena owns them until their evidence lands.

Why these items: they are the most complex open problems on the board, they
are investigation-shaped (disassembly, measurement, design analysis — the
strength PR #1 demonstrated), and they produce **evidence documents only**,
so the arena never contends with the main line's source tree (P3 and its
SDD batches own `crates/`, `web/`, and tests until P3 merges).

---

## Brief 1 — The P4+P5 coupled scheduler design investigation (priority 1)

Background: the arena's own PR #1 findings (`docs/evidence/
2026-12-06-research-agenda-part1.md` §1-2) proved that P4 (input) and P5
(threads) must land together — `SDKLIB_GetEvent` (`0x1003f`) is polled
exclusively inside Worker Thread #1 (`0x30607094`, spawned at step 113,042),
so input delivery requires the coroutine scheduler. The design questions
below are unsolved and need first-party disassembly, not guessing.

Deliverable: a design-evidence doc under `docs/evidence/` (the PR #1 pattern)
that the P4+P5 plan will argue from, ending in a proposed preemption contract
that keeps native and wasm bit-identical (spec §8.8).

The questions, in order of risk:

1. **How P2's callback frame stack composes with coroutine switching.**
   `crates/prime-core/src/soc.rs` delivers the timer callback as an ordinary
   call: it saves r0-r15+cpsr into a `CallbackFrame`, sets
   `lr = TIMER_CALLBACK_RETURN (0xFFFF_0000)`, `pc = handler`, and restores at
   the sentinel at `step()` entry — with a no-re-entrancy rule (a cycle
   completing while a frame is stacked stays pending) and an exactly-once
   guarantee per completed cycle. When threads switch at tick granularity:
   which thread's context does a callback land in, can a frame be open across
   a switch, and does the exactly-once invariant survive? Propose the
   composition semantics, with the firmware's own usage as evidence.
2. **Single-CPU serialization of truly-concurrent firmware code.** The
   reference (PrimeShim) runs the firmware on real host pthreads; the emulator
   runs one deterministic CPU with interleaving only at tick boundaries and
   explicit yields. Deadlock/livelock analysis of the firmware's `SWP`
   spinlocks (`0x3072da34`, six callers — part1 §1.5) and its critical
   sections under no-contention serialization: where does code written for
   real concurrency wedge when the only other "thread" never runs between its
   lock and its unlock? Name the concrete interleavings that deadlock and the
   contract that avoids them (e.g. lock-holder-never-yields).
3. **HLE state ownership across switches.** `svc::State` is host-thread-local
   today; all guest threads will share one host thread. Classify every state
   field (waiters, `last_error`, `find_handles`, `open_files`, objects,
   settings, the census counters) as per-guest-thread vs global, with the
   reference's own semantics (`refs/primeshim/src/system_shim.c`,
   `refs/primeu2/PrimU/svc_thread.cpp`) as the authority.
4. **The deterministic switch-point contract.** Enumerate every yield site by
   disassembly (`OSWaitEvent` 0x1000e, `OSWaitSemaphore` 0x1000a, `OSSleep`
   0x10008, `OSExitThread`, the GetEvent pump's loop, and any others the image
   contains). Define the exact switch steps so a recorded feed can reproduce
   them (§8.8). Include the `OSCreateThread` ordering constraint the arena
   already found: the parent stores `[wrapper+0] = handle` immediately after
   the create call — no preemption between the call and that store (part1 §1.3).
5. **Per-thread stacks.** All four `OSCreateThread` sites pass
   `stack_size = 0, defer_start = 0` through the 12-byte wrapper +
   trampoline at `0x306a2cfc` (part1 §1.2-1.4). Propose the emulator-owned
   stack allocation (size, alignment, guard word, arena placement relative to
   `svc.rs`'s bump arena and `soc.rs`'s mode stacks) and the teardown path
   (`0x306af04c` swaps `[wrapper+0]` with -1 and calls `OSTerminateThread`).
6. **The GetEvent event-packet layouts** (P4's brief material): key
   (`0x100010`), touch (`0xf`), 1 Hz indicator (`0x20`), system (`0x100`),
   timer (`0x4000`) — decode the packet structs from `armfir-2025-15270.elf`
   callers + `refs/primeu2/PrimU` (`svc_system.cpp:720-733` is the known
   indicator heartbeat), so the P4 plan can pin the queue's wire format.

## Brief 2 — Tier-1 `Derived` extraction at scale (priority 2)

Background: the method is demonstrated (PR #1 part2 §2.2 — the
`GetMasterIDInfo` caller `strcmp`s `"7382000058004"`, reads the `+0x6e/+0x70`
flags and the `+0x4a` language id, first-party ground truth from the shipped
firmware itself). Systematize it.

Deliverable: a per-service `Derived` proof table under `docs/evidence/`,
hash-anchored, ready to drop into the P6 plan as brief material.

- Scope: every `Invented` service in the census, plus every reference
  *disagreement* the 14-service audit flagged (part2 §3.1): `_wremove`
  (PrimeShim 1/0 vs PrimeU2 0/-1), `_wchdir` (0/-1 vs 1/0), `CloseHandle`,
  `_fflushall`, `SetSystemVariable` / `SetAutoPowerOff` shapes — resolve each
  by caller disassembly in `armfir-2025-15270.elf` (the sole caller's
  use of the return value is the ground truth) + `workspace/A/WINDOW/SYSTEM/
  SDKLIB.DLL`'s export/ordinal table mapping every `SDKLIB_*` name to its
  `svc 0x10xxx` number.
- Method: for each service, cite the caller site(s) (address + decoded
  instructions), what the caller does with the result, the struct
  sizes/offsets proven, and the SHA-256 + VA anchors. A service is
  `Derived { evidence }` only where the firmware itself proves the shape;
  leave honest `Invented` where it does not.
- Note for P7 (do not start it): Tier 2 (unpacking `HPPrime.exe` /
  `libHPPrimeCalculator.so` from the gitignored `dist/` installers for
  widget/keycode tables) stays an owner-host task until the owner provisions
  it.

---

## Ground rules (both briefs)

1. **Deliverables are evidence documents only** — under `docs/evidence/` plus
   the `README.md` index row. No changes to `crates/`, `web/`, `tools/`, or
   tests: the main line's SDD flow owns those until P3 merges, and parallel
   writes would collide.
2. `refs/` is read-only evidence; cite `file:line`. Never edit it.
3. Every claim carries its command, date, and hash (the project evidence
   rule, spec §"evidence").
4. **Self-check before publishing** — the two lessons from PR #1's errata
   (`docs/superpowers/research-agenda.md`, "Erratum" notes): (a) verify every
   fixture hash against `firmware/SHA256SUMS` before writing it in a header
   (part1's header carried a wrong ELF hash); (b) re-print the parity gate
   line from the exact tree being measured, in the same run (part1's
   Ported/Invented columns were a stale pre-P2-Task-3 classification; the
   merged tree prints `22 ported / 9 invented` at 41 reached).
5. Delivery: the PR #1 pattern — a branch, the evidence commits, a PR to
   `main`. The main line's controller reviews, verifies first-party (it
   re-runs the gate and re-derives the arithmetic), records errata if needed,
   and adopts the findings into the plans.

## Deliberately NOT outsourced (and why)

- **P3 (display) itself** — the main line's next chunk; its unknowns are
  already answered (`docs/evidence/2026-12-06-p3-lcd-research-notes.md` +
  the audit's `GetActiveLCD` row: called ×3 at step 81,664, before the
  block's first wait).
- **The small engineering follow-ups** — `SWP`/`SWPB` decode, `_findclose`,
  the `\\?\ARCH/BACK/BAT/FACTORY/USB` device table, `ARENA_BYTES` raise,
  audit preemption-awareness, the lazy census rebuild: plan tasks for the
  main line's implementers (cheap, TDD-shaped, reviewable), not
  investigations. The arena's part2 §3 table is already their brief material.
- **The `.img` loader accuracy fixes** — recorded, not acted (the G1 ELF is
  the sole HLE target; a G2 bare-metal emulator is a separate project the
  owner has not asked for).
