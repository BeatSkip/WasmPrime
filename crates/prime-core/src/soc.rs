//! SoC assembly: bus + CPU + the HLE boot of an OS update image.
//!
//! # Three models live here
//!
//! * **Fault snapshot** — [`Soc::snapshot`] captures pc/opcode/mode/cpsr/r0-r15
//!   at the instant the interpreter stops, so a fault is self-explaining
//!   (`RunReport::snapshot` carries it for the CLI and the wasm ABI).
//! * **BESTA syscall gate** — the firmware never inlines a service call.  Every
//!   SDKLIB entry is a 12-byte ARM gate:
//!
//!   ```text
//!   e92d0001   push {r0}
//!   e92d4000   push {lr}
//!   ef0101xx   svc  #0x101xx      <- BESTA service number
//!   ```
//!
//!   The SVC handler owns the *return*: it reloads `lr` from the frame it was
//!   entered with, drops the 8-byte frame (`sp += 8`) and returns to the gate's
//!   caller.  PrimeShim models exactly this with
//!   `RUNTIME_SYSCALL_BESTA_FRAME` ("BESTA enters an SWI after push {r0};
//!   push {lr}", `include/runtime_patcher.h`; the trampoline does
//!   `add sp, sp, #8` and tail-dispatches to the C handler with the original
//!   LR, `docs/PROJECT.md` §4).  A plain "return to pc+4" instead falls through
//!   into the *next* gate, which is how the emulator used to walk 461 gates and
//!   land in unrelated code.
//! * **Stack model** — a real ARM core banks `r13` per mode and the kernel
//!   primes every bank; our interpreter starts them at 0, so an exception (or a
//!   bogus `ldm`-into-sp) can leave the machine running on a NULL stack, where
//!   `sub sp, #0x20` yields `0xffff_ffe0`. The SoC owns the memory map, so it
//!   owns the stacks: [`Soc::mode_stacks`] gives every mode a DRAM stack and
//!   [`Soc::after_step`] substitutes one whenever sp leaves DRAM, recording the
//!   culprit in [`Soc::sp_watch`] / [`Soc::sp_first_bad`]. `--no-stack-guard`
//!   on the CLI turns the repair off to reproduce a NULL-stack fault.
//!
//! [`Soc::step`] models that convention: after an SVC that sits in a gate, if
//! the HLE dispatcher has not redirected pc itself, the frame is torn down and
//! control returns to `lr`.  Set [`Soc::besta_gates`] to `false` (CLI:
//! `--no-gates`) to measure the machine without it.

use crate::jit::Jit;
use crate::bus::{Bus, LowSlot};
use std::collections::BTreeMap;
use crate::cpu::{Cpu, Fault};
use crate::loader::{self, ImageInfo, LoadError, DEFAULT_BASE, DEFAULT_RAM_BYTES};

/// ARM `push {r0}` — first instruction of a BESTA syscall gate.
const GATE_PUSH_R0: u32 = 0xe92d_0001;
/// ARM `push {lr}` — second instruction of a BESTA syscall gate.
const GATE_PUSH_LR: u32 = 0xe92d_4000;
/// `svc #imm24`, condition field ignored.
const ARM_SVC_MASK: u32 = 0x0f00_0000;
const ARM_SVC: u32 = 0x0f00_0000;

/// Number of stack-pointer changes retained by [`Soc::sp_watch`].
pub const SP_WATCH_LEN: usize = 64;

/// The machine context saved when a timer callback is delivered: the
/// ordinary-call contract (spec §8.4) restores the *whole* interrupted
/// machine on return — registers and cpsr, flags and instruction set alike.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallbackFrame {
    /// `r0..r15` at the interrupted step boundary (`r15` = the interrupted
    /// pc, `r13` = the interrupted sp; the callback runs on the same stack).
    pub r: [u32; 16],
    /// `cpsr` at the boundary.
    pub cpsr: u32,
}

/// One instruction that changed `r13`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpEvent {
    pub steps: u64,
    /// Address of the instruction that wrote sp.
    pub pc: u32,
    pub opcode: u32,
    /// `true` when `opcode` is a 16-bit Thumb encoding.
    pub opcode_16: bool,
    pub thumb: bool,
    /// Mode after the instruction.
    pub mode: u32,
    pub old: u32,
    /// Value the instruction actually produced (before any repair).
    pub raw: u32,
    /// Value sp holds now (== `raw` unless the guard substituted one).
    pub new: u32,
    /// The change came with a mode switch (exception entry or return).
    pub exception: bool,
    /// The new value is outside DRAM or not word aligned.
    pub bad: bool,
    /// Value the SoC substituted because it was `bad` (0 = untouched).
    pub repaired_to: u32,
}

/// How one initial-frame slot is filled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameValue {
    /// A literal word.
    Constant(u32),
    /// A pointer to the callable "return 0" veneer (`|1`, so it is callable
    /// from Thumb and usable as a plain pointer).
    Veneer,
    /// The boot stack pointer (always inside DRAM).
    BootSp,
}

/// One slot of the synthesised initial stack frame.
#[derive(Debug, Clone, Copy)]
pub struct InitFrameSlot {
    pub addr: u32,
    pub value: u32,
    pub role: &'static str,
}

