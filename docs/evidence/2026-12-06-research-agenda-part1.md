# P4–P7 Research Agenda Findings (Part 1: Threads, Post-Wait Graph, Bus/RAM & Timed-Boot Telemetry)

Date: 2026-12-06  
Fixture: `firmware/armfir-2025-15270.elf` (SHA-256 `156c2a0c04425011a44f387c9eb0d646b249e2736d19f2e61d7eb46e0a2395aa`)  
References: `refs/primeshim` (`Natsuki-Min/PrimeShim`), `refs/primeu2` (`telecomadm1145/PrimeU2`), and `origin/feature/p2-time-delivery` (`docs/superpowers/research-agenda.md`).

This document records empirical disassembly and 100,000,000-step timed-boot measurements resolving Items **#1**, **#2**, **#4**, **#5**, and the native portion of **#7**/**#8** from `docs/superpowers/research-agenda.md`. Items **#3** (`HPPrime_OS.img` 47-instruction death), **#6** (`HPPrime.exe` `Derived` evidence source), the full reference mapping of **#7**, and wasm throughput for **#8** follow in Part 2.

---

## 1. Item #1 — Thread Stacks & Scheduler ABI (`OSCreateThread` `0x10000`)

### 1.1 Headline Verdict
**The guest firmware never allocates or supplies thread stacks.** Every `OSCreateThread` call site in `armfir-2025-15270.elf` passes `r2 = 0` (`stack_size = 0`, meaning "use kernel default") and `r3 = 0` (`defer_start = 0`, runnable immediately). P5's coroutine/preemptive scheduler **must** allocate a dedicated stack per spawned thread from an emulator-owned arena in DRAM (for example, `0x4000` / 16 KiB or `0x8000` / 32 KiB per thread, 8-byte AAPCS-aligned, disjoint from `svc.rs`'s bump arena and `soc.rs`'s mode stacks).

### 1.2 Exact `OSCreateThread` Call Chain in `armfir-2025-15270.elf`
All firmware thread creation funnels through a single thin wrapper at `0x3069a800` into SDKLIB veneer #0 (`0x307fbcac`):

```text
; Wrapper 0x3069a800 — forwards all 4 register arguments (r0..r3), no stack args
0x3069a800  e92d40f0  push {r4, r5, r6, r7, lr}
0x3069a804  e1a04000  mov  r4, r0          ; entry
0x3069a808  e1a05001  mov  r5, r1          ; param
0x3069a80c  e1a06002  mov  r6, r2          ; stack_size
0x3069a810  e1a07003  mov  r7, r3          ; defer_start
0x3069a814  e1a03007  mov  r3, r7
0x3069a818  e1a02006  mov  r2, r6
0x3069a81c  e1a01005  mov  r1, r5
0x3069a820  e1a00004  mov  r0, r4
0x3069a824  eb058520  bl   #0x307fbcac     ; SDKLIB_OSCreateThread veneer (svc #0x10000)
0x3069a828  e8bd80f0  pop  {r4, r5, r6, r7, pc}
```

This matches `PrimeU2`'s reversed 4-argument prototype (`refs/primeu2/PrimU/svc_thread.cpp:75`: `(r0 = start_addr, r1 = param, r2 = stack_size, r3 = defer_start) -> thread_t*`, where `stack_size == 0` defaults to `0x2000` bytes at `svc_thread.cpp:94`).

### 1.3 The 12-Byte Guest TCB Wrapper & Trampoline (`0x306a2cfc`)
Across the entire 7.7 MiB ELF image, `0x3069a800` has **exactly 3 static callers** (`0x30605694`, `0x30699084`, `0x30b1ae0c`), and every one follows the identical pattern:
1. Calls `lmalloc(0xc)` (`bl 0x307ffbf0` → `0x307fbf40`, `svc #0x10037`) to allocate a 12-byte guest wrapper struct:
   - `+0x00`: `u32 os_thread_handle` (written by parent right after `OSCreateThread` returns: `str r0, [r4]`)
   - `+0x04`: `fn_ptr worker_fn`
   - `+0x08`: `u32 worker_arg`
