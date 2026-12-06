# HP Prime G2 — web demo

The real firmware, the real ARM interpreter, in a browser. Nothing here fakes
calculator output: the LCD either shows a RAM window you pointed it at, or an
explicit emulator-status panel.

- `index.html` — the page: official Virtual Calculator skin, LCD canvas, CPU /
  Wall / MMIO / memory panels, key matrix, framebuffer probe, RAM scan.
- `app.js` — DOM wiring only (skin hitboxes, 60 fps loop, panels).
- `machine.js` — the whole emulator flow, no DOM, no Node APIs. `verify.mjs`
  imports this same module, so the headless check is the page's code path.
- `disasm.js` — small ARM/Thumb decoder for the Wall panel (raw word always
  shown; `? 0x…` when an encoding is not decoded here).
- `verify.mjs` — headless mirror of the page flow with assertions.
- `page-check.mjs` — runs `app.js` itself against minimal DOM/canvas/fetch stubs,
  drives animation frames and asserts what the page produced.
- `prime_wasm.wasm` — build artifact (`prime-wasm` crate), built by
  `tools/build-web.sh`.
- Firmware is **not** duplicated here: the page loads
  `../firmware/armfir-2025-15270.elf` (PrimeShim 2025-15270, the container that
  actually executes, 7.85 MB) and `../firmware/HPPrime_OS.img` (update image,
  18.58 MB; boots the loader but stops at a PC that leaves the image).
- `assets/` — `prime_med.png` 206.8 KB, `prime_med_pressed.png` 221.5 KB,
  `prime_med_hover.png` 221.9 KB, `skin.primeskin` 8.5 KB (LCD rect 28,58
  320x240, 51 keys).
- `test-node.mjs` — one-line shim that runs `verify.mjs`, kept for old notes.

## Run it

```sh
# from the repo root, so one server exposes both web/ and ../firmware
./tools/build-web.sh             # build prime-wasm, copy it here, print the sha256
python -m http.server 8000
# open http://127.0.0.1:8000/web/
```

Python serves `app.js`/`machine.js` as `text/javascript` and `prime_wasm.wasm`
as `application/wasm`, so ES modules and `WebAssembly.instantiate` work without
extra headers.

### Which firmware

**`armfir.elf` is the default**, because it is the container that actually
executes. `HPPrime_OS.img` stays selectable and is never substituted silently:
if the ELF is missing the status line says so and points at the dropdown.

- Dropdown in the Machine panel: `armfir.elf` (default) or `HPPrime_OS.img`.
- File picker: any `.elf` / `.img` / `.bin` from disk.
- URL query, checked at load time:
  - `?elf=/path/to/armfir.elf` — load an ELF from anywhere
  - `?img=/path/to/HPPrime_OS.img` — load an update image
  - `?fw=elf` / `?fw=img` — pick one of the two bundled files
  - `?fb=0x30602000&format=rgb565` — start with the framebuffer probe on
  - `?autostart=1` — press Run as soon as the image boots

`verify.mjs` asserts that no query and `?fw=elf` both resolve to
`./armfir.elf`, so the default cannot drift.

### Wall panel

The page and the CLI tell the same story because both read the core's
`Cpu::tail` — the last 64 instructions the CPU attempted, recorded *before*
execution:

| field | source |
| --- | --- |
| fault | `prime_last_fault` (none / undecoded / left image) |
| pc now | `prime_pc` |
| instruction | last tail record: pc, T/A, raw word (`prime_peek32`) |
| decoded | `disasm.js` mnemonic for that word |
| sp / lr / cpsr | `prime_reg(13)`, `prime_reg(14)`, `prime_cpsr` |
| pc source | derived from the mnemonic: pc-relative immediate, a named register, or a stack slot |
| registers | `prime_reg(0..15)`, 4×4 dump with sp/lr/pc aliases; `*` marks a register equal to pc, and a note says whether sp is inside DRAM |

