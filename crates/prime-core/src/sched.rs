//! The deterministic guest-thread scheduler.
//!
//! The firmware is multi-threaded (`OSCreateThread`); the emulator has one CPU.
//! Each guest thread is a saved [`CpuContext`] plus a stack, and the scheduler
//! decides whose context is loaded. Three rules, all counted in retired
//! instructions so native and wasm switch on the same step (spec §8.8):
//!
//! * **Round-robin with a fixed slice** ([`SLICE_STEPS`]). The reference runs
//!   these threads on preemptive host pthreads
//!   (`refs/primeshim/src/system_shim.c:381-406`), so the firmware already
//!   tolerates a switch at any instruction. Round-robin ignores the priority
//!   slot on purpose: every runnable thread keeps getting slices, so a thread
//!   spinning on a guest `SWP` lock (`0x3072da34`) can never starve its holder.
//! * **Blocking is park-and-retry.** A service that cannot complete parks its
//!   thread *on the `svc` instruction* ([`WaitPort`]). When something is
//!   signalled, or the deadline passes, the thread runs again and the service
//!   re-evaluates its condition — the host-condvar loop, without the host.
//! * **Nothing runnable means idle time**, not a spin: the clock advances and
//!   the timer keeps firing until a deadline or an input event wakes someone.

use crate::cpu::{Cpu, CpuContext};

/// Instructions a thread runs before another ready thread gets the CPU: 10 ms
/// of virtual time at the default clock.
pub const SLICE_STEPS: u32 = 10_000;

/// Return address a thread's entry function starts with. Reaching it means the
/// entry returned, which ends the thread. Outside the guest address space, like
/// [`crate::timer::TIMER_CALLBACK_RETURN`].
pub const THREAD_RETURN: u32 = 0xFFFF_0100;

/// Stack for a thread created with `stack_size = 0`, as every firmware call
/// site does. PrimeU2 uses 8 KiB; PrimeShim inherits the host's 8 MiB. Guest
/// DRAM is mostly empty, so this errs on the generous side.
const DEFAULT_STACK_BYTES: u32 = 0x4_0000;
/// DRAM set aside for thread stacks, directly below the HLE arena.
const STACK_REGION_BYTES: u32 = 16 << 20;
const STACK_GAP: u32 = 8;

/// How a blocking service talks to the scheduler, carried on the [`Cpu`].
#[derive(Debug, Clone, Copy, Default)]
pub struct WaitPort {
    /// Calling guest thread, or 0 when the caller cannot block: a direct
    /// dispatch with no scheduler, or the timer callback.
    pub thread: u32,
    /// Deadline (virtual ms) armed by an earlier attempt of this same call.
    pub deadline: Option<u64>,
    /// Set by the service: do not complete, park the thread on this `svc`.
    pub parked: bool,
}

/// Wait forever.
pub const FOREVER: u64 = u64::MAX;

impl WaitPort {
    /// Try to block the calling thread until `now + timeout_ms`.
    ///
    /// `true` means the thread is parked and the service must return without
    /// side effects. `false` means it must answer now: the caller cannot block,
    /// or the deadline of this call has passed.
    pub fn park(&mut self, now_ms: u64, timeout_ms: u64) -> bool {
        if self.thread == 0 {
            return false;
        }
        let deadline = self.deadline.unwrap_or(now_ms.saturating_add(timeout_ms));
        if now_ms >= deadline {
            return false;
        }
        self.deadline = Some(deadline);
        self.parked = true;
        true
    }

    /// Is this the first attempt of the call (not a retry after a wake-up)?
    pub fn first_attempt(&self) -> bool {
        self.deadline.is_none()
    }
}

