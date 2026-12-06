# Run evidence

Raw output kept because a report claims a number and this is where the number
comes from. Both dump files were produced by the CLI on `firmware/armfir-2025-15270.elf`.

| file | what it holds |
| --- | --- |
| `analysis-trace.txt` | `addr word` pairs of the executed path at the `blx r2` wall — the trace the wall panel's "why did pc leave the image" argument was built on |
| `new_thumb32.txt` | the `thumb32_execute` draft that became the Thumb-2 decoder in `crates/prime-core/src/cpu.rs`. Kept as the record of the encoding decisions, not as code. |
| `2026-12-06-boot-after-p1.md` | the close-of-P1 boot measurement (2026-12-06, strict 10M-step `--hle-report` run and companions): the scan gone, the new service mix and gate line, the timer-poll wall, and the pre-P1 baseline it moved from |

Neither dump file is imported by anything. Add a date and the command that
produced any new dump here rather than in a crate root.
| `2026-12-06-p2-timer-research-notes.md` | the P2 pre-plan research: PrimeShim's timer model (TCNTO4 synthesized down-counter, 80 µs/tick, callback cadence), the measured root cause of the 0x34600000 sweep (GetSysTime 4-byte stride), and the cmp-disasm proposals that became 239db9a/45c5581 |
| `2026-12-06-p3-lcd-research-notes.md` | the P3 pre-plan research: LCD pane layout (one contiguous guest allocation per pane, LCD_MAGIC 0x14 at +0x100, pixels at +0x114), the SetSupportDoubleLCD flag, and the headless pixel-path test plan |
| `2026-12-06-research-agenda-part1.md` | Part 1 of the P4–P7 research-agenda investigation: ground-truth `OSCreateThread` ABI & 4 worker threads (+ `SWP` CPU decode blocker), post-wait producer-consumer graph (`GetEvent` worker `0x30607094` → `OSSetEvent` `0x341c20f0`), 100M-step bus/RAM audit, and native 10⁸-step benchmark (4.15 s / 24.1 MIPS) |

