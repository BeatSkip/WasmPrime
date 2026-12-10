# HP Prime G2 — SoC interpreter and wasm emulator

An ARMv7-A/Thumb-2 interpreter for the HP Prime G2 that runs the **real** firmware
image, plus a WebAssembly build and a browser page that drives it. Nothing here
fakes calculator output.

**Try it: <https://beatskip.github.io/WasmPrime/>**. Made by [BeatSkip](https://github.com/BeatSkip).
Not affiliated with HP; the firmware and the calculator's artwork are HP's.

```
crates/prime-core   bus, CPU, SoC, HLE service layer, loader
crates/prime-cli    prime-run: headless runs, wall reports, evidence
crates/prime-wasm   the WebAssembly ABI the page uses
web/                the calculator page, the bring-up page (lab.html), headless checks
firmware/           the firmware images and their hashes (see firmware/README.md)
workspace/          Disk A:/C: tree the guest enumerates (see workspace/README.md)
refs/               reference implementations, cloned and pinned (see refs/README.md)
analysis/           shipped-artifact evidence for the APK and the Virtual Calculator
docs/               evidence dumps, design specs and implementation plans
tools/              build helpers
```

## What runs today

The firmware boots to a working calculator, natively and in the browser: first-run
setup, Home, CAS, the application library, plots, Python, keys and touch. It runs in
real time. In the browser hot ARM code is translated to WebAssembly, which on the
development machine gives an estimated 60 to 80% of the real CPU's power.

- What was checked, how, and what is still missing: `docs/evidence/2026-12-10-boot-to-home.md`
- Speed and the translator: `docs/evidence/2026-12-10-translator.md`

## Try it

On Windows, double-click `run.cmd`. It builds everything, serves it on this computer
only and opens the browser. It needs Rust with the `wasm32-unknown-unknown` target,
and Node.js. `run.cmd --check` runs the web checks instead.

Elsewhere:

```sh
tools/build-web.sh
node tools/serve.mjs --open
```

Every push to `main` is tested and published by `.github/workflows/pages.yml`.

The **Debug** button under the calculator shows run statistics: clock accuracy, speed
compared with a real Prime, CPU load, frame rate. See `web/README.md`.

## Develop

```sh
cargo test --offline --release           # includes the firmware regressions
./target/release/prime-run.exe firmware/armfir-2025-15270.elf --steps 10000000 --hle-report
```
