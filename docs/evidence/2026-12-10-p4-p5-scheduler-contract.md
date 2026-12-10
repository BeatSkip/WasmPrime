# P4 + P5 scheduler contract — design closure and remaining evidence gaps

**Date:** 2026-12-10  
**Scope:** design evidence for the coupled input/thread scheduler (P4 + P5), per `docs/arena-development.md` Brief 1.  
**Firmware:** `firmware/armfir-2025-15270.elf`  
**SHA-256:** `33d4c0f9f94180b03c1327e8c5668e7fe0dd14cce8a2daa859db7e9f426335f5`  
**Status:** the 124-byte packet ABI, bounded core GetEvent queue, CPU context snapshots, and a first cooperative guest-thread scheduler slice are implemented in this working tree. Exact firmware caller cross-check, browser/feed wiring, wait-object blocking/wakeup, and runtime validation remain open.

## Method and limits

This is a synthesis of the checked-in first-party notes and the current implementation, not a new firmware measurement. The firmware hash was checked in this run:

```console
$ sha256sum firmware/armfir-2025-15270.elf
33d4c0f9f94180b03c1327e8c5668e7fe0dd14cce8a2daa859db7e9f426335f5  firmware/armfir-2025-15270.elf
```

Source reviewed with `sed`/`grep` on `docs/arena-development.md`, `docs/evidence/2026-12-06-research-agenda-part1.md`, `docs/evidence/2026-12-06-research-agenda-part2.md`, `docs/evidence/2026-12-06-p2-time-delivery.md`, `docs/superpowers/specs/2026-12-06-wasm-g2-parity-design.md` §§8.4–8.8, `crates/prime-core/src/soc.rs`, `crates/prime-core/src/svc.rs`, `crates/prime-core/src/cpu.rs`, and the read-only reference checkouts. Reference revisions used: PrimeShim `c4e8f3358be3176ec289cf34d613b9062e5544d2` (`git -C refs/primeshim rev-parse HEAD`) and PrimeU2 `d20acad1ba329f8a4efd475a0f312eae5607702a` (`git -C refs/primeu2 rev-parse HEAD`); both were cloned from their documented GitHub repositories for this review. In this environment `cargo`/`rustc` are absent; `cargo test --offline --release --no-fail-fast --workspace` could not run (`cargo: command not found`). No runtime measurement below is claimed as newly reproduced.

The fixture hash above is the current `firmware/SHA256SUMS` value. This deliberately supersedes the stale `156c2a0c…` ELF hash printed in the header of `2026-12-06-research-agenda-part1.md`; the later P3 evidence and the checked-in manifest agree on `33d4c0f9…`.

## Implementation checkpoint (2026-12-10)

The current branch now has `CpuContext` save/restore for the complete register/bank/Thumb/exception snapshot, plus a first deterministic scheduler in `Soc`: `OSCreateThread` creates an independent HLE thread context and bounded DRAM stack, deferred threads stay suspended until resumed, suspend/resume/terminate/exit update scheduler state, and `OSSleep`, semaphore/event waits, and message-queue get yield cooperatively (the existing immediate HLE wait result is unchanged). Each thread receives a monotonically assigned deterministic ID, cached priority, stack bounds, and scheduler state in `RunReport`; priority breaks ties by a rotating scan from the next thread. Create return has a one-instruction inhibit so the caller can store the returned handle before a pending switch. Callback frames remain atomic: pending switches wait for their return sentinel.

This is deliberately **cooperative**, not arbitrary 64-instruction preemption: the references identify guest spinlocks, but no lock-range/ownership map is yet implemented. Wait services still use the existing immediate HLE behavior rather than suspending a waiter with an event/semaphore deadline. The synthetic scheduler unit test exercises deferred creation, resume, context round trips, and switch accounting. Rust syntax parsing and `git diff --check` pass; actual compilation and test execution are still blocked because this environment has no Rust toolchain.

## 1. Callback frames and coroutine contexts

### Established behavior

`Soc::timer_callback_boundary` runs before instruction fetch (`soc.rs:575-624`). A due timer cycle is held pending while a callback frame is open; when delivery is permitted, the implementation saves all `r0..r15` and CPSR in `CallbackFrame`, sets LR to `TIMER_CALLBACK_RETURN`, and enters the handler as an ordinary function, interworking according to the handler pointer's low bit. Reaching the sentinel at a later step boundary restores the saved register file and CPSR. The existing no-reentrancy rule is what gives each completed timer cycle exactly one delivery: cycles completing while a handler is active remain pending.

