# Research notes for the P3 (display) plan — LCD_MAGIC, panes, pixel path, wasm blit

Read-only groundwork for the P3 phase (`docs/superpowers/specs/2026-12-06-wasm-g2-parity-design.md` §8.6 lines 236–249, §9 phase table line 321, §10 lines 344–345).

**Method.** Repository source (`crates/`, `web/`) was read at the immutable committed baseline `14a820e` via `git show`; nothing was read from the working tree, which another agent is editing. `refs/` and `docs/` were read directly from disk. The two references are used as follows: **primeshim** (`refs/primeshim`) is the native-code shim — it patches the firmware's `svc` sites to tail-jump into host C handlers (refs/primeshim/src/runtime_patcher.c:649–667), so its handler *signatures and struct layout* are the contract; **primeu2** (`refs/primeu2`) is a full Unicorn-based emulator like ours — its handlers are HLE, and it is the only reference that actually models panes, guest allocations and the pixel path.

Citation shorthand: `lcd_device.c` = `refs/primeshim/src/platform/lcd_device.c`, `lcd_pc.c` = `refs/primeshim/src/platform/lcd_pc.c`, `svc_gdi.cpp` = `refs/primeu2/PrimU/svc_gdi.cpp`, `LCD.h` = `refs/primeu2/PrimU/LCD.h`, `LCD.cpp` = `refs/primeu2/PrimU/LCD.cpp`, `spec` = `docs/superpowers/specs/2026-12-06-wasm-g2-parity-design.md`. Baseline file citations are marked `(14a820e)`.

---

## 1. The LCD_MAGIC struct

### 1.1 Exact layout — the two references agree field-for-field

primeshim (natural alignment; identical in both backends):

```c
struct LCD_MAGIC {                       // lcd_device.c:38-47, lcd_pc.c:20-29
    uint16_t SomeVal;                    // +0x00
    uint16_t x_res;                      // +0x02
    uint16_t y_res;                      // +0x04
    uint16_t pixel_bits;                 // +0x06
    uint16_t bytes_per_line;             // +0x08  (primeu2 name: unk2_640)
    uint16_t brightness_level;           // +0x0A
    uint32_t unk1_0;                     // +0x0C
    uint32_t window1_bufferstart;        // +0x10
};
```

primeu2 declares the same eight fields in the same order, explicitly `#pragma pack(1)` (LCD.h:5–18). Both layouts are byte-identical because the u32 fields land on offsets 0x0C/0x10 without padding. **`sizeof(LCD_MAGIC) = 0x14` (20 bytes)** — confirmed independently by the kernel-analysis doc, which measured the real firmware's `GetWindowSize` returning `sizeof(LCD_MAGIC)` = `0x14` (refs/primeu2/docs/kernel-analysis.en.md:103) and by primeu2's `CalcImageSizeBytes`/`GetWindowSize` implementations (svc_gdi.cpp:2300–2308, 2318–2325).

| offset | size | primeshim name | primeu2 name | value in the real pane | citations |
|---|---|---|---|---|---|
| 0x00 | u16 | `SomeVal` | `SomeVal` | `0x5850` (validity tag; checked at svc_gdi.cpp:392) | lcd_device.c:425, lcd_pc.c:104, LCD.cpp:359 |
| 0x02 | u16 | `x_res` | `x_res` | 320 | lcd_device.c:426, lcd_pc.c:105, LCD.cpp:360 |
| 0x04 | u16 | `y_res` | `y_res` | 240 | lcd_device.c:427, lcd_pc.c:106, LCD.cpp:361 |
| 0x06 | u16 | `pixel_bits` | `pixel_bits` | 32 | lcd_device.c:428, lcd_pc.c:107, LCD.cpp:362–363 |
| 0x08 | u16 | `bytes_per_line` | `unk2_640` | primeshim 1280 (=320·4); primeu2 writes 640 in the real pane but *uses* 1280; virtual panes write the true stride | lcd_device.c:441/449, lcd_pc.c:108, LCD.cpp:364, svc_gdi.cpp:2044 |
| 0x0A | u16 | `brightness_level` | `brightness_level` | 2 | lcd_device.c:429, lcd_pc.c:109, LCD.cpp:365 |
| 0x0C | u32 | `unk1_0` | `unk1_0` | 8 in the real pane; **palette pointer** when `pixel_bits ≤ 8` in images; 0 in primeu2's virtual panes | lcd_device.c:430, lcd_pc.c:110, LCD.cpp:366, svc_gdi.cpp:2046, 633 |
| 0x10 | u32 | `window1_bufferstart` | `window1_bufferstart` | pointer (VA) of the 320×240×4 pixel buffer | lcd_device.c:440/404, lcd_pc.c:111, LCD.cpp:367–368, svc_gdi.cpp:2047 |