Frozen decoder baseline (cpu.rs `67582eb2…`), measured with
`node verify.mjs` — kept as the record of the pre-P1 freeze, the last build
that faulted; the re-baselined boot runs past this wall (see the measured
table and the freeze pin below). The wasm reproduced the CLI at this build:

```
35,654 instructions · left image at pc=0x00000000
last instruction 0x30601972 T 0x4790  blx r2
r2=0x00000000  sp=0x345fefd8  lr=0x30601975  cpsr=0x400000d3
skipped words: none
```

What the panel is for: it shows *why* pc left the image. Here `pc source` reads
`register r2`, and the register dump shows `r2 = 0x00000000`: five instructions
earlier, `ldr r2,[sp,#40]` at `0x30601968` loaded that zero, and `blx r2`
branched to it. This is the first wall where a register really did supply the
target — earlier walls were a pc-relative `blne` and, before that, a
`pop {…,r15}` reading an out-of-DRAM stack slot.

The full r0..r15 dump is there to check the claim against the machine, not to
decorate it. The panel also lists the lenient-skipped Thumb-2 words; on the
frozen ELF baseline that list is empty (the update image still hits 5).

The status line above the Machine panel repeats the wall as one sentence a human
can act on — fault kind, pc, decoded instruction, sp, and whether sp is inside
DRAM:

```
left image: pc 0x00000000 is outside the image, after "blx r2" at 0x30601972;
sp 0x345fefd8 is inside DRAM (0x30600000..0x34600000)
```

No extra panel: the same sentence is what the page shows when a run or a single
step hits the wall.

Decoder caveats, so nobody over-reads it: `disasm.js` covers ARM branches,
block transfers/pop-push, data processing, single data transfer, BX/BLX,
MOVW/MOVT, SVC, and the common Thumb-16 forms. Thumb-2 words it does not model
print `? 0x…`. For `cond=1111` + bits 27..25 = 101 it prints `blx`, following
`prime-core` (which ignores the H bit), not the ARM ARM.

### Keys