PrimeShim calls the registered function pointer from `timer_expiration_handler` (`refs/primeshim/src/timer.c:51-57`), reached by its timer worker (`:95-116`); `InterruptInitialize` stores the callback (`:162-175`). That is a function call, not guest IRQ-mode exception entry. The firmware-side path and addresses are catalogued in `2026-12-06-research-agenda-part1.md` §2, and current `soc.rs:575-624` specifies the emulator's instruction-boundary save/restore. The scheduler must preserve that behavior rather than turn the callback into an IRQ-mode exception.

### Proposed composition contract

1. A callback belongs to the currently running guest thread. Its ordinary-call stack is that thread's stack; no synthetic callback thread is introduced.
2. A scheduler context must include the complete CPU execution context, not merely visible `r0..r15` and CPSR: banked mode registers/SPSRs, Thumb IT state, and any active callback frame state must travel together.
3. The initial implementation must be **callback-atomic with respect to thread switching**: do not switch guest threads while `callback_frames` is non-empty. Timer cycles may accrue while the callback runs, but remain pending and are delivered after the sentinel restores the interrupted thread. Explicit-yield requests from inside a callback are deferred until after the sentinel.
4. A switch occurs only after the callback has returned and at an instruction boundary. Thus no callback frame is open across a switch, and the existing exactly-once accounting remains a single SoC-level queue of pending cycles.
5. If later evidence requires yielding from inside a callback, move the callback frame stack into the owning thread context before enabling that behavior; do not leave it as an unowned global stack.

This is the conservative composition: it preserves today's callback semantics while avoiding the ambiguous case where a callback frame is captured in one coroutine and restored in another.

## 2. Single-CPU serialization and spinlocks

The prior firmware audit records `SWP` at `0x3072da34` (`e1002091`) and six callers, including the input-queue paths `0x306087d4` and `0x30699024`; the `SWP` decoder is already present in the current `cpu.rs`. The same audit identifies a separate unlock helper at `0x3072da40` and thread teardown callers. These are firmware spinlock paths, not necessarily the OS critical-section API tracked by `svc::critical_depth()`.

On one emulated CPU, a thread that is descheduled after acquiring a guest spinlock cannot make progress while another runnable thread spins on that lock. Therefore, `critical_depth() == 0` alone is not a sufficient proof that a context switch is safe: it only covers the modeled OS critical-section calls, not every firmware `SWP` lock.

### Proposed safe-point rule

- Timer ticks set a deterministic reschedule request; they do not themselves authorize a switch at an arbitrary instruction boundary.
- Initially, perform switches only at explicit scheduler services (`OSWaitForEvent`, `OSWaitForSemaphore`, `OSSleep`, `OSExitThread`/termination) and at tick boundaries proven to be outside all non-yielding lock regions. Keep execution within lock acquire/release code non-preemptible.
- Never switch from the `OSCreateThread` return boundary until its caller has executed the immediately following store of the returned handle to `[wrapper+0]`. The firmware audit shows this store follows the create call at each static site; set a one-instruction preemption inhibit on return and keep the new child staged/not-yet-runnable until that store is retired.
- Add lock-region recognition/ownership to the scheduler before enabling general tick preemption. Do not infer safety from “no host thread ran concurrently”: that is precisely the mismatch that can strand a guest lock owner.
- If the lock-region map is not yet implemented, favor cooperative switching at explicit yields over speculative preemption. This is deterministic and safe, although it is a temporary restriction on the spec's desired tick-granular preemption.

**Open evidence required:** a fresh disassembly of each acquire/release caller and the loop body is needed to define lock-safe ranges or a more general lock-depth instrumentation contract. The checked-in notes establish the SWP sites/callers but do not provide enough detail to claim all of those ranges here.

## 3. HLE state ownership

All guest threads execute on one host thread, so the present `thread_local!` service state cannot stand in for guest-thread-local state. Split the service model into process/global data and current-thread data before enabling concurrency.

