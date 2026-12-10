# Speed: a faster interpreter and an ARM to WebAssembly translator

Date: 2026-12-10. Firmware `armfir-2025-15270.elf`, sha256 `33d4c0f9…6335f5`.
Branch `feature/p5-boot-to-home`, rustc 1.100.0, node v26.12.1, Windows 11.
Wasm built from this tree: `1da31ef9611c31f012fc35c23e38a8ede3fbce9f4951c1a6e7ee03e9e70a1c25` (445,518 B).

## What changed

1. `Soc::run_fast` executes in batches in which no tick, callback or thread switch
   can fall due, and keeps no diagnostics. `Soc::run` stays the reference.
2. `prime_core::jit` translates hot ARM code to wasm. The page compiles it in the
   background. Anything but arithmetic, branches and RAM accesses goes back to the
   interpreter, before the instruction concerned.
3. The page follows the speed of the host (60% of what it measures, at most 400 MIPS)
   while running. A change of speed no longer needs a restart.

## Measurements

Million instructions per second on the same work. Every column ended each phase in
the same fingerprint (registers, counters and all 64 MB of RAM).

| phase | native reference | native fast | wasm reference | wasm fast | wasm translated | fingerprint |
| --- | --- | --- | --- | --- | --- | --- |
| boot | 33 | 79 | 26 | 60 | 73 | `d7e510d2da6306aa` |
| 2^9999 in CAS | 40 | 103 | 31 | 85 | 178 | `fe188d26db231a8f` |
| library | 33 | 80 | 27 | 67 | 197 | `b7e207640ded10b6` |
| function app | 39 | 97 | 31 | 81 | 326 | `d30b00319418079f` |
| plot and zoom | 32 | 75 | 27 | 67 | 282 | `2c95ef4be49dad94` |
| more zooming, already translated | | | | | 403 to 427 | |

```sh
cargo run --offline --release -p prime-core --example bench -- [--reference]
node web/bench.mjs [--reference | --interpret | --again]
```

One run each; repeats differ by some 10%. Compile time is not in the MIPS: 7 to 29 ms
per phase.

In Chromium, read from the debug panel: the host managed 386 MIPS just after boot and
541 in Python; the emulated CPU followed to 232 and 320 MIPS, with the clock at 100%.
Before, the page emulated 11 to 15 MIPS.

## Python

Typed into the Python app, on the translated build:

- `2**70` gives 1180591620717411303424.
- `main.py` with a function and a loop, saved, imported and run: the 300th Fibonacci
  number equals CPython's, all 63 digits.
- `sum(i*i for i in range(100000))`: 171 M instructions, 341 to 386 ms translated
  (442 to 503 MIPS) against 2.9 s interpreted (60 MIPS), in node.
- The same over 1,000,000 in Chromium: right answer, about 6 s.

## How it is checked

- `cargo test -p prime-core --test calculator running_fast_changes_nothing`.
- `node web/jit-check.mjs [PROGRAMS] [SEED]`: random programs, reference against
  translated, 1,200 passed (seeds 1, 5000 and 20000, 400 each). It found one bug:
  translated code was still entered in the batch in which the guest had just changed
  its own code. The firmware never does that.
- `node web/calculator-check.mjs`: translated code lands on the native screens, and
  the clock runs evenly through changes of speed.

## Limits

- The native build does not translate.
- The first second after a start is slower, because nothing is translated yet.
- Code is taken to be the ELF's read-only section. A store there by the CPU ends
  translation; a *service* asked to write there would go unnoticed.
- Thumb code is interpreted; it is 1.4% of what the firmware executes.
- The 400 MIPS of a real G1 remains an upper estimate, not a measurement.
- Measured on one computer, in Chromium and node (both V8). Not tried: Firefox,
  Safari, phones, hours-long runs.
