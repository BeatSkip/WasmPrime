# HP Prime G2 — SoC interpreter and wasm emulator

An ARMv7-A/Thumb-2 interpreter for the HP Prime G2 that runs the **real** firmware
image, plus a WebAssembly build and a browser page that drives it. Nothing here
fakes calculator output.

```
crates/prime-core   bus, CPU, SoC, HLE service layer, loader
crates/prime-cli    prime-run: headless runs, wall reports, evidence
crates/prime-wasm   the WebAssembly ABI the page uses
web/                the page: skin, LCD canvas, CPU/Wall/MMIO panels, headless checks
firmware/           the firmware images and their hashes (see firmware/README.md)
workspace/          Disk A:/C: tree the guest enumerates (see workspace/README.md)
refs/               reference implementations, cloned and pinned (see refs/README.md)
analysis/           shipped-artifact evidence for the APK and the Virtual Calculator
docs/               evidence dumps, design specs and implementation plans
tools/              build helpers
```

## What runs today

`firmware/armfir-2025-15270.elf` boots, executes 10,000,000 instructions with
**zero undecoded words** and no fault — and the timer block at `0x51000000`
now ticks by executed instructions and delivers the firmware's interrupt
callback as an ordinary call at exact step boundaries: the firmware arms it at
step 81,808, and at 10M steps the boot has seen 123,977 ticks and 760 delivered
callbacks (one per 13,040-step cycle, zero suppressed), the OS tick global
advancing by exactly 10 per delivery. The boot still ends in the OS's
event-wait retry — but the wait is now a *reported block* (the boot's own
event, 7,798 timeout waits from step 760,425, never set) instead of a budget
burn. Measured strict (no `--lenient`), bare boot, on 2026-12-06 with the
command below: 25,519 service calls across 41 distinct services — the same
set P1 closed with, with `InterruptDone` now the ISR's per-delivery call
(×761) — busiest `OSEnterCriticalSection` at 31%, gate line 41 reached / 10
unimplemented / 22 ported / 9 invented / 0 derived. The full record is
`docs/evidence/2026-12-06-p2-time-delivery.md`; the missing piece is display
(P3), and `docs/` holds the design and the plan.

```sh
cargo build --offline --release          # crates + CLI
cargo test  --offline --release          # includes the firmware regression
./target/release/prime-run.exe firmware/armfir-2025-15270.elf --steps 10000000 --hle-report
```

## The page

```sh
cargo build --offline --release --target wasm32-unknown-unknown -p prime-wasm
cp target/wasm32-unknown-unknown/release/prime_wasm.wasm web/
python -m http.server 8000               # from the repo root
# open http://127.0.0.1:8000/web/
```

`web/README.md` documents the ABI surface, the panels, and the headless checks
(`node web/verify.mjs`, `node web/page-check.mjs`).