| State currently represented in `svc::State` | Proposed owner | Reason / scheduler treatment |
|---|---|---|
| `objects`, descriptor addresses, queues, LCD state, timer IRQ handlers, vectors, device handles, VFS-backed file/find handles, strings and guest allocations | Global process state | These are guest-visible shared handles/objects. A thread switch must not clear or clone them. |
| `settings`, attached workspace identity, clock/feed configuration | Global machine/process state | The feed defines one deterministic machine identity; all guest threads observe it. |
| service census (`order`, `counts`, `first_pc`, `implemented`), recent-call journal, slot journal, call sequence | Global instrumentation | Reports describe the whole guest process/run, not one thread. Keep event ordering deterministic across switches. |
| timer enabled state, callback handler map, timer pending cycles, LCD power/contrast and global critical-section aggregate | Global machine state | These coordinate the shared virtual device/peripheral. Per-object critical-section owner/recursion must still be tracked separately if the firmware relies on ownership. |
| `last_error` | Per guest thread | PrimeU2 routes set/get through `sThreadHandler` (`refs/primeu2/PrimU/svc_thread.cpp:277-293`) and stores an error in a new thread descriptor (`:99-101`); switching must save/restore it, not share one process-global value. |
| wait bookkeeping (`wait_stats` today) | Split: wait-object state global; waiter records per guest thread | A wait is attached to a shared event/semaphore/message queue but each blocked thread needs its own wait kind, object, timeout/deadline and result. Existing aggregate counters remain report instrumentation. |
| `open_files` / `find_handles` and their cursor/context | Global per-handle objects; ownership metadata may be per thread | Handles must remain usable across scheduler switches and preserve reference-like shared-handle behavior. Do not clone the cursor on every switch. Confirm whether close-on-thread-exit is required from reference sources before adding that policy. |
| `slept_ms` | Per-thread pending sleep deadline plus global virtual time | Time advances from executed steps/ticks globally; each sleeping thread has its own wake deadline. |
| guest CPU context, stack allocation, run state, priority, pending wake/result | Per guest thread | Required for coroutine scheduling; must include the full CPU context described in §1. |

The census and service-object containers remain global even if the implementation later introduces a small `ThreadLocalState` for `last_error`, wait result, and thread-local errno-like values. This avoids accidentally duplicating handles or corrupting report counts when `svc::State` is split.

## 4. Deterministic scheduling points and ordering

Use one monotonically increasing retired-instruction counter as the scheduling clock. The order at a step boundary should be fixed and shared by native and wasm:

1. Finish the instruction and account for any timer tick/cycle it completed.
2. If the CPU is at the timer callback sentinel, restore that thread's callback frame first.
3. If a timer callback is due and delivery is allowed, deliver it before ordinary guest instruction fetch; while its frame is active, defer all thread switching.
4. Apply wakeups whose virtual deadlines/events have become ready.
5. If a switch is pending, the current thread is at a recognized safe point, and no callback or guest lock hold forbids it, select the next runnable thread by priority and deterministic round-robin order.
6. Fetch/execute exactly one instruction of the selected thread.

Explicit yield points in the current service ABI are `OSWaitForEvent` (`0x1000e`), `OSWaitForSemaphore` (`0x1000a`), `OSSleep` (`0x10008`), `OSExitThread` (`0x10007`), plus termination/suspend paths when they actually make the current thread unrunnable. `OSSetEvent`/semaphore release and message-queue posts are wakeup points, not implicit switches in the middle of the service; service return completes before the scheduler dispatches the newly runnable waiter. The P4 `GetEvent` poll belongs to Worker #1 (`0x30607094`, service `0x1003f`), so its blocking/timeout behavior must use the same scheduler wait model.

### Creation ordering

At `OSCreateThread`, create the descriptor and allocate the child stack/context, but stage the child. Retire the parent's immediate `[wrapper+0] = handle` store before the child can run. A stable rule is to inhibit switching of the parent for one instruction after the create SVC returns, retire its handle store, then make the child runnable at that post-instruction boundary; timer cycles accrued during the inhibit are handled immediately afterward. Tests must pin the parent-store-before-child-first-instruction ordering, including when the return boundary coincides with a timer tick.

### Wakeups and timeouts

Events, semaphores and message queues are shared objects. Waiters are queued in deterministic registration order. On a set/release/post, resolve the oldest eligible waiter and queue it runnable; auto-reset/latch semantics remain on the shared event object. Timeouts are represented as virtual tick/instruction deadlines, never wall-clock timers. If no runnable thread exists and no future virtual event can wake one, stop with a block report naming every blocked thread, wait object and deadline rather than spin to the instruction budget.

## 5. Per-thread stacks and teardown

The four firmware thread creation sites pass `stack_size = 0`, `defer_start = 0`; the existing audit records PrimeU2's default as `0x2000` bytes. Use that `0x2000` size for the first emulator-owned default stack unless a fresh reference inspection proves a different ABI default. Honor a nonzero guest-requested stack size after alignment and bounds checks.

