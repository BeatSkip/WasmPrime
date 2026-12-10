# The firmware boots to a working calculator, natively and in the browser

Date: 2026-12-10. Firmware `armfir-2025-15270.elf`, sha256 `33d4c0f9…6335f5`.
Branch `feature/p5-boot-to-home`, rustc 1.100.0, node v26.12.1, Windows 11.
Wasm built from this tree: `a7475ebf…d769ea` (389,853 B).

## Correction to the earlier records

"The firmware paints the home UI" (P3 and follow-ups records) was wrong. That
picture was the first-run *Slide to unlock* screen, without any text because the
firmware could not open its fonts.

## What was in the way

| symptom | cause | fix |
| --- | --- | --- |
| `1+2 Enter` crashed | `SBCS`/`ADCS`/`RSCS` ignored the incoming carry; `CLZ`, `SMULxy` and the rest of the miscellaneous space ran as compares | decoded in `cpu.rs`; unknown encodings there now fault |
| no text anywhere | `GetCurrentPathA` answered an invented `A:\`, so the firmware never opened its resource container | it answers `\\.\ARMFIR.ROM` |
| resources read from the wrong place | the firmware edits base and size inside the file handle itself | handles are 32-byte guest descriptors |
| gestures got lost | the default of 80 steps per tick is a 1 MIPS calculator | at 800 (10 MIPS) and up the unlock swipe worked 6 times out of 6 |

The Chinese interface seen with `workspace/` comes from settings saved on that
disk. Without `C:\DATA\settings` and `calc.hpsettings` the firmware runs its own
first-time setup. The web page starts that way.

## What is checked automatically

- `cargo test --offline --release -p prime-core --test calculator`: boot, `1+2 = 3`,
  application library, first-run setup to an English Home. Screens are pinned by
  hash and were looked at first (`PRIME_SHOTS=dir` writes them out).
- `node web/calculator-check.mjs`: the wasm build lands on the **same two hashes**
  as native for the setup, keeps its settings across a reset, and holds real time.

## What was seen in Chromium (once, by hand, 13 MIPS emulated)

Setup by touch; `7*6 = 42` from the PC keyboard; `SIN(3) = 0.14112000806` from the
skin; `2^100` exact in CAS; spreadsheet entry; `F1(X)=SIN(X)` typed, plotted and
tabulated; a held arrow key repeats; the title-bar clock advances; Home returns in
English after a page reload. No console errors, no unimplemented service reached,
clock at 100% of real time whenever it was read.

## Speed

Superseded the same day by `2026-12-10-translator.md`; kept as the starting point.

| | MIPS |
| --- | --- |
| native, busy | about 41 |
| wasm in node, 25 boots of 8M (`node web/verify.mjs`) | 37.1 |
| wasm in Chromium, debug panel | 22 to 30 |
| real G1, 400 MHz ARM926EJ-S at one instruction per clock | 400 at most (estimate, not measured) |

The page gives the emulated CPU half of what it measures at start, so the
firmware's clock is right but its computing power is about 3% of the real one.

## Known gaps

- Speed, as above, and dragging a plot by 100 pixels moved it by about 20. Both
  solved by the translator.
- Powering off (Shift, On) waits for input but leaves the last picture on the LCD.
- History is only kept if the firmware wrote it to its disk before the page closed.
- Not tried: programs, 3D graphs, exam mode, connectivity, hours-long runs.
- Services the firmware can call but that were not reached are still missing, among
  them `SetSysTime`, `GetChineseFont`, `_OpenFileW`, `GetCurrentPathW`.
- `HPPrime_OS.img` (the G2 image) still stops in its loader; that is a separate machine.
