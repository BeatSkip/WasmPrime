# Research agenda — big-ticket unknowns

Date: 2026-12-06. **Status: all eight items ANSWERED** by the arena investigation
(`docs/evidence/2026-12-06-research-agenda-part1.md`, `...-part2.md`, merged via
PR #1) — this document now records each answer, the concrete action it pins, and
the engineering follow-ups it opened. New plans argue from the evidence files,
not from this summary.

**Erratum (controller-verified):** research-agenda-part1.md's header hashes the
ELF as `156c2a0c…`; the committed fixture hashes to `33d4c0f9…` (verified against
`firmware/SHA256SUMS` and Part 2's header). Part 1's measurements were taken on
the same tree (its numbers match Part 2's runs exactly); the header hash is a
transcription error, not a fixture mismatch.

**Second erratum (controller-verified):** Part 1's census columns read
`19 Ported / 12 Invented` (no-VFS) and `20/12` (with-VFS); the merged P2 tree's
gate prints **`22 / 9`** (controller run, 2M strict, matching P2's Task 7
evidence) — the three `INTERRUPT_*` arms went `Invented → Ported` in P2 Task 3.
The stale split does not affect any of Part 1's conclusions: the reached SET,
call counts, callbacks/ticks/waits, step numbers, and the power-off step all
verify exactly against the tree, and Part 2's 14-service audit is
classification-independent.

| # | item | ANSWER (evidence) | concrete action (owner) |
| --- | --- | --- | --- |
| 1 | **Thread stacks & the scheduler ABI** | The firmware NEVER supplies stacks: all 4 `OSCreateThread` sites pass `stack_size=0, defer=0` through a 12-byte wrapper + trampoline (`0x306a2cfc`); the emulator must allocate per-thread stacks (e.g. 32 KiB) from its own arena. Worker #1 (`0x30607094`, spawned at step 113,042) is the input/UI event pump. **Trap found:** the thread spinlock/teardown uses ARMv5 `SWP`/`SWPB`, which our decoder currently faults on (`cpu.rs` routes it to halfword-transfer → `Unimplemented`). (Part 1 §1) | P5's plan: per-thread stacks + the scheduler; **`SWP`/`SWPB` decode is a required pre-P5 fix**; do not preempt the parent before it stores `[wrapper+0]` (tick-boundary switch). |
| 2 | **The post-wait boot graph** | The main thread at `0x30679a00` IS the live idle UI loop; the blocked event (`0x341c20f0`, `[queue+0x124]`) is signalled ONLY by Worker #1 polling `GetEvent` (`0x1003f`). The ISR's 250 ms UI-blink deadline fires but never `OSSetEvent`s. At 100M steps the idle power-off fires at step 40,809,013 (`SysPowerOff` + Timer4 re-init — cleanly explaining the 4 newly-reached services and the 2 suppressed callbacks). (Part 1 §2) | **P3 (display) ships standalone** — `GetActiveLCD` is called ×3 at step 81,664, BEFORE the block's first wait (760,425). **P4 (input) + P5 (threads) land together** (GetEvent lives in Worker #1, which needs the scheduler + `SWP`). |
| 3 | **The img container's 47-instruction death** | Not XOR-obfuscated: an unencrypted 86-record G2 (i.MX6ULL Cortex-A7) update archive. Record 0 is a bare-metal G2 OS — a different hardware stack from the G1 Besta ELF. The 47-step death is three compounding loader bugs: `CPSR.T=1` on ARM vectors (a Thumb-2 `blx` misdecode of `0xe59ff018`), the `+0x18` archive-header shift, and `image.len()` mapped instead of Record 0's `0x7d035f`. (Part 2 §1) | Keep the G1 ELF as the sole HLE target; **no G2 emulator project now**. The loader fixes are recorded, to be applied only if the `.img` path is ever made accurate (entry `0x80002000` ARM, map `file[0x18..0x18+0x7d035f]`). Doc claims corrected (firmware/README, lib.rs). Records 2-85 are a font/theme/asset goldmine. |
| 4 | **Should unmapped reads fault?** | Zero unmapped addresses touched across 10⁸ steps once Timer4 is mapped; all non-timer hardware is behind `svc` gates. Historic trade: faulting would have caught the P1 stride bug 360k steps earlier, but stopped boot at ~112k before the census. (Part 1 §3) | Opt-in strict policy later (fault `<0x1000` NULL + `ram_end..0x4000_0000` overrun; keep the peripheral aperture record-zero) + assert `unmapped.is_empty()` in CI. Recorded, not acted — a P6/CI-plan item. |
| 5 | **RAM window vs physical map** | The firmware never touches raw addresses above `.bss` (`0x30d640f8`); nothing hardcodes `0x34600000`; LCD panes and thread stacks come from emulator-owned allocators. 52 MiB sits untouched between `.bss` and the svc arena. (Part 1 §4) | Keep `0x30600000 + 64 MiB`. **Raise `svc.rs` `ARENA_BYTES` from 4 MiB to 16-32 MiB** (and/or add free-list reuse) before long interactive sessions — a P3/P5 plan item (P3 adds ~308 KiB of panes). |
| 6 | **`HPPrime.exe` as the Derived evidence source** | It is a native x86/x64 Qt build — it carries NO `0x10xxx` gate numbers. But Tier-1 Derived proofs are available offline TODAY: caller disassembly of `armfir.elf` + `SDKLIB.DLL`'s export table. Demonstrated on `GetMasterIDInfo`: the firmware `strcmp`s the serial against `"7382000058004"` and reads flags at `+0x6e/+0x70`, language at `+0x4a`. (Part 2 §2) | P6/P7 use the Tier-1 workflow (armfir + SDKLIB.DLL, hash-anchored) for `Derived` upgrades; Tier 2 (unpack `HPPrime.exe`/`libHPPrimeCalculator.so` on the owner host for widget/keycode tables) when input/UI semantics are needed. |
| 7 | **The remaining `Unimplemented` services** | Full audit of all 14, with exact runtime arguments, both references, and VFS-mutation flags (Part 2 §3). Headlines: `GetActiveLCD` is P3-critical; `_findclose` is an **urgent handle-leak** (one boot allocates 32 find handles and calls `_findclose` 32× — without it the cap exhausts on the second scan); `CreateFile` is only ever called on `\\?\ARCH/BACK/FACTORY` devices (a tiny device table resolves it + `DeviceIoControl` + `CloseHandle`); `__wfopen` + the `FILE*` stream family over a per-boot copy-on-write VFS overlay stops the boot's `.hpappdir` purge-and-recreate cycle; INI write-back touches the VFS. | `GetActiveLCD` → **P3**. `_findclose`, the `FILE*` streams + CoW overlay, INI, the `\\?\` device table, power/sysvar stubs → **P6** (the audit's per-service table is the ready-made brief material). |
| 8 | **10⁸-step throughput** | Native 4.03 s (24.8 MIPS), wasm 4.80 s (20.9 MIPS, 1.18× native), bit-identical runs; a 200k-step browser slice takes 9.6 ms — inside a 60 Hz frame with the blit. (Part 2 §4) | **No interpreter rewrite.** Optional: make `prime_wasm`'s per-slice `svc::census()` rebuild lazy (only when `prime_hle_rows()` is queried). |

## Follow-ups these answers opened (the working list for future plans)

1. **`SWP`/`SWPB` decode** (`cpu.rs`, pre-P5) — the input-queue spinlock and thread teardown fault today.
2. **`_findclose`** (`svc.rs`, P6-urgent) — reference `filesystem.c:1047-1064`; frees the find slot.
3. **`\\?\` device table** (`svc.rs`, P6) — `ARCH`/`BACK`/`BAT`/`FACTORY`/`USB` handles for `CreateFile`/`DeviceIoControl`/`CloseHandle`.
4. **`ARENA_BYTES` raise** (`svc.rs`, P3/P5) — 4 MiB bump-only → 16-32 MiB and/or free-list.
5. **The `.img` loader accuracy fixes** (recorded; apply only if that path is ever made real).
6. **Audit preemption-awareness** (`prime-cli/src/main.rs`) — the P2-known 101-instruction false-positive window around a delivery preempting a Thumb `blx` (evidence: `2026-12-06-p2-time-delivery.md`).
7. **Tier-1 `Derived` upgrades** — start with `GetMasterIDInfo`, `GetLanguageType`, `Get/SetLCDContrast` (caller-disassembly proofs, P6/P7).
8. **Lazy census rebuild in `prime_wasm`** (optional perf).