/// The initial stack frame the SoC writes above the boot sp.
///
/// PrimeShim's firmware runs as a **Linux process**, so by the time its entry
/// point executes the kernel has already placed a populated frame at the top of
/// the stack: the stacked argument block (`argc`, `argv[]`, `envp[]`, `auxv`,
/// `AT_NULL`) plus the saved register context the vector trampoline uses.  We
/// boot straight into the ELF entry with an empty stack, so any code that walks
/// *up* from its own frame reads zeros — which is how the dispatcher at
/// `0x3060195c` ended up doing `blx r2` with `r2 = 0` from `[sp,#40]`.
///
/// Nothing is written **below** sp: the firmware owns that from its first push.
#[derive(Debug, Clone)]
pub struct InitFrame {
    /// Boot stack pointer the frame sits on.
    pub base: u32,
    /// Address of the `movs r0,#0 ; bx lr` veneer (Thumb bit set).
    pub veneer: u32,
    /// Slots written, in layout order.
    pub slots: Vec<InitFrameSlot>,
    /// Bytes reserved above sp.
    pub bytes: u32,
}

/// Which slot layout the SoC installs, in document order.
///
/// `0x00..0x1f` mirrors the ARM/Linux stacked-argument block; `0x80` holds the
/// return-0 veneer, so any slot consumed as a callback is callable.
pub const INIT_FRAME_LAYOUT: &[(u32, FrameValue, &str)] = &[
    (0x00, FrameValue::Veneer, "stacked argument 0 / callback slot (read as [sp,#40])"),
    (0x04, FrameValue::BootSp, "stacked argument 1 -> boot sp (valid DRAM pointer)"),
    (0x08, FrameValue::Constant(1), "stacked argument 2 (scalar, non-zero)"),
    (0x0c, FrameValue::Veneer, "stacked argument 3 / second callback"),
    (0x10, FrameValue::BootSp, "saved r4 slot -> boot sp"),
    (0x14, FrameValue::Constant(1), "saved r5 slot"),
    (0x18, FrameValue::BootSp, "saved r6 slot -> boot sp"),
    (0x1c, FrameValue::Constant(0x7f), "saved r7 slot / small scalar"),
    (0x20, FrameValue::Constant(0), "envp terminator (NULL)"),
    (0x24, FrameValue::Constant(0), "auxv AT_NULL pair, first word"),
    (0x28, FrameValue::Constant(0), "auxv AT_NULL pair, second word"),
];

/// Offset of the callable veneer inside the frame.
pub const INIT_VENEER_OFFSET: u32 = 0x80;
/// Bytes reserved above the boot sp.
pub const INIT_FRAME_BYTES: u32 = 0x100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    /// Reached the requested instruction budget.
    Budget,
    /// The interpreter hit an encoding it does not decode yet.
    Fault(Fault),
}

/// Register state captured the moment the CPU stops.
#[derive(Debug, Clone)]
pub struct FaultSnapshot {
    pub steps: u64,
    pub pc: u32,
    pub opcode: u32,
    /// `true` when the faulting word is a 16-bit Thumb encoding.
    pub opcode_16: bool,
    pub thumb: bool,
    /// `cpsr & 0x1f`.
    pub mode: u32,
    pub cpsr: u32,
    pub r: [u32; 16],
    /// pc of the most recent bus access (should match `pc` at a fault).
    pub bus_pc: u32,
}

impl FaultSnapshot {
    /// One-letter mode name for the classic ARM modes.
    pub fn mode_name(&self) -> &'static str {
        match self.mode {
            0x10 => "usr",
            0x11 => "fiq",
            0x12 => "irq",
            0x13 => "svc",
            0x17 => "abt",
            0x1b => "und",
            0x1f => "sys",
            _ => "???",
        }
    }

    /// CPSR condition flags as `NZCV`.
    pub fn flags(&self) -> String {
        let f = |bit: u32, ch: char| if self.cpsr & (1 << bit) != 0 { ch } else { '.' };
        format!(
            "{}{}{}{}",
            f(31, 'N'),
            f(30, 'Z'),
            f(29, 'C'),
            f(28, 'V')
        )
    }
}

#[derive(Debug, Clone)]
pub struct RunReport {
    pub steps: u64,
    pub pc: u32,
    pub thumb: bool,
    pub stop: StopReason,
    /// Register state at the stop, captured in [`Soc::run`].
    pub snapshot: Option<FaultSnapshot>,
    pub mmio_reads: u64,
    pub mmio_writes: u64,
    pub first_mmio: Vec<crate::bus::FirstTouch>,
    /// Addresses still unmapped (everything that landed in MMIO).
    pub unmapped: Vec<u32>,
    /// First device writes: (addr, size, pc, value).
    pub device_writes: Vec<(u32, u8, u32, u32)>,
    /// Low-address register slots that were touched: (addr, slot).
    pub low_regs: Vec<(u32, LowSlot)>,
    /// Low slots read before anything wrote them.
    pub low_orphan_reads: Vec<u32>,
    pub cp15: Vec<(u32, u32, u32, u32, u32, u32)>,
    pub last_exception: Option<(u32, u32)>,
    /// How many BESTA syscall gates were torn down by [`Soc::step`].
    pub gate_returns: u64,
    /// (svc pc, returned-to pc, sp) of the first gates.
    pub gate_log: Vec<(u32, u32, u32)>,
    /// sp installed at boot and the per-mode stacks the SoC provides.
    pub sp_boot: u32,
    pub mode_stacks: [u32; 6],
    /// Stack-pointer writes, oldest first.
    pub sp_watch: Vec<SpEvent>,
    /// First write that left DRAM.
    pub sp_first_bad: Option<SpEvent>,
    /// Times the guard had to substitute a stack pointer.
    pub stack_repairs: u64,
    /// The synthesised initial stack frame, if one was installed.
    pub init_frame: Option<InitFrame>,
    /// Every retired `svc`, uncapped (the service log caps itself).
    pub svc_total: u64,
    /// Service numbers by call count, busiest first.
    pub svc_by_id: Vec<(u32, u64)>,
    /// (pc, service number) of the most recent `svc`.
    pub svc_last: Option<(u32, u32)>,
    /// Timer ticks elapsed by the run's executed instructions (the timer
    /// block's own accounting; see `prime_core::timer`).
    pub ticks: u64,
    /// Completed timer cycles whose callback is still due (a cycle
    /// completing inside a delivered handler stays pending until it
    /// returns).
    pub timer_pending: u32,
    /// Timer callbacks delivered at step boundaries, cumulative over the
    /// machine's life (spec §8.4's ordinary-call contract).
    pub callbacks: u64,
    /// Timer callbacks suppressed by the firmware's mask state and reported,
    /// never silently dropped (spec §8.4's deliberate divergence).
    pub callbacks_suppressed: u64,
    /// The first suppressed step (executed-instruction count at the
    /// boundary), when at least one callback was suppressed.
    pub callback_first_suppressed: Option<u64>,
    /// The boot's blocked waits — objects waited on (timeout path) that
    /// nothing ever set or released — snapshotted from the service layer's
    /// live state at report time (spec §8.4).
    pub blocks: Vec<crate::svc::WaitStat>,
    /// Every guest thread, the one on the CPU, and how often that changed.
    pub guest_threads: Vec<crate::sched::GuestThreadReport>,
    pub current_thread_id: u32,
    pub thread_switches: u64,
    /// Steps during which every thread was blocked (time passed, nothing ran).
    pub idle_steps: u64,
}