#[derive(Debug, Clone)]
struct GuestThread {
    id: u32,
    handle: u32,
    priority: u16,
    context: CpuContext,
    last_error: u32,
    /// Parked on a blocking `svc`; `signal` is the signal count it last saw.
    blocked: bool,
    signal: u64,
    deadline: Option<u64>,
    suspended: bool,
    terminated: bool,
    stack_low: u32,
    stack_top: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuestThreadReport {
    pub id: u32,
    pub handle: u32,
    pub priority: u16,
    pub blocked: bool,
    pub suspended: bool,
    pub terminated: bool,
    pub stack_low: u32,
    pub stack_top: u32,
}

pub struct Scheduler {
    threads: Vec<GuestThread>,
    current: usize,
    next_id: u32,
    slice: u32,
    stack_cursor: u32,
    stack_floor: u32,
    switches: u64,
    /// Steps during which every thread was blocked.
    pub idle_steps: u64,
}

impl Scheduler {
    /// The boot flow becomes thread 1, on the stack it already has.
    pub fn new(cpu: &Cpu, sp_boot: u32) -> Self {
        let arena = crate::svc::arena_bounds(cpu).0;
        Self {
            threads: vec![GuestThread {
                id: 1,
                handle: 0,
                priority: 8,
                context: cpu.save_context(),
                last_error: 0,
                blocked: false,
                signal: 0,
                deadline: None,
                suspended: false,
                terminated: false,
                stack_low: cpu.bus.base,
                stack_top: sp_boot,
            }],
            current: 0,
            next_id: 2,
            slice: SLICE_STEPS,
            stack_cursor: arena.saturating_sub(STACK_GAP) & !7,
            stack_floor: arena.saturating_sub(STACK_REGION_BYTES).max(cpu.image_end.max(cpu.bus.base)),
            switches: 0,
            idle_steps: 0,
        }
    }

    pub fn current_id(&self) -> u32 {
        self.threads[self.current].id
    }

    pub fn switches(&self) -> u64 {
        self.switches
    }

    pub fn report(&self) -> Vec<GuestThreadReport> {
        self.threads
            .iter()
            .map(|t| GuestThreadReport {
                id: t.id,
                handle: t.handle,
                priority: t.priority,
                blocked: t.blocked,
                suspended: t.suspended,
                terminated: t.terminated,
                stack_low: t.stack_low,
                stack_top: t.stack_top,
            })
            .collect()
    }

    /// The port for an `svc` the current thread is about to execute.
    pub fn port(&self) -> WaitPort {
        let t = &self.threads[self.current];
        WaitPort { thread: t.id, deadline: t.deadline, parked: false }
    }

    /// Record how that `svc` ended: parked (with its deadline) or completed.
    pub fn after_service(&mut self, port: WaitPort) {
        let t = &mut self.threads[self.current];
        t.blocked = port.parked;
        t.deadline = if port.parked { port.deadline } else { None };
        t.signal = crate::svc::signals();
    }

    /// Give the rest of the current slice away (`OSSleep(0)`).
    pub fn yield_now(&mut self) {
        self.slice = 0;
    }

    /// Account one executed instruction against the slice.
    #[inline]
    pub fn tick(&mut self) {
        self.slice = self.slice.saturating_sub(1);
    }

    /// How many instructions the current thread may execute before
    /// [`Scheduler::dispatch`] has to look again.
    #[inline]
    pub fn runway(&self) -> u32 {
        let t = &self.threads[self.current];
        if t.blocked || t.suspended || t.terminated { 0 } else { self.slice }
    }

    /// Account `n` executed instructions, at most [`Scheduler::runway`].
    #[inline]
    pub fn consume(&mut self, n: u32) {
        self.slice -= n;
    }

    /// Make a ready thread current, loading its context if it is not the one
    /// already on the CPU. `false` when every thread is blocked.
    #[inline]
    pub fn dispatch(&mut self, cpu: &mut Cpu) -> bool {
        let t = &self.threads[self.current];
        if self.slice > 0 && !t.blocked && !t.suspended && !t.terminated {
            return true;
        }
        self.switch(cpu)
    }

