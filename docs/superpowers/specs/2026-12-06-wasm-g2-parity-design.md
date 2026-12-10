# Design — HP Prime G2 parity in the wasm emulator

Date: 2026-12-06
Status: P0–P5 work in the CLI core and in the page as of 2026-12-10; P6 is open (no
unimplemented service was reached in the runs made, but the sweep was not systematic).
Current state: `docs/evidence/2026-12-10-boot-to-home.md`. Section 2 below is the older
2026-12-06 measurement; its "home UI" was the first-run screen.

Decisions taken with the project owner:

1. **Scope** — parity with PrimeShim, the long game: the firmware runs unbounded, draws,
   answers keys and reads its files, in the CLI and in wasm.
2. **Ambition** — parity first, then exceed it: P1–P6 reproduce the reference (including
   the services it answers with a bare `0`), and P7 replaces those with real semantics.
3. **Workspace** — the Disk A:/C: content is committed under `workspace/` so the parity
   gate is reproducible off one machine.
4. **Reference** — the installed official Virtual Calculator
   (`C:\Program Files\HP\HP Prime Virtual Calculator\HPPrime.exe`) is the visual
   authority for "booted", and its x86 build of the same service layer is the evidence
   source for P7.
5. **Repository** — one git repository, already created, with this document in
   `docs/superpowers/specs/`.

## 1. Intent

`prime-core` is a real ARMv7-A/Thumb-2 interpreter that boots the shipped HP Prime OS
`15270` ELF and executes millions of its instructions without a decode error. What it
does *not* have is enough of the firmware's service and peripheral contract to let the
OS finish starting. The goal is for the emulator to run the firmware the way PrimeShim
does — an unbounded run that boots to the OS, draws, answers keys, opens files and
resources — and to expose that same machine in the browser, where the LCD shows the
framebuffer the OS itself points at.

Why this shape: PrimeShim and PrimeU2 already encode the ABI knowledge (PrimeShim as
source-available C, PrimeU2 as a second implementation with wider HLE coverage). The
interpreter is done. The remaining work is a contract to be reimplemented, tested and
*measured*, not an open research problem.

## 2. What the machine does today

Measured after P3 + the follow-ups batch (2026-12-06) with the in-tree CLI on
`firmware/armfir-2025-15270.elf`, **strict** (no `--lenient`), bare boot (no
workspace attached, default feed, timer ratio 80). The numbers come from
`cargo run --offline --release -q -p prime-cli -- firmware/armfir-2025-15270.elf --steps 10000000 --hle-report`
and its companion budgets below; the full record, including the run
configuration, the census, the before/after measurements and the re-baselined
pins, is `docs/evidence/2026-12-06-followups-batch.md` (the P3 close:
`docs/evidence/2026-12-06-p3-display.md`):