2. Calls `0x3069a800(r0 = 0x306a2cfc, r1 = wrapper_ptr, r2 = 0, r3 = 0)`.

The universal thread entry trampoline at `0x306a2cfc` unpacks `[r0 + 4]` and `[r0 + 8]`, invokes `worker_fn(worker_arg)`, and on return cleans up via `0x306af04c`:

```text
0x306a2cfc  e92d4010  push {r4, lr}
0x306a2d00  e1a04000  mov  r4, r0          ; r4 = wrapper_ptr
0x306a2d04  e2800004  add  r0, r0, #4
0x306a2d08  e8900006  ldm  r0, {r1, r2}    ; r1 = worker_fn, r2 = worker_arg
0x306a2d0c  e1a00002  mov  r0, r2
0x306a2d10  e12fff31  blx  r1              ; worker_fn(worker_arg)
0x306a2d14  e1a00004  mov  r0, r4
0x306a2d18  e8bd4010  pop  {r4, lr}
0x306a2d1c  ea0030ca  b    #0x306af04c     ; swaps [wrapper+0] with -1, calls OSTerminateThread(h, 0)
```

> **P5 Scheduler Ordering Constraint**: The parent stores `r0` (`os_thread_handle`) into `[wrapper + 0]` at the instruction immediately following `bl 0x3069a800` (e.g. `0x30605698: str r0, [r4]`). Either `OSCreateThread` should enqueue the child runnable without preempting the parent until the next tick boundary (recommended), or note that the child only reads `[wrapper + 0]` upon exit (`0x306af04c`).

### 1.4 Complete Catalog of Firmware Worker Threads in `armfir-2025-15270.elf`

| # | Call site | Sub-caller | Global / Owner | `worker_fn` | `worker_arg` | `r2` (`stack`) | `r3` (`defer`) | Priority | Role |
|---|---|---|---|---|---|---|---|---|---|
| 1 | `0x30605694` | boot init | `[0x30d57a60]` | `0x30607094` | `0` | `0` | `0` | default (8) | **Input & UI event pump**: loops on `SDKLIB_GetEvent` (`0x1003f`), posts events into UI queue, signals `OSSetEvent` (`0x1000f`). **Spawned at step `113,042`** in timed boot (`handle = 0x341c5230`, `wrapper = 0x341c5220`). |
| 2 | `0x30699084` | `0x30699004` | `[0x30d5f708 + 0x5c]` | `0x306a5420` | `0x30d5f708` | `0` | `0` | default (8) | **Deferred worker**: waits on `[0x30d5f708 + 0x60]` via `OSWaitForEvent` (`0x1000e`) and runs `[0x30d5f708 + 0x00]`. |
| 3 | `0x30b1ae0c` | `0x309f5124` | `[r4 + 0x08]` | `0x309f4778` | `r4 + 8` | `0` | `0` | `18` (`0x30b1add0(tcb, 6)` → `OSSetThreadPriority` via table at `0x30cdb1dc`) | Subsystem background worker A (unreached in single-thread boot). |
| 4 | `0x30b1ae0c` | `0x309f9308` | `[r4 + 0x00]` | `0x309f8b84` | `r4` | `0` | `0` | default (8) | Subsystem background worker B (unreached in single-thread boot). |

### 1.5 Critical CPU Decoder Trap Discovered: ARMv5 `SWP` (`0xe1002091`)
While tracing the thread exit helper (`0x306af054` → `0x3072da40`) and the input-queue spinlock (`0x306087d4` / `0x30699024` → `0x3072da34`), disassembly exposed an ARMv5 atomic swap instruction:

```text
0x3072da34  e1002091  swp  r2, r1, [r0]
0x3072da38  e1a00002  mov  r0, r2
0x3072da3c  e12fff1e  bx   lr
```

In `crates/prime-core/src/cpu.rs` (`Cpu::arm_execute`), `ins & 0x0e00_0090 == 0x0000_0090` currently checks `arm_mul` (`0x0fc0_00f0 == 0x0000_0090`) and `arm_mul_long` (`0x0f80_00f0 == 0x0080_0090`) and routes **everything else** to `arm_halfword_transfer`. Because `SWP` (`0x0100_0090`) and `SWPB` (`0x0140_0090`) have `bits[6:5] == 0b00`, `arm_halfword_transfer` immediately faults with:
`Fault::Unimplemented { note: "ARM extra load/store undefined form" }`.