For every guest thread, allocate an 8-byte-aligned stack with a fixed guard word at its low end and a recorded usable range. With the current `svc.rs` configuration (`ARENA_BYTES = 16 MiB`, `STACK_RESERVE = 0x40000` at lines 396-401 and arena calculation at 1347-1362), the service arena is `0x335c0000..0x345c0000` for the 64 MiB map. Keep thread stacks in a dedicated DRAM arena, disjoint from that HLE bump arena and the SoC's six mode stacks near the top of DRAM (`soc.rs:426-432`). Do not allocate thread stacks from the HLE object bump allocator: its lifetime and rollback policy differ. A first implementation can reserve a dedicated block in the currently unused gap between the ELF end and service arena, with checked overflow and an explicit allocation failure; stack growth must never silently collide with guest RAM or HLE allocations.

The trampoline at `0x306a2cfc` calls the worker and branches through the cleanup helper at `0x306af04c`; the audit records that helper swapping `[wrapper+0]` with `-1` before `OSTerminateThread`. Scheduler teardown should therefore mark the matching TCB terminated, release its stack only after it is no longer current and has no active callback frame, and preserve the guest descriptor/handle semantics expected by the firmware. Reuse of stack memory should be deterministic; initially, a monotonic stack arena with no reuse is safer than reclaiming a stack still referenced by a saved context.

## 6. GetEvent packet layouts — source definitions verified

The firmware audit identifies Worker #1 (`0x30607094`) polling `SDKLIB_GetEvent` (`0x1003f`). The ABI layouts below come from the two checked-out, hash-pinned references: `refs/primeshim/include/ui.h:13-173` and `refs/primeu2/PrimU/ui.h:325-489`. PrimeShim explicitly annotates 32-bit offsets; PrimeU2's `VirtPtr` fields have the corresponding 32-bit guest-pointer representation. All multi-byte fields are little-endian in this ARM guest ABI.

### `ui_event_prime_s`: 124 bytes (`0x7c`), 4-byte aligned

| Offset | Size | Field | Meaning |
|---:|---:|---|---|
| `0x00` | 4 | `recipient` | Null for broadcast input events. |
| `0x04` | 4 | `event_type` | 32-bit enum. |
| `0x08` | 4 | union | Key: `key_code0:u16`, `key_code1:u16`; touch: `touch_x:u16`, `touch_y:u16`. |
| `0x0c` | 4 | `usb_data` | Pointer, usually zero for the input cases in scope. |
| `0x10` | 4 | `unk16` | Unknown pointer-sized field. |
| `0x14` | 4 | `unk20` | Unknown pointer-sized field. |
| `0x18` | 2 | `available_multipress_events` | Number of valid entries, maximum 8. |
| `0x1a` | 2 | `unk_0x1a` | Unknown/reserved. |
| `0x1c` | 96 | `multipress_events[8]` | Eight 12-byte entries, ends at `0x7c`. |

`UIMultipressEvent` is 12 bytes: `type/status:u32` at `+0`, `finger_id:u16` at `+4`, union of (`key_code0:u16` or `touch_x:u16`) at `+6`, union of (`key_code1:u16` or `touch_y:u16`) at `+8`, and `unk_0xb:u16` at `+10` (`primeshim/include/ui.h:57-97`; `primeu2/PrimU/ui.h:373-413`).

### Packet cases in the P4 scope

| Packet | Outer `event_type` | Entry fields | Evidence |
|---|---:|---|---|
| Key batch | `UI_EVENT_TYPE_KEY_BATCH = 0x100010` | `available_multipress_events` entries; `type = KEY (16)` or `KEY_UP (0x100000)`, `key_code0` is the 16-bit key code. PrimeShim creates one entry for a key press/release and zeroes the rest. | `primeshim/include/ui.h:33-48,103-173`; `primeshim/src/keyboard.c:278-288`; same enum/struct in PrimeU2 `ui.h:344-364,419-489`. |
| Touch batch | `UI_EVENT_TYPE_TOUCH = 0x0f` | Up to 8 entries; each carries `finger_id`, `touch_x`, `touch_y`, and `type = TOUCH_BEGIN (1)`, `TOUCH_MOVE (2)`, or `TOUCH_END (8)`. | `primeshim/include/ui.h:19-31,57-97`; `primeshim/src/mouse.c:78-111`. |
| Indicator heartbeat | `UI_EVENT_TYPE_INDICATOR_TIMER = 0x20` in PrimeShim (PrimeU2 names it `DEVICE_TIMER`) | Outer type only; all remaining bytes zero. | `primeshim/include/ui.h:35-38`; heartbeat path `primeshim/src/system_shim.c:697-739`. |
| System event | `UI_EVENT_TYPE_SYSTEM = 0x100` in PrimeU2 | Special values below `0x100` except `0x20` are placed in `key_code0`; otherwise the special type itself becomes `event_type`. | `primeu2/PrimU/ui.h:346-350`; `primeu2/PrimU/svc_system.cpp:597-605,716-725`. |
| System timer | `UI_EVENT_TYPE_SYS_TIMER = 0x4000` | Outer type only for the event branch in the firmware audit. | `primeshim/include/ui.h:35`; PrimeU2 `ui.h:346`; firmware runtime path summarized in Part 1 §2.3. |