### 1.2 Field semantics worth knowing for P3

- **320×240 32bpp is the OS-facing contract, not the panel.** primeshim's internal pixel type is `uint32_t` with the comment "The internal format the emulated application provides. This MUST be ARGB8888" (lcd_device.c:34–35); `PRIMESHIM_LCD_WIDTH/HEIGHT` are 320/240 and the framebuffer byte count is `320*240*sizeof(uint32)` = 307 200 (refs/primeshim/include/host_ipc.h:6–9). primeu2 draws all its GDI primitives at 32bpp `0xFFRRGGBB` (refs/primeu2/docs/kernel-analysis.en.md:52, 103). The spec pins the same contract: 320×240, 32 bpp, `bytes_per_line` 1280 (spec:238–239).
- **`window1_bufferstart` is *the* pixel pointer.** primeu2's `GetMagicPixelData` returns `hdr->window1_bufferstart` when set, and only falls back to "pixels right after the LCD_MAGIC (+ palette bytes for ≤8bpp)" when it is zero (svc_gdi.cpp:426–437). The whole OS image convention is `[LCD_MAGIC][optional palette][pixels]`: `GetWindowSize(x0,y0,x1,y1)` = `w*h*4 + sizeof(LCD_MAGIC)` (svc_gdi.cpp:2300–2308), `ImageData(p)` = `p + sizeof(LCD_MAGIC)` (svc_gdi.cpp:2338–2341).
- **`bytes_per_line` discrepancy, resolved.** primeshim sets 1280 (lcd_pc.c:108; lcd_device.c:441 — the DRM zero-copy path sets the hardware stride instead, lcd_device.c:449). primeu2 writes 640 in the real pane's magic (LCD.cpp:364) but then **ignores it**: its stride resolution hard-codes `LCD_W * 4` for the real LCD (svc_gdi.cpp:383, 395, 458, 470) and only trusts `unk2_640` for virtual/image headers (svc_gdi.cpp:386–388, 2044). The spec pins 1280 (spec:239). **P3 should write 1280 and honour its own field** — that keeps the emulator self-consistent and matches the spec; the 640 in primeu2 is dead data its own code refuses to read.
- **`unk1_0`** is 8 on the real pane (all three implementations: lcd_device.c:430, lcd_pc.c:110, LCD.cpp:366), 0 on primeu2's virtual panes (svc_gdi.cpp:2046), and a palette VA for ≤8bpp images (svc_gdi.cpp:633). Semantics beyond that are unknown; copying the 8 is safe because nothing reads it at 32bpp.

### 1.3 What `SDKLIB_GetActiveLCD` (0x1008D) returns

Both references return a **double pointer** (`LCD_MAGIC **` in r0): the caller must dereference once to get the `LCD_MAGIC *`.

- **primeshim**: `struct LCD_MAGIC** SDKLIB_GetActiveLCD()` returns the address of a static pointer cell that holds `&LcdMagic` (lcd_device.c:472–478; lcd_pc.c:196–202), lazily powering the panel on first call (lcd_device.c:473–475). The struct and the framebuffer live in the *shim's* memory — primeshim executes the firmware natively, so `window1_bufferstart` is a host pointer cast to `u32` (lcd_device.c:404, 440; lcd_pc.c:111).
- **primeu2**: `GetActiveLCD` returns the guest VA of a **4-byte cell in guest RAM**; the cell's content is the guest VA of the active pane's `LCD_MAGIC` (svc_system.cpp:125–127 → `LCDHandler::GetActiveLCDPtr()` LCD.cpp:212 → cell written at LCD.cpp:193–197). The cell is allocated by `DyanmicAlloc(..., 0x4)` (LCD.cpp:193), separately from the LCD object itself (LCD.cpp:187).

So the P3 contract is: **`GetActiveLCD` returns a stable guest address of a 4-byte cell; `*cell` = guest VA of the active pane's `LCD_MAGIC`; `magic->window1_bufferstart` = guest VA of that pane's 320×240×4 pixels.** The double indirection exists so the "active pane" can be switched by rewriting one cell — that is the pane-switching seam (§2).

