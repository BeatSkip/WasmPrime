# Boot after P1 — the scan is gone, the wall is now the clock

The close-of-P1 measurement for the boot-scan-unblock plan
(`docs/superpowers/plans/2026-12-06-boot-scan-unblock.md`): what the firmware
does once the directory scan terminates, recorded as the evidence the P2 plan
(time & delivery) argues from. Every number below was produced on 2026-12-06 by
the command printed next to it, on `firmware/armfir-2025-15270.elf`
(sha256 `33d4c0f9f94180b03c1327e8c5668e7fe0dd14cce8a2daa859db7e9f426335f5`),
rustc 1.100.0, from the tree at `8c2ff32` (branch `feature/boot-scan-unblock`).

## Step 1 — the strict measurement

```sh
cargo run --offline --release -q -p prime-cli -- \
  firmware/armfir-2025-15270.elf --steps 10000000 --hle-report
```

Run configuration (matters, because the numbers describe exactly this boot):
the CLI **attaches no workspace** — this is a *bare* boot. No `--feed` flag was
given, so the default feed applies (RTC epoch 2025-01-31T12:00:00Z, serial `0`,
current path `A:\`, 1 ms per 1000 instructions). Strict mode: no `--lenient`.
In this configuration `FSGetDiskRoomState` answers 0 free bytes (it is not
reached at this budget), `_wmkdir` answers -1 — the OS makes 185 attempts
anyway — and `CreateFile` answers 0, this layer's invalid-handle convention
(3 calls) — the same answers the tests' own boots produce.

| signal | value |
| --- | --- |
| instructions run | **10,000,000**, stop: instruction budget reached, **no fault** (pc `0x307ffabc`, arm) |
| decode | 0 undecoded words, 0 wrong-state instructions (instruction-set audit CLEAN, `--steps 10000000` as above, 2026-12-06) |
| services | 33,817 retired, **41 distinct**; busiest `0x10013` `OSEnterCriticalSection` ×10,824 (**32%**) |
| is `__wfindnext` still the busiest service? | **No. `__wfindnext` (0x10271) is gone from the reached set entirely — 0 calls in 10M instructions.** |
| MMIO | 64,926 reads / 3 writes over **3 distinct unmapped addresses**, all in PrimeShim's `TIMER_REGISTER_BASE` block: `0x51000008`, `0x5100003c`, `0x51000040` |
| device writes | `0x5100003c = 0xa2`, `0x51000008 = 0x00600000` then `0x00500000` (from pc `0x306c3058`/`0x306c306c`/`0x306c3080`) — the timer config the firmware polls and never reads back as time |
| gate line from `--hle-report` | **`parity gate: 41 reached, 10 unimplemented, 19 ported, 12 invented, 0 derived`** |

(command: the Step 1 command above; date: 2026-12-06)

### The 0x34600000 sweep is gone — a stronger P1 close than the plan expected

The plan's baseline ended its MMIO story with a stride probe past DRAM.
Re-measured on the pre-P1 tree (`a8107c1`, extracted with `git archive`,
strict, 2026-12-06): **12,330 unmapped reads — a 12,328-word linear sweep
`0x34600000..0x3460c09c`** (the first word past the 64 MB DRAM window
`0x30600000..0x34600000`, one read per 4-byte address, all from pc
`0x3069a094`), plus the two timer words. The old boot_wall tripwire pinned the
same 12,330 at 4M steps ("the sweep is finished before 2M steps and never
grows"). After Task 8's `GetSysTime` stride fix the sweep is **gone**:

| measurement | before (pre-P1 tree `a8107c1`, 2M steps, strict, 2026-12-06) | after (this tree, 10M steps, strict, 2026-12-06) |
| --- | --- | --- |
| command | `./target/release/prime-run.exe firmware/armfir-2025-15270.elf --steps 2000000 --hle-report` (on the `a8107c1` tree) | the Step 1 command above |
| unmapped reads from `0x34600000`… | 12,328 (the entire sweep, `0x34600000..0x3460c09c`) | **0** |
| distinct unmapped addresses | 12,330 | **3** (`0x51000008`, `0x5100003c`, `0x51000040` — the timer block) |
| what the reads are | a one-pass stride probe past DRAM | the firmware **polling a timer that never ticks** (64,926 reads at 10M steps, growing with the budget) |

The scan terminates **and** the runaway walk is gone. What remains is the
next wall, and it is exactly the one the P2 plan targets: a firmware waiting on
a clock that never advances.

### What the boot is doing now: the event-wait retry

The 2M..4M window of a split run is a pure, flat loop — measured with
`./target/release/prime-run.exe firmware/armfir-2025-15270.elf --steps 4000000`
and the 2M/4M census of the same commands on 2026-12-06:

- every call past 2M steps is one round trip of
  `OSEnterCriticalSection` (0x10013) + `OSWaitForEvent` (0x1000e) +
  `OSLeaveCriticalSection` (0x10014) — **2,339 of each, 7,017 total**, and
  **no other service's count moves** between 2M and 4M steps;
- `OSWaitForEvent` answers `WAIT_TIMEOUT` at once (the event is never set), so
  the loop's MMIO is the timer poll: the window adds 14,036 unmapped reads, all
  inside the timer block (`0x51000008`/`0x5100003c`/`0x51000040`);
- the run still ends on the budget with forward progress in the last 64
  instructions — this is a wait, not a decode or memory fault.

## The new service mix

The full census at 10M steps (Step 1 command, 2026-12-06), in first-hit order —
this is the reached set P2 starts from. The count is the boot's own; the state
is the provenance table (`crates/prime-core/src/svc.rs`).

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
| `InterruptDisable` 0x10020 | 1 | Invented |
| `InterruptInitialize` 0x1001e | 1 | Invented |
| `InterruptDone` 0x10021 | 1 | Invented |
| `LCDOn` 0x10029 | 1 | Ported |
| `GetMasterIDInfo` 0x100c1 | 1 | Invented |
| `lrealloc` 0x10039 | 59 | Ported |
| `CreateFile` 0x102a7 | 3 | Ported |
| `OSEnterCriticalSection` 0x10013 | 10,824 | Ported |
| `OSLeaveCriticalSection` 0x10014 | 10,824 | Ported |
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
| `OSWaitForEvent` 0x1000e | 10,818 | Invented |

The 10 `Unimplemented` services are the P2+ wall list: the file/profile family
(`__wfopen`, `__wremove`, `_wchdir`, the two `_PrivateProfileString`), the
identity/settings pair (`SetSystemVariable`, `SetAutoPowerOff`), the display
entry point (`GetActiveLCD`), and the handle plumbing (`DeviceIoControl`,
`CloseHandle`).

## The first service reached that was not reachable before

**`__wremove` (0x10274)** — first hit at pc `0x307fda24`, 22 calls in the 10M
run. It is the first entry in the new census's first-hit order that the pre-P1
baseline never reached.

Measured against the pre-P1 tree (`a8107c1`, extracted with
`git archive`, strict, `--steps 2000000 --hle-report`, 2026-12-06): the baseline
reaches 38 distinct services and `__wremove` is not among them. Diffing the
two reached sets:

- out: `__wfindnext` 0x10271 (was ×2,053 at 2M in the baseline — the wall itself);
- in: `__wremove` 0x10274, `DeviceIoControl` 0x102ac, `CloseHandle` 0x102ad,
  `OSWaitForEvent` 0x1000e (×10,818 at 10M — the loop the boot now lives in).

38 − 1 + 4 = 41, the measured reached set at every budget tried (2M, 4M, 10M).

## The gate line is this run's numbers (census snapshot semantics)

`--hle-report` prints the census at the end of the run, *after* the CLI's
instruction-set audit pass has re-booted the machine; the census lives in
thread-local state that `svc::State::sync` (`crates/prime-core/src/svc.rs`,
the `GENERATION` check) clears the moment a fresh `Cpu` dispatches. So the
printed table is the audit replay's census, and the claim "these are the
measured run's numbers" needed proof, not assertion. Verified two ways, both on
2026-12-06:

1. **`--no-audit`**: the same Step 1 command with `--no-audit` (no re-boot, so
   the census *is* the measured run's by construction) prints a census
   byte-identical to the audited run's — same 41 rows, same counts, same gate
   line `41 reached, 10 unimplemented, 19 ported, 12 invented, 0 derived`
   (`diff` of the two `=== HLE SERVICE CENSUS ===` blocks: empty).
2. **the run's own counters**: the run report's per-machine table
   (`report.svc_by_id`, which the audit pass cannot touch) says
   `#0x10013 ×10,824, #0x10014 ×10,824, #0x1000e ×10,818, #0x10037 ×709,
   #0x1003a ×229, #0x10277 ×185` — exactly the census's counts for the same
   services.

The two boots are deterministic replays of each other, which is why the
replay's census equals the measured run's.

## Does the default serial `0` change the boot path?

No observable difference. A 2M-step strict run fed a serial of `738200005`
(`--feed` a feed file differing from the default only in its `serial` line;
command `./target/release/prime-run.exe firmware/armfir-2025-15270.elf
--steps 2000000 --feed <serial-738200005> --hle-report`, 2026-12-06) reproduces
the default serial-`0` run's report lines and census byte-for-byte: same
5,746 retired / 41 distinct, same pc `0x30679a44`, same 8,784/3 MMIO, same
gate line. The serial is read back through `GetMasterIDInfo` and nothing on
the measured boot path branches on it. Task 8's concern that a serial of `0`
might read as "unprogrammed" is therefore not observable at this budget; the
feed remains the right place to change it if a later phase proves otherwise.

## Companion measurements (same tree, same date)

| budget | command | retired / distinct | busiest | MMIO r/w | gate line |
| --- | --- | --- | --- | --- | --- |
| 2M | `./target/release/prime-run.exe firmware/armfir-2025-15270.elf --steps 2000000 --hle-report` | 5,746 / 41 | `0x10013` ×1,467 (26%) | 8,784 / 3 | 41 / 10 / 19 / 12 / 0 |
| 4M | same with `--steps 4000000` | 12,763 / 41 | `0x10013` ×3,806 (30%) | 22,820 / 3 | 41 / 10 / 19 / 12 / 0 |
| 8M | same with `--steps 8000000` | 26,800 / 41 | `0x10013` ×8,485 (32%) | 50,890 / 3 | 41 / 10 / 19 / 12 / 0 |
| 10M | the Step 1 command | 33,817 / 41 | `0x10013` ×10,824 (32%) | 64,926 / 3 | 41 / 10 / 19 / 12 / 0 |

The wasm artifact rebuilt this task (193,789 B, sha256
`bbe0860fa2ccefa948b164af288e27c4e4cd289982971e8128adf9c75d233193`) reproduces
the native CLI on the ELF target exactly: `node web/verify.mjs
--steps=1000000 --chunks=10` (2026-12-06) runs the same 10,000,000
instructions with no fault at the same pc `0x307ffabc`, 64,926/3 MMIO and 41
census rows; `node web/verify.mjs` is 31/31 and `node web/page-check.mjs`
passes against it.

## Verdict

P1 is closed, and more decisively than the plan's threshold asked: not only
has the `__wfindnext` flood stopped (0 calls, out of the reached set), the
runaway `0x34600000` walk it masked is gone too. The boot now walks into the
OS's own idle path — event wait, timer poll — and stops only because the step
budget runs out. The next wall is time & delivery (P2): make the timer at
`0x51000000` tick and deliver callbacks on exact steps, and `OSWaitForEvent`'s
10,818 timeouts become progress.
