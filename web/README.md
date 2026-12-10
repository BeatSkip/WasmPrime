# HP Prime in the browser

The real firmware on the real ARM interpreter. Nothing here fakes calculator output:
the screen is the firmware's own framebuffer.

## The calculator (`index.html`)

Start it with `run.cmd` in the repository root, or `tools/build-web.sh` and
`node tools/serve.mjs --open`.

- **Input**: click or touch the keys and the screen, or type. Digits, operators,
  arrows, Enter, Backspace, Esc and Home map to their keys; a letter is sent as ALPHA
  plus its key, so it comes out as a capital, or in Python as a small letter.
- **Memory**: drive C: is saved in this browser (IndexedDB) within a second of a
  change. *Restart* keeps it, *Factory reset* erases it.
- **Debug** (or `?debug` in the address): clock against real time, emulated MIPS and
  how that compares with a real Prime, CPU load, what this computer can do, frame rate,
  screen updates, emulation time per frame. The CPU speed can be set there;
  *Automatic* follows what this computer can do.

`calculator.js` is the page, `calculator-runtime.js` the pacing, input queue and
statistics without any DOM, `calculator-check.mjs` the headless check of the latter.
`Translator` in `machine.js` compiles the ARM code the core translated to wasm;
`jit-check.mjs` compares it with the reference interpreter on random programs, and
`bench.mjs` measures speed (`docs/evidence/2026-12-10-translator.md`).
`disk.bin` is `workspace/` packed by `prime-run --pack-disk`, without the saved settings.

## The bring-up page (`lab.html`)

The rest of this document is about this older page. It boots without a disk at 1 MIPS
and sends no input to the firmware; it is for inspecting the machine.