Return-value plumbing (identical in all three codebases): arguments arrive in r0–r3 with the 5th+ at `[sp+8]` because the SDKLIB veneer executes `push {r0}; push {lr}` before `svc` (refs/primeu2/docs/kernel-analysis.en.md:99–100; prime-core `crates/prime-core/src/svc.rs:17–25, 935–942` (14a820e); primeshim models the same frame with `add sp, sp, #8` in the trampoline, refs/primeshim/src/runtime_patcher.c:652–656). The handler's return value lands in r0 (refs/primeu2/PrimU/SvcDispatcher.cpp:54–60).

### 1.4 The object the struct lives inside (context, useful for pane switching)

- primeu2's reverse-engineered **guest LCD-object header** (`GuestLCD`, packed, exactly 0x100 bytes): `lcdMagicPtr` +0x00, `secondBufferStart` +0x04, `bufferSize` +0x08, `bkColor` +0x0C, `transparentColor` +0x10, `fgColor` +0x18, clip rect +0x6C..0x72, `cursorPtr` +0x80, `xRes` +0x84, `yRes` +0x86 (svc_gdi.cpp:241–262, static_assert at 262).
- The full real-OS object (`struct LCD // BLIGLCD`, packed): `LCDMagicPtr`, `secondBufferstart`, `bufferSize`, `itself`, `unk[0x70]`, `LCDSubObjectPtr`, `xRes/yRes`, five `unk`s, critical-section function pointers, `unk5[92]`, the embedded `LCD_MAGIC`, and a pixel buffer `uint16_t buffer[320*240*3]` (LCD.h:28–51). The buffer is 460 800 bytes — one 32bpp pane (307 200) plus one 16bpp-sized remainder — and it is what the real pane's `window1_bufferstart` points at (LCD.cpp:367–368).
- An `LCD_MAGIC` handed around by the OS can be *either* a magic VA directly (checked by `SomeVal == 0x5850`, svc_gdi.cpp:389–402) or an LCD-object VA whose first word is the magic VA (svc_gdi.cpp:405–418). P3's `Resolve`-equivalent should accept both, like primeu2 does.

---

## 2. The P3 blocking unknown — panes: separate allocations or one buffer at an offset?

### 2.1 The answer

**One contiguous guest allocation per pane, with the pixel buffer at a fixed offset inside it — not separate allocations.** Concretely, per primeu2's `CreateVirtualLCD` (svc_gdi.cpp:1999–2051), a virtual pane is a single `DyanmicAlloc` block of

```
totalBytes = 0x114 + stride*h + stride          (svc_gdi.cpp:2012–2014)
+0x000  GuestLCD header (0x100 bytes)           (svc_gdi.cpp:2021)
+0x100  LCD_MAGIC         (0x14 bytes)         (svc_gdi.cpp:2022–2023)
+0x114  pixel buffer, stride*h bytes, this is magic->window1_bufferstart (svc_gdi.cpp:2024, 2047)
+0x114+stride*h  second buffer, one stride-sized region (lcd->secondBufferStart, svc_gdi.cpp:2028)
```

with `bufferSize = stride*h` (svc_gdi.cpp:2029), header `xRes/yRes` and clip rect = w/h (svc_gdi.cpp:2033–2038), and the magic filled with `SomeVal 0x5850, x_res w, y_res h, pixel_bits 32, unk2_640 = stride, brightness from the handler, unk1_0 = 0, window1_bufferstart = vp+0x114` (svc_gdi.cpp:2040–2047). The service returns the block's base VA (svc_gdi.cpp:2050). The stride parameter is forced up to the 32bpp minimum `((w*32+31)/32)*4` (svc_gdi.cpp:2007–2009).

The **real pane** follows the same "one allocation" rule: `LCDHandler::InitActiveLCD` makes one `DyanmicAlloc(sizeof(LCD))` and placement-news the LCD object into it — magic and pixel buffer are *members at offsets inside that allocation* (LCD.cpp:187–191; `LcdMagic` at LCD.h:46, `buffer` at LCD.h:47, `window1_bufferstart = VA(&buffer)` at LCD.cpp:367–368, `LCDMagicPtr = VA(&LcdMagic)` at LCD.cpp:370–371). The **only separate allocation** in the whole display model is the 4-byte `GetActiveLCD` pointer cell (LCD.cpp:193–197).