    #[inline(never)]
    fn switch(&mut self, cpu: &mut Cpu) -> bool {
        let now = crate::svc::clock_ms(cpu);
        let signals = crate::svc::signals();
        let n = self.threads.len();
        let ready = |t: &GuestThread| {
            !t.terminated
                && !t.suspended
                && (!t.blocked || t.signal != signals || t.deadline.is_some_and(|d| now >= d))
        };
        // From the next thread round to the current one, so it only keeps the
        // CPU when nobody else is ready.
        let Some(next) =
            (1..=n).map(|k| (self.current + k) % n).find(|&i| ready(&self.threads[i]))
        else {
            return false;
        };
        self.slice = SLICE_STEPS;
        if next != self.current {
            let last_error = crate::svc::replace_last_error(self.threads[next].last_error);
            let old = &mut self.threads[self.current];
            old.context = cpu.save_context();
            old.last_error = last_error;
            cpu.restore_context(self.threads[next].context);
            self.current = next;
            self.switches += 1;
        }
        // Retrying a parked service re-parks it if its condition still fails.
        self.threads[next].blocked = false;
        true
    }

    /// The earliest time a blocked thread wakes up by itself.
    pub fn next_deadline(&self) -> Option<u64> {
        let waiting = self.threads.iter().filter(|t| t.blocked && !t.suspended && !t.terminated);
        waiting.filter_map(|t| t.deadline).min()
    }

    /// The current thread's entry function returned.
    pub fn exit_current(&mut self) {
        self.threads[self.current].terminated = true;
    }

    /// Apply the thread-control side of a completed service. `args` are the
    /// registers it was called with, `result` its `r0`.
    #[inline(never)]
    pub fn on_service(&mut self, cpu: &mut Cpu, number: u32, args: [u32; 4], result: u32) {
        match number {
            // OSCreateThread: the service returned the descriptor it filled in.
            0x10000 if result != 0 => {
                if !self.spawn(cpu, result) {
                    cpu.r[0] = 0;
                }
            }
            0x10001 => self.with(args[0], |t| t.terminated = true),
            0x10002 => self.with(args[0], |t| t.priority = args[1] as u16),
            0x10004 => self.with(args[0], |t| t.suspended = true),
            0x10005 => self.with(args[0], |t| t.suspended = false),
            // OSWakeUpThread ends a sleep early: the deadline is now.
            0x10006 => self.with(args[0], |t| {
                if t.blocked {
                    t.deadline = Some(0);
                }
            }),
            0x10007 => self.exit_current(),
            0x10008 => self.yield_now(),
            _ => {}
        }
    }

    /// Start a thread that the host owns: no guest handle refers to it. It calls
    /// `entry(a, b)` and ends. Returns its id, or `None` without stack space.
    pub fn spawn_host(&mut self, cpu: &Cpu, entry: u32, (a, b): (u32, u32)) -> Option<u32> {
        let (slot, low, top) = self.take_stack(DEFAULT_STACK_BYTES)?;
        let mut context = cpu.new_thread_context(entry, a, top, THREAD_RETURN);
        context.r[1] = b;
        Some(self.insert(slot, 0, 8, context, false, (low, top)))
    }

    fn with(&mut self, handle: u32, f: impl FnOnce(&mut GuestThread)) {
        if handle != 0 {
            if let Some(t) = self.threads.iter_mut().find(|t| t.handle == handle && !t.terminated) {
                f(t);
            }
        }
    }

