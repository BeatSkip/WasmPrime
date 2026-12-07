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
**zero undecoded words** and no fault — and the OS framebuffer is real: the
firmware's own GDI paints the home UI into the pane `GetActiveLCD` hands out
(`LCD_MAGIC` at the pane's `+0x100`, pixels at `+0x114`), and the page blits
exactly that buffer through the additive `BGRA8888` format — the pane check
pins `window1_bufferstart` straight from the service (`web/verify.mjs`), no
guessed address anywhere. The timer block at `0x51000000` ticks by executed
instructions (the display-init path runs first: the firmware arms it at step
389,045, 120,136 ticks at 10M, deliveries at the 13,040-step cadence, zero
suppressed), and the P2 event-wait block is gone — the display path unlocked
the boot past it, and the run now ends inside a bounded fill loop: drawing,
not stuck. Measured strict (no `--lenient`), bare boot, on 2026-12-06 with the
command below: 2,150 service calls across 40 distinct services — busiest
`InterruptDone` at 34% (the timer ISR, which the display path keeps fed),
`OSCreateThread` reached — gate line 40 reached / 7 unimplemented / 24 ported
/ 8 invented / **1 derived** (`GetActiveLCD`, from the firmware's own deref
sequence; `DeviceIoControl` ×5 and `CloseHandle` ×3 answer the `\\?\`
ARCH/BACK/BAT/FACTORY/USB device table). The full record is
`docs/evidence/2026-12-06-followups-batch.md` (the P3 close:
`docs/evidence/2026-12-06-p3-display.md`); the next wall is input (P4:
`GetEvent` and the scheduler), and `docs/` holds the design and the plan.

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
