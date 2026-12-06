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
**zero undecoded words**, zero wrong-state instructions and no fault — and the
directory scan that used to own 82% of its service calls is gone: `__wfindnext`
is no longer called at all. The boot now walks into the OS's own idle path and
stops only because the step budget runs out: an event-wait retry
(`OSWaitForEvent` answers its timeout at once) polling the timer block at
`0x51000000`, waiting on a clock that never ticks. Measured strict (no
`--lenient`), bare boot, on 2026-12-06 with the command below: 33,817 service
calls across 41 distinct services, busiest `OSEnterCriticalSection` at 32%,
gate line 41 reached / 10 unimplemented / 19 ported / 12 invented / 0 derived.
The full record is `docs/evidence/2026-12-06-boot-after-p1.md`; the missing
piece is time & delivery (P2), and `docs/` holds the design and the plan.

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