pub struct Soc {
    pub cpu: Cpu,
    pub image: ImageInfo,
    /// 0 = running, 1 = unimplemented instruction, 2 = left the image
    pub last_fault: u32,
    /// Model the BESTA `push {r0}; push {lr}; svc` gate convention.
    pub besta_gates: bool,
    pub gate_returns: u64,
    pub gate_log: Vec<(u32, u32, u32)>,

    // ---- stack model --------------------------------------------------------
    /// Per-mode stack top supplied by the SoC (index = banked register slot).
    ///
    /// A real ARM core banks `r13` per mode, and the kernel primes every bank
    /// before enabling interrupts. Our interpreter starts all six banks at 0,
    /// so the first exception that enters a fresh mode would otherwise run on a
    /// *null* stack — `sub sp, #0x20` on it yields `0xffff_ffe0`, which is
    /// precisely the "0 - 0x20" signature of a frame built on a NULL stack.
    /// The SoC owns the memory map, so it owns the stacks: it installs these
    /// whenever a mode starts or sp leaves DRAM.
    pub mode_stacks: [u32; 6],
    /// Enable the per-mode stack installation / repair.
    pub stack_guard: bool,
    /// How many times the guard substituted a stack pointer.
    pub stack_repairs: u64,
    /// sp installed at boot.
    pub sp_boot: u32,
    /// Last [`SP_WATCH_LEN`] writes to r13, oldest first.
    pub sp_watch: std::collections::VecDeque<SpEvent>,
    /// The first write that put sp outside DRAM (or off a word boundary).
    pub sp_first_bad: Option<SpEvent>,
    /// Install the synthesised initial stack frame above the boot sp.
    pub init_frame: bool,
    /// Description of the frame that was written (`None` when skipped).
    pub init_frame_info: Option<InitFrame>,

    // ---- service census -----------------------------------------------------
    /// Every `svc` that retired, uncapped.
    ///
    /// `svc.rs` keeps a *log* (first N entries) because it is meant for humans;
    /// that cap makes "4096 calls" a statement about the log, not the run. This
    /// counter is the truth, and it is what tells a spinning OS apart from a
    /// working one.
    pub svc_calls: u64,
    /// How many times each service number was entered (`imm24`/`imm8`).
    pub svc_by_id: BTreeMap<u32, u64>,
    /// (pc, service number) of the most recent `svc`.
    pub svc_last: Option<(u32, u32)>,
    /// Completed timer cycles awaiting callback delivery. `Soc::step` advances
    /// the bus's timer block once per executed instruction and counts every
    /// completed cycle here; the delivery itself consumes them one per step
    /// boundary.
    pub timer_pending: u32,

    // ---- timer callback delivery (Task 3; spec §8.4) ------------------------
    /// Timer callbacks delivered as ordinary calls at step boundaries.
    pub callback_delivered: u64,
    /// Timer callbacks suppressed by the firmware's mask state and
    /// **reported** here — never silently dropped (spec §8.4's deliberate
    /// divergence: the reference has no per-irq mask at all,
    /// `refs/primeshim/src/timer.c:53-56`).
    pub callback_suppressed: u64,
    /// The executed-instruction count at the boundary that suppressed the
    /// first callback, if any (the step that would have delivered it).
    pub callback_first_suppressed: Option<u64>,
    /// Saved contexts of delivered-but-not-returned callbacks. Delivery
    /// never re-enters an active callback: a cycle completing while a frame
    /// is stacked keeps its pending slot until the handler returns, so every
    /// completed cycle delivers exactly once.
    pub callback_frames: Vec<CallbackFrame>,
    /// Guest threads: whose context is on the CPU, and who is ready to run.
    pub sched: crate::sched::Scheduler,
    /// The last step found every thread blocked.
    idle: bool,
}

/// Banked-register slot for a mode (`Cpu` keeps the same order).
pub fn bank_index(mode: u32) -> usize {
    match mode {
        0x11 => 1, // fiq
        0x12 => 2, // irq
        0x13 => 3, // svc
        0x17 => 4, // abt
        0x1b => 5, // und
        _ => 0,    // usr / sys share
    }
}

impl Soc {
    pub fn boot(image: &[u8]) -> Result<Self, LoadError> {
        Self::boot_with_ram(image, DEFAULT_RAM_BYTES)
    }