- `lab.html` — the page: official Virtual Calculator skin, LCD canvas, CPU /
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
node tools/serve.mjs
# open http://127.0.0.1:8000/web/lab.html
```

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

**Captured, not delivered.** The firmware takes key events from `GetEvent`, not
from a matrix, so these bits never reach it. The calculator page uses
`prime_send_key` instead. `prime_key_matrix_ptr()`,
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

What `verify.mjs` checks (40 checks, both containers pass): plain
`WebAssembly.instantiate`, `prime_load` accepting the container, image kind,
RAM mapping, the lenient skip log, the service census over `prime_hle_*`
(non-empty on the ELF; honestly empty on the update image, which faults in its
loader before any service call; the census is rebuilt lazily — one rebuild on
the first query after a `prime_run` — so the check drives the interleaved
shape: the empty pre-boot census before any run, stable reads across repeated
queries, and a second run's calls reflected through every reader), timer
parity over `prime_ticks` /
`prime_callbacks` / `prime_unmapped_count` / `prime_blocks_*` (the tick count
is the measured constant for the budget — the firmware arms the timer at
step 81,808, not at step 0; the delivered-callback count equals the native
constant N = 147 at the same 2,000,000-step budget; the timer block is mapped
device traffic, and the boot's blocked-wait report is readable), RGB565 and
RGBA blits, the "identical frame
does not bump the version" contract, out-of-range rejection, key matrix
transitions, the scan snapshot, a scan diff self-test (it pokes RAM directly —
explicitly labelled, not firmware activity), every `$('id')` in `app.js` existing
in `lab.html`, every referenced asset existing, and the `?elf=` / `?img=` /
`?fw=` switch.

Measured on 2026-12-06, node v26.12.1, rustc 1.100.0, wasm32-unknown-unknown
release build (the freeze-pinned artifact below; the CLI-side record with the
commands and the census is `docs/evidence/2026-12-06-followups-batch.md`):

| measurement | value |
| --- | --- |
| `armfir.elf` instruction count | **8,000,000** (verify's 40×200,000-chunk budget), **no fault** — the run ends on the chunk budget, pc `0x306aa5a4` |
| wall detail | none — the last instruction at the budget stop is `bge 0x306aa5a4` at `0x306aa5bc`: the bounded 7-instruction fill loop of the home-screen paint (the P3 display path unblocked the boot past the event wait; it ends drawing, not polling) |
| registers at the budget stop | `sp 0x345fed58`, `lr 0x30618568`, `cpsr 0x200000d3` |
| timer (the P2 exports) | **95,136 ticks, 583 callbacks delivered / 0 suppressed** at 8M steps (the firmware arms the timer at step 389,045; one delivery per 13,040-step cycle), **0 blocked waits** — the boot no longer waits on the never-set event |
| undecoded words | 0 on the ELF baseline (5 on the update image) |
| `armfir.elf` MMIO | 85 reads / 3 writes at 8M steps — the timer block (3 distinct addresses: `0x51000008`, `0x5100003c`, `0x51000040`), all **mapped device traffic: 0 unmapped addresses** |
| `HPPrime_OS.img` | 47 instructions, `pc=0x8136389c`, 5 skipped words, 0 reads / 1 write, 1 unmapped address (`0xfc07e060`, the loader's device write), 0 timer traffic |
| throughput | **21.71 MIPS** wasm over 25 boots (8,000,000 instructions/boot, 368.45 ms/boot) |
| RGB565 320×240 → RGBA blit | **0.520 ms/frame** (~1,924 fps of headroom) |
| wasm artifact | 228,283 B |

### Freeze pin

Current tree (2026-12-10): wasm sha256
`1da31ef9611c31f012fc35c23e38a8ede3fbce9f4951c1a6e7ee03e9e70a1c25` (445,518 B),
`verify.mjs` 40/40, `page-check.mjs`, `jit-check.mjs` and `calculator-check.mjs` green.
The table above and the text below describe the previous pin.


`web/prime_wasm.wasm` is the build of the current tree (ARM `SWP`/`SWPB`, P3
`LCD_MAGIC` / `GetActiveLCD` + LCD/GDI surface services, `BGRA8888` blit and
the `prime_lcd_*` exports, and the follow-ups batch: `_findclose`, the `\\?\`
ARCH/BACK/BAT/FACTORY/USB device table, the lazy served census), wasm sha256
`05088ce769f518ba2fdce348c21f87ad0f508d71cbdca7ff83fc145e0c9b85d9`
(228,283 B). This is the deliberate post-follow-ups re-baseline the design's
§6 allows, and it corrects a drift: the previous pin `cc6d34e4…` (220,076 B)
was the arena workspace's own build hash — no committed tree builds it (the
P3 adoption tree `ad84a27` builds `abaaeef2…` (221,005 B), the pre-batch base
`18111f7` builds `6bcb1418…` (221,005 B), and this tree builds the hash
pinned above), so the pin again names the artifact the recorded tree
produces. Earlier pins — `78a240cd…` (202,372 B, post-P2), `bbe0860f…`
(193,789 B, post-P1), `33381e0e…` (171,881 B, P0) and `077e615e…` (the
pre-P0 `blx r2` wall) — remain superseded because the firmware now boots past
`GetActiveLCD` and paints its native 22-colour 320×240 Home screen into
`window1_bufferstart` (`0x335c230c`).

The new artifact reproduces the native CLI on the ELF target exactly: a
fresh wasm boot run to 2,000,000 steps delivers **123 callbacks**, the number
`tests/callback.rs::native_delivery_count_at_two_million` pins in native, and
`verify.mjs` is **40/40** on both containers (`page-check.mjs` passes in all
four variants: default, `--fb`, `--fw=img`, `--fw=img --fb`).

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
| `prime_lcd_active_addr/magic_addr/stride/w/h` | active OS `LCD_MAGIC` pane geometry (`window1_bufferstart`, `LCD_MAGIC` VA, stride, width, height) once `GetActiveLCD` runs |
| `prime_fb_blit` + geometry/version/hash | framebuffer reader (`RGB565 = 0`, `RGBA8888 = 1`, `BGRA8888 = 2`) |
| `prime_send_key(code, down)` / `prime_send_touch(x, y, phase)` | real input for the firmware; 0 means its queue is full, send again later |
| `prime_disk_attach/restore/save/ptr/version` | the calculator's drives as one archive |
| `prime_set_steps_per_tick(n)` | emulated CPU speed, `n / 80` MIPS, at any time |
| `prime_usb_plug(1 or 0)` | plug the USB cable in or out; 0 means the event queue is full, try again later |
| `prime_usb_state()` | 0 unplugged, 1 plugged, 2 the firmware's driver listens |
| `prime_usb_ptr()` / `prime_usb_send(len)` / `prime_usb_receive()` | 64-byte HID reports: write one at the pointer and send it (0: queue full), or receive one there (its length, 0 when none) |
| `prime_run_fast` | as `prime_run`, same result, without the instruction tail |
| `prime_jit_enable/build/ptr/table_end/install/regions` | translated code; see `Translator` in `machine.js` |
| `prime_fingerprint` | hash of the whole machine, to compare two ways of running |
| `prime_clock_ms` | the calculator's clock since power-on |
| `prime_idle_steps` | instructions skipped because every thread was waiting |
| `prime_key_*` | 8×8 key matrix of the bring-up page (not delivered) |
| `prime_scan_*` | RAM-change scan |

The full contract lives in `crates/prime-wasm/src/lib.rs`.

## Embedding and USB

`index.html?embed` in an iframe drops the page chrome, takes `&theme=dark|light`,
and lets the page around it (of the same origin only) plug into the
calculator's USB port. The messages are described at the top of `embed.js`;
`Calculator.plug` in `calculator-runtime.js` does the work. PrimeDev uses this
to connect to the emulator as to a calculator. `node web/usb-check.mjs` checks
the port headless; `docs/evidence/2026-12-10-usb-connectivity.md` has what the
firmware's driver does.

## Known limits of the bring-up page

- The firmware runs past `GetActiveLCD`, allocates its virtual panes, and paints
  into `window1_bufferstart` (`0x335c230c`), which the page auto-binds as
  `BGRA8888`. Without a disk it has no fonts, so the first-run screen has no text.
- No interrupt controller or keypad controller model; the timer is the one
  live peripheral, its callback delivered as an ordinary call (spec §8.4).
  The page labels the remaining gaps instead of papering over them.
- `HPPrime_OS.img` does not execute past its loader yet; `armfir.elf` is the
  target that runs.
