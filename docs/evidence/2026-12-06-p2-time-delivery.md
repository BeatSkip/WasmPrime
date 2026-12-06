# Boot after P2 — the clock ticks, delivery lands on exact steps

The close-of-P2 measurement for the time & delivery plan
(`docs/superpowers/plans/2026-12-06-p2-time-delivery.md`): what the firmware
does once the timer block at `0x51000000` ticks by executed instructions and
the interrupt callback is delivered as an ordinary call at exact step
boundaries, recorded as the evidence the P3 plan (display) argues from. Every
number below was produced on 2026-12-06 by the command printed next to it, on
`firmware/armfir-2025-15270.elf`
(sha256 `33d4c0f9f94180b03c1327e8c5668e7fe0dd14cce8a2daa859db7e9f426335f5`),
rustc 1.100.0, from the tree at `e4867ef` (branch `feature/p2-time-delivery`;
the plan's Tasks 1-6 merged, Task 6's wasm parity exports included).

## Step 1 — the strict measurement

```sh
cargo run --offline --release -q -p prime-cli -- \
  firmware/armfir-2025-15270.elf --steps 10000000 --hle-report
```

Run configuration (the same bare boot as the P1 close): the CLI attaches no
workspace, the default feed applies (RTC epoch 2025-01-31T12:00:00Z, serial
`0`, current path `A:\`), the timer ratio is the feed's `ticks_per_step = 80`
(`DEFAULT_STEPS_PER_TICK`), strict mode — no `--lenient`. Wall time: 4.3 s
(10M steps plus the instruction-set audit's 10M-step replay).

| signal | value |
| --- | --- |
| instructions run | **10,000,000**, stop: instruction budget reached, **no fault** (pc `0x306116a4`, arm — inside the firmware's race-free TCNTO4 reader at `0x306116a0`) |
| decode | 0 undecoded words (the instruction-set audit's one caveat is below) |
| timer ticks | **123,977** — `(10,000,000 − 81,808) ÷ 80` exactly; the firmware's TCON start write arms the timer at **step 81,808**, not at step 0 |
| callbacks delivered | **760** at exact step boundaries — one per completed 163-tick cycle (`TCNTB4 = 0xa2` → cycle = 163 ticks = 13,040 steps), the first at the **step 94,849** boundary (its cycle completes mid-step 94,848) |
| callbacks suppressed | **0**, first suppressed step: none — no cycle boundary lands with the irq masked or a critical section held at this budget |
| the OS tick global (`0x30d57a2c`) | reads **7,610** = its image-shipped base 10 + 10 × 760 deliveries — the deadline ISR's `add r0,r0,#0xa` ran exactly once per delivery |
| blocks (the blocked-wait report) | **1**: kind `event`, object `0x341c20f0` (the boot's own event), **7,798 timeout waits from step 760,425**, waiter pc `0x307fbd5c` (the OSWaitForEvent gate), sets 0 — nothing ever set it |
| services | 25,519 retired, **41 distinct**; busiest `0x10013` `OSEnterCriticalSection` ×7,805 (**31%**, the CLI's own rounding of 30.57); `InterruptDone` **×761** (760 ISR calls + the bring-up call) |
| MMIO | **50,047 reads / 3 writes, 0 distinct unmapped addresses** — the timer block is mapped device traffic now; the reads are the timer poll (`0x51000008`, `0x5100003c`, `0x51000040`) |
| device writes | `0x5100003c = 0xa2`, `0x51000008 = 0x00600000` then `0x00500000` (from pc `0x306c3058`/`0x306c306c`/`0x306c3080`) — the timer config, now read back as time |
| gate line (`--hle-report`) | parity gate: **41 reached, 10 unimplemented, 22 ported, 9 invented, 0 derived** |

(command: the Step 1 command above; date: 2026-12-06)

## The end-state classification: budget-while-blocked

The run ends **on the instruction budget while blocked** — the block is the
boot's event (`0x341c20f0`), waited on at `0x307fbd5c` since step 760,425 and
never set. **The `OSWaitForEvent` retry loop did not exit**: the last retired
service is `#0x1000e` (`OSWaitForEvent`) from the same waiter pc, the block's
`sets` count is 0, and no service the ISR could post an event through
(`OSSetEvent` is not in the reached set) was ever called — the deadline ISR's
only SDKLIB call is `InterruptDone`, once per delivery. The 2M measurement
Batch C recorded (1,052 waits, 0 suppressions) grew to 7,798 waits at 10M:
the loop keeps retrying, and the answer it polls the timer for never comes
within this budget.

**No service was reached that the P1 boot never reached.** The reached set is
the same 41 numbers as P1's close (P1's own record:
`docs/evidence/2026-12-06-boot-after-p1.md`); what moved is the mix and the
provenance, not the set: the three `INTERRUPT_*` entries moved
`Invented` → `Ported` (Task 3, citing `refs/primeshim/src/timer.c:162-175,
183-186, 188-193`), which is the whole gate-line move from
`19 ported / 12 invented` to **`22 ported / 9 invented`**. Whether the boot
ever walks past the event-wait retry — the P3/P4 hope, since the ISR's
deadline handlers are what should post the event — is a question for a longer
budget, honestly left open by this run.

### One instruction-set-audit caveat, recorded not hidden

The audit pass reports `101` wrong-state instructions
(`arm-executing-thumb=101`), one bad switch at **step 746,848**: pc
`0x307fb356`, word `0x47a0` (Thumb `blx r4` → `0x30600075`), "encoding
requires thumb state, the core stayed in arm state". This is the audit's one
blind spot against P2's delivery model, not a decode regression: the audit
decodes the instruction at the boundary pc, then checks the state after
`Soc::step` — but the callback delivery happens *inside* that step, at its
entry, preempting the decoded instruction. The 51st delivery (step 746,848)
preempted exactly a Thumb `blx`; the delivery entered the firmware's deadline
ISR at `0x306073d0` — ARM code, entered in ARM state per the interworking
rule (the registered handler is even) — so the audit reads "expected Thumb,
got ARM" and counts the ISR's own ~100 ARM instructions (steps 746,849
through 746,949) as a wrong-state window. The window is identical at every
budget tried (one delivery, one preemption of a mode-switching branch), and
the delivery itself is proven correct by the measurements above: the OS tick
global advances by exactly 10 per delivery (`10 + 10 × 760`), and the
callback tests (`tests/callback.rs`) pin delivery, return and suppression
exactly. The audit instrument predates step-boundary preemption; teaching it
about the callback boundary is a follow-up, not a P2 defect.

## Time & delivery facts, pinned for reuse

- **Arm step 81,808**: the TCON start write (`0x00500000` from pc
  `0x306c3080`) executes at step 81,808; from there
  `ticks(budget) = (budget − 81,808) ÷ 80` exactly — verified at 94,847
  (162), 94,848 (163 — the first cycle completes mid-step), 2M (23,977), 4M
  (48,977), 8M (98,977) and 10M (123,977).
- **First delivery: step 94,849** — the boundary after the first cycle
  completes during step 94,848 (`timer_pending = 1`, callbacks 0 at 94,848;
  callbacks 1 at 94,849, measured by bisection).
- **Cadence**: one delivery per 163 ticks = **13,040 steps** (`TCNTB4 = 0xa2`
  → 163-tick cycles, 80 steps per tick), so delivered callbacks at a budget
  = completed cycles = `ticks ÷ 163` (147 at 2M — the cross-parity constant
  `tests/callback.rs::native_delivery_count_at_two_million` pins and
  `web/verify.mjs` asserts in wasm at the same budget; 300 at 4M; 607 at 8M;
  760 at 10M).
- `InterruptDone` count = deliveries + 1 (the bring-up call) at every budget
  tried.

## Companion budgets (same tree, same date, same command with `--steps N`)

| budget | retired / distinct | busiest | MMIO r/w | ticks | delivered / suppressed | block waits | OS tick global |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 2M | 4,668 / 41 | `0x10013` ×1,059 (23%) | 6,806 / 3 | 23,977 | 147 / 0 | 1,052 | 1,480 |
| 4M | 9,879 / 41 | `0x10013` ×2,745 (28%) | 17,617 / 3 | 48,977 | 300 / 0 | 2,738 | 3,010 |
| 8M | 20,312 / 41 | `0x10013` ×6,121 (30%) | 39,248 / 3 | 98,977 | 607 / 0 | 6,113 | — |
| 10M | 25,519 / 41 | `0x10013` ×7,805 (31%) | 50,047 / 3 | 123,977 | 760 / 0 | 7,798 | 7,610 |

Command: the Step 1 command with `--steps 2000000` / `4000000` / `8000000`;
the ticks/callbacks/blocks columns are the run report's fields (the CLI does
not print them; measured through the same bare boot in the test harness,
`support::boot()` + `run(N)` at ratio 80 — which reproduces the CLI's printed
svc/MMIO numbers exactly at every budget).