Every skin key is bound to the ABI's 8×8 matrix:
`prime_key_down(code)` / `prime_key_up(code)` with `code = row*8 + col`
(the skin's own key `code` attribute). The panel shows the eight matrix bytes.

**Captured, not yet delivered.** `prime-core` models no keypad controller, so
the firmware cannot read these bits yet. The page, the panel and the crate docs
all say so; nothing pretends a key reaches the OS. `prime_key_matrix_ptr()`,
`prime_key_matrix_row(r)`, `prime_keys_pressed()` and `prime_key_events()` are
the read side, ready for the day a keypad register appears in the SoC.

## Point the LCD at a real framebuffer

The ABI converts a RAM window to RGBA **in Rust**, so the page never runs a
per-pixel JS loop.

```
prime_fb_blit(addr, format, stride, w, h) -> 0 ok | 1 outside RAM
                                           | 2 no machine | 3 bad geometry
prime_fb_ptr()      RGBA8888 pixels, w*h*4 bytes, in wasm memory
prime_fb_w/h/len()  geometry of the last blit
prime_fb_version()  bumps only when the pixels or the window changed
prime_fb_hash()     FNV-1a of the source bytes (log a probe without dumping it)
```

`format`: `0` = RGB565 little-endian, `1` = RGBA8888. `stride = 0` means tightly
packed, anything else overrides the row pitch (for padded lines). Max 320×240.

Three equivalent ways to aim it:

1. Page controls: tick **framebuffer**, type the address, pick RGB565/RGBA8888,
   press **Apply**. The badge under the LCD shows the address, size, format and
   the blit version counter.
2. URL: `?fb=0x30602000&format=rgba`.
3. Console / your own code:

```js
const machine = await instantiateWasm(wasmBytes);   // machine.js
machine.loadImage(elfBytes, 'armfir.elf');
machine.setFramebuffer({ addr: 0x30602000, format: FB_FORMAT.rgb565 });
const frame = machine.blit();          // status, changed, version, w, h
if (frame.changed) draw(machine.framebufferView());  // Uint8ClampedArray
```

The page caches one `ImageData` and only calls `putImageData` when the blit
reports `changed` — i.e. when the emulator advanced or the probe changed. A
paused machine repaints nothing.

**The address is a guess until the OS writes it.** There is nothing to show
yet: `armfir.elf` runs to its step budget with no fault but never reaches
display init (`GetActiveLCD` is unimplemented — P3), so no LCD buffer is ever
touched. The page therefore draws the status panel
instead of inventing pixels, and the framebuffer badge says "raw RAM window …
unverified".

### Finding the real address: the RAM scan

`prime_scan_*` snapshots per-64-byte-block FNV checksums of the whole 64 MB RAM
window, then after the firmware runs, ranks LCD-sized windows by changed bytes.

```js
machine.snapshotScan();                       // 1,048,576 blocks
machine.run(200_000);                         // let the OS draw
machine.scanChangedBytes();                   // total motion in RAM
machine.scanCandidates({ windowBytes: 320*240*2, stepBytes: 1024, max: 10 });
// [{ addr, changed, permille }] best first
```

In the page: **Snapshot RAM → Run → Rank changed windows** (or the one-button
"Snapshot → run → rank"), then press **use** next to a candidate and eyeball the
blit. What counts as a hit: an RGB565 panel is 153,600 bytes, so a candidate
that moved ~100% of its window while neighbouring windows did not is the
framebuffer plus its dirty-rect bookkeeping. Use `windowBytes: 320*240*4` when
probing for RGBA8888.

The scan is a probe, not proof: it ranks memory that changed, and a moving
buffer is not automatically the panel. Always confirm visually.

## Verification

```sh
cd web
node verify.mjs                 # armfir.elf, local files
node verify.mjs --fw=img        # HPPrime_OS.img
node verify.mjs --base=http://127.0.0.1:8000/   # fetch like the browser does
node verify.mjs --ppm           # also dump the raw RAM window as P6 PPM
node verify.mjs --json          # machine-readable summary
node page-check.mjs             # run app.js itself against DOM/canvas stubs
node page-check.mjs --fb=0x30602000 --format=rgba
node page-check.mjs --fw=img --fb=0x80002000
```

`verify.mjs` also checks the decoder against 14 known words (including
`0xe8bd8010` → `pop {r4,r15}` and the Thumb format-2 regression
`0x2b10` → `cmp r3,#16`) so the page cannot start mislabeling encodings.

`page-check.mjs` is a harness, not a browser: it stubs `document`, the canvas
2D context, `fetch`, `requestAnimationFrame` and the skin XML parse, then
imports the real `app.js` and drives frames. It asserts boot, the skin's 51 key
hitboxes, the Run loop executing instructions and reporting wall evidence, the
16-register dump (`r13/sp`/`r14/lr`/`r15/pc` aliases, sp placement note), the
one-sentence status line, key capture, LCD uploads, and — with the probe on —
that a stopped machine repaints nothing. Without the probe it proves both edges
of the status panel's redraw guard: it pauses a demonstrably live machine,
asserts unchanged status lines produce no upload, then changes the content
(one step, or a re-boot on a faulted machine) and asserts the panel redraws.

What `verify.mjs` checks (35 checks, both containers pass): plain
`WebAssembly.instantiate`, `prime_load` accepting the container, image kind,
RAM mapping, the lenient skip log, the service census over `prime_hle_*`
(non-empty on the ELF; honestly empty on the update image, which faults in its
loader before any service call), timer parity over `prime_ticks` /
`prime_callbacks` / `prime_unmapped_count` / `prime_blocks_*` (the tick count
is the measured constant for the budget — the firmware arms the timer at
step 81,808, not at step 0; the delivered-callback count equals the native
constant N = 147 at the same 2,000,000-step budget; the timer block is mapped
device traffic, and the boot's blocked-wait report is readable), RGB565 and
RGBA blits, the "identical frame
does not bump the version" contract, out-of-range rejection, key matrix
transitions, the scan snapshot, a scan diff self-test (it pokes RAM directly —
explicitly labelled, not firmware activity), every `$('id')` in `app.js` existing
in `index.html`, every referenced asset existing, and the `?elf=` / `?img=` /
`?fw=` switch.

Measured on 2026-12-06, node v26.12.1, rustc 1.100.0, wasm32-unknown-unknown
release build (the freeze-pinned artifact below; the CLI-side record with the
commands and the census is `docs/evidence/2026-12-06-p2-time-delivery.md`):

| measurement | value |
| --- | --- |
| `armfir.elf` instruction count | **8,000,000** (verify's 40×200,000-chunk budget), **no fault** — the run ends on the chunk budget, pc `0x30679cb8` |
| wall detail | none — the last instruction at the budget stop is `ldr r0,[pc,#648]` at `0x30679cb4`; the boot is in the OS's event-wait retry, now polling a timer that ticks |
| registers at the budget stop | `sp 0x345fef68`, `lr 0x3068d228`, `cpsr 0x600000d3` |
| timer (the P2 exports) | **98,977 ticks, 607 callbacks delivered / 0 suppressed** at 8M steps (the firmware arms the timer at step 81,808; one delivery per 13,040-step cycle), **1 blocked wait** — the boot's event, 6,113 timeout waits from step 760,425, never set |
| undecoded words | 0 on the ELF baseline (5 on the update image) |
| `armfir.elf` MMIO | 39,248 reads / 3 writes at 8M steps — the timer-block poll (3 distinct addresses: `0x51000008`, `0x5100003c`, `0x51000040`), all **mapped device traffic now: 0 unmapped addresses** |
| `HPPrime_OS.img` | 47 instructions, `pc=0x8136389c`, 5 skipped words, 0 reads / 1 write, 1 unmapped address (`0xfc07e060`, the loader's device write), 0 timer traffic |
| throughput | **18.89 MIPS** wasm over 25 boots (8,000,000 instructions/boot, 423.56 ms/boot) |
| RGB565 320×240 → RGBA blit | **0.535 ms/frame** (~1,870 fps of headroom) |
| wasm artifact | 202,372 B |

### Freeze pin

`web/prime_wasm.wasm` is the build of the current tree (the timer block,
callback delivery, the blocked-wait report and the timer parity exports
included), wasm sha256
`78a240cde51ca71e749b5202b8c0205d67c8317330b22ea9a7652d7d081b7449`
(202,372 B). This is the deliberate post-P2 re-baseline the design's §6
allows: the previous pins — `bbe0860f…` (193,789 B, the post-P1 re-baseline:
feed, workspace VFS, find/file services, census exports), `33381e0e…`
(171,881 B, P0's census exports, the tree that first ran the full 4M budget)
and, before it, `077e615e…` (the declared-frozen `cpu.rs` `67582eb2…` that
stopped after 35,654 instructions at the `blx r2` wall) — are superseded,
because the boots they froze no longer happen.

The new artifact reproduces the native CLI on the ELF target exactly,
including the P2 close measurement: `node web/verify.mjs
--steps=1000000 --chunks=10` (2026-12-06) runs the same 10,000,000
instructions with no fault at the same pc `0x306116a4`, the same 50,047 MMIO
reads / 3 writes, the same 41-row service census, and the same timer facts
(123,977 ticks, 760 delivered callbacks, 1 blocked wait) as
`prime-run --steps 10000000 --hle-report` — the full record is
`docs/evidence/2026-12-06-p2-time-delivery.md`. The cross-parity check pins
the spec's "ticks and deliveries land on the same step in native and wasm": a
fresh wasm boot run to exactly 2,000,000 steps delivers **147 callbacks**, the
number `tests/callback.rs::native_delivery_count_at_two_million` pins in
native. `node verify.mjs` is 35/35 on both containers and
`node page-check.mjs` passes against this artifact (all four variants:
default, `--fb`, `--fw=img`, `--fw=img --fb`).

One caveat stays: `prime-core` is being extended in parallel, so the
instruction count moves between builds; what is stable is that the wasm
reproduces the native CLI **exactly** at each measurement (same count, same
skipped words, same MMIO and timer totals). The old "a short run cannot
measure steady-state throughput" caveat is resolved by the re-baseline itself
— the measured table's throughput row is now counted over
8,000,000-instruction boots.

The instruction count, pc, MMIO totals and census match the native CLI:

```sh
cargo run --offline --release -q -p prime-cli -- \
  "firmware/armfir-2025-15270.elf" --steps 10000000 --hle-report
```

## ABI surface used by the page

| export | purpose |
| --- | --- |
| `prime_alloc` / `prime_dealloc` | stage firmware bytes, free them after load |
| `prime_load` | boot `.elf` or `.img` |
| `prime_image_kind` / `prime_image_base` / `prime_entry_pc` | what was loaded |
| `prime_run`, `prime_instructions`, `prime_pc`, `prime_thumb`, `prime_last_fault` | execution |
| `prime_set_lenient`, `prime_skipped_count/pc/op` | decode-gap log, same as CLI `--lenient` |
| `prime_ram_base/ptr/len`, `prime_peek32` | memory inspection without MMIO side effects |
| `prime_reg`, `prime_cpsr` | registers for the wall panel |
| `prime_tail_len/pc/op` | last 64 attempted instructions (same record the CLI prints) |
| `prime_mmio_count/addr/kind/pc` | first-touch peripheral map |
| `prime_hle_rows/number/state/count` | service census: every SDKLIB number the firmware called, its call count and its provenance state (0 Derived, 1 Ported, 2 Invented, 3 Unimplemented, 4 Unreached) |
| `prime_ticks` / `prime_callbacks` / `prime_callbacks_suppressed` | timer stats: ticks elapsed by executed instructions, callbacks delivered at exact step boundaries, and callbacks suppressed by the firmware's mask state (reported, never dropped) |
| `prime_unmapped_count` | distinct addresses still unmapped — the timer block `0x51000000..0x51000043` is mapped device traffic and no longer counts |
| `prime_blocks_count/object/kind/first_step/waiter_pc/waits` | blocked-wait report, rebuilt after each run: objects the firmware waited on that nothing ever set (kind 0 event, 1 semaphore, 3 no such row) |
| `prime_fb_blit` + geometry/version/hash | framebuffer reader |
| `prime_key_*` | 8×8 key matrix (captured, not delivered) |
| `prime_scan_*` | RAM-change scan |

The full contract lives in `crates/prime-wasm/src/lib.rs`.

## Known limits (unchanged by this page)

- The firmware runs to its step budget with no fault, but it never reaches LCD
  init (`GetActiveLCD` is unimplemented — P3), so no framebuffer is ever
  written and the page keeps drawing the status panel. The peripheral map is
  no longer empty: the timer block (`0x51000008`, `0x5100003c`,
  `0x51000040`) ticks and delivers the firmware's deadline ISR (P2), but the
  boot still ends in its event-wait retry — a wait the run report now carries
  as a blocked wait — and the page lists every device touch by address and
  accessing pc.
- No interrupt controller or keypad controller model; the timer is the one
  live peripheral, its callback delivered as an ordinary call (spec §8.4).
  The page labels the remaining gaps instead of papering over them.
- `HPPrime_OS.img` does not execute past its loader yet; `armfir.elf` is the
  target that runs.
