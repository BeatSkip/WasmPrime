# Run evidence

Raw output kept because a report claims a number and this is where the number
comes from. Both dump files were produced by the CLI on `firmware/armfir-2025-15270.elf`.

| file | what it holds |
| --- | --- |
| `analysis-trace.txt` | `addr word` pairs of the executed path at the `blx r2` wall — the trace the wall panel's "why did pc leave the image" argument was built on |
| `new_thumb32.txt` | the `thumb32_execute` draft that became the Thumb-2 decoder in `crates/prime-core/src/cpu.rs`. Kept as the record of the encoding decisions, not as code. |
| `2026-12-06-boot-after-p1.md` | the close-of-P1 boot measurement (2026-12-06, strict 10M-step `--hle-report` run and companions): the scan gone, the new service mix and gate line, the timer-poll wall, and the pre-P1 baseline it moved from |
| `2026-12-06-p2-timer-research-notes.md` | the P2 pre-plan research: PrimeShim's timer model (TCNTO4 synthesized down-counter, 80 µs/tick, callback cadence), the measured root cause of the 0x34600000 sweep (GetSysTime 4-byte stride), and the cmp-disasm proposals that became 239db9a/45c5581 |
| `2026-12-06-p3-lcd-research-notes.md` | the P3 pre-plan research: LCD pane layout (one contiguous guest allocation per pane, LCD_MAGIC 0x14 at +0x100, pixels at +0x114), the SetSupportDoubleLCD flag, and the headless pixel-path test plan |
| `2026-12-06-research-agenda-part1.md` | Part 1 of the P4–P7 research-agenda investigation: ground-truth `OSCreateThread` ABI & 4 worker threads (+ `SWP` CPU decode blocker), post-wait producer-consumer graph (`GetEvent` worker `0x30607094` → `OSSetEvent` `0x341c20f0`), 100M-step bus/RAM audit, and native 10⁸-step benchmark (4.15 s / 24.1 MIPS) |
| `2026-12-06-research-agenda-part2.md` | Part 2 of the P4–P7 research-agenda investigation: `HPPrime_OS.img` 86-part G2 (i.MX6ULL Cortex-A7) container & exact 47-step `LeftImage` root causes, `HPPrime.exe` / `SDKLIB.DLL` `Derived` workflow, runtime-arg & `refs/` mapping for all 14 `Unimplemented` services, and wasm 10⁸-step benchmark (4.80 s / 20.9 MIPS vs 4.03 s native) |
| `2026-12-06-p2-time-delivery.md` | the close-of-P2 boot measurement (2026-12-06, strict 10M-step `--hle-report` run and companions): the ticking timer (armed at step 81,808), 760 delivered callbacks at exact step boundaries, the never-resolved event wait as a reported block, the gate-line move to 22 ported / 9 invented, and the pins P2 re-baselined |
| `2026-12-06-p3-display.md` | the close-of-P3 boot measurement (2026-12-06, strict 10M-step `--hle-report` run on the adopted arena PR #2 tree): the OS framebuffer real (the firmware's own GDI paints the home UI into the pane; `GetActiveLCD` the first `Derived`-from-firmware service), the P2 event-wait block gone (the boot ends drawing in a bounded fill loop), the timer re-armed at step 389,045, the gate line 40/9/22/8/1, the two-implementation adoption record with cross-validated pins, and the six re-baselined pins |
| `2026-12-06-followups-batch.md` | the close-of-follow-ups-batch measurement (2026-12-06, strict 10M-step `--hle-report` at `3299957` + the pre-batch base re-measured for the before line): the `\\?\` device table answers (`DeviceIoControl`/`CloseHandle` leave `Unimplemented`, 9 → 7, 22 → 24 ported, +4 retired SVCs), `_findclose`'s two-scan proof (the base's table fills at exactly 32; the fixed tree completes 57 full scans in the same budget), the instruction-set audit's callback-boundary fix (preemptions 737 / 24,892 exempt / wrong state 0 at the P2-shaped budget), the re-baselined pins with their causes, the freeze-pin drift corrected first-party, and the batch's errata |
| `2026-12-10-p4-p5-scheduler-contract.md` | P4/P5 scheduler design synthesis and working-tree progress: callback-frame composition, single-CPU spinlock safety, global vs per-thread HLE state, deterministic switch ordering, stack placement, pinned GetEvent packet ABI, and the remaining scheduler/browser/runtime validation gaps |
| `2026-12-10-boot-to-home.md` | the firmware as a working calculator, natively and in Chromium: what blocked it, what is checked, speed against a real Prime, known gaps, and the correction of the earlier "home UI" claim |
| `2026-12-10-translator.md` | the fast interpreter loop and the ARM to WebAssembly translator: speed before and after with matching machine fingerprints, Python, how equality is checked, limits |

Neither dump file is imported by anything. Add a date and the command that
produced any new dump here rather than in a crate root.