    pub fn boot_with_ram(image: &[u8], ram_bytes: usize) -> Result<Self, LoadError> {
        if loader::is_elf(image) {
            return Self::boot_elf(image, ram_bytes);
        }
        let info = loader::parse(image)?;
        let ram = loader::ram_for(image, ram_bytes)?;
        let bus = Bus::new(DEFAULT_BASE, ram);
        // Evidence: the bytes at the vector target decode as 32-bit Thumb-2
        // (`f10c0080` at 0x80741ed4, `f8d5...` loads nearby), so the machine
        // starts in Thumb state even though the vector literal is even.
        let entry = DEFAULT_BASE + crate::loader::VECTOR_FILE_OFFSET as u32;
        let mut cpu = Cpu::new(bus, entry, info.payload_len as u32);
        cpu.cpsr |= 1 << 5; // T bit
        Ok(Self::with_cpu(cpu, info))
    }

    pub fn boot_elf(image: &[u8], ram_bytes: usize) -> Result<Self, LoadError> {
        let elf = loader::parse_elf(image)?;
        // Place the segments relative to the lowest vaddr so the CPU model keeps
        // one contiguous DRAM window.
        let base = elf
            .segments
            .iter()
            .map(|(v, _)| *v)
            .min()
            .ok_or(LoadError::Truncated)?;
        let mut ram = vec![0u8; ram_bytes];
        let mut end = 0usize;
        for (vaddr, bytes) in &elf.segments {
            let off = (*vaddr - base) as usize;
            if off + bytes.len() <= ram.len() {
                ram[off..off + bytes.len()].copy_from_slice(bytes);
                end = end.max(off + bytes.len());
            }
        }
        let mut bus = Bus::new(base, ram);
        if elf.code.start == base {
            bus.code_len = elf.code.len().min(end);
        }
        let mut cpu = Cpu::new(bus, elf.entry, end as u32);
        if image[24] & 0 == 0 && (elf.entry & 1) == 0 {
            // ELF32 ARM entry is even; PrimeShim's build is ARMv5TE code.
        }
        cpu.r[15] = elf.entry & !1;
        // PrimeShim gets a process stack from Linux; we must provide one.
        // AAPCS: 8-byte aligned, near the top of DRAM.
        cpu.r[13] = (base + ram_bytes as u32 - 0x1000) & !7;
        // The firmware's vectors live at its image base, not at the entry.
        cpu.vector_base = base;
        let info = ImageInfo {
            header_total: image.len() as u32,
            header_code_end: end as u32,
            header_aux: 0,
            header_version: 0,
            payload_offset: 0,
            payload_len: end,
            load_base: base,
        };
        Ok(Self::with_cpu(cpu, info))
    }

    pub(crate) fn with_cpu(mut cpu: Cpu, image: ImageInfo) -> Self {
        let base = cpu.bus.base;
        let ram = cpu.bus.ram.len() as u32;
        // Six stacks, 16 KiB apart, walking down from the top of DRAM. Slot 0
        // (USR/SYS) matches the boot stack the loader installs.
        let top = (base.wrapping_add(ram) & !7).wrapping_sub(0x1000);
        let mut mode_stacks = [0u32; 6];
        for (i, slot) in mode_stacks.iter_mut().enumerate() {
            *slot = top.wrapping_sub(i as u32 * 0x4000) & !7;
        }
        // A boot image that never sets sp would otherwise start on the NULL
        // stack; give it the SVC/USR stack before the first instruction.
        let sp_boot = {
            let candidate = cpu.r[13];
            let delta = candidate.wrapping_sub(base) as usize;
            if delta < cpu.bus.ram.len() && candidate & 3 == 0 && candidate != 0 {
                candidate
            } else {
                let slot = mode_stacks[bank_index(cpu.mode())];
                cpu.r[13] = slot;
                slot
            }
        };
        let sched = crate::sched::Scheduler::new(&cpu, sp_boot);
        let mut soc = Self {
            cpu,
            image,
            last_fault: 0,
            besta_gates: true,
            gate_returns: 0,
            gate_log: Vec::new(),
            mode_stacks,
            stack_guard: true,
            stack_repairs: 0,
            sp_boot,
            sp_watch: Default::default(),
            sp_first_bad: None,
            init_frame: true,
            init_frame_info: None,
            svc_calls: 0,
            svc_by_id: BTreeMap::new(),
            svc_last: None,
            timer_pending: 0,
            callback_delivered: 0,
            callback_suppressed: 0,
            callback_first_suppressed: None,
            callback_frames: Vec::new(),
            sched,
            idle: false,
        };
        soc.install_init_frame();
        soc
    }

    /// Write the initial stack frame above the boot sp (see [`InitFrame`]).
    ///
    /// Attributed and bounded: every slot is logged in
    /// [`Soc::init_frame_info`], nothing below sp is touched, and the write is
    /// skipped (with the reason visible in the report) when the DRAM window has
    /// no room above the boot sp.
    pub fn install_init_frame(&mut self) {
        self.init_frame_info = None;
        if !self.init_frame {
            return;
        }
        let base = self.sp_boot;
        let ram_end = self.cpu.bus.base.wrapping_add(self.cpu.bus.ram.len() as u32);
        if base == 0 || base & 3 != 0 {
            return;
        }
        if base.wrapping_add(INIT_FRAME_BYTES) > ram_end {
            return;
        }
        let veneer = base.wrapping_add(INIT_VENEER_OFFSET) | 1;
        // Thumb veneer: movs r0,#0 ; bx lr  — callable, returns 0.
        self.cpu.bus.write16(base.wrapping_add(INIT_VENEER_OFFSET), 0x2000);
        self.cpu.bus.write16(base.wrapping_add(INIT_VENEER_OFFSET + 2), 0x4770);
        let mut slots = Vec::with_capacity(INIT_FRAME_LAYOUT.len() + 2);
        for (off, kind, role) in INIT_FRAME_LAYOUT {
            let value = match kind {
                FrameValue::Constant(v) => *v,
                FrameValue::Veneer => veneer,
                FrameValue::BootSp => base,
            };
            let addr = base.wrapping_add(*off);
            self.cpu.bus.write32(addr, value);
            slots.push(InitFrameSlot { addr, value, role });
        }
        slots.push(InitFrameSlot {
            addr: base.wrapping_add(INIT_VENEER_OFFSET),
            value: 0x4770_2000,
            role: "Thumb veneer: movs r0,#0 ; bx lr (return 0)",
        });
        self.init_frame_info = Some(InitFrame { base, veneer, slots, bytes: INIT_FRAME_BYTES });
    }