The 2M..4M window of a split run is still a flat loop, now with a second
occupant: **5,211 calls = 1,686 `OSEnterCriticalSection` + 1,686
`OSWaitForEvent` + 1,686 `OSLeaveCriticalSection` + 153 `InterruptDone`** —
the window's 153 delivered callbacks each run the ISR, which retires exactly
one `InterruptDone`. A 2M+2M split run reproduces a single 4M run exactly
(svc totals, MMIO totals, ticks, callbacks, block waits — all identical),
which is what the re-pinned `boot_wall` test asserts.

## The service mix at 10M steps

The full census (Step 1 command, 2026-12-06), in first-hit order — the same
41 rows as P1; counts and states are this run's. The state is the provenance
table (`crates/prime-core/src/svc.rs`).

| service | count | state |
| --- | --- | --- |
| `GetCurrentPathA` 0x10119 | 1 | Invented |
| `ProgramIsRunningA` 0x1011a | 3 | Invented |
| `WriteComDebugMsg` 0x102a1 | 2 | Ported |
| `_LoadLibraryA` 0x10286 | 1 | Ported |
| `_GetModuleFileNameA` 0x10287 | 1 | Ported |
| `_OpenFile` 0x100ec | 2 | Ported |
| `_FindResourceW` 0x10293 | 1 | Ported |
| `_CloseFile` 0x100ef | 1 | Invented |
| `_FreeLibrary` 0x10297 | 1 | Invented |
| `GetApplicationHeadInfoA` 0x102cb | 1 | Invented |
| `lcalloc` 0x10038 | 1 | Ported |
| `_afnsplit` 0x100c5 | 1 | Ported |
| `_afnmerge` 0x100c6 | 1 | Ported |
| `_lfree` 0x1003a | 229 | Ported |
| `lmalloc` 0x10037 | 709 | Ported |
| `OSInitCriticalSection` 0x10012 | 3 | Ported |
| `OSCreateEvent` 0x1000d | 2 | Ported |
| `SetSystemVariable` 0x1004c | 2 | **Unimplemented** |
| `SetAutoPowerOff` 0x1002f | 1 | **Unimplemented** |
| `GetSysTime` 0x100a5 | 1 | Invented |
| `GetActiveLCD` 0x1008d | 3 | **Unimplemented** |
| `InterruptDisable` 0x10020 | 1 | **Ported** (was Invented — P2 Task 3) |
| `InterruptInitialize` 0x1001e | 1 | **Ported** (was Invented — P2 Task 3) |
| `InterruptDone` 0x10021 | **761** | **Ported** (was Invented; ×1 at P1 — now the ISR's per-delivery call) |
| `LCDOn` 0x10029 | 1 | Ported |
| `GetMasterIDInfo` 0x100c1 | 1 | Invented |
| `lrealloc` 0x10039 | 59 | Ported |
| `CreateFile` 0x102a7 | 3 | Ported |
| `OSEnterCriticalSection` 0x10013 | 7,805 | Ported |
| `OSLeaveCriticalSection` 0x10014 | 7,805 | Ported |
| `OSCreateThread` 0x10000 | 1 | Ported |
| `_GetPrivateProfileString` 0x10111 | 1 | **Unimplemented** |
| `_WritePrivateProfileString` 0x10112 | 3 | **Unimplemented** |
| `_wmkdir` 0x10277 | 185 | Invented |
| `__wfopen` 0x1026f | 74 | **Unimplemented** |
| `_wchdir` 0x10279 | 3 | **Unimplemented** |
| `_wfindfirst` 0x10270 | 23 | Ported |
| `__wremove` 0x10274 | 22 | **Unimplemented** |
| `DeviceIoControl` 0x102ac | 4 | **Unimplemented** |
| `CloseHandle` 0x102ad | 1 | **Unimplemented** |
| `OSWaitForEvent` 0x1000e | 7,798 | Invented |

The 10 `Unimplemented` services are the same P2+ wall list as P1's close: the
file/profile family (`__wfopen`, `__wremove`, `_wchdir`, the two
`_PrivateProfileString`), the identity/settings pair (`SetSystemVariable`,
`SetAutoPowerOff`), the display entry point (`GetActiveLCD` — P3's first
target), and the handle plumbing (`DeviceIoControl`, `CloseHandle`).

## The wasm parity (Task 6's exports, the spec's "same step in native and wasm")

The wasm artifact rebuilt from this tree (`tools/build-web.sh`, 2026-12-06):
**202,372 B**, sha256
`78a240cde51ca71e749b5202b8c0205d67c8317330b22ea9a7652d7d081b7449`
(wasm32-unknown-unknown release). `node web/verify.mjs --steps=1000000
--chunks=10` (2026-12-06) runs the same 10,000,000 instructions with **no
fault at the same pc `0x306116a4`**, the same 50,047/3 MMIO, the same 41-row
census, and the same timer facts the native run reports: **123,977 ticks,
760 delivered / 0 suppressed, 0 unmapped, 1 block**. The cross-parity check
`web/verify.mjs` now pins — a fresh wasm boot run to exactly 2,000,000 steps
delivers **147 callbacks**, the native constant `N` at the same budget
(`tests/callback.rs::native_delivery_count_at_two_million`).

`node web/verify.mjs` is **35/35** on both containers (the count moved from
31: four timer-parity checks — ticks, the native delivery constant, the
mapped timer block, the blocked-wait report — plus the DECODER_TESTS format-2
regression case `0x2b10 → 'cmp r3,#16'`), and passes in every parameterized
invocation tried (`--fw=img`, `--steps=1000000 --chunks=10`,
`--steps=200000 --chunks=10`, and the below-arm-step `--steps=94848
--chunks=1`, where the tick check pins 163 and the block check honestly
reports the boot has not reached the wait loop). `node web/page-check.mjs`
passes in all four variants (default, `--fb=0x30602000`, `--fw=img`,
`--fw=img --fb=0x80002000`) — **no page expectation moved**: the page's pins
are structural (fault kind, the no-`blx r2` re-baseline, redraw guards), and
the live timer faults nowhere inside the page's frame budget.

## The re-baselined pins (this commit, deliberately)

`crates/prime-core/tests/boot_wall.rs` — the timed boot moved every pinned
number (P2's by-design move, exactly as the plan's Task 2 predicted):

| pin | P1 value | P2 value (measured) | why it moved |
| --- | --- | --- | --- |
| 4M `mmio_reads` | 22,820 | **17,617** | the timer block is mapped device traffic; with delivery live the wait loop polls a now-ticking TCNTO4 and the loop retires fewer polls per budget (Batch A's mid-P2 23,333 was pre-delivery: the reader re-reading a live counter; the ISR's own instructions now consume budget inside the loop) |
| 4M busiest share | 29% (3,806 of 12,763) | **28% (2,745 of 9,879)** | the ISR's 300 `InterruptDone` calls at 4M add retired calls without touching the busiest service |
| window `mmio` delta 2M..4M | 14,036 | **10,811** | same cause as the 4M pin |
| window call equality | `enter + leave + wait` | **`enter + leave + wait + done`** | the window's 153 delivered callbacks each retire one `InterruptDone` inside the loop |
| unmapped set | 3 timer addresses | **0 addresses** | the timer block is mapped (Task 2); nothing else in this boot touches unmapped MMIO |

`crates/prime-core/tests/service_census.rs` — **unchanged**: 41 reached / 10
unimplemented at 2M is still the timed boot's census (the INTERRUPT_* state
moves do not change the gate's two counts, and no service enters or leaves
the reached set).