| signal | value |
| --- | --- |
| instructions at 10,000,000 steps | 10,000,000 executed, **0 undecoded**, no fault (pc `0x306aa5ac`, arm, mid-way through a bounded 7-instruction fill loop — 8 complete cycles in the last 64 instructions: the boot is **drawing**, not stuck; the P3 close stopped 2 instructions earlier, at the loop head `0x306aa5a4` — the device table's real answers shift the stream slightly) |
| time | the timer block ticks by executed instructions: the firmware arms it at **step 389,045** (P2: 81,808 — the display-init path runs first), so ticks = (steps − 389,045) ÷ 80 — **120,136 ticks at 10M**, deliveries at the 13,040-step cadence, **0 suppressed**; `InterruptDone` ×738 at 10M = the ISR's per-delivery calls |
| where it ends | the P2 block is **gone**: the never-set event wait (`0x341c20f0`, 7,798 timeout waits at P2) is no longer reached — the display path (`GetActiveLCD` ×3 first at `0x307fc350`) unlocked the boot past it, and the run ends on the budget **inside the same bounded fill loop (head `0x306aa5a4`, stop pc `0x306aa5ac` at this tree)**, with **0 blocked waits reported at 10M** |
| services in 10M steps | 2,150 retired, **40 distinct**; busiest `InterruptDone` (0x10021) ×738 = **34%**; `lmalloc` ×726, `_lfree` ×244, `_wmkdir` ×185, `__wfopen` ×74; `DeviceIoControl` ×5 and `CloseHandle` ×3 answer the follow-ups `\\?\` device table (P3: ×4 / ×1 answering 0 — the real answers are the +4 retired SVCs); `OSCreateThread` ×1 at `0x307fbcb4` — the scheduler door is open |
| MMIO | **0 distinct unmapped addresses** — the timer block (`0x51000008`, `0x5100003c`, `0x51000040`) is mapped device traffic, 111 reads at 10M (P3: 110 — one more timer poll in the shifted stream) |
| device writes | `0x5100003c = 0xa2`, `0x51000008 = 0x0060_0000` then `0x0050_0000` — the timer config (the bring-up moved past the P2 200k-step test window; the timer test now drives the arm directly) |
| gate line (`--hle-report`) | parity gate: **40 reached, 7 unimplemented, 24 ported, 8 invented, 1 derived** (P3: 40/9/22/8/1, P2: 41/10/22/9/0 — `GetActiveLCD` the first `Derived`-from-firmware service; the follow-ups batch's `\\?\` device table moved `DeviceIoControl` and `CloseHandle` from `Unimplemented` to `Ported`) |
| wasm | `node web/verify.mjs` **40/40** on both containers — the pane check pins **`window1_bufferstart 0x335c230c` (LCD_MAGIC `0x335c22f8`, 320×240, stride 1280) from `GetActiveLCD`**, the delivery constant **N = 123 at the 2M budget** in native and wasm alike, 95,136 ticks / 583 delivered at the 8M wasm budget, 0 blocks |

Read plainly: the clock ticks, the framebuffer is real — the OS's own GDI
paints the home UI into the pane (`LCD_MAGIC` handed out through the
`GetActiveLCD` cell), and the page blits exactly that buffer through the
additive `BGRA8888` format, no guessed address anywhere. The P2 event-wait
block is gone; the boot ends drawing. The remaining `Unimplemented` set is
file/profile/system housekeeping (7 services, P6 — the device housekeeping
left it with the follow-ups batch's `\\?\` table), and the next wall is input
(P4): `GetEvent` is now the scheduler block §8.6 predicted, with
`OSCreateThread` already reached and `SWP`/`SWPB` decoded.

## 3. Goals

1. The firmware runs **indefinitely** in `prime-cli` and in wasm — no fault, no spin
   that is merely a step budget, no "stops at". "Indefinitely" is measured, not
   asserted: a 10⁸-instruction run with a stable service mix.
2. Boot reaches the OS's own drawing path, and the LCD services return a real
   `LCD_MAGIC` whose framebuffer is guest RAM the page blits — no guessed address, no
   invented pixels.
3. Every service the firmware actually calls is **implemented and pinned by a test**,
   or is *explicitly* recorded as unimplemented with the reference that explains it.
   Coverage is reported by the emulator, per boot.
4. Keys reach the OS through the device interface it opens, and the OS reacts.
5. Files, resources and programs behave as under PrimeShim: the virtual `A:`/`C:`
   drives, `_wfindfirst`/`_wfindnext`, INI access, program/application loading.
6. Determinism: the same image and the same input schedule produce the same pc,
   service sequence and framebuffer hash in the CLI, in tests and in the browser.

## 4. Non-goals

- USB HID, power-off, battery, and the physical panel's DRM path (PrimeShim's
  `usbdhid.c`, `lcd_device.c`): they are host concerns with no browser meaning.
- Modelling SoC peripherals the firmware never touches (DRAM controller, GPU, crypto).
- Cycle accuracy, cache modelling, or floating point (the firmware is soft-float ARMv5TE
  EABI; the interpreter needs no FPU).
- Running the *update image* (`HPPrime_OS.img`) past its loader. It stays a second
  selectable container, not a target.
- Native (non-wasm) packaging, installers, release engineering.

## 5. Anti-goals

What would make this a failure even if the page looked right:

- **Pixels that do not come from the OS.** No screenshot fallbacks, no "if the
  framebuffer looks empty, show the skin's placeholder text as if it were output".
- **A spin hidden by a budget.** A run that "completes" because `--steps` ran out is a
  failure, not a pass, and must not be reported as parity.
- **Coverage by count instead of contract.** A service returning 0 to make it stop
  being called is not implemented; the return shape has to match the reference.
- **Unreproducible evidence.** No number lands in a doc without the command, the image
  hash and the date that produced it.

## 6. Constraints

- Rust 1.100, `wasm32-unknown-unknown`, offline builds; no new dependencies without a
  reason that survives review (the crate currently has none).
- Node ≥ 22 for `web/verify.mjs` and `web/page-check.mjs`.
- `refs/primeshim` and `refs/primeu2` are **read-only**: a difference between our
  behaviour and theirs is recorded, never patched away in the clone.
- The core owns no wall clock and no host I/O: time advances by executed instructions
  and every host interaction crosses an explicit ABI.
- The frozen wasm artifact (`web/prime_wasm.wasm`, git-ignored; the current pin
  is sha256 `bbe0860f…`, 193,789 B) is re-baselined only deliberately, by a
  phase that rebuilds it with `tools/build-web.sh` and updates the pin in
  `web/README.md`'s "Freeze pin" section in the same commit (P0's census and
  Task 9's post-P1 re-baseline each did exactly that).
- Repository holds text, the 7.85 MB ELF and the committed `workspace/` Disk A/C tree;
  installers, the update image and extracted shared objects stay ignored and hashed
  (`firmware/SHA256SUMS`).
- Gates run **strict** (`prime-run` without `--lenient`). Lenient skips undecodable words,
  which is the hidden gap §5 forbids; it stays a diagnostic flag, never a gate.
- The reference for what the OS looks like is the installed official build at
  `C:\Program Files\HP\HP Prime Virtual Calculator\HPPrime.exe` (x86-64, 2026-09-09).
  It is an *app-level* authority: same OS, different architecture. It cannot be an
  instruction-level oracle, but it fixes what a boot looks like and its x86 build of the
  service layer is static evidence for return shapes (§8.9, P7).

## 7. Approaches considered

| | Approach | Trade-off | Decision |
| --- | --- | --- | --- |
| A | Port the contracts from PrimeShim's C in the order the firmware demands them, measuring each step in the CLI | Fastest honest path; the reference is source-available but **not complete** — about 74 of 742 numbers are real, the rest are `return 0` weak stubs — so "port" means reproduce the effect and record which effects are inventions | **chosen** |
| B | Interop with PrimeU2 (replay identical service sequences, diff returns) | Cheap oracle for semantics; its own coverage is unverified and its architecture differs | used as a *second opinion*, never as the design |
| C | Model the real peripherals and IRQ controller first, stay a faithful machine | The LCD path is an SVC struct, not MMIO, so purity draws nothing; months of SoC modelling the firmware never reads | rejected for display, adopted **only** where the firmware genuinely uses MMIO (`0x51000000` timer, IRQ delivery) |

The owner chose A for the whole parity effort, with B as a cross-check. C's useful part
is a single subsystem (time/interrupts), not the plan.

## 8. Design

### 8.1 Workspace (built in this session)

```
crates/prime-core   bus, cpu, soc, svc, loader
crates/prime-cli    prime-run — headless runs, wall reports, evidence, --feed
crates/prime-wasm   the browser ABI
web/                page, panels, headless checks
firmware/           one copy per container + SHA256SUMS + provenance
workspace/          the committed Disk A:/C: tree the VFS serves (P0)
refs/               PrimeShim + PrimeU2 clones, pinned, ignored
analysis/           REA evidence, split by subject
docs/               evidence dumps + reference captures, specs, plans
tools/build-web.sh  build wasm, copy to web/, print sha256
```

### 8.2 The service layer is the unit of work

Every step of this project is "another slice of the contract works". So the contract
gets a first-class report instead of a doc comment:

- `prime-core` keeps a table of all 742 service numbers from
  `refs/primeshim/tools/interruptmap.txt`, each with a `ServiceState`:
  `Derived { evidence }` (real semantics, from disassembly or the x86 build) |
  `Ported { reference }` (reproduces PrimeShim's effect, including a documented
  `return 0`) | `Invented { reference }` (reproduces data the reference fabricates, e.g.
  the hand-built 152-byte process struct) | `Unimplemented { reason }` | `Unreached`.
- The existing `ServiceUse` report grows into `--hle-report`: for each number called,
  the symbol, the count, the state, and — for stubs — the PrimeShim file and function
  that defines the real behaviour.
- wasm exposes the same report (`prime_hle_*`) so the page's machine panel can show
  coverage for the boot it just ran.
- Parity gate: **no `Unimplemented` among the services the firmware reaches** over a
  10⁸-step run, with the `Ported`/`Invented` distribution printed — those are exactly the
  places where the OS behaves only as well as PrimeShim does. The reachable universe is
  not 742: the app issues 78 distinct SDKLIB services and no KRNLLIB ones. The "exceed"
  phase (P7) is measured by converting `Ported`-because-bare-0 into `Derived`.

A service reaches `Ported`/`Derived` only with: the reference or evidence cited, the
return shape asserted in a test, and a fixed input/output case. Anything else stays
`Unimplemented` and visible.

### 8.3 Files and resources

The current wall is `__wfindnext` at 82% of calls, with `GetCurrentPathA`,
`FindResourceW`, `LoadLibraryA` and `GetModuleFileNameA` around it: the OS is resolving
its own module and scanning a directory for resources. Design:

- An **in-memory DOS-like VFS** inside `prime-core`, seeded from a workspace image (the
  content of PrimeShim's `runtime/prime_data`, `A:`/`C:`), with DOS 8.3 names — the
  name-split helper already exists in `svc.rs`.
- `_wfindfirst`/`_wfindnext` are stateful handles over a snapshot of a directory:
  enumeration terminates, and a fresh scan starts where the last one left off.
- `CreateFile`/`CreateFileA`/`CloseFile` route through the same VFS; the guest device
  registry (PrimeShim `device.c`) handles device names, filesystem paths go to the VFS.
- Resource calls (`FindResourceW`, `LoadLibraryA`, `GetModuleFileNameA`,
  `GetApplicationHeadInfoA`) answer from the **loaded image itself** — the ELF header,
  segment table and the firmware's own resource blob — not from invented data.
- Tests: enumeration of a seeded directory returns every entry exactly once and then
  "no more"; a resource lookup for a known offset matches bytes read out of the image.

### 8.4 Time and interrupts

- A deterministic timer behind `0x51000000` following PrimeShim `timer.c`: a register
  block whose counter advances by *executed instructions* (a fixed ratio, exposed as
  `--ticks-per-step`), not by host time. IRQ raised through a virtual controller when
  the firmware enables it (`InterruptInitialize`/`InterruptEnable`, already recorded in
  `svc.rs`).
- Delivery follows the reference, not the ARM ARM: `InterruptInitialize` stores `fn` and
  the timer calls it as an ordinary function in the interrupted thread's context. That is
  what the firmware demonstrably runs under (it boots under PrimeShim), so parity means
  callback delivery — no IRQ-mode exception entry, no vector fetch. The divergence to
  watch: PrimeShim ignores masks, so it can fire inside a critical section. We honour the
  firmware's mask state and report a suppressed delivery, because a callback inside a
  critical section is a bug we can see rather than inherit.
- Same code path in wasm: the page's Run loop supplies the step budget; nothing reads
  `Date.now()` inside the core. The browser's "wall clock" panel stays a host-side
  measurement.
- Tests: a timer interrupt at a fixed step count is delivered at exactly that step on
  both native and wasm; a stub handler is entered once per tick.

### 8.5 Threads and events

The firmware is multi-threaded (`OSCreateThread`, semaphores, events, message queues,
critical sections — the descriptor magics are already modelled from PrimeU2). One CPU,
so:

- Each guest thread is a **coroutine**: saved r0–r15, cpsr and mode bank, plus its
  ownership of the HLE objects.
- Stack: the guest supplies it when its ABI carries one (the four-argument form noted in
  `svc.rs` has a requested size at `+0x24`); otherwise the emulator allocates from a DRAM
  arena with a guard word, and the choice is recorded in the run report. Getting this
  wrong is memory corruption against the bump arena, so the ABI is read off the gate
  before any scheduler work starts.
- Preemption exists, but only at **tick granularity**: a switch can happen at a timer
  tick or an explicit yield, never mid-instruction and never at a random point. That is a
  deliberate divergence from PrimeShim's Linux preemption, and it is what makes §8.8
  possible — every switching point is a step number the feed can reproduce.
- `OSWaitEvent`/`OSWaitSemaphore`/`OSSleep`/`OSExitThread` yield to the scheduler; the
  scheduler picks by priority then round-robin, deterministic and recorded.
- A wait that can never be satisfied is a **reported block**, not a spin: the run
  report names the thread, the object and the waiter, and the step budget stops being
  how we find out.
- Tests: two threads ping-pong in a fixed order; a semaphore wait releases at the exact
  step the other thread posts; a deadlock is reported as a block, not a timeout.

### 8.6 Display

- `SDKLIB_GetActiveLCD` (0x1008D) returns a real `LCD_MAGIC` in guest RAM (320×240,
  32 bpp, `bytes_per_line` 1280, `window1_bufferstart` → a 320×240×4 framebuffer the
  emulator allocates in DRAM). `SetActiveLCD`/`SelectLCDObject`/`CreateVirtualLCD`
  switch panes over the same allocator.
- `SDKLIB_ClearScreen`/`SetPixel`/`GetPixel` operate on the active pane, so the pixel
  path is testable without the browser.
- The wasm ABI's existing blit (`prime_fb_blit`, `format` 1 = RGBA8888) points at that
  buffer; the page stops offering a *guessed* address as the primary control. The RAM
  scan stays as a diagnostic, labelled as such.
- Test: draw a known pattern through the service calls, blit, compare the hash; the
  page's `verify.mjs` asserts the blit address equals the `window1_bufferstart` the
  services returned.

### 8.7 Input

The guest-facing input contract is not a device it opens — it is `SDKLIB_GetEvent`
(0x10058) over an event queue, fed with `UI_EVENT_TYPE_KEY_BATCH` / `KEY` / `KEY_UP`
packets (`refs/primeshim/include/ui.h`). `keyboard.c` in the reference is the host-side
`/dev/input` reader and is out of scope.

- The page's matrix state (`prime_key_down`/`up`) becomes a producer into that queue,
  with press/release timestamps in ticks.
- Blocking semantics: the reference blocks on a condition with a timeout to the next
  second and synthesises a 1 Hz `UI_EVENT_TYPE_INDICATOR_TIMER` when idle. Parity means
  we reproduce that heartbeat (the OS uses it to refresh clock/status), with the timeout
  counted in ticks so it is deterministic: the calling thread blocks, the tick handler
  makes it runnable, and if the queue is still empty the call returns the indicator event.
- This makes `GetEvent` a scheduler block from P3 onward, not P5: the phase order in §9
  reflects that.
- Test: a synthetic press turns into the same packet sequence the reference hands the OS,
  and the OS's own state changes; an idle second produces exactly one indicator event.

### 8.8 Determinism and the wasm boundary

- Feed order is part of the input, and the feed is versioned, because a field added
  later invalidates every recorded hash:
  `feed_version`, image hash, workspace image hash (Disk A/C), timer configuration
  (`--ticks-per-step`), key events with tick stamps, step budget, and the machine
  identity the reference reads from the host: RTC epoch (`GetSysTime`), master
  ID/serial (`GetMasterIDInfo`), free space per drive (`FSGetDiskRoomState`),
  `GetCurrentPathA`'s string. Defaults are fixed constants taken from the reference's own
  values and the firmware build date, never from the host — the host clock must not reach
  a guest-visible value.
- Two runs with the same feed are byte-identical, in the CLI and in wasm.
- The ABI grows only additively; existing exports keep their meaning so
  `web/verify.mjs` stays the contract test it is today.
- A "replay" file (feed + expected pc/service digest) is what the CLI writes and what
  the tests assert against.

### 8.9 Verification and oracles

- Per phase: the CLI signal (service mix, block report, new services reached) and the
  wasm signal (`verify.mjs`, `page-check.mjs`) must agree — the project's existing
  invariant, kept.
- **Visual reference (P3/P6)**: launch the installed Virtual Calculator
  (`C:\Program Files\HP\HP Prime Virtual Calculator\HPPrime.exe`), capture the boot
  sequence and the home screen, and store the captures with their timestamps under
  `docs/evidence/reference/`. Those are the only artefacts a "booted" claim is compared
  against; without them P3 is only self-consistent (a splash screen would pass).
- **Behavioural oracle — what is actually available.** This host has no `qemu-arm` and no
  WSL distribution, so PrimeShim cannot be executed here: it is a *static* oracle
  (its C and `interruptmap.txt`), plus a runnable one if the owner provisions the ARM
  toolchain (recorded as a task, not a dependency). PrimeU2 needs MSVC, a 1 MB
  `PRIME_OS.ROM` at `0x30000000` and Disk A, and exposes only a GDB stub and a
  CommandServer — no per-service trace — so it is also static. P6's "oracle diff" is
  therefore: cite the reference for each return shape, and diff against the x86 build of
  the same service layer in `HPPrime.exe` (REA-backed, below) rather than against a live
  shim.
- **x86 build as evidence (P7)**: the Virtual Calculator is HP's own port of this OS to
  x86-64, so its `SDKLIB` implementations are the true semantics for the services
  PrimeShim only stubs. Extracting those (REA on `HPPrime.exe`) is the evidence route for
  turning `Ported`-because-bare-0 into `Derived`, and it replaces the unachievable
  "run PrimeShim here" oracle.
- Long-run harness: 10⁸ steps, fixed feed, comparing service histogram, block report and
  framebuffer hash across the CLI and wasm builds.

## 9. Phases and the signal that closes each

| phase | work | closes when |
| --- | --- | --- |
| **P0** baseline & instruments | re-baseline the tree (the frozen wasm is behind it) with **strict** gates; `--hle-report` skeleton over all 742 numbers; versioned `--feed`; commit `workspace/` from PrimeShim's Disk A/C + its hash in the feed; record today's spin as a regression test | the report lists every reached service with a state; the 4M-step regression asserts today's loop; two identical feeds give byte-identical reports |
| **P1** files & resources | VFS over `workspace/`, stateful `_wfindfirst`/`_wfindnext`, `CreateFile`/`CloseFile` routing, module/resource answers read out of the loaded image | the directory scan terminates (no repeated `__wfindnext` flood); the report names the services reached past it |
| **P2** time & delivery | `0x51000000` register block, tick ratio, callback IRQ delivery honouring mask state, blocked-wait reporting | no run ends because the step budget ran out; ticks and deliveries land on the same step in native and wasm |
| **P3** display | `LCD_MAGIC` + LCD services + blit wiring; capture the Virtual Calculator's boot and home screen as the reference | the page draws the OS framebuffer, `verify.mjs` proves the address came from the service, and the frame matches the reference capture in shape and palette |
| **P4** input | `GetEvent` queue, `KEY`/`KEY_UP`/`KEY_BATCH` packets, 1 Hz `INDICATOR_TIMER` with a tick-based timeout (minimal block support) | a key press changes OS state in the CLI and in the page; an idle second yields exactly one indicator event |
| **P5** threads | coroutine scheduler, tick-granular preemption, semaphores/events/message queues, block report | a 10⁸-step multi-thread boot has a stable service mix and no unexplained block |
| **P6** parity | sweep the reached set to zero `Unimplemented`; publish the `Ported`/`Invented` table; re-baseline the wasm artifact and both READMEs; one script that runs every strict gate | `--hle-report` shows 0 `Unimplemented` among reached, the 10⁸-step run is stable, the checkers are green, and the parity table is in the repo |
| **P7** exceed | derive real semantics for the services the reference only stubs, evidence extracted from `HPPrime.exe`'s own SDKLIB (REA) and the firmware's disassembly | each conversion moves a service from `Ported` to `Derived` with a test and a cited evidence id, with no regression in the P6 gate |

P1–P3 are the visible arc (a drawing, key-responding OS in the browser). P4–P6 are what
makes it parity rather than a demo. P7 is the follow-on the owner chose: parity first,
then beat it, same tests.

## 10. Left to the builder

- Exact register layout of the `0x51000000` block and the tick ratio: read from
  `refs/primeshim/src/timer.c` and the firmware's own writes (`0x51000008 = 0x0060_0000`
  then `0x0050_0000`); pick a ratio that makes the OS's own timeouts behave, document it.
- Whether the `0x34600000` read sweep is a DRAM-size model bug or a legitimate scan past
  the image: decide from the disassembly around `0x3069a094` and record the finding.
- How much of `runtime/prime_data` to commit under `workspace/` (all 8.7 MB, or the
  subset the OS actually opens) and whether it is a raw tree; the owner approved
  committing HP's content, so reproducibility wins over repo weight.
- Scheduler tie-breaks inside equal priorities.
- Feed serialisation (JSON vs a compact text form) and how a recorded feed is replayed
  by `prime-run` and by the page.
- Whether `LCD_MAGIC` panes are separate allocations or one buffer with an offset, and
  how `SetSupportDoubleLCD` is honoured.
- The `cmp` disassembly discrepancy in the CLI (`0xe3510000` printed as `cmp r0,#0`;
  `web/disasm.js` gets it right): fix in `prime-cli`'s formatter, with a test.
  **Done** — `239db9a` fixed the CLI formatter (ARM test ops name Rn, `cmp r1,#0`; pinned
  by `arm_test_ops_print_rn_not_rd`) and `45c5581` fixed the Thumb format-2 mnemonic in
  `web/disasm.js`; `thumb_format2_reads_register_from_bits_10_8` pins the CLI side.