    /// Is `addr` inside the modelled DRAM window?
    pub fn in_dram(&self, addr: u32) -> bool {
        let delta = addr.wrapping_sub(self.cpu.bus.base) as usize;
        delta < self.cpu.bus.ram.len()
    }

    fn stack_slot(&self, mode: u32) -> u32 {
        self.mode_stacks[bank_index(mode)]
    }

    fn read_opcode(&mut self, pc: u32) -> (u32, bool) {
        if self.cpu.thumb() {
            (self.cpu.bus.read16(pc) & 0xffff, true)
        } else {
            (self.cpu.bus.read32(pc), false)
        }
    }

    // ---- BESTA syscall gate -------------------------------------------------

    /// Is the instruction at `pc` an SVC in a `push {r0}; push {lr}; svc` gate?
    fn is_gate_svc(&mut self, pc: u32) -> bool {
        if pc < 8 || self.cpu.thumb() {
            return false;
        }
        let word = self.cpu.bus.read32(pc);
        if word & ARM_SVC_MASK != ARM_SVC {
            return false;
        }
        self.cpu.bus.read32(pc - 8) == GATE_PUSH_R0
            && self.cpu.bus.read32(pc - 4) == GATE_PUSH_LR
    }

    /// Undo the gate frame and return to the gate's caller.
    ///
    /// Skipped when the HLE dispatcher already moved pc somewhere else, so a
    /// future `svc.rs` implementation of the same convention stays authoritative.
    #[inline(never)]
    fn gate_return(&mut self, svc_pc: u32) {
        if self.cpu.r[15] != svc_pc.wrapping_add(4) {
            return;
        }
        let sp = self.cpu.r[13];
        let lr = self.cpu.bus.read32(sp);
        self.cpu.r[13] = sp.wrapping_add(8);
        if lr & 1 == 1 {
            self.cpu.cpsr |= 1 << 5;
            self.cpu.r[15] = lr & !1;
        } else {
            self.cpu.cpsr &= !(1u32 << 5);
            self.cpu.r[15] = lr & !3;
        }
        self.gate_returns += 1;
        if self.gate_log.len() < 64 {
            self.gate_log.push((svc_pc, self.cpu.r[15], sp));
        }
    }

    // ---- timer callback delivery -------------------------------------------

    /// The timer-callback boundary at `step()` entry, before any fetch
    /// (spec §8.4; Task 3).
    ///
    /// * A step whose entry pc is [`timer::TIMER_CALLBACK_RETURN`] has just
    ///   returned from the handler: pop the frame, restore `r[0..16]` and
    ///   `cpsr`, and let this step execute the interrupted instruction.
    /// * Otherwise, one due cycle ([`Soc::timer_pending`]) is consumed: with
    ///   no frame stacked (no re-entrancy) and the firmware's mask open, the
    ///   callback is **delivered** — the whole machine is saved, `r14` takes
    ///   the sentinel and pc the remembered handler, and this step executes
    ///   the handler's first instruction. Delivery and return cost no
    ///   instruction of their own.
    /// * A due cycle with the mask closed (or with a frame already stacked —
    ///   cycles completing inside a handler wait for its return) is
    ///   **suppressed and reported** here, never silently dropped. The mask
    ///   is the firmware's own state (Task 4): the irq disabled
    ///   (`svc::timer_enabled`) **or** a critical section held
    ///   (`svc::critical_depth`) — the deliberate, documented divergence
    ///   from the reference, whose only gate is `g_irq_enabled` and which
    ///   fires inside critical sections
    ///   (`refs/primeshim/src/timer.c:28,53-56`).
    #[inline(never)]
    fn timer_callback_boundary(&mut self) {
        if self.cpu.r[15] == crate::timer::TIMER_CALLBACK_RETURN {
            if let Some(frame) = self.callback_frames.pop() {
                self.cpu.r = frame.r;
                self.cpu.cpsr = frame.cpsr;
            }
            return;
        }
        if self.timer_pending == 0 || !self.callback_frames.is_empty() {
            return;
        }
        self.timer_pending -= 1;
        self.cpu.usb.on_timer();
        self.deliver_usb();
        if crate::svc::timer_enabled() && crate::svc::critical_depth() == 0 {
            if let Some(handler) = crate::svc::timer_handler() {
                self.callback_frames.push(CallbackFrame { r: self.cpu.r, cpsr: self.cpu.cpsr });
                self.cpu.r[14] = crate::timer::TIMER_CALLBACK_RETURN;
                // The handler address interworks like a call through a
                // function pointer: bit 0 selects the instruction set, so an
                // ARM handler is entered in ARM state whatever the
                // interrupted flow was running.
                if handler & 1 != 0 {
                    self.cpu.cpsr |= 1 << 5;
                    self.cpu.r[15] = handler & !1;
                } else {
                    self.cpu.cpsr &= !(1u32 << 5);
                    self.cpu.r[15] = handler & !1;
                }
                self.callback_delivered += 1;
                return;
            }
        }
        self.callback_suppressed += 1;
        if self.callback_first_suppressed.is_none() {
            self.callback_first_suppressed = Some(self.cpu.instructions);
        }
    }