    fn spawn(&mut self, cpu: &mut Cpu, handle: u32) -> bool {
        let entry = cpu.bus.read32(handle + 0x18);
        let argument = cpu.bus.read32(handle + 0x1c);
        let suspended = cpu.bus.read16(handle + 0x20) & 8 != 0;
        let priority = cpu.bus.read16(handle + 0x22) as u16;
        let requested = cpu.bus.read32(handle + 0x24);
        let size = if requested == 0 { DEFAULT_STACK_BYTES } else { requested };
        let size = size.max(0x2000).saturating_add(7) & !7;
        let Some((slot, low, top)) = self.take_stack(size) else { return false };
        let context = cpu.new_thread_context(entry, argument, top, THREAD_RETURN);
        self.insert(slot, handle, priority, context, suspended, (low, top));
        // The creator stores the handle right after the call returns; a fresh
        // slice guarantees the child cannot run before that store.
        self.slice = SLICE_STEPS;
        true
    }

    /// Stack of at least `size` bytes: the slot to reuse, if any, and its range.
    fn take_stack(&mut self, size: u32) -> Option<(Option<usize>, u32, u32)> {
        // A finished thread's slot is reused when its stack fits; otherwise the
        // stack comes off the top of what is left of the region.
        let current = self.current;
        let reuse = self.threads.iter().enumerate().position(|(i, t)| {
            i != current && i != 0 && t.terminated && t.stack_top - t.stack_low >= size
        });
        if let Some(i) = reuse {
            return Some((reuse, self.threads[i].stack_low, self.threads[i].stack_top));
        }
        let top = self.stack_cursor;
        let low = top.checked_sub(size).filter(|low| *low >= self.stack_floor)?;
        self.stack_cursor = low.saturating_sub(STACK_GAP);
        Some((None, low, top))
    }

    fn insert(
        &mut self,
        slot: Option<usize>,
        handle: u32,
        priority: u16,
        context: CpuContext,
        suspended: bool,
        (stack_low, stack_top): (u32, u32),
    ) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        let thread = GuestThread {
            id,
            handle,
            priority,
            context,
            last_error: 0,
            blocked: false,
            signal: 0,
            deadline: None,
            suspended,
            terminated: false,
            stack_low,
            stack_top,
        };
        match slot {
            Some(i) => self.threads[i] = thread,
            None => self.threads.push(thread),
        }
        id
    }
}

#[cfg(test)]
mod tests {
    use crate::{bus::Bus, cpu::Cpu, loader::ImageInfo, svc, Soc};

    const BASE: u32 = 0x0010_0000;
    const WORKER: u32 = BASE + 0x200;

    /// A machine whose main thread starts at `BASE + 0x100`.
    fn machine(main: &[u32], worker: &[u32]) -> Soc {
        svc::reset();
        let mut ram = vec![0; 64 << 20];
        for (at, code) in [(0x100, main), (0x200, worker)] {
            for (slot, word) in ram[at..].chunks_exact_mut(4).zip(code) {
                slot.copy_from_slice(&word.to_le_bytes());
            }
        }
        let cpu = Cpu::new(Bus::new(BASE, ram), BASE + 0x100, 0x1000);
        let image = ImageInfo {
            header_total: 0x1000,
            header_code_end: 0x1000,
            header_aux: 0,
            header_version: 0,
            payload_offset: 0,
            payload_len: 0x1000,
            load_base: BASE,
        };
        let mut soc = Soc::with_cpu(cpu, image);
        soc.cpu.cpsr &= !(1 << 5); // ARM state
        soc.cpu.r[15] = BASE + 0x100;
        soc.besta_gates = false;
        soc
    }