- **Why single-thread boot hasn't hit it yet**: `0x3072da34` has 6 callers (`0x306087d4`, `0x3060ad18`, `0x30699024`, `0x309f4c48`, `0x309f4cb8`, `0x30b1ae48`), the first of which (`0x306087d4`) runs inside Worker Thread #1 (`0x30607094`) as soon as touch/key input is processed; `0x3072da40` has 3 callers (`0x3069a67c`, `0x306af054`, `0x306d1144`) on thread/timer teardown.
- **Required fix before P4/P5**: Decode `ins & 0x0fb0_0ff0 == 0x0100_0090` (`SWP` when bit 22 = 0, `SWPB` when bit 22 = 1) in `Cpu::arm_execute` before `arm_halfword_transfer`.

---

## 2. Item #2 — The Post-Wait Boot Graph & Why P2 Alone Does Not Unblock `OSWaitForEvent`

### 2.1 Measured Timed-Boot Progression (`2M`, `10M`, `100M` steps)
Running `armfir-2025-15270.elf` with the P2 S3C2416 Timer4 + step-boundary callback delivery (`DEFAULT_STEPS_PER_TICK = 80`, cycle = `163 * 80 = 13,040` steps, critical-section masking enabled):

| Run | Steps | Stop | Ticks | Callbacks | Suppressed (1st step) | `[0x30d57a2c]` (ms) | `OSWaitForEvent` (`0x341c20f0`) | Services (`Ported`/`Invented`/`Unimpl`) |
|---|---:|---|---:|---:|---|---:|---|---|
| `no_vfs_2M` | `2,000,000` | `Budget` | `23,977` | `147` | `0` (`None`) | `1,480` | `1,052` waits, `0` sets (`first_step = 760,425`) | `41` (`19` / `12` / `10`) |
| `no_vfs_10M` | `10,000,000` | `Budget` | `123,977` | `760` | `0` (`None`) | `7,610` | `7,798` waits, `0` sets (`first_step = 760,425`) | `41` (`19` / `12` / `10`) |
| `with_vfs_10M` | `10,000,000` | `Budget` | `123,977` | `760` | `0` (`None`) | `7,610` | `8,027` waits, `0` sets (`first_step = 1,169,625`) | `44` (`20` / `12` / `12`) |
| `with_vfs_100M` | `100,000,000` | `Budget` | `1,248,977` | `7,659` | `2` (`40,809,013`) | `76,600` | `89,863` waits, `0` sets (`first_step = 1,169,625`) | `48` (`22` / `12` / `14`) |

### 2.2 The Software-Timer Deadline Walk Inside ISR `0x306073d0`
Disassembly of `0x306073d0..0x30607450` and its registration helper `0x3067b6e0..0x3067b754` shows:
- `0x30d57a2c`: `u32 os_tick_ms` (`+10` per Timer4 callback; initialized to `10` before the first callback, so after `N` callbacks it holds `10 * (N + 1)`).
- `0x30d57a1c[0..3]`: 3 deadline slots (`0` = inactive, `1` = disabled, `> 1` = expiration tick in `os_tick_ms` units).
- `0x30d57a24[0..3]`: 3 function-pointer slots (`fn(&mut deadline_slot)`).
- During the `with_vfs` boot (once the directory scan finishes around step `1.17M`), the main UI loop (`0x30679cd4` → `0x3067e418`) arms **slot 1** (`0x30d57a20`) with handler **`0x3067e4f0`** and period **`0xfa` = 250 ms** (`0x3067e53c: add r0, r0, #0xfa; str r0, [r8]`). Every ~250 virtual ms, the ISR invokes `0x3067e4f0(&slot_1)` to advance cursor/UI blink state and reschedule `+250 ms` (`77,100` at `os_tick_ms = 76,600`).
- **Crucially, neither `0x306073d0` nor `0x3067e4f0` ever calls `OSSetEvent`!**