PrimeShim's queue is eight full packets; `EnqueuePacket` copies exactly `sizeof(ui_event_prime_s)` and drops a new packet when full (`system_shim.c:681-695`). `SDKLIB_GetEvent` clears the output first and returns zero; queued packets are copied out whole (`:697-771`). With no queued input, that implementation emits one 1 Hz indicator event at its next-second timeout (`:709-739`). PrimeU2 instead gathers special, touch, then key events and sleeps in 50 ms intervals while idle (`svc_system.cpp:585-635`); it does not synthesize the PrimeShim heartbeat in this function. For this emulator, use the already-approved spec's PrimeShim-compatible, deterministic 1 Hz virtual-time heartbeat, and record the PrimeU2 difference rather than inheriting host-time behavior.

**Feed ABI note:** `prime_core::feed::KeyEvent.code` is currently `u8`, whereas the packet carries a `u16` keycode and PrimeShim's keyboard map includes extended values (for example `0xE047`, `keyboard.c:271`). Before accepting extended keycodes, widen/version the feed field; do not truncate the packet field silently.

This closes the reference-source packet-layout question. The remaining firmware-side validation item is to re-run a disassembly of the exact `armfir-2025-15270.elf` worker callsites and pin how the guest reads `available_multipress_events` and each entry; the existing Part 1 audit provides the producer/consumer addresses and event-type dispatch cases, but that disassembly was not independently reproduced in this pass.

## Proposed preemption contract

> The guest is a deterministic, single-CPU coroutine system. Instructions retire one at a time. Timer ticks and feed events become pending at exact retired-instruction/tick boundaries. A guest thread switch occurs only at a documented explicit yield or a tick boundary where the current thread is known not to own a guest spinlock, no timer callback frame is active, and no create-thread handle store is outstanding. The callback executes as an ordinary call on the interrupted thread's context and stack; callback frames are restored before any switch. Runnable selection is stable priority-then-round-robin. All timeouts use virtual ticks. Identical image, workspace, feed and step budget therefore produce identical switches, service traces, and framebuffer hashes in native and wasm.

This contract is intentionally stricter than unconstrained host-thread scheduling. Its conservative parts (callback-atomic switches and cooperative fallback when lock ownership is unknown) are necessary until the outstanding lock-range and event-packet evidence is supplied.

## Implementation sequence implied by this contract

1. **Started in this working tree:** added `CpuContext` save/restore for r0-r15, CPSR, banked registers/SPSRs, Thumb IT state and exception state, with unit tests; tests still need a Rust toolchain to execute.
2. Add scheduler state and deterministic run-queue tests with synthetic guest code: create/store ordering, priority/round-robin, event/semaphore ping-pong, sleep timeout, exit, and deadlock report.
3. Split per-thread API state (`last_error`, waiter/result and sleep state) from global service objects/census; prove handles and global report totals survive switches.
4. Add the guarded thread-stack arena and test alignment, bounds, guard corruption, allocation exhaustion and teardown.
5. **Partially implemented:** added the pinned 124-byte event packet encoder, bounded queue, `GetEvent` dispatch, and virtual-time indicator heartbeat plus byte-level tests. The empty-queue call still returns an invalid packet until P5 can block the guest, and the wasm page/feed is not wired to these producer APIs.
6. Add tick preemption only after lock-safe points are pinned; prove the callback exactly-once invariant and deterministic native/wasm replay under switch-heavy feeds.
7. Re-measure the strict 10M/100M boot and publish the P4/P5 evidence, including the first scheduler block (if any) and service/framebuffer replay hashes.
