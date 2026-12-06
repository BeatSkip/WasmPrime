# P2 research notes — timer block, the 0x34600000 sweep, the `cmp` disassembly defect

Date: 2026-12-06. Read-only research for the P2 ("time & delivery") plan
(`docs/superpowers/specs/2026-12-06-wasm-g2-parity-design.md` §8.4, §10) and the §10
`cmp` bug. No repository file was changed and no commit was made by this pass.

**Method.** The working tree was being edited concurrently (`git status` showed
`crates/prime-cli/src/main.rs`, `crates/prime-wasm/src/lib.rs`, `web/verify.mjs`,
`web/page-check.mjs` modified), so all repository source was read from the committed
baseline `14a820e` via `git show 14a820e:<path>`; `refs/` and `docs/` were read from
disk (untouched by the other agent). Live runs were made from a pristine extract of
the baseline: `git archive 14a820e | tar -x -C /tmp/p2notes/baseline && cd
/tmp/p2notes/baseline && cargo build --release -p prime-cli --offline` (rustc 1.100.0),
so measured behaviour is the committed baseline's, not the working tree's. Firmware
disassembly was produced with a small purpose-built ARM/ARMv5 disassembler script
(`/tmp/p2notes/armdis.py`, written for this pass) against
`firmware/armfir-2025-15270.elf` (PT_LOAD vaddr 0x30600000, filesz 0x75e08c, memsz
0x7640f8, entry 0x30604ae8); every firmware claim below cites the address and the raw
instruction word. Where a decode is load-bearing it was cross-checked by measured
runtime state (the `sweep_probe` example, appendix A.3).

---

## 1. The 0x51000000 timer register block

### 1.1 What PrimeShim implements — `refs/primeshim/src/timer.c`