The "second buffer" is **not a second pane allocation**: `secondBufferStart = window1_bufferstart + bufferSize` in both `CreateVirtualLCD` (svc_gdi.cpp:2028) and `SetDCObject` (svc_gdi.cpp:2232–2234) — it is simply the region *after* the pixel buffer inside the same block (one stride, in `CreateVirtualLCD`'s sizing). primeu2 never reads or writes through it in the drawing path (only `SetDCObject` recomputes it).

### 2.2 What `SetActiveLCD` / `SelectLCDObject` do with allocations

Neither allocates. They rebind pointers:

- **`SetActiveLCD` (0x1008B)** (svc_gdi.cpp:1980–1997): stores the new active handle host-side, resolves its magic, resets the clip rect to `x_res-1 / y_res-1`, returns the previous active handle. Non-zero r0 only (r0==0 keeps the current).
- **`SelectLCDObject` (0x10091)** (svc_gdi.cpp:2252–2256): returns 0 if `r1 == 0`, otherwise delegates to `SetDCObject`.
- **`SetDCObject` (0x10093)** (svc_gdi.cpp:2184–2250): for a virtual LCD, sets `lcd->lcdMagicPtr = objVp` (i.e. re-points the object's magic at an image), then recomputes `bufferSize = stride*y_res` and `secondBufferStart = objHdr->window1_bufferstart + bufferSize` from the object header (svc_gdi.cpp:2230–2234); for the real LCD it stores a `realDcMagicOverride` instead (svc_gdi.cpp:2200–2222). This works because every OS image is already an `[LCD_MAGIC][pixels]` block (§1.2). It returns the previous magic pointer.
- Companions, for completeness: `GetRealLCD` returns the real handle (svc_gdi.cpp:1965–1969); `SetRealLCD` swaps the real handle (1971–1978); `SetToVirtualLCD(vlcd, copy)` sets active + optional real→virtual blit (2099–2128); `SetToRealLCD(copy)` sets active back + optional virtual→real blit (2075–2097); `CreateCompatibleLCD(src)` allocates **only the 0x100 header** with `lcdMagicPtr/secondBufferStart/bufferSize = 0` (2130–2160); `DeleteVirtualLCD`/`DeleteLCD` free the block and restore the real pane if it was active (2053–2073, 2162–2184).

### 2.3 `SetSupportDoubleLCD` (0x102C5): no layout effect, flag only

- primeu2 stores the flag in `g_gdi.supportDoubleLcd` (default `-1`, svc_gdi.cpp:308) and **never reads it anywhere** — the only other occurrences are the handler itself (svc_gdi.cpp:2271–2276) and its registration (refs/primeu2/PrimU/Services.cpp:221–222). Return convention: `flag == -1` → 0, anything else → 0xFFFFFFFF (svc_gdi.cpp:2275). The neighbouring `SetCurrentVideoDevice` behaves the same way (svc_gdi.cpp:2262–2269).
- primeshim does not implement it at all — it is a weak "log and return 0" stub (refs/primeshim/src/syscall_stubs.c:715), as are `CreateVirtualLCD`/`SetActiveLCD`/`SelectLCDObject` (syscall_stubs.c:141, 145, 151). **primeshim models exactly one pane** (one static `LCD_MAGIC` + one framebuffer, lcd_device.c:60–74, lcd_pc.c:31–33) and therefore contributes no pane-layout evidence; primeu2 is the pane reference.
- "How it is honoured": in both references it is *not* honoured beyond remembering the flag; no allocation, no stride change, no second pane. P3 can implement it as remembered state with primeu2's return convention and be at parity with both references; the field can be revisited in P7 (REA on `HPPrime.exe`, spec §8.9) if the real semantics matter.

### 2.4 Evidence quality — what P3 can build on, and the honest caveat

The pane-layout claim rests on primeu2, which is an HLE *re-implementation* rather than a trace of the real allocator. Its `GuestLCD` header and the `[LCD_MAGIC][palette][pixels]` conventions are explicitly reverse-engineered from the real OS (svc_gdi.cpp:241–262 with the 0x100 static_assert; refs/primeu2/docs/kernel-analysis.en.md:52, 103), and the real OS's dynamic memory is the kernel heap behind `lmalloc` (refs/primeu2/docs/kernel-analysis.en.md:15, 47), so a single-`lmalloc`-block pane is the consistent reading. But the exact `0x114 + bufSize + stride` sizing is primeu2's choice, not measured OS behaviour. P3 should therefore treat §2.1 as the **ported contract** (cite `refs/primeu2/PrimU/svc_gdi.cpp:1999–2051`), keep the layout data-driven (all offsets derived from `sizeof(LCD_MAGIC)` and the header size, not magic numbers duplicated), and leave a P7 task to confirm the real `CreateVirtualLCD` allocation size from `HPPrime.exe`'s SDKLIB or the firmware disassembly.

Mapping onto prime-core's existing machinery: the emulator already has the allocator the spec means by "the same allocator" (spec:240–241) — `lmalloc` (0x10037) hands out 8-byte-aligned zeroed blocks from a 4 MB bump arena in DRAM below the firmware stack (`crates/prime-core/src/svc.rs:263–266, 623–634, 1532–1545` (14a820e), doc at 133). One pane costs 0x114 + 1280·240 + 1280 = 308 892 bytes, comfortably inside the arena; `GetActiveLCD`'s cell is one more 4-byte (min 8) allocation. The `SetActiveLCD`/`SelectLCDObject` rebind semantics need no allocator changes at all.

---

## 3. The pixel path

### 3.1 What each reference implements

- **primeshim implements only the surface, not the pixels.** `SetPixel`/`GetPixel` are unimplemented weak stubs (syscall_stubs.c:117–118) — the firmware's *own* GDI code does the pixel drawing, natively, through the pointer it got from `GetActiveLCD`. What primeshim does implement: `SDKLIB_ClearScreen` memsets the active framebuffer — the shadow buffer (`320*240*sizeof(buffer_pixel_t)` bytes) or the hardware VRAM in zero-copy mode (lcd_device.c:458–470; lcd_pc.c:191–194 zeroes `PRIMESHIM_FRAMEBUFFER_BYTES`) — and `GetActiveLCD` hands out the pointer (§1.3).
- **primeu2 implements the pixel path as HLE on the active pane:**
  - `SetPixel(x=r0, y=r1, color=r2)` → `PutPixelClipped` into the active surface, storing `0xFF000000 | (color & 0x00FFFFFF)`; returns the same value (svc_gdi.cpp:1469–1477; the clip+store at 476–483).
  - `GetPixel(x=r0, y=r1)` → `fb[y*stridePx + x] & 0x00FFFFFF`, 0 when out of bounds (svc_gdi.cpp:1459–1467).
  - `ClearScreen(mode=r0)` → fills the **clip rect** of the active surface with `bkColor` when mode==0 else `fgColor`, via `FillRectInternal` (svc_gdi.cpp:1715–1722, 524–540).
  - "Active surface" = the active pane's `window1_bufferstart` buffer: `GetActiveSurface` resolves the active handle → magic → pixels, falling back to the real pane (svc_gdi.cpp:440–474 via `GetMagicPixelData` 426–437).
  - The real firmware's own `SetPixel` at `0x3003019C` stores the same `0xFF000000 | (color & 0x00FFFFFF)` (refs/primeu2/docs/kernel-analysis.en.md:103) — primeu2's HLE matches the firmware, so it is safe to copy.

### 3.2 Pixel format and stride

- 32bpp, pixel **value** `0xFFrrggbb`; in little-endian guest memory the bytes are **B, G, R, 0xFF** (refs/primeu2/docs/kernel-analysis.en.md:103). Corroborated by primeshim's RGB565 conversion reading `r=(s>>16), g=(s>>8), b=s` (lcd_device.c:717–721) and by primeu2's UI reading bytes as b,g,r at `i*4` (LCD.cpp:455–465).
- Stride: 320 px = 1280 bytes for the real pane (§1.2); virtual panes carry their own `bytes_per_line`/`unk2_640` (svc_gdi.cpp:2044).
- Geometry bounds (`FillRect`/`ClearSetArea`/`GetImage`) are inclusive; `GetMaxScrX/Y` return 319/239 (svc_gdi.cpp:2310–2312; kernel-analysis.en.md:103).

### 3.3 What this implies for a headless pixel path

Everything the pixel path touches is **guest RAM at a service-known address**. A CLI test needs no browser and no canvas:

1. Boot, let the OS reach the display services (or drive the SVCs directly through `svc::invoke`-level seams as the existing prime-core tests do).
2. Draw through the services — `ClearScreen`, then `SetPixel` at known coordinates (or let the firmware's own GDI draw once `GetActiveLCD` has handed it `window1_bufferstart`).
3. Read guest memory at the address the services returned and compare bytes — the pattern, the `0xFF000000|color` alpha rule, the 1280-byte stride are all checkable; `GetPixel` round-trips the same value `SetPixel` stored.
4. Hash-compare the same window after a `prime_fb_blit` — this is exactly the spec's P3 test ("draw a known pattern through the service calls, blit, compare the hash", spec:247–249).

prime-core's current display state is only `lcd_on`/`contrast` bookkeeping (svc.rs:1508–1522 (14a820e)) — there is no LCD_MAGIC, no framebuffer, and no pixel services yet; the numbers 0x1006F–0x10095 and 0x102C5 are already in the name table (svc.rs:1840–1861 (14a820e)), matching refs/primeshim/tools/interruptmap.txt:112–150, 710 and refs/primeu2/PrimU/interrupts.h:117–152, 715.

---

## 4. The wasm blit ABI (baseline 14a820e) — what P3 wiring must keep

### 4.1 The existing contract

From `git show 14a820e:crates/prime-wasm/src/lib.rs`:

- **`prime_fb_blit(addr: u32, format: u32, stride: u32, w: u32, h: u32) -> u32`** (lib.rs:571; doc 560–569). Returns `0` ok, `1` window outside RAM, `2` no machine, `3` unsupported format/geometry. `w/h` must be 1..=320/240 (lib.rs:57–58, 575–577). `format`: **0 = RGB565 little-endian, 1 = RGBA8888** (lib.rs:53–55). `stride` is bytes per row; 0 means tightly packed `w*bpp`; `stride < w*bpp` is error 3 (lib.rs:583–587). The window is `stride*(h-1) + w*bpp` bytes at `addr`, which must lie inside `[bus.base, base+ram.len)` (lib.rs:588–596).
- **Conversion happens in Rust** into `state().fb`, a `w*h*4` RGBA byte buffer (lib.rs:601); the host wraps it in `ImageData` (lib.rs:32–36).
- **RGB565 path**: `r=(px>>11)&0x1f`, `g=(px>>5)&0x3f`, `b=px&0x1f` scaled to 0..255 (lib.rs:608–614). **RGBA8888 path**: `(r,g,b) = (src[i], src[i+1], src[i+2])`, alpha forced 255 (lib.rs:615–620).
- Companion exports: `prime_fb_w/h` (520/526), `prime_fb_ptr` (532), `prime_fb_len` (537), `prime_fb_version` (544 — increments **only** when the source hash or geometry changed, 624–627), `prime_fb_hash` (FNV-1a of the source window, 550/598), `prime_fb_addr` (556, the last blit's address).
- Web-side contract: `FB_FORMAT = { rgb565: 0, rgba8888: 1 }` (web/machine.js:27 (14a820e)), `setFramebuffer({addr, format, stride=0, width=320, height=240})` → `blit()` calls `prime_fb_blit` (machine.js:253, 267–271); `verify.mjs` asserts: RGB565 blit inside RAM succeeds, an identical frame does **not** bump `prime_fb_version`, outside-RAM and below-base addresses are rejected, RGBA8888 blit succeeds, 60 fps conversion budget (web/verify.mjs:176–202 (14a820e)). The README documents the exports and states the current address "is a guess until the OS writes it" (web/README.md:126–138, 163 (14a820e)) — that guess is what P3 replaces (spec:244–246).

### 4.2 The byte-order wrinkle P3 must handle explicitly

The ABI's format 1 reads source bytes as **R,G,B,X** (lib.rs:615), but the OS framebuffer stores **B,G,R,X** (little-endian `0xFFrrggbb`, §3.2). Pointing format 1 straight at `window1_bufferstart` would display red and blue swapped. The spec's P3 gate requires "the frame matches the reference capture in shape and palette" (spec:321), so the channel order must be right by the end of P3.

### 4.3 What the P3 wiring must keep (the additive-ABI rules)

Per spec §8.8: "The ABI grows only additively; existing exports keep their meaning so `web/verify.mjs` stays the contract test it is today" (spec:282–283). Concretely:

1. **Every existing export keeps its exact signature and meaning** — `prime_fb_blit` parameter order/units, the `0/1/2/3` status codes, format codes `0` and `1` with their current byte interpretation, the tight-stride default, the 320×240 cap, `fb_version`'s bump-only-on-change semantics, `fb_hash`'s FNV-1a-of-source-window definition, `fb_addr`'s last-blit meaning. `verify.mjs` (176–202) must stay green unchanged.
2. **The channel-order fix is additive**: reserve a *new* format value (e.g. `2 = BGRA8888`, reading source bytes as b,g,r,x) rather than redefining format 1. Existing format 0/1 behaviour is frozen by the contract test.
3. **The P3 wiring itself**: the page reads the pane geometry from the service-returned `LCD_MAGIC` and calls `prime_fb_blit(window1_bufferstart, format, bytes_per_line /* 1280 */, x_res /* 320 */, y_res /* 240 */)`. `verify.mjs` then asserts the blit address equals the `window1_bufferstart` the services returned (spec:247–249) — `prime_fb_addr()` exists for exactly that assertion (lib.rs:556).
4. **The RAM scan stays**, relabelled as a diagnostic, not the primary control (spec:245–246): `prime_scan_*` exports and the "unverified raw RAM window" badge wording change in *presentation* only; no scan export's meaning changes.
5. Nothing about the scan or blit may become non-deterministic: the blit is a pure RAM→RGBA conversion (lib.rs:597–633), which is what keeps the P3 framebuffer hash usable as a replay-oracle field (spec §8.8: two runs with the same feed are byte-identical).

---

## 5. Answers for the P3 plan

1. **LCD_MAGIC** (0x14 bytes, both refs agree): `+0x00 u16 SomeVal=0x5850` (validity tag, checked at svc_gdi.cpp:392), `+0x02 u16 x_res=320`, `+0x04 u16 y_res=240`, `+0x06 u16 pixel_bits=32`, `+0x08 u16 bytes_per_line=1280`, `+0x0A u16 brightness_level=2`, `+0x0C u32 unk1_0=8`, `+0x10 u32 window1_bufferstart=` VA of the pane's 320×240×4 pixel buffer. `SDKLIB_GetActiveLCD` (0x1008D) returns a **pointer to a 4-byte guest cell** whose content is the active pane's magic VA (LCD_MAGIC** — deref once); the magic plus its pixel buffer is what the emulator must put in guest RAM.
2. **Panes are ONE allocation per pane, buffer at an offset — not separate allocations.** Virtual pane block: `[0x100 GuestLCD header][0x14 LCD_MAGIC][stride*h pixels][one stride-sized second region]`, one allocation, pixels at +0x114, `secondBufferStart = window1_bufferstart + bufferSize` (svc_gdi.cpp:2012–2047). The real pane is one allocation too (the LCD object embeds magic and buffer; LCD.cpp:187–191, LCD.h:46–47); the only separate allocation is the 4-byte GetActiveLCD cell. `SetActiveLCD`/`SelectLCDObject`/`SetDCObject` rebind pointers and clip rects and never allocate (svc_gdi.cpp:1980–1997, 2252–2256, 2184–2250). `SetSupportDoubleLCD` is remembered state only — no layout effect, never read after being set, returns 0 for flag −1 else 0xFFFFFFFF (svc_gdi.cpp:2271–2276, 308). primeshim has a single pane and stubs all of these (syscall_stubs.c:141, 145, 151, 715), so primeu2 is the pane reference; the block layout is a ported contract (cite svc_gdi.cpp:1999–2051), with P7 left to confirm the real OS's allocation size.
3. **Pixel path**: `ClearScreen(mode)` fills the active pane's clip rect with bk/fg colour; `SetPixel(x,y,color)` writes `0xFF000000|color&0xFFFFFF` at `fb[y*stride+x]` of the active pane's `window1_bufferstart` buffer; `GetPixel(x,y)` reads it back masked to 24 bits (svc_gdi.cpp:1459–1477, 1715–1722; the real firmware's SetPixel does the same, kernel-analysis.en.md:103). primeshim implements only the surface (ClearScreen + GetActiveLCD) and lets the firmware draw natively (syscall_stubs.c:117–118). Because every pixel the path touches is guest RAM at a service-known address, the P3 test is fully headless: draw through the SVCs, read/hash `window1_bufferstart`, compare — then reuse the same hash after `prime_fb_blit` (spec:247–249).
4. **Wasm blit**: keep every existing export's meaning (additive ABI, spec:282–283); `prime_fb_blit(addr, format, stride, w, h)` statuses 0–3, format 0=RGB565-LE/1=RGBA8888, stride 0=tight, cap 320×240, conversion in Rust, `fb_version` bumps only on change, `fb_addr`/`fb_hash` for the assertion (lib.rs (14a820e):53–58, 520–558, 571–633). P3 wires the page to blit `(window1_bufferstart, bytes_per_line=1280, 320, 240)` and `verify.mjs` asserts blit addr == the service-returned `window1_bufferstart` (spec:247–249). One additive change is required: the OS buffer's byte order is B,G,R,X while format 1 assumes R,G,B,X (lib.rs:615 vs kernel-analysis.en.md:103) — add a new format code (e.g. 2 = BGRA8888) rather than redefining 1; the RAM scan stays a labelled diagnostic (spec:245–246).

**SVC numbers and reference signatures for the P3 service set** (refs/primeshim/tools/interruptmap.txt:112–150, 710; refs/primeu2/PrimU/interrupts.h:117–152, 715 — identical):

| number | service | signature / behaviour (primeu2 unless noted) |
|---|---|---|
| 0x1006F | GetPixel | `(x, y) → fb[y*stride+x] & 0xFFFFFF` (svc_gdi.cpp:1459) |
| 0x10070 | SetPixel | `(x, y, color) → writes 0xFF000000|color, returns it` (svc_gdi.cpp:1469) |
| 0x1007E | ClearScreen | `(mode) → fill active clip rect with bk (mode 0) / fg color` (svc_gdi.cpp:1715) |
| 0x10084 | GetRealLCD | `() → real handle` (svc_gdi.cpp:1965) |
| 0x10085 | SetToRealLCD | `(copy) → active = real; optional virtual→real blit` (svc_gdi.cpp:2075) |
| 0x10086 | SetToVirtualLCD | `(vlcd, copy) → prev virtual; active = vlcd; optional real→virtual blit` (svc_gdi.cpp:2099) |
| 0x10087 | CreateVirtualLCD | `(w, h, stride) → one block: 0x100 header + 0x14 magic + stride*h pixels + stride second` (svc_gdi.cpp:1999) |
| 0x10088 | DeleteVirtualLCD | `(vp) → free, restore real if active` (svc_gdi.cpp:2053) |
| 0x10089 | _BitBlt | `(dstVp, dx, dy, w, h, srcVp, sx, sy, rop) → BlitSurface` (svc_gdi.cpp:2278–2296) |
| 0x1008B | SetActiveLCD | `(lcd) → prev active; rebind + clip reset, no alloc` (svc_gdi.cpp:1980) |
| 0x1008C | SetRealLCD | `(lcd) → prev real handle` (svc_gdi.cpp:1971) |
| 0x1008D | GetActiveLCD | `() → &cell; *cell = active magic VA` (svc_system.cpp:125, LCD.cpp:193–197) |
| 0x1008E | CreateCompatibleLCD | `(src) → header-only object (0x100), no pixels` (svc_gdi.cpp:2130) |
| 0x10090 | DeleteLCD | `(vp) → free, return 1` (svc_gdi.cpp:2162) |
| 0x10091 | SelectLCDObject | `(lcd, obj) → 0 if obj==0 else SetDCObject` (svc_gdi.cpp:2252) |
| 0x10092 | DeleteLCDObject | `(obj) → free` (svc_gdi.cpp:2258) |
| 0x10093 | SetDCObject | `(lcd, obj) → rebind lcd->lcdMagicPtr, recompute bufferSize/secondBufferStart` (svc_gdi.cpp:2184) |
| 0x10094 | GetWindowSize | `(x0,y0,x1,y1) → w*h*4 + sizeof(LCD_MAGIC)` (svc_gdi.cpp:2300) |
| 0x102C5 | SetSupportDoubleLCD | `(flag) → 0 if flag==-1 else 0xFFFFFFFF; flag stored, never read` (svc_gdi.cpp:2271) |
| 0x10029/2A/2B | LCDOn/LCDOff/CheckLCDOn | already implemented in prime-core (svc.rs:1514–1522 (14a820e)) |

**Where the allocations land in our emulator**: the existing `lmalloc` bump arena in DRAM (`crates/prime-core/src/svc.rs:263–266, 623–634` (14a820e)) is "the same allocator" of spec:240–241 — one pane (≈308.9 KB) and the 4-byte cell fit with room to spare, and every address it hands out is already inside the blit's valid RAM window (lib.rs:589–596), so `verify.mjs`'s address assertion needs no ABI change.