    // ---- USB ---------------------------------------------------------------

    /// Queue one USB report for the firmware; see [`crate::usb::Usb::host_send`].
    pub fn usb_send(&mut self, report: &[u8]) -> bool {
        self.cpu.usb.host_send(report) && {
            self.deliver_usb();
            true
        }
    }

    /// Hand the next USB report to the firmware's callback, on a thread of its
    /// own. One at a time, in order: the end of that thread delivers the next.
    fn deliver_usb(&mut self) {
        if self.cpu.usb.thread.is_some() {
            return;
        }
        let Some(report) = self.cpu.usb.take_rx() else { return };
        let buffer = self.cpu.usb.buffer;
        for (addr, byte) in (buffer..).zip(report) {
            self.cpu.bus.write8(addr, byte as u32);
        }
        let callback = self.cpu.usb.callback;
        self.cpu.usb.thread =
            self.sched.spawn_host(&self.cpu, callback, (buffer, report.len() as u32));
    }

    // ---- stepping -----------------------------------------------------------

    /// Execute one instruction, modelling the BESTA syscall-gate return and
    /// delivering the timer callback at the exact step boundary.
    pub fn step(&mut self) -> Result<(), Fault> {
        // Before anything is fetched: return from a delivered callback, or
        // deliver/suppress one due cycle. The delivered handler's
        // instructions are ordinary steps from here on.
        if self.timer_pending > 0 || self.cpu.r[15] == crate::timer::TIMER_CALLBACK_RETURN {
            self.timer_callback_boundary();
        }
        let in_callback = !self.callback_frames.is_empty();
        self.idle = false;
        // A callback runs to completion on the context it interrupted; threads
        // only switch outside one.
        if !in_callback {
            if self.cpu.r[15] == crate::sched::THREAD_RETURN {
                self.sched.exit_current();
                if self.cpu.usb.thread == Some(self.sched.current_id()) {
                    self.cpu.usb.thread = None;
                    self.deliver_usb();
                }
            }
            self.idle = !self.sched.dispatch(&mut self.cpu);
            if self.idle {
                self.cpu.instructions += 1;
                self.sched.idle_steps += 1;
                if self.cpu.bus.timer.on_step() {
                    self.timer_pending += 1;
                }
                return Ok(());
            }
        }
        let pc = self.cpu.r[15] & if self.cpu.thumb() { !1 } else { !3 };
        let svc = self.svc_number_at(pc);
        let gate = svc.is_some() && self.besta_gates && self.is_gate_svc(pc);
        let sp_before = self.cpu.r[13];
        let mode_before = self.cpu.mode();
        let exception_before = self.cpu.last_exception;
        let call_args = [self.cpu.r[0], self.cpu.r[1], self.cpu.r[2], self.cpu.r[3]];
        if svc.is_some() {
            self.cpu.wait = if in_callback { Default::default() } else { self.sched.port() };
        }
        let result = self.cpu.step();
        // A parked service did not happen yet: stay on the `svc`, with the gate
        // frame and arguments intact, for the retry.
        let parked = svc.is_some() && self.cpu.wait.parked;
        if parked {
            self.cpu.r[15] = pc;
        }
        if result.is_ok() && gate && !parked {
            self.gate_return(pc);
        }
        if result.is_ok() {
            if let Some(id) = svc.filter(|_| !parked) {
                self.svc_calls += 1;
                *self.svc_by_id.entry(id).or_insert(0) += 1;
                self.svc_last = Some((pc, id));
            }
            // Time advances exactly once per executed instruction — the only
            // place it does (the deterministic timer block owns the rest).
            // A completed cycle is a due callback;
            // `timer_callback_boundary` delivers or suppresses it at the
            // next step entry.
            if self.cpu.bus.timer.on_step() {
                self.timer_pending += 1;
            }
            self.after_step(pc, sp_before, mode_before, exception_before);
            if !in_callback {
                self.sched.tick();
                if let Some(number) = svc {
                    self.sched.after_service(self.cpu.wait);
                    if !parked {
                        let result = self.cpu.r[0];
                        self.sched.on_service(&mut self.cpu, number, call_args, result);
                    }
                }
            }
        }
        result
    }

    /// The `svc` immediate at `pc`, if the instruction there is an `svc`.
    ///
    /// This is the *census* path (see [`Soc::svc_by_id`]): it decodes the
    /// encoding only far enough to read the service number, so it cannot drift
    /// with the CPU's handling of the call itself.
    fn svc_number_at(&mut self, pc: u32) -> Option<u32> {
        if self.cpu.thumb() {
            let hw = self.cpu.bus.read16(pc);
            if hw & 0xff00 == 0xdf00 {
                return Some((hw & 0xff) as u32);
            }
            None
        } else {
            let word = self.cpu.bus.read32(pc);
            if word & ARM_SVC_MASK == ARM_SVC {
                return Some(word & 0x00ff_ffff);
            }
            None
        }
    }

    /// Stack bookkeeping for one executed instruction: record the write to r13
    /// and, if it left DRAM, put the mode's stack back.
    ///
    /// Only successful steps are considered — a faulting step has not executed,
    /// so nothing is "repaired" behind the fault report's back.
    fn after_step(
        &mut self,
        pc: u32,
        sp_before: u32,
        mode_before: u32,
        exception_before: Option<(u32, u32)>,
    ) {
        let mode_after = self.cpu.mode();
        let switched = mode_after != mode_before;
        let entered_exception = self.cpu.last_exception != exception_before;
        if self.cpu.r[13] != sp_before || switched || entered_exception {
            self.stack_changed(pc, sp_before, mode_after, switched || entered_exception);
        }
    }