`web/verify.mjs` — the new pins are this file's measured constants: ticks via
the arm step 81,808 (the check evaluates the measured constant at whatever
budget the run used — 98,977 at the 8M default), `prime_callbacks() === 147`
at the same 2M budget as the native pin, `prime_unmapped_count() === 0` on
the ELF (1 on the update image: its loader's single device write
`0xfc07e060`), and the blocked-wait row (event `0x341c20f0`, first wait step
760,425, waiter pc `0x307fbd5c`, waits growing with the budget).

## Verdict

P2 is closed on its own terms: the timer block ticks by executed instructions
(123,977 ticks at 10M, exactly `(steps − 81,808) ÷ 80`), the firmware's
interrupt callback is delivered as an ordinary call at exact step boundaries
(760 deliveries at 10M, one per 13,040-step cycle, zero suppressions, the OS
tick global advancing by exactly 10 per delivery), the mask state is honoured
and the blocked wait is *reported* instead of burning budget invisibly — and
native and wasm assert the same delivery numbers (147 at 2M, in both). What
P2 did not do is walk the boot past the event-wait retry: at 10M steps the
boot still waits on its never-set event, now honestly classified as a block.
The next wall is display (P3): `GetActiveLCD` is unimplemented, the ISR's
deadline handlers run but post no event this boot waits on, and the page
still draws the status panel instead of pixels.