## Appendix — services reached after P2

Census at 10M steps, strict, bare boot, 2026-12-06 — 41 distinct, gate line
41 reached / 10 unimplemented / 22 ported / 9 invented / 0 derived. States and
the full table: `docs/evidence/2026-12-06-p2-time-delivery.md`.

```
0x10013 OSEnterCriticalSection x7805    0x10286 _LoadLibraryA x1          0x1004c SetSystemVariable x2
0x10014 OSLeaveCriticalSection x7805    0x10287 _GetModuleFileNameA x1    0x1002f SetAutoPowerOff x1
0x1000e OSWaitForEvent x7798            0x10293 _FindResourceW x1         0x1008d GetActiveLCD x3
0x10037 lmalloc x709                    0x100ef _CloseFile x1              0x10111 _GetPrivateProfileString x1
0x1003a _lfree x229                     0x10297 _FreeLibrary x1           0x10112 _WritePrivateProfileString x3
0x10277 _wmkdir x185                    0x102cb GetApplicationHeadInfoA x1 0x102a7 CreateFile x3
0x10039 lrealloc x59                    0x10038 lcalloc x1                 0x102ac DeviceIoControl x4
0x1026f __wfopen x74                    0x100c5 _afnsplit x1              0x102ad CloseHandle x1
0x10274 __wremove x22                   0x100c6 _afnmerge x1             0x10119 GetCurrentPathA x1
0x10270 _wfindfirst x23                 0x10012 OSInitCriticalSection x3   0x1011a ProgramIsRunningA x3
0x10279 _wchdir x3                      0x1000d OSCreateEvent x2           0x1001e InterruptInitialize x1
0x102a1 WriteComDebugMsg x2             0x10020 InterruptDisable x1        0x10021 InterruptDone x761
0x10000 OSCreateThread x1               0x10029 LCDOn x1                   0x100a5 GetSysTime x1
                                        0x100c1 GetMasterIDInfo x1         0x100ec _OpenFile x2
```