    #[inline(never)]
    fn stack_changed(&mut self, pc: u32, sp_before: u32, mode_after: u32, switched: bool) {
        let old = sp_before;
        let raw = self.cpu.r[13];
        let mut new = raw;
        let mut repaired_to = 0u32;
        if self.stack_guard {
            // A mode switch loads a *banked* sp — including a bank that was
            // never initialised (0). Hand that mode a DRAM stack immediately.
            if switched {
                if !self.in_dram(new) || new & 3 != 0 || new < self.sp_boot.saturating_sub(0x4000) {
                    repaired_to = self.stack_slot(mode_after);
                }
            }
            if repaired_to == 0 && (!self.in_dram(new) || new & 3 != 0) {
                repaired_to = self.stack_slot(mode_after);
            }
            if repaired_to != 0 {
                self.cpu.r[13] = repaired_to;
                self.stack_repairs += 1;
                new = repaired_to;
            }
        }
        if new == old && repaired_to == 0 {
            return;
        }
        let (opcode, opcode_16) = self.read_opcode(pc);
        let event = SpEvent {
            steps: self.cpu.instructions,
            pc,
            opcode,
            opcode_16,
            thumb: self.cpu.thumb(),
            mode: mode_after,
            old,
            raw,
            new,
            exception: switched,
            bad: !self.in_dram(sp_before) || sp_before & 3 != 0 || repaired_to != 0,
            repaired_to,
        };
        if event.bad && self.sp_first_bad.is_none() {
            self.sp_first_bad = Some(event);
        }
        if self.sp_watch.len() == SP_WATCH_LEN {
            self.sp_watch.pop_front();
        }
        self.sp_watch.push_back(event);
    }

    /// Register snapshot of the current machine state.
    ///
    /// `opcode` is re-read from memory when pc is still inside the image; a
    /// fault that left the image reports the word the *fault* carried instead
    /// (see [`RunReport::snapshot`]).
    pub fn snapshot(&mut self) -> FaultSnapshot {
        let pc = self.cpu.r[15] & if self.cpu.thumb() { !1 } else { !3 };
        let in_image = {
            let delta = pc.wrapping_sub(self.cpu.bus.base) as usize;
            delta < (self.cpu.image_end.wrapping_sub(self.cpu.bus.base)) as usize
        };
        let (opcode, opcode_16) = if !in_image {
            (0, self.cpu.thumb())
        } else if self.cpu.thumb() {
            (self.cpu.bus.read16(pc) & 0xffff, true)
        } else {
            (self.cpu.bus.read32(pc), false)
        };
        FaultSnapshot {
            steps: self.cpu.instructions,
            pc,
            opcode,
            opcode_16,
            thumb: self.cpu.thumb(),
            mode: self.cpu.mode(),
            cpsr: self.cpu.cpsr,
            r: self.cpu.r,
            bus_pc: self.cpu.bus.pc,
        }
    }

    /// Snapshot that describes `fault`, including the word the core refused.
    pub fn snapshot_for(&mut self, fault: &Fault) -> FaultSnapshot {
        let mut snap = self.snapshot();
        if let Fault::Unimplemented { pc, opcode, thumb, .. } = fault {
            snap.pc = *pc;
            snap.opcode = *opcode;
            snap.opcode_16 = *thumb;
        }
        snap
    }

    pub fn run(&mut self, max_steps: u64) -> RunReport {
        let mut steps = 0u64;
        let mut stop = StopReason::Budget;
        let mut snapshot = None;
        while steps < max_steps {
            match self.step() {
                Ok(()) => {
                    steps += 1;
                    steps += self.skip_idle(max_steps - steps);
                }
                Err(err) => {
                    self.last_fault = match err {
                        Fault::Unimplemented { .. } => 1,
                        Fault::LeftImage { .. } => 2,
                    };
                    // Capture the machine state before the fault unwinds.
                    snapshot = Some(self.snapshot_for(&err));
                    stop = StopReason::Fault(err);
                    break;
                }
            }
        }
        if snapshot.is_none() {
            snapshot = Some(self.snapshot());
        }
        let mut report = self.report(stop.clone());
        report.snapshot = snapshot;
        report
    }

    /// [`Soc::run`] without the per-instruction diagnostics (`Cpu::tail`,
    /// `sp_watch`): the machine ends in the same state, sooner. `true` when the
    /// budget was reached, `false` on a fault (see [`Soc::last_fault`]).
    ///
    /// Stretches in which nothing but the CPU can act are executed in one go;
    /// everything else (ticks, callbacks, services, thread switches, Thumb) goes
    /// through [`Soc::step`].
    pub fn run_fast(&mut self, max_steps: u64) -> bool {
        let mut left = max_steps;
        while left > 0 {
            left -= self.batch(left);
            if left == 0 {
                break;
            }
            if let Err(fault) = self.step() {
                self.last_fault = match fault {
                    Fault::Unimplemented { .. } => 1,
                    Fault::LeftImage { .. } => 2,
                };
                return false;
            }
            left -= 1;
            left -= self.skip_idle(left);
        }
        true
    }

    /// Change how many instructions make one 80 µs tick, i.e. the speed of the
    /// emulated CPU, at any time. The clock continues from where it is.
    pub fn set_speed(&mut self, steps_per_tick: u32) {
        self.cpu.clock_anchor = (self.cpu.instructions, crate::svc::clock_us(&self.cpu));
        self.cpu.bus.timer.set_steps_per_tick(steps_per_tick);
    }