    #[test]
    fn a_wait_blocks_until_the_other_thread_wakes_up_and_signals() {
        let mut soc = machine(
            &[
                0xe3a0_0000, // mov r0, #0
                0xe3a0_1000, // mov r1, #0
                0xef01_000d, // OSCreateEvent
                0xe1a0_4000, // mov r4, r0
                0xe3a0_0c02, // mov r0, #0x200
                0xe280_0601, // add r0, r0, #0x100000
                0xe1a0_1004, // mov r1, r4
                0xe3a0_2000, // mov r2, #0
                0xe3a0_3000, // mov r3, #0
                0xef01_0000, // OSCreateThread(WORKER, event, 0, 0)
                0xe1a0_0004, // mov r0, r4
                0xe3e0_1000, // mvn r1, #0
                0xef01_000e, // OSWaitForEvent(event, forever)
                0xe3a0_6077, // mov r6, #0x77
                0xeaff_fffe, // b .
            ],
            &[
                0xe1a0_4000, // mov r4, r0
                0xe3a0_0005, // mov r0, #5
                0xef01_0008, // OSSleep(5)
                0xe1a0_0004, // mov r0, r4
                0xef01_000f, // OSSetEvent(event)
                0xe12f_ff1e, // bx lr: ends the thread
            ],
        );
        for _ in 0..4_000 {
            soc.step().unwrap();
        }
        assert_eq!(soc.sched.report().len(), 2);
        assert!(soc.sched.report().iter().all(|t| t.blocked), "one sleeps, one waits");
        assert!(soc.sched.idle_steps > 3_000, "nobody spins while both are blocked");
        for _ in 0..3_000 {
            soc.step().unwrap();
        }
        let threads = soc.sched.report();
        assert_eq!(soc.cpu.r[6], 0x77, "the wait completed");
        assert!(!threads[0].blocked && threads[1].terminated);
        assert_eq!((threads[1].stack_top & 7, soc.sched.current_id()), (0, 1));
    }

    #[test]
    fn skipping_idle_time_is_the_same_as_stepping_through_it() {
        let main = [
            0xe3a0_0007, // loop: mov r0, #7
            0xef01_0008, // OSSleep(7)
            0xe284_4001, // add r4, r4, #1
            0xeaff_fffb, // b loop
        ];
        let state = |soc: &Soc| {
            let t = &soc.cpu.bus.timer;
            (soc.cpu.instructions, soc.cpu.r, soc.sched.idle_steps, t.ticks(), t.cycles())
        };
        let start_timer = |soc: &mut Soc| {
            soc.cpu.bus.write32(0x5100_003c, 0xa2);
            soc.cpu.bus.write32(0x5100_0008, 0x0060_0000);
            soc.cpu.bus.write32(0x5100_0008, 0x0050_0000);
            soc.cpu.bus.timer.set_steps_per_tick(93);
        };
        let mut stepped = machine(&main, &[]);
        start_timer(&mut stepped);
        for _ in 0..100_000 {
            stepped.step().unwrap();
        }
        let expected = state(&stepped);
        assert!(expected.1[4] > 5 && expected.2 > 90_000 && expected.4 > 5);
        let mut skipped = machine(&main, &[]);
        start_timer(&mut skipped);
        skipped.run(33_333);
        skipped.run(66_667);
        assert_eq!(state(&skipped), expected);
    }

    #[test]
    fn busy_threads_share_the_cpu_and_keep_their_registers() {
        let mut soc = machine(
            &[
                0xe3a0_0c02, // mov r0, #0x200
                0xe280_0601, // add r0, r0, #0x100000
                0xe3a0_1000, // mov r1, #0
                0xe3a0_2000, // mov r2, #0
                0xe3a0_3000, // mov r3, #0
                0xef01_0000, // OSCreateThread(WORKER)
                0xe284_4001, // loop: add r4, r4, #1
                0xeaff_fffd, // b loop
            ],
            &[
                0xe244_4001, // sub r4, r4, #1
                0xeaff_fffd, // b WORKER
            ],
        );
        for _ in 0..10 * super::SLICE_STEPS {
            soc.step().unwrap();
        }
        assert!(soc.sched.switches() >= 8);
        while soc.sched.current_id() != 1 {
            soc.step().unwrap();
        }
        let main = soc.cpu.r[4] as i32;
        while soc.sched.current_id() != 2 {
            soc.step().unwrap();
        }
        assert!(main > 0 && (soc.cpu.r[4] as i32) < 0, "each thread has its own r4");
        assert!((WORKER..WORKER + 8).contains(&soc.cpu.r[15]));
    }
}