### 2.3 Exact Producer–Consumer Graph for the Blocked Event (`0x341c20f0`)
1. **Creation**: Two events are created via `0x30605638` (`lr = 0x30605650`):
   - `0x341c0e20` (created early, `0` waits, `0` sets across `100M` steps).
   - `0x341c20f0` (stored at `[queue + 0x124]` of the main UI message queue `[0x30d58564 + 8]`).
2. **Consumer (Main Thread)**: `0x30679a00..0x30679f20` is **already the firmware's main UI/application loop**! At `0x30679cfc`, it calls `0x3068da3c(queue, timeout_ms)`:
   - Checks `0x30684bd4(queue)`: compares ring indices `[queue + 0x104]` vs `[queue + 0x100]`.
   - When empty, loops calling `0x306925e0` → `OSWaitForEvent([queue + 0x124], slice_ms)` (`waiter_pc = 0x306925f8`).
3. **Producer (Worker Thread #1 `0x30607094`)**: Across the entire ELF, `OSSetEvent` (`0x3069a13c` → `0x307fbd60`) is called on `[queue + 0x124]` at only two sites:
   - `0x306098b0..0x306098cc`: `ldr r0, [r0, #8]; ldr r0, [r0, #0x124]; b 0x3069a13c` — called directly by **Worker Thread #1 (`0x30607094`)** at `0x30607130`, `0x30607154`, `0x30607164`, `0x30607170`, `0x30607180` when `SDKLIB_GetEvent` (`0x1003f`) delivers system/timer events (`0x100`, `0x4000`), and indirectly via `0x30698728` → `0x3067ddec` (`ldr r0, [r4, #0x124]; bl 0x3069a13c`) when `SDKLIB_GetEvent` delivers key (`0x100010`) or touch (`0xf`) batches or the 1 Hz indicator heartbeat (`0x20`, `refs/primeshim/src/system_shim.c:720-733`).
4. **Auto-Power-Off Proof at Step `40,809,013`**: Because the main thread is already in its live idle UI loop with no input events arriving, after ~40.8M steps (~31s of `os_tick_ms` / ~40.8s of `GetSysTime`) in `with_vfs_100M`, the firmware's idle power-off timer expires! It calls `_fflushall` (`0x100cd`), `OSSuspendThread` (`0x10004`), `InterruptDisable` (`0x10020`), `SysPowerOff` (`0x10032`), re-initializes Timer4 (`device_writes` count rises from 3 to 9), and calls `OSResumeThread` (`0x10005`) — cleanly explaining both the 4 newly-reached services and the `2` suppressed callbacks (`first_suppressed = 40,809,013`).

### 2.4 Implication for P3, P4, and P5 Sequencing
- **P2** works as designed and advances virtual/OS time, driving the main UI loop's deadline/idle state machine (and even triggering idle suspend at 40.8M steps).
- **P3 (Display)**: Does the boot already draw the home screen before entering the `0x30679a00` idle loop? Notice `0x1008d SDKLIB_GetActiveLCD` is called **3 times** before step `760,425`! Implementing `GetActiveLCD` + `LCD_MAGIC` panes in P3 will immediately reveal the initial boot/home framebuffer without needing P5 first.
- **P4 (Input) + P5 (Threads) are coupled**: Because `SDKLIB_GetEvent` (`0x1003f`) is polled exclusively inside **Worker Thread #1 (`0x30607094`)** (spawned at step `113,042`, never scheduled in single-thread mode), delivering key/touch events through `GetEvent` requires **P5's scheduler** (plus the `SWP` instruction fix in §1.5) to actually run thread `0x30607094` so it can post to the UI queue and call `OSSetEvent(0x341c20f0)`.

---

## 3. Item #4 — Bus Model: Should Unmapped Reads Fault?

### 3.1 Post-P2 Unmapped Touch Catalog (`10⁷` and `10⁸` steps)
Across all four timed runs (`no_vfs_2M`, `no_vfs_10M`, `with_vfs_10M`, and `with_vfs_100M`):
- **Unmapped addresses touched**: **0** (`rep.unmapped.len() == 0`).
- **Mapped MMIO traffic (`0x51000000..0x51000044`)**:
  - `10M` steps (`with_vfs`): `52,314` reads (`0x51000008` `TCON`, `0x51000040` `TCNTO4`), `3` writes (`0x5100003c = 0xa2`, `0x51000008 = 0x00600000`, `0x51000008 = 0x00500000`).
  - `100M` steps (`with_vfs`): `585,504` reads, `9` writes (initial Timer4 init + 2 wake/re-init cycles after `SysPowerOff`).
- Zero touches occur to S3C2416 GPIO, IRQ controller, LCD controller registers, UART, or NAND MMIO in the ELF firmware — all non-timer hardware access is abstracted behind `SDKLIB_*` `svc` calls (`refs/primeshim/src/timer.c:254-280` is likewise the only MMIO region `PrimeShim` maps).

### 3.2 Cost-Benefit Verdict on Faulting Unmapped Accesses
- **Historic cost if unmapped reads had faulted**:
  1. Before P2, the firmware's bring-up read `0x51000008` (`pc = 0x306c3060`) and `0x51000040` (`pc = 0x306116b0`). Faulting would have stopped boot at step ~112k instead of letting a single run catalog all 3 timer registers *and* reach the 41-service census in one pass.
  2. Conversely, during the P1 `GetSysTime` stride bug (`docs/evidence/2026-12-06-p2-timer-research-notes.md` §2.4), the runaway loop read past `0x34600000`, burning ~360k instructions summing zeros before halting cleanly; faulting out-of-bounds RAM reads would have caught the `GetSysTime` bug **360,000 steps earlier** at the exact offending `ldr` (`0x306c33cc`).
- **Recommendation**: Split the non-DRAM address space in `Bus` into two behaviors controlled by a policy enum (`UnmappedPolicy::RecordZero` default in `--lenient`, `UnmappedPolicy::FaultOutsideMmio` or `FaultAllUnmapped` opt-in for strict/CI gates):
  1. **RAM overrun guard zone (`ram_end .. 0x4000_0000` and `< 0x0000_1000` null page)**: Faulting here catches pointer/stride corruption and NULL dereferences immediately on the offending load/store instead of absorbing 360k steps of zeros.
  2. **S3C2416 peripheral aperture (`0x4800_0000 .. 0x6000_0000`)**: Since `armfir-2025-15270.elf` touches **zero** unmapped MMIO addresses across `100,000,000` steps once Timer4 is mapped, strict runs can safely assert `report.unmapped.is_empty()` (preserving multi-register discovery in a single run while failing the gate if any unexpected peripheral register is ever touched).

---

## 4. Item #5 — RAM Window (`0x30600000 + 64 MiB`) vs Physical Map (`0x30000000 + 64 MiB`)

### 4.1 How the Firmware Learns Memory Boundaries
Static audit of `armfir-2025-15270.elf` + `refs/primeshim` + `refs/primeu2` + `100M`-step DRAM page scan:
1. **ELF Static Image + `.bss`**: Single `PT_LOAD` segment at `vaddr = 0x30600000`, `filesz = 0x75e08c` (7.37 MiB), `memsz = 0x7640f8` (ends at **`0x30d640f8`**, ~7.39 MiB). In our `100M`-step scan, the highest non-zero 4 KiB page below the HLE arena is **`0x30d63000`** — the firmware **never** touches raw addresses above `.bss` on its own!
2. **No Hardcoded `0x34000000` End-of-RAM Constant**: All dynamic allocations in `armfir-2025-15270.elf` go through BESTA heap/LCD services:
   - `SDKLIB_lmalloc` (`0x10037`), `lcalloc` (`0x10038`), `lrealloc` (`0x10039`), `_lfree` (`0x1003a`), `AllocBlock` (`0x10145`).
   - LCD framebuffers (`320 * 240 * 2 = 153,600` bytes + `0x114` header = `153,876` bytes per pane, `docs/evidence/2026-12-06-p3-lcd-research-notes.md`) are handed out by the emulator's `GetActiveLCD` / `InitLCD` service (`refs/primeshim/src/lcd.c`), **not** placed by the guest at a fixed physical top-of-DRAM address.
3. **Why `0x30000000` vs `0x30600000` Exists on Real Hardware**:
   - On physical S3C2416 / BestaRTOS (and `PrimeU2`, `refs/primeu2/PrimU/Emulator.cpp` DRAM base `0x30000000`), physical DDR2 SDRAM starts at `0x30000000`: the first 6 MiB (`0x30000000..0x30600000`) belongs to the First-Stage Bootloader, MMU page tables, exception vectors, and kernel `SDKLIB` heap/stacks, while the userland/OS application (`armfir.elf`) links at `0x30600000`.
   - Currently `Soc::boot_elf` (`crates/prime-core/src/soc.rs:342-360`) sets `bus.base = 0x30600000` and `ram.len() = 64 MiB`, placing `ram_end = 0x34600000`, `sp_boot = 0x345ff000`, and `svc` arena `0x341c0000..0x345c0000`.
4. **Measured 100M-Step Footprint**:
   - Non-zero 4 KiB pages across `100,000,000` steps: **1,922 pages (7.51 MiB)** total (`0x30600000..0x30d640f8` image/BSS + `115 KiB` of `svc` arena `0x341c0000..0x341dcf68` for `564` `lmalloc` blocks totaling `72,492` bytes + stack frame at `0x345ff000`, `0` stack repairs).
5. **Verdict for P3 & P5**:
   - Keeping `64 MiB` total RAM is plenty, **and** if we ever want exact physical-map fidelity (`0x30000000..0x34000000` for G1 32/64 MiB or `0x80000000` for G2 i.MX6ULL `.img`), nothing in `armfir-2025-15270.elf` hardcodes `0x34600000` — only `soc.rs` (`sp_boot`, `mode_stacks`) and `svc.rs` (`arena_start..arena_end`) choose high addresses relative to `bus.base + bus.ram.len()`.
   - **Important P5/Long-Run Caveat**: `svc.rs` currently sets `ARENA_BYTES = 4 MiB` (`0x341c0000..0x345c0000`) as a **bump-only** allocator (only rolling back if the very last block is `_lfree`d). With 555 `_lfree`s out of 1,118 `lmalloc`s already in boot, adding P3 LCD panes (~308 KiB for two panes), P5 thread stacks (e.g. `8 * 32 KiB = 256 KiB`), and interactive CAS/GUI churn means `ARENA_BYTES` should be raised to **16–32 MiB** (there is **52 MiB** of completely untouched zeroed RAM between `0x30d65000` and `0x341c0000`!) and/or given a simple size-class free list before long interactive sessions.

---

## 5. Preliminary Summary of Items #7 & #8 (Native Measurements)

- **Item #7 (Newly Reached & `Unimplemented` Services in `100M` Timed Boot)**:
  - Without VFS (`2M` and `10M`): **41** services reached (`19 Ported`, `12 Invented`, `10 Unimplemented`).
  - With `prime_data` VFS at `10M` steps: **44** services reached (`+3`: `0x10271 _wfindnext` [Ported], `0x100da _findclose` [Unimplemented, x32], `0x10278 _wrmdir` [Unimplemented, x31]).
  - With `prime_data` VFS at `100M` steps: **48** services reached (`+4` at step ~40.8M idle power-off: `0x100cd _fflushall` [Unimplemented, x2], `0x10004 OSSuspendThread` [Ported, x2], `0x10032 SysPowerOff` [Unimplemented, x2], `0x10005 OSResumeThread` [Ported, x2]).
  - Exact `refs/` implementations and VFS write-back requirements for all 14 `Unimplemented` services are detailed in Part 2.
- **Item #8 (Native `10⁸`-Step Throughput)**:
  - `100,000,000` strict steps (with VFS, timer ticking every 80 steps, `7,659` callbacks delivered, `280,033` `svc` calls) completed natively in **`4.15 s` (`24.11 MIPS`)** — **3.6× faster** than the `15 s`–`30 s` comfort budget and **217× faster** than the 15-minute warning threshold in `research-agenda.md`. Wasm `10⁸`-step timing follows in Part 2.