    /// Let [`Soc::run_fast`] translate hot code (see [`crate::jit`]). `table` is
    /// the first function table index the host sets aside for it. The machine
    /// must not move in memory afterwards.
    pub fn enable_jit(&mut self, table: u32) {
        // Translated code leaves stack repairs to the interpreter, which makes
        // them only with the guard on.
        if self.stack_guard && !self.cpu.bus.code_written {
            self.cpu.jit = Jit::new(&self.cpu, table).map(Box::new);
        }
    }

    /// Hash of everything the guest can observe. Two runs of the same machine
    /// agree on it, whichever way they were executed.
    pub fn fingerprint(&self) -> u64 {
        let mut hash = crate::feed::Fnv64::new();
        for value in self.cpu.r.iter().chain([&self.cpu.cpsr]) {
            hash.write(&value.to_le_bytes());
        }
        for value in [
            self.cpu.instructions,
            self.sched.idle_steps,
            self.sched.switches(),
            self.cpu.bus.timer.ticks(),
            self.cpu.bus.mmio_reads,
            self.cpu.bus.mmio_writes,
            self.callback_delivered,
            self.callback_suppressed,
            self.svc_calls,
            self.stack_repairs as u64,
        ] {
            hash.write(&value.to_le_bytes());
        }
        hash.write(&self.cpu.bus.ram);
        hash.finish()
    }

    /// Execute up to `max` instructions during which no tick, callback or
    /// thread switch can fall due. Returns how many.
    fn batch(&mut self, max: u64) -> u64 {
        let in_callback = !self.callback_frames.is_empty();
        if (self.timer_pending > 0 && !in_callback) || self.cpu.bus.trace {
            return 0;
        }
        let mut max = self.cpu.bus.timer.room(max.min(u32::MAX as u64)) as u32;
        if !in_callback {
            max = max.min(self.sched.runway());
        }
        if self.cpu.bus.code_written {
            // Translated code assumes the code never changes.
            self.cpu.jit = None;
        }
        let started = self.cpu.bus.timer.started();
        self.cpu.bus.timer_written = false;
        let sp_before = self.cpu.r[13];
        let (done, bad_stack) = self.cpu.run_batch(max, sp_before);
        if done == 0 {
            return 0;
        }
        if self.cpu.bus.timer_written {
            // The batch ended on a write that may have started or stopped the
            // timer; that instruction already counts under the new setting.
            self.cpu.bus.timer.pass(done as u64 - 1, started);
            let cycle = self.cpu.bus.timer.on_step();
            self.timer_pending += cycle as u32;
        } else {
            self.cpu.bus.timer.pass(done as u64, started);
        }
        if let Some((pc, sp_before)) = bad_stack {
            self.stack_changed(pc, sp_before, self.cpu.mode(), false);
        }
        if !in_callback {
            self.sched.consume(done);
        }
        done as u64
    }

    /// While every thread is blocked, pass time in one go up to the next tick
    /// or wake-up. Identical to idling through [`Soc::step`], only faster.
    #[inline]
    fn skip_idle(&mut self, max: u64) -> u64 {
        if !self.idle || self.timer_pending > 0 {
            return 0;
        }
        let until_deadline = self.sched.next_deadline().map_or(u64::MAX, |ms| {
            crate::svc::steps_at_ms(&self.cpu, ms).saturating_sub(self.cpu.instructions)
        });
        let n = self.cpu.bus.timer.skip(max.min(until_deadline));
        self.cpu.instructions += n;
        self.sched.idle_steps += n;
        n
    }

    /// Build a [`RunReport`] from the current machine state.
    ///
    /// Prefer this over a `RunReport { … }` literal: it keeps working when a
    /// field is added, which is what the fault-diagnosis workstream keeps doing.
    pub fn report(&mut self, stop: StopReason) -> RunReport {
        RunReport {
            steps: self.cpu.instructions,
            pc: self.cpu.r[15],
            thumb: self.cpu.thumb(),
            stop,
            snapshot: None,
            mmio_reads: self.cpu.bus.mmio_reads,
            mmio_writes: self.cpu.bus.mmio_writes,
            first_mmio: self.cpu.bus.first_touch.clone(),
            unmapped: self.cpu.bus.unmapped(),
            device_writes: self.cpu.bus.device_writes.clone(),
            low_regs: self.cpu.bus.low_touched(),
            low_orphan_reads: self.cpu.bus.low_orphan_reads.clone(),
            cp15: self.cpu.bus.cp15.clone(),
            last_exception: self.cpu.last_exception,
            gate_returns: self.gate_returns,
            gate_log: self.gate_log.clone(),
            sp_boot: self.sp_boot,
            mode_stacks: self.mode_stacks,
            sp_watch: self.sp_watch.iter().copied().collect(),
            sp_first_bad: self.sp_first_bad,
            stack_repairs: self.stack_repairs,
            init_frame: self.init_frame_info.clone(),
            svc_total: self.svc_calls,
            svc_by_id: {
                let mut v: Vec<(u32, u64)> =
                    self.svc_by_id.iter().map(|(k, n)| (*k, *n)).collect();
                v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
                v
            },
            svc_last: self.svc_last,
            ticks: self.cpu.bus.timer.ticks(),
            timer_pending: self.timer_pending,
            callbacks: self.callback_delivered,
            callbacks_suppressed: self.callback_suppressed,
            callback_first_suppressed: self.callback_first_suppressed,
            blocks: crate::svc::wait_blocks(),
            guest_threads: self.sched.report(),
            current_thread_id: self.sched.current_id(),
            thread_switches: self.sched.switches(),
            idle_steps: self.sched.idle_steps,
        }
    }
}