PrimeShim registers the block with its runtime patcher as a peripheral, deliberately
leaving the page unmapped so the first access identifies the exact instruction
(`src/timer.c:283-284` comment "Keep the page unmapped so the first actual access
identifies the exact instruction"):

* `TIMER_REGISTER_BASE 0x51000000`, `TIMER_REGISTER_SIZE 0x44`,
  `TIMER4_COUNT_OFFSET 0x40` (`src/timer.c:255-257`), registered as
  `"s3c2416-timer4"` (`src/timer.c:287-289`) — i.e. the block spans offsets
  `0x00..0x43`, ending exactly one word past `+0x40`.
* Backing store: `static uint8_t timer_registers[0x44]` (`src/timer.c:259`).
* **Write semantics**: every write of any width is copied verbatim into
  `timer_registers` — no side effects, no rate, no state machine
  (`timer4_runtime_write`, `src/timer.c:274-280`).
* **Read semantics**: a 32-bit read at offset `0x40` is *synthesized from the host
  monotonic clock* as `calculate_current_timer_value()` (`src/timer.c:267-268`);
  every other read (any offset, and non-32-bit reads of `+0x40`) returns the stored
  bytes (`src/timer.c:270`).
* `calculate_current_timer_value()` (`src/timer.c:33-47`): an 8-bit **down-counter**
  `INITIAL_VALUE - (elapsed_ns / TICK_INTERVAL_NS mod (INITIAL_VALUE+1))`, i.e.
  0xA2→0→0xA2, where `INITIAL_VALUE = 0xA2` (`src/timer.c:16`) and
  `TICK_INTERVAL_NS = 80000` — **80 µs per tick** (`src/timer.c:17`). Nothing ticks
  in storage: the value is derived from `CLOCK_MONOTONIC` at read time.
* Callback cadence: one callback per full counter cycle, `CYCLE_INTERVAL_NS =
  (0xA2+1) × 80 µs = 13,040,000 ns` (`src/timer.c:19`), i.e. **163 ticks = 13.04 ms
  → 76.69 Hz** (the reference's own comment calls it 76.7 Hz, `src/timer.c:143`).

Offset map of the block. PrimeShim only names `+0x40` itself; the remaining meanings
are the Samsung S3C24xx PWM-timer layout (the peripheral's own registered name is
"s3c2416-timer4"), each corroborated below by the firmware's own instructions:

| offset | S3C24xx name | PrimeShim treatment (`timer.c`) | observed firmware use (2025 ELF) |
| --- | --- | --- | --- |
| `0x00` | TCFG0 (prescalers) | stored verbatim | never touched in 4M steps (measured, A.1) |
| `0x04` | TCFG1 (mux/DMA select) | stored verbatim | never touched in 4M steps |
| `0x08` | TCON (timer control) | stored verbatim | RMW ×2: `0x00600000` then `0x00500000` (§1.2) |
| `0x0c/0x10/0x14` | TCNTB0/TCMPB0/TCNTO0 | stored verbatim | never touched |
| `0x18/0x1c/0x20` | timer1 B/O | stored verbatim | never touched |
| `0x24/0x28/0x2c` | timer2 B/O | stored verbatim | never touched |
| `0x30/0x34/0x38` | timer3 B/O | stored verbatim | never touched |
| `0x3c` | TCNTB4 (timer4 reload buffer) | stored verbatim | written `0x000000a2` (§1.2) |
| `0x40` | TCNTO4 (timer4 count observation) | **u32 reads synthesized from host clock** (`timer.c:267-268`) | read by the firmware's time reader at `0x306116b0` (§1.2) |

Note the deliberate asymmetry: writes to `+0x40` are stored but a later 32-bit read
ignores them (always synthesized). Nothing in the block *behaves* — PrimeShim's
model is "store the firmware's writes so read-backs succeed; fake the counter;
fire the callback on a wall-clock schedule".

### 1.2 What the firmware itself does — disassembly of `armfir-2025-15270.elf`

**Timer bring-up** — one straight-line function at `0x306c3044` (prologue
`e92d4010 push {r4,lr}`), fully executed within the 4M-step run (all three device
writes in the run report come from it):

```
0x306c3048  e3a0000e  mov r0,#0xe                 ; irq 14 = INT_TIMER4
0x306c304c  eb04e376  bl 0x307fbe2c              ; gate: svc #0x10020 InterruptDisable(14)
0x306c3050  e3a000a2  mov r0,#0xa2               ; reload constant 162
0x306c3054  e3a01451  mov r1,#0x51000000
0x306c3058  e581003c  str r0,[r1,#0x3c]          ; TCNTB4 = 0xa2
0x306c305c  e3a00451  mov r0,#0x51000000
0x306c3060  e5900008  ldr r0,[r0,#0x8]           ; TCON read-back
0x306c3064  e3c00607  bic r0,r0,#0x700000        ; clear timer4 field bits [22:20]
0x306c3068  e3800606  orr r0,r0,#0x600000        ; auto-reload(bit22)+manual-update(bit21)
0x306c306c  e5810008  str r0,[r1,#0x8]           ; TCON = 0x0060_0000
0x306c3070  e3a00451  mov r0,#0x51000000
0x306c3074  e5900008  ldr r0,[r0,#0x8]           ; TCON read-back
0x306c3078  e3c00607  bic r0,r0,#0x700000
0x306c307c  e3800605  orr r0,r0,#0x500000        ; auto-reload(bit22)+start(bit20)
0x306c3080  e5810008  str r0,[r1,#0x8]           ; TCON = 0x0050_0000
0x306c3084  e3a03000  mov r3,#0x0
0x306c3088  e59f2014  ldr r2,=0x306073d0         ; the callback fn (literal at 0x306c30a4)
0x306c308c  e1a01003  mov r1,r3                  ; arg = 0
0x306c3090  e3a0000e  mov r0,#0xe                ; irq 14
0x306c3094  eb04e35e  bl 0x307fbe14              ; gate: svc #0x1001e InterruptInitialize(14,0,0x306073d0)
0x306c3098  e3a0000e  mov r0,#0xe
0x306c309c  eb04e365  bl 0x307fbe38              ; gate: svc #0x10021 InterruptDone(14)
0x306c30a0  e8bd8010  pop {r4,pc}
```

Service gates verified word-by-word: `0x307fbe14: e92d0001/e92d4000/ef01001e`
(svc **0x1001e**), `0x307fbe2c: e92d0001/e92d4000/ef010020` (svc **0x10020**),
`0x307fbe38: e92d0001/e92d4000/ef010021` (svc **0x10021**). Names per
`refs/primeshim/tools/interruptmap.txt:31-34`: `SDKLIB_InterruptInitialize =
0x1001E`, `InterruptEnable = 0x1001F`, `InterruptDisable = 0x10020`,
`InterruptDone = 0x10021`.

So the firmware's own writes pin the register semantics the emulator must model:

* **`+0x08` (TCON)**: the firmware treats bits `[22:20]` as a 3-bit timer4 field —
  bit 22 = auto-reload, bit 21 = manual update (latch TCNTB4 into the counter),
  bit 20 = start/stop. `0x0060_0000` = latch the buffer with auto-reload on;
  `0x0050_0000` = start counting with auto-reload on. This is the canonical S3C24xx
  PWM sequence, and it is read-modify-write (hence the two recorded *reads* of
  `0x51000008` in the run report).
* **`+0x3c` (TCNTB4)**: the reload constant `0xa2` = 162, written before the
  manual-update TCON write.
* **The interrupt contract**: `InterruptInitialize(irq=14, arg=0, fn=0x306073d0)`
  then `InterruptDone(14)`. No `InterruptEnable` (0x1001f) call — consistent with
  PrimeShim's `SDKLIB_InterruptInitialize` enabling by itself
  (`src/timer.c:174`).
* **`+0x00/+0x04` (TCFG0/TCFG1) are never written** in the measured 4M-step run
  (run report keeps the first 32 device writes; exactly 3 occurred, A.1). The
  firmware assumes the prescaler/divider are already configured (real device:
  bootloader), and the *rate* is therefore **not** derivable from the firmware's
  own writes in this run.

**The registered ISR** (`fn = 0x306073d0`) — an ordinary ARM function, not an
exception handler in form:

```
0x306073d0  e92d4010  push {r4,lr}
0x306073d4  e59f0078  ldr r0,=0x30d57a2c     ; OS tick global
0x306073d8  e5900000  ldr r0,[r0]
0x306073dc  e280000a  add r0,r0,#0xa         ; += 10 per timer interrupt
0x306073e0  e59f106c  ldr r1,=0x30d57a2c
0x306073e4  e5810000  str r0,[r1]
0x306073e8  e3a04002  mov r4,#2
... walk a software-timer table at 0x30d57a1c (deadlines) / 0x30d57a24 (handlers)
    (0x30607400-0x30607444: deadline[i] <= now → fire entry i)
```

**The OS time reader** at `0x306116a0` — combines that global with the hardware
counter, reading until the pair is stable (the classic race-free read):

```
0x306116a4  e59f004c  ldr r0,=0x30d57a2c
0x306116a8  e5904000  ldr r4,[r0]             ; global
0x306116ac  e3a00451  mov r0,#0x51000000
0x306116b0  e590c040  ldr r12,[r0,#0x40]      ; TCNTO4
0x306116b8-0x306116f4  ; re-read both; if unchanged (0x306116d0 orrs / beq) store to *r2,*r3
```

So the firmware consumes **both** sides of the timer: the interrupt cadence
(its tick global advances +10 per callback) and the raw down-counter at
`0x51000040` (sub-tick resolution). Both must exist for OS time to run at all.
This reader was not reached within 4M steps (only `0x51000008`/`0x5100003c` were
ever read), but it is the direct consumer of the P2 register block.

### 1.3 How the reference advances time, and how the callback is delivered

* **Time advancement**: there is no ticking state. `TCNTO4` is *synthesized* from
  `CLOCK_MONOTONIC` at read time (`src/timer.c:33-47`); the callback schedule is an
  absolute-time worker: `timer_worker` sleeps to `next += CYCLE_INTERVAL_NS`
  (`clock_nanosleep TIMER_ABSTIME`, `src/timer.c:95-101`, `add_cycle_interval`
  `src/timer.c:87-93`) and calls the handler once per cycle. A legacy
  `SIGEV_THREAD` mode (a fresh host thread per expiry) exists behind the
  `PRIMESHIM_TEST_SIGEV_THREAD_TIMER` env var (`src/timer.c:131-141`); the default
  is one persistent worker because "At 76.7 Hz [SIGEV_THREAD] consumed several CPU
  seconds per calculation on the single-core ARM9" (`src/timer.c:143-146`).
* **Callback delivery**: `SDKLIB_InterruptInitialize(irq, b, fun)` ignores `irq`
  and `b`, stores `fun` in `g_callback_fun` (`src/timer.c:162-165`), lazily starts
  the timer if needed (`src/timer.c:166-172`, `inittimer4` at `src/timer.c:122`),
  and sets `g_irq_enabled = true` (`src/timer.c:174`). Delivery is
  `timer_expiration_handler`: `if (g_irq_enabled && g_callback_fun != NULL)
  g_callback_fun();` (`src/timer.c:53-56`) — **an ordinary C function call**. No
  ARM exception entry, no vector fetch, no mode switch, no banked stack, no SPSR.
  The registered firmware ISR (`0x306073d0`, above) is compiled as a normal
  function (`push {r4,lr}` … `pop {r4,pc}`), which only works because it is called
  as one.
* **"In the interrupted thread's context" — verification result: not literal.**
  The reference does not interrupt a firmware thread at all. The callback runs on
  the *timer worker pthread's own stack* (`pthread_create(&g_timer_thread, NULL,
  timer_worker, ...)` `src/timer.c:148`), concurrently with the firmware's
  threads — which are themselves host pthreads (`SDKLIB_OSCreateThread` →
  `pthread_create`, `refs/primeshim/src/system_shim.c:381-400`, each wrapped with
  `runtime_patcher_enter/leave_firmware_thread`, `include/runtime_patcher.h`).
  PrimeShim is "a compatibility layer, not a CPU emulator" running the firmware as
  a Linux process (`refs/primeshim/docs/PROJECT.md:5`). For the emulator's
  single-CPU model, §8.4's "call it in the interrupted thread's context at a step
  boundary" is the right *single-CPU adaptation of the same observable contract*
  (plain call, no exception entry) — but the plan should state it as an adaptation,
  not as a quote of the reference, because in the reference there is no
  "interrupted thread" and the callback may run on another core concurrently.
* **Mask handling**: the *only* gate in the reference is `g_irq_enabled`
  (`src/timer.c:28`), set by `InterruptInitialize` (`:174`) and
  `SDKLIB_InterruptEnable` (`:178-181`), cleared by
  `SDKLIB_InterruptDisable` (`:183-186`); `SDKLIB_InterruptDone` is a no-op
  (`:188-193`). ARM CPSR I/F bits are not modelled at all (native execution).
  Critical sections are host pthread mutexes with reentrance counting
  (`SDKLIB_OSEnterCriticalSection`, `system_shim.c:202-233`) and do **not** mask
  the timer callback — the callback can run while another firmware thread holds
  the lock (and would block on the same mutex if it enters that section). This is
  exactly the divergence §8.4 flags: the emulator honouring the firmware's mask
  state and reporting a suppressed delivery is a deliberate, documented
  improvement, not parity.
* One more reference mechanism worth knowing (do not port it): for the *old*
  firmware image PrimeShim also rewrites firmware timer-read instructions into
  calls to naked helpers `gettimer4r0/r1/r2/r12` (`src/timer.c:199-227`;
  `tools/generate_shim.py:100` writes `bl gettimer4r{R}`), which return
  `calculate_current_timer_value()` in a chosen register. For the 2025 ELF the
  live path is the MMIO read (`0x306116b0`), served by `timer4_runtime_read`.

### 1.4 Recommended ticks-per-step ratio

**Recommendation: 1 timer tick per 80 executed instructions** — i.e. 12,500 ticks
per 1,000,000 steps, `--ticks-per-step = 1/80` (a rational; implement as a
fixed-point accumulator or "steps-per-tick = 80"). Equivalently:

* one TCNTO4 decrement every **80 steps**;
* one full counter cycle (163 ticks) = **13,040 steps** → one callback per
  13,040 steps (76.7 Hz of virtual time);
* the OS's own tick unit (+10 per callback, `0x306073dc`) = **1,304 steps**;
* one virtual second = **1,000,000 steps**.

Grounding:

1. **The firmware's writes do not set a rate — PrimeShim's constant does.**
   The observed writes (`TCNTB4=0xa2`, TCON latch+start) configure *reload and
   run* only; TCFG0/TCFG1 (prescaler/divider) are never touched in the run
   (§1.2), so the tick rate is not in the firmware's own writes. On real hardware
   the bootloader set it; in the reference it is simply `TICK_INTERVAL_NS =
   80000` (`src/timer.c:17`) — 80 µs/tick, 163 ticks/cycle = 13.04 ms,
   76.69 interrupts/s (`src/timer.c:19`, `:143`). Parity (the spec's chosen
   approach A) means reproducing *that* rate in virtual time.
2. **The OS's timeout math is consistent with that rate and nothing else
   observable.** The OS's coarse tick global gets +10 per interrupt
   (`0x306073dc`), so an OS timeout of N units is N×13.04ms/10 = N×1.304 ms;
   second-scale waits are ~767 units = 10,000 ticks. PrimeShim's patch-target
   decompilations corroborate the ms-ish scale on a different firmware build
   (`(TCNTO4 >> 4)` used as a ~1.28 ms unit, `+1000` per timeout,
   `src/timer.c:239`, `:247`, `:252`) — note these `FUN_*` snippets are stale
   decompilations of an older build (this ELF's code at 0x30ae8b88/0x30b476b4/
   0x3078875c differs), so cite them as PrimeShim's *model*, not as this
   firmware's math. (If one insisted the "+1000" be exactly 1.000 s the tick
   would be 62.5 µs; the reference's 80 µs is the operative contract — the
   firmware demonstrably boots under it.)
3. **The emulator has already pinned the virtual second.** The baseline
   `GetSysTime` handler advances "one millisecond per 1000 executed instructions
   plus accumulated OSSleep time" — `crates/prime-core/src/svc.rs:1608-1611`
   (comment at `:187-191`), virtual clock = firmware build date. Choosing
   80 steps/tick makes the MMIO timer and `GetSysTime` *the same clock*:
   12,500 ticks/s ↔ 1,000 ms/s, both = 10⁶ steps. Any other ratio creates two
   disagreeing guest-visible clocks (the date sweep of §2 is a live example of
   what inconsistent time does to this OS).
4. **Cost**: one callback per 13,040 steps ≈ 0.0077% of the budget — the tick
   handler cannot distort the service mix, and a 10⁸-step gate covers 100 virtual
   seconds. At the measured wasm rate (16.38 MIPS, spec §2) a virtual second
   costs ~61 ms wall — the OS heartbeat stays comfortably observable in the
   browser.
5. **Rejected alternative**: derive the tick from S3C2416 PCLK/(prescaler+1)/mux.
   Not defensible: TCFG0/TCFG1 are never written (measured), reset defaults
   (0/0 → PCLK/2) would be an absurd ~MHz-class tick, and PrimeShim ignores
   them entirely. The reference's 80 µs is the only grounded number.

For the P2 plan, the deterministic timer is therefore: keep `timer_registers`-style
verbatim storage for `+0x00..+0x3f` (read-back of the firmware's writes must
work — it does RMW on TCON), synthesize `+0x40` as `0xa2 - (total_ticks mod 163)`
where `total_ticks = steps_executed / 80`, and fire the remembered
`InterruptInitialize` fn once every 163 ticks (13,040 steps) when enabled,
delivering it as an ordinary call at a step boundary, honouring the firmware's
mask state and *reporting* suppressed deliveries (the reference's `g_irq_enabled`
is the only mask, §1.3).

---

## 2. The 0x34600000 read sweep

### 2.1 Measurement (baseline build, 2026-12-06, appendix A.1)

`prime-run firmware/armfir-2025-15270.elf --steps 4000000 --lenient` reproduces the
spec §2 wall exactly (4,000,000 executed, 0 undecoded, 12-instruction loop around
`0x30699b2c`, pc `0x30699b48`) and reports:

```
unmapped (MMIO, reads return 0): 12330 address(es) in 3 run(s)
  0x34600000..0x3460c09c  (12328 words)
  0x51000008                (1 word)
  0x5100003c                (1 word)
first MMIO touches: 0x34600000.. read u32 from pc 0x3069a094  (all of them)
device writes (3 kept):
  0x5100003c  u32 = 0x000000a2  from pc 0x306c3058
  0x51000008  u32 = 0x00600000  from pc 0x306c306c
  0x51000008  u32 = 0x00500000  from pc 0x306c3080
```

So the sweep is **12,328 consecutive words, `0x34600000..0x3460c09c`, every one from
pc `0x3069a094`** — a single load instruction inside a loop. The other two unmapped
reads are the TCON read-backs of §1.2.

Geometry: the emulator's RAM window is `[0x30600000, 0x34600000)` —
`boot_elf` bases 64 MiB of RAM (`DEFAULT_RAM_BYTES`,
`crates/prime-core/src/loader.rs:15`) at the ELF's lowest segment vaddr
(`crates/prime-core/src/soc.rs:327-346`); boot sp and mode stacks sit at the top
(`soc.rs:352-378`, sp_boot = 0x345FF000). The sweep starts **exactly at the first
word past that window**. (The spec §2 parenthetical "4 MB past the 64 MB DRAM end"
is off: measured, 0x34600000 is the window end itself; it is 6 MiB past the
physical S3C2416 64 MiB DRAM end 0x34000000, because the window is based at the
image base 0x30600000, not at DRAM 0x30000000.)

### 2.2 What the code at/around pc 0x3069a094 does

`0x3069a094` is inside a small function at **`0x30699ff4`** (prologue
`e92d41f0` push {r4-r8,lr}; `e24dd088` sub sp,#0x88) that converts a
calendar date into seconds since the 1970 epoch — a `mktime`-style routine:

```
0x30699ffc-0x3069a01c  mov/str/add args; stm sp,{r0,r1,r2}
                       bl 0x3060b008      ; GetSysTime wrapper (svc 0x100a5, below)
                       ; fills year*[sp+0xc], month*[sp+0x70], day*[sp+0x78],
                       ; hour*[sp+0x7c], minute*[sp+0x80], second*[sp+0x84]
0x3069a020  e59f6108  ldr r6,=0x7b2       ; 1970 (epoch year)
0x3069a024  e59f7108  ldr r7,=0x16e       ; 366
0x3069a030  e02784c6  eor r8,r7,r6,asr #9 ; 366 ^ (1970>>9) = 365 (days/year)
loop1 0x3069a038-0x3069a064: for r6 = 1970.. while r6 < year: sum64 += is_leap(year)?366:365
     ; is_leap_year = 0x30606ff0: bl 0x307ff5d4(y,0x190); if r1==0 ->1;  // %400==0
     ;                 bl 0x307ff5d4(y,0x64);  if r1==0 ->0;  // %100==0
     ;                 tst y,#3; if eq ->1; else 0            // %4==0
loop2 0x3069a06c-0x3069a0ac:
0x3069a06c  e59f10c4  ldr r1,=0x30c3cca0  ; 24-word table: days-per-month,
                                         ; common year then leap year (verified:
                                         ; 31,28,31,30,31,30,31,31,30,31,30,31,
                                         ;         31,29,31,30,... at 0x30c3cca0)
0x3069a070  e59d800c  ldr r8,[sp,#0xc]    ; year
0x3069a074  e3a02060  mov r2,#0x60        ; 96 bytes
0x3069a078  e28d0010  add r0,sp,#0x10
0x3069a07c  eb017683  bl 0x306f7a90       ; memcpy(sp+0x10, table, 96)
0x3069a080  e1a00008  mov r0,r8
0x3069a084  ebfdb3d9  bl 0x30606ff0       ; is_leap_year(year)
0x3069a088  e3500000  cmp r0,#0
0x3069a08c  e0870106  add r0,r7,r6,lsl #2 ; addr = sp+0x10 + 4*month_index
0x3069a090  1590002c  ldrne r0,[r0,#0x2c] ; leap:  table[12+idx-1]
0x3069a094  05100004  ldreq r0,[r0,#-4]   ; common: table[idx-1]   <-- THE SWEEP
0x3069a098  e2866001  add r6,r6,#1
0x3069a09c  e0944000  adds r4,r4,r0       ; 64-bit accumulate
0x3069a0a0  e0a55fc0  adc r5,r5,r0,asr #31
0x3069a0a4  e59d0070  ldr r0,[sp,#0x70]   ; the MONTH bound
0x3069a0a8  e1560000  cmp r6,r0
0x3069a0ac  baffffee  blt 0x3069a06c
then: sum64 += day-1 (0x3069a0b0-0x3069a0c8), ×24 hours (r12=0x18, 0x3069a0c4
      umull e0842c90), +hour, ×60 (r12=0x3c), +minute, ×60, +second
      (0x3069a0cc-0x3069a124) → epoch seconds in r0:r1; epilogue at 0x3069a128.
```

The read at `0x3069a094` is `[sp+0x10 + 4*r6 - 4]` — the days-per-month table the
function just copied to its own stack — walked for `r6 = 1 .. month-1`. With a
**valid month (1..12) it reads 12 words on the stack and never leaves the frame.**
The wrapper `0x3060b008` (prologue `e92d47f0`, `e24dd018`) calls the
`GetSysTime` service gate at `0x307fc468` (`e92d0001/e92d4000/ef0100a5` →
**svc 0x100a5 = SDKLIB_GetSysTime**, `refs/primeshim/tools/interruptmap.txt:166`)
with the struct at its `sp+4`, then unpacks u16 fields from it:
`0x3060b038 e1dd00b4 ldrh r0,[r13,#4]` (Year), `0x3060b048 e1dd00b6 …,#6`
(Month), `0x3060b058 …,#0xa` (Day), `0x3060b068 …,#0xc` (Hour),
`0x3060b078 …,#0xe` (Minute), `0x3060b088 e1dd01b0 …,#0x10` (Second),
`0x3060b098 …,#0x12` (Milliseconds) — i.e. the standard **8×u16 struct at
2-byte stride** {Year, Month, DayOfWeek, Day, Hour, Minute, Second, MSec},
DayOfWeek skipped.

### 2.3 Root cause — measured live (appendix A.3)

A probe (a `examples/sweep_probe.rs` built against the pristine baseline in
/tmp, *not* added to the repo) stops at the loop head and dumps the frame:

```
=== arrival #0 at loop2 head 0x3069a06c, step 80616 ===
sp              = 0x345fef18
[sp+0x0c] year   = 0x000007e9     (2025)
[sp+0x70] month  = 0x0000345f     (13,407 — GARBAGE)
[sp+0x78] day    = 0x00000000
[sp+0x7c] hour   = 0x00000005     (= the handler's DayOfWeek field)
[sp+0x80] minute = 0x0000341c     (garbage)
[sp+0x84] second = 0x0000001f     (31 = the handler's Day field)
```

Those values are exactly what the baseline `GetSysTime` handler produces when its
**field stride is wrong**. `crates/prime-core/src/svc.rs:1623-1625` (baseline
14a820e) writes the eight u16 fields with a **4-byte stride**:

```rust
for (i, v) in fields.iter().enumerate() {
    cpu.bus.write16(a0 + 4 * i as u32, *v & 0xffff);   // ← stride 4, struct is 2-byte
}
```

so Year lands at a0+0 (read correctly as 2025), Month at a0+4 (which the wrapper
reads as DayOfWeek), DayOfWeek at a0+8 (read as Hour → 5), Day at a0+12 (read as
Second → 31) — and the fields the wrapper *does* read, Month (a0+2), Day (a0+6),
Minute (a0+10), are **never written** and retain stack garbage: `u16` at a0+2
= `0x345f`, the high half of a stale stack pointer. The comment above the handler
(`svc.rs:187-191`) says "8 u16 fields", so the intent is 2-byte; the code is wrong.

The arithmetic closes exactly:

* month = `0x345f` = 13,407 → loop2 runs r6 = 1..13,406;
* read address(r6) = sp+0x10+4·(r6−1) = `0x345fef24 + 4·r6`;
* first read outside the RAM window: r6 = 1079 → **`0x34600000`** (matches the
  sweep start; the 1,078 in-window reads below 0x34600000 are not recorded —
  they are ordinary DRAM reads);
* last read: r6 = 13,406 → **`0x3460c09c`** (matches the sweep end);
* sweep length = 13,406 − 1,079 + 1 = **12,328 words** (matches the report);
* reads past the window return 0, so the runaway still terminates at r6 = month.

### 2.4 Verdict and what it implies for the bus model

**Neither of the two offered hypotheses.** It is not a DRAM-size model bug: the
firmware never probes memory size — the address is `sp + 4·r6`, a stack-relative
walk through a table the function copied to its own frame; the model choice that
*0x34600000* is where it becomes visible is just where the emulator's RAM window
(image base + 64 MiB, §2.1) ends. It is also not a legitimate scan past the image:
no firmware code intends to read there — with a valid month the loop touches 12
words of stack, and on real hardware a walk off the top of DRAM would take a data
abort, not zeros.

**It is an emulator service defect amplified by the bus model**: `GetSysTime`'s
4-byte field stride leaves the month as stack garbage (0x345f = 13,407), and the
firmware's date-conversion loop then walks `[sp+0x10+4·(r6−1)]` past the stack,
past the RAM window, through 12,328 unmapped words that all read 0. The bus model
worked as designed — unmapped reads return 0 *and are recorded*, which is precisely
how the defect was discoverable ("the peripheral map the firmware expects can be
discovered instead of guessed", `crates/prime-core/src/bus.rs:13-15`).

For the plan:

1. **P2 owns the fix**: `svc.rs` `GET_SYS_TIME` must write u16 fields at
   2-byte stride (`a0 + 2*i`). With the month then 1 (build date 2025-01-31),
   loop2 reads 12 words of stack and **the sweep vanishes** — a perfect P2
   regression signal ("the 0x34600000 run disappears; unmapped MMIO reads drop
   to the two TCON read-backs").
2. Note the ordering dependency: this fix is in the *time* contract (P2), which
   is where the spec puts the wall anyway ("waiting on a clock that never
   ticks", spec §2).
3. Keep the unmapped-read instrumentation as-is. A silent reads-return-0 bus
   *absorbs* firmware runaways (this one consumed ~360k instructions adding
   zeros); the run report is the only thing that made it visible. Whether reads
   past the RAM window should eventually fault is a separate, later bus-model
   decision (it would change the discovery model); record, don't act.
4. The RAM window's placement (image base rather than DRAM base, so it ends at
   0x34600000 instead of 0x34000000) is harmless today but worth one line in the
   plan: any future guest-visible "end of memory" (framebuffer allocation, heap
   sizing) should use the physical map, not the window geometry.

One correction for the spec text: §2's "(exactly 4 MB past the 64 MB DRAM end)"
should read "exactly at the end of the emulator's 64 MiB RAM window (image base
0x30600000 + 64 MiB); 6 MiB past the physical 0x34000000 DRAM end".

---

## 3. The `cmp` disassembly discrepancy (spec §10)

### 3.1 The defect

`git show 14a820e:crates/prime-cli/src/main.rs` — the ARM data-processing
formatter (inside `decode_arm`, `main.rs:402`):

```rust
635:        let no_rn = matches!(opc, 8..=11 | 13 | 15);
658:        d.hint = if no_rn {
659:            format!("{name}{sfx}{s_suffix} r{rd},{operand}")
660:        } else {
661:            format!("{name}{sfx}{s_suffix} r{rd},r{rn},{operand}")
662:        };
```

`no_rn` (line 635) conflates two different single-register cases:

* opc 13/15 — MOV/MVN: the single register is **Rd** (bits 15-12); line 659 is
  correct;
* opc 8..=11 — **TST/TEQ/CMP/CMN**: the single register is **Rn** (bits 19-16);
  the Rd field is SBZ (should be zero, architecturally ignored). Line 659 prints
  `rd` anyway.

`0xe3510000` = `1110 001 1 0101 0001 0000 0000 0000 0000`: cond AL, I=1,
opcode 1010 = CMP, S=1, **Rn = 0001 (r1)**, Rd = 0000 (SBZ), rot=0, imm8=0 →
`cmp r1, #0`. The baseline CLI prints `cmp r0,#0x0`. This is visible in the
project's own wall report — the 4M-step run prints, for the loop body:

```
0x30699b50 0xe1d010b0 A  ldrh r1,[r0]
0x30699b54 0xe3510000 A  cmp r0,#0x0      ← should be "cmp r1,#0x0"
```

(the instruction tests the `ldrh`'s r1 for the string terminator — it must be r1).
`web/disasm.js` gets it right because its formatter special-cases the test ops
and prints `rn`: `const TEST_OPS = new Set(['tst','teq','cmp','cmn'])`
(`web/disasm.js:22`) and `if (TEST_OPS.has(name)) return
`${name}${suffix} ${regName(rn)},${operand2}`;` (`web/disasm.js:154`).

### 3.2 Minimal fix (proposed — NOT applied; another agent owns that file)

In `crates/prime-cli/src/main.rs`, change only the `no_rn` arm (baseline lines
658-662) so the test ops print `rn` while MOV/MVN keep `rd`:

```rust
        d.hint = if no_rn {
            // TST/TEQ/CMP/CMN (opc 8..=11) name their one register in Rn;
            // MOV/MVN (13/15) use Rd.  The Rd field of a test op is SBZ.
            let reg = if matches!(opc, 8..=11) { rn } else { rd };
            format!("{name}{sfx}{s_suffix} r{reg},{operand}")
        } else {
            format!("{name}{sfx}{s_suffix} r{rd},r{rn},{operand}")
        };
```

No other baseline code reads `no_rn` (the `s_suffix` suppression at line 637 stays
correct: cmp/tst never show an `s`). `decode_arm` is private, so the test goes in
the same file.

### 3.3 One focused test

`main.rs` currently has no `#[cfg(test)]` module; add one at the end of the file:

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arm_test_ops_print_rn_not_rd() {
        let r = [0u32; 16];
        // 0xe3510000: cmp r1, #0 — Rn = r1 (bits 19-16); Rd = 0 is SBZ.
        // The baseline formatter printed "cmp r0,#0x0" for this word.
        assert_eq!(decode_arm(0, 0xe351_0000, &r).hint, "cmp r1,#0x0");
        // Contrast: cmp r0, #0 really encodes Rn = r0 — same string the bug
        // printed for the word above, so this assertion alone cannot catch it.
        assert_eq!(decode_arm(0, 0xe350_0000, &r).hint, "cmp r0,#0x0");
    }
}
```

Run with `cargo test -p prime-cli`. The first assertion fails on the baseline
(`"cmp r0,#0x0"`) and passes after the fix; the second pins the format so the
first cannot be "fixed" by cosmetically changing it.

### 3.4 Related defect found while verifying (out of §10's scope — flagging only)

The same file's **Thumb-16 format-2** formatter has the same class of bug:
`main.rs:147-149` prints `movs/cmp/adds/subs #imm8` with `rd = (i & 7)`
(`main.rs:121`), but format 2 encodes its register in **bits 10:8** —
`i & 7` is the low 3 bits of the immediate. Example: `0x2b10` is
`cmp r3,#0x10`; the baseline prints `cmp r0,#0x10`. It coincidentally looks
right whenever `imm8 & 7 == Rn` (e.g. `movs r0,#0x60` → 0x2060). The web
formatter's Thumb path should be diffed when this is fixed; I did not touch or
verify the web side for this encoding (the §10 deliverable is the ARM `cmp`).

---

## Answers for the P2 plan

1. **Timer block** — PrimeShim models `0x51000000`+`0x44` as verbatim storage for
   every write, with one synthesized value: 32-bit reads of `+0x40` (TCNTO4)
   return `0xa2 - (elapsed_ns/80µs mod 163)` from the host clock
   (`refs/primeshim/src/timer.c:16-19,33-47,255-270`). The firmware's own writes
   decode as: `+0x3c` TCNTB4 = reload 162; `+0x08` TCON with timer4 bits
   [22:20] = auto-reload/manual-update/start (`0x00600000` latch, `0x00500000`
   start, RMW with `bic #0x700000` at 0x306c3044-0x306c30a0); TCFG0/TCFG1 are
   never written — the rate is PrimeShim's 80 µs/tick constant, not in the
   firmware's writes. Time in the reference = host-monotonic synthesis + an
   absolute-schedule worker thread that calls the remembered
   `InterruptInitialize` fn as an **ordinary function** (`timer.c:53-56,
   162-176`) — not an exception entry, and not literally "in the interrupted
   thread's context" (the reference has no interrupted thread: the callback runs
   on its own pthread concurrently with the firmware's pthreads). The only mask
   is `g_irq_enabled` (Initialize/Enable/Disable; `InterruptDone` is a no-op);
   critical sections do **not** mask it. **Recommended ratio: 1 tick per 80
   executed instructions** (12,500 ticks per 10⁶ steps; one callback per 13,040
   steps; one OS tick-unit per 1,304 steps) — it reproduces PrimeShim's 80 µs
   tick and 76.69 Hz callback in a virtual second already defined by the
   baseline's `GetSysTime` (1 ms per 1000 instructions, `svc.rs:1608-1611`),
   so the MMIO timer and the service clock are the same clock.
2. **The 0x34600000 sweep** — it is a stack-relative over-read in the firmware's
   date→epoch-seconds conversion at `0x30699ff4` (the read is
   `ldreq r0,[r0,#-4]` at `0x3069a094`, walking the days-per-month table copy),
   driven by a **garbage month = 0x345f (13,407)** — because the baseline
   `GetSysTime` handler writes its 8 u16 fields with a 4-byte stride
   (`svc.rs:1624`), leaving Month/Day/Minute unwritten stack. Measured
   arithmetic closes exactly: 13,407 − 1 = 13,406 iterations, first unmapped read
   at r6=1079 → 0x34600000, last at r6=13,406 → 0x3460c09c, 12,328 words. **Not
   a DRAM-size model bug and not a legitimate scan**: the RAM window (image base
   + 64 MiB = [0x30600000, 0x34600000)) only sets where the runaway becomes
   visible; reads-return-0 plus the recorded-run report is what surfaced it.
   P2 should fix the stride (the sweep then disappears — use that as the
   regression signal) and keep the instrumentation; make reads-past-window
   faulting a recorded future decision, not an action.
3. **The `cmp` discrepancy** — the CLI's ARM data-processing formatter prints
   `rd` for the "no Rn" opcodes, but TST/TEQ/CMP/CMN (opc 8..=11) carry their
   single register in **Rn**; only MOV/MVN use Rd (`main.rs:635,658-662`,
   baseline 14a820e; visible in the wall report's `0x30699b54 0xe3510000
   "cmp r0,#0x0"`). Fix: print `rn` for opc 8..=11 in the `no_rn` arm (patch in
   §3.2, **not applied** — another agent owns the file), plus the unit test in
   §3.3 (`decode_arm(0, 0xe3510000, &r).hint == "cmp r1,#0x0"` with the
   `0xe3500000` contrast). A sibling bug exists in the same file's Thumb
   format-2 immediate path (`main.rs:121,147-149` prints bits 2:0 of the
   immediate as the register; format 2's register is bits 10:8) — flagged in
   §3.4, outside this deliverable.

---

## Appendix — live measurements (all 2026-12-06, UTC)

Baseline: commit `14a820e`, extracted via `git archive` to
`/tmp/p2notes/baseline` and built there (`cargo build --release -p prime-cli
--offline`, rustc/cargo 1.100.0) so the concurrently-edited working tree could not
affect the numbers. Firmware: `firmware/armfir-2025-15270.elf` (8,230,724 bytes,
PT_LOAD vaddr 0x30600000 filesz 0x75e08c memsz 0x7640f8, entry 0x30604ae8 —
read directly; ELF dump script `/tmp/p2notes/elfdump.py`).

* **A.1** 4M-step run, ~18:08-18:10 UTC:
  `./target/release/prime-run.exe firmware/armfir-2025-15270.elf --steps 4000000 --lenient`
  → 4,000,000 instructions, 0 undecoded; wall = 12-instruction loop
  `0x30699b2c..0x30699b58`, pc `0x30699b48`; mmio 12,330 reads / 12,330 distinct
  unmapped = the 12,328-word run `0x34600000..0x3460c09c` (all from pc
  `0x3069a094`) + `0x51000008` + `0x5100003c`; device writes `0x5100003c =
  0x000000a2` (pc 0x306c3058), `0x51000008 = 0x00600000` (pc 0x306c306c),
  `0x51000008 = 0x00500000` (pc 0x306c3080). Full output kept at
  `/tmp/p2notes/run4m.txt`.
* **A.2** Static disassembly of the firmware (not a run): `/tmp/p2notes/armdis.py`
  (purpose-built ARMv5 decoder for this pass) over the ELF; all instruction
  quotes in §1.2, §2.2, §3.1 come from it, with raw words printed next to every
  address. Load-bearing decodes (`ldreq r0,[r0,#-4]`, `ldr r12,[r0,#0x40]`, the
  `ldrh` field offsets in `0x3060b008`) were confirmed by A.3's measured state.
* **A.3** Frame probe, ~18:25 UTC: `examples/sweep_probe.rs` (added only to the
  /tmp baseline copy, never to the repo) run as
  `./target/release/examples/sweep_probe.exe firmware/armfir-2025-15270.elf`:
  first arrival at `0x3069a06c` at **step 80,616**, sp = 0x345fef18,
  month = 0x345f, year = 2025, hour = 5, second = 31 — the fingerprint of the
  4-byte-stride `GetSysTime` write (§2.3). Arithmetic check: sweep length
  13,406 − 1,079 + 1 = 12,328 words = the A.1 run length exactly.

Non-findings (searched, not present): `0x34600000`/`0x3069a094` do not occur in
`docs/evidence/analysis-trace.txt` (that trace covers the earlier `blx r2` wall
only); no TCFG0/TCFG1 writes anywhere in the 4M-step run; no other
`0x510000xx` accessors in the image besides `0x306c3044-0x306c30a0` (init) and
`0x306116a0-0x306116f8` (time reader), found by scanning for
`mov rX,#0x51000000` encodings and `0x51000xxx` literal-pool words.