The reached set is P1's unchanged 41 — no service entered or left it; what
moved is the mix (`InterruptDone` ×1 → ×761, the ISR's per-delivery call) and
the provenance (`InterruptInitialize`/`InterruptDisable`/`InterruptDone`
Invented → Ported, P2 Task 3). `__wfindnext` (0x10271) stays absent: 0 calls.
The P1 census it replaced (same 41, `OSWaitForEvent` ×10,818 at 10M, gate
19 ported / 12 invented) is preserved as
`docs/evidence/2026-12-06-boot-after-p1.md`.

## Appendix — services reached after P3

Census at 10M steps, strict, bare boot, 2026-12-06 — 40 distinct (2,150
retired), gate line 40 reached / 7 unimplemented / 24 ported / 8 invented /
1 derived. States and the full table:
`docs/evidence/2026-12-06-followups-batch.md` (the P3 close it moved from:
`docs/evidence/2026-12-06-p3-display.md`).

```
0x10021 InterruptDone x738            0x10013 OSEnterCriticalSection x13   0x102a1 WriteComDebugMsg x2
0x10037 lmalloc x726                 0x10014 OSLeaveCriticalSection x13   0x100ec _OpenFile x2
0x1003a _lfree x244                   0x102ac DeviceIoControl x5         0x10012 OSInitCriticalSection x3
0x10277 _wmkdir x185                  0x1011a ProgramIsRunningA x3       0x1004c SetSystemVariable x3
0x1026f __wfopen x74                  0x1000d OSCreateEvent x2            0x10119 GetCurrentPathA x1
0x10039 lrealloc x59                  0x10112 _WritePrivateProfileString x3  0x10286 _LoadLibraryA x1
0x10270 _wfindfirst x23               0x102a7 CreateFile x3               0x10287 _GetModuleFileNameA x1
0x10274 __wremove x22                 0x10279 _wchdir x3                  0x10293 _FindResourceW x1
                                      0x100ef _CloseFile x1               0x10297 _FreeLibrary x1
0x1008d GetActiveLCD x3 (Derived)     0x102cb GetApplicationHeadInfo x1   0x10038 lcalloc x1
0x10029 LCDOn x1                      0x100c5 _afnsplit x1               0x100c6 _afnmerge x1
0x100a5 GetSysTime x1                 0x100c1 GetMasterIDInfo x1          0x10000 OSCreateThread x1
0x1002f SetAutoPowerOff x1            0x10020 InterruptDisable x1         0x1001e InterruptInitialize x1
0x10111 _GetPrivateProfileString x1   0x102ad CloseHandle x3
```

The reached set moved for the first time since P1: `OSWaitForEvent` (0x1000e)
left it — the display path (`GetActiveLCD` ×3, the first `Derived`-classified
service, from the firmware's own deref at `armfir-2025-15270.elf@0x306056b0`)
replaced the event-wait retry loop — and `OSEnterCriticalSection` fell ×7,805
→ ×13 with it. The timer bring-up moved to step 389,045 (past the P2 200k
test window), `InterruptDone` is the new busiest at 34%, and the LCD family's
fifteen pane arms, the pixel path (`GetPixel`/`SetPixel`/`ClearScreen`/
`_BitBlt`), `CLEAR_SET_AREA` and `FILL_RECT` are implemented but beyond the
boot's 10M reach so far (`Unreached`). The P2 census it replaced is preserved
as `docs/evidence/2026-12-06-p2-time-delivery.md`.

The follow-ups batch (2026-12-06,
`docs/evidence/2026-12-06-followups-batch.md`) kept the reached set at 40 but
moved two rows out of `Unimplemented`: the `\\?\` device table
(ARCH/BACK/BAT/FACTORY/USB) answered the boot's three `CreateFile` calls with
real device handles, so `DeviceIoControl` ×4 → ×5 and `CloseHandle` ×1 → ×3
are `Ported` (9 unimplemented → 7, 22 ported → 24), and the real answers
shifted the boot's later path by +4 retired SVCs (2,146 → 2,150;
`SetSystemVariable` ×2 → ×3 with them — the census rows above are the
follow-ups tree's, measured at `3299957`). Two transcription slips in the P3
version of this table are corrected with them: `OSInitCriticalSection` was
always ×3 (the P3 tree measures it; the old table summed to 2,145 against the
recorded 2,146), and `_WritePrivateProfileString` lost its `String`.

Commands behind the numbers in §2:

```sh
cargo run --offline --release -q -p prime-cli -- \
  firmware/armfir-2025-15270.elf --steps 10000000 --hle-report
./target/release/prime-run.exe firmware/armfir-2025-15270.elf --steps 4000000 --hle-report
node web/verify.mjs --steps=1000000 --chunks=10    # wasm reproduces the CLI pc/service/MMIO/timer counts at 10M
node web/page-check.mjs
```

