//! ARMv7-A (ARM + Thumb-2) instruction interpreter.
//!
//! Milestone 0 scope: integer core, CPSR flags, mode banking, exceptions, and
//! the encodings a FreeRTOS+MicroPython firmware executes. Anything not yet
//! decoded returns [`Fault::Unimplemented`] with the encoding, so the next
//! increment can be driven by real firmware traces instead of guesses.

use crate::bus::Bus;
use crate::jit::{self, Jit};

pub const MODE_USR: u32 = 0x10;
pub const MODE_FIQ: u32 = 0x11;
pub const MODE_IRQ: u32 = 0x12;
pub const MODE_SVC: u32 = 0x13;
pub const MODE_ABT: u32 = 0x17;
pub const MODE_UND: u32 = 0x1b;
pub const MODE_SYS: u32 = 0x1f;

const TAIL_LEN: usize = 64;

const FLAG_N: u32 = 1 << 31;
const FLAG_Z: u32 = 1 << 30;
const FLAG_C: u32 = 1 << 29;
const FLAG_V: u32 = 1 << 28;
/// Sticky saturation flag (ARMv5TE).
const FLAG_Q: u32 = 1 << 27;
const FLAG_T: u32 = 1 << 5;
const FLAG_F: u32 = 1 << 6;
const FLAG_A: u32 = 1 << 8;
const FLAG_I: u32 = 1 << 7;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fault {
    /// An encoding the interpreter does not decode yet.
    Unimplemented { pc: u32, opcode: u32, thumb: bool, note: &'static str },
    /// Execution left the mapped image (bad branch, wild pointer, ...).
    LeftImage { pc: u32, reason: &'static str },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Bank {
    sp: u32,
    lr: u32,
    spsr: u32,
}

/// Guest-visible CPU execution state for one coroutine.
///
/// The bus and machine-wide counters are deliberately not included: guest
/// threads share one address space, timer and instruction timeline. This
/// snapshot does include every register bank and Thumb IT state, which must
/// travel with the active thread when the scheduler switches contexts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuContext {
    pub(crate) r: [u32; 16],
    cpsr: u32,
    banks: [Bank; 6],
    itstate: u8,
    last_exception: Option<(u32, u32)>,
}

pub struct Cpu {
    pub r: [u32; 16],
    pub cpsr: u32,
    banks: [Bank; 6],
    pub bus: Bus,
    itstate: u8,
    pub instructions: u64,
    /// Instruction count and virtual time in µs at the last change of speed
    /// ([`crate::Soc::set_speed`]).
    pub clock_anchor: (u64, u64),
    pub vector_base: u32,
    /// One past the last loaded payload byte; execution beyond it is a wild branch.
    pub image_end: u32,
    pub last_exception: Option<(u32, u32)>,
    /// Most recent (pc, opcode) pairs, oldest first.
    pub tail: std::collections::VecDeque<(u32, u32)>,
    /// BESTA service calls issued by the firmware: (pc, syscall number).
    pub svc_calls: Vec<(u32, u32)>,
    /// Bump allocator handing out object handles for HLE services.
    pub svc_heap: u32,
    /// Blocking-service handshake with the guest-thread scheduler.
    pub wait: crate::sched::WaitPort,
    /// The USB device port; unplugged after a reset.
    pub usb: crate::usb::Usb,
    /// Exploratory mode: treat undecoded Thumb-2 words as no-ops and record
    /// them, so the trace shows how much of the wall is decode vs. semantics.
    pub lenient: bool,
    pub skipped: Vec<(u32, u32)>,
    /// Translated code for [`Cpu::run_batch`]; see [`crate::jit`].
    pub jit: Option<Box<Jit>>,
}

/// Per condition code, a bit for each value of the NZCV flags that passes it.
const CONDITIONS: [u16; 16] = {
    let mut table = [0u16; 16];
    let mut flags = 0;
    while flags < 16 {
        let (n, z, c, v) = (flags & 8 != 0, flags & 4 != 0, flags & 2 != 0, flags & 1 != 0);
        let pass = [z, c, n, v, c && !z, n == v, !z && n == v, true];
        let mut i = 0;
        while i < 8 {
            table[2 * i + !pass[i] as usize] |= 1 << flags;
            i += 1;
        }
        flags += 1;
    }
    table
};

fn bank_index(mode: u32) -> usize {
    match mode {
        MODE_FIQ => 1,
        MODE_IRQ => 2,
        MODE_SVC => 3,
        MODE_ABT => 4,
        MODE_UND => 5,
        _ => 0, // USR and SYS share
    }
}

impl Cpu {
    pub fn new(mut bus: Bus, entry: u32, bus_len: u32) -> Self {
        bus.pc = entry;
        let mut cpu = Self {
            r: [0; 16],
            cpsr: MODE_SVC | FLAG_I | FLAG_F,
            banks: [Bank::default(); 6],
            bus,
            itstate: 0,
            instructions: 0,
            clock_anchor: (0, 0),
            vector_base: entry & !0x3F,
            image_end: entry.wrapping_add(bus_len),
            last_exception: None,
            tail: std::collections::VecDeque::with_capacity(TAIL_LEN),
            svc_calls: Vec::new(),
            svc_heap: 0,
            wait: Default::default(),
            usb: Default::default(),
            lenient: false,
            skipped: Vec::new(),
            jit: None,
        };
        cpu.r[15] = entry;
        cpu
    }

    /// Capture the guest execution state for a coroutine switch.
    ///
    /// The returned value is independent of the memory bus: all contexts share
    /// this CPU's address space and instruction/timer timeline.
    pub fn save_context(&self) -> CpuContext {
        CpuContext {
            r: self.r,
            cpsr: self.cpsr,
            banks: self.banks,
            itstate: self.itstate,
            last_exception: self.last_exception,
        }
    }

    /// Restore a context previously captured from a compatible CPU.
    ///
    /// This does not rewind instruction counts, memory, timer state, traces or
    /// service census data; those are machine-wide and remain shared across
    /// guest threads.
    pub fn restore_context(&mut self, context: CpuContext) {
        self.r = context.r;
        self.cpsr = context.cpsr;
        self.banks = context.banks;
        self.itstate = context.itstate;
        self.last_exception = context.last_exception;
        self.bus.pc = self.r[15];
    }

    /// Build a clean initial context for an HLE-created guest coroutine.
    ///
    /// The new thread shares this CPU's mode/flags and address space, but gets
    /// zeroed general registers, an independent stack pointer and fresh banks.
    /// The low bit of `entry` selects ARM/Thumb as for a function pointer.
    pub fn new_thread_context(
        &self,
        entry: u32,
        argument: u32,
        stack_top: u32,
        return_to: u32,
    ) -> CpuContext {
        let mut cpsr = self.cpsr;
        if entry & 1 != 0 {
            cpsr |= FLAG_T;
        } else {
            cpsr &= !FLAG_T;
        }
        let banks = [
            Bank { sp: stack_top, lr: 0, spsr: cpsr },
            Bank { sp: stack_top, lr: 0, spsr: cpsr },
            Bank { sp: stack_top, lr: 0, spsr: cpsr },
            Bank { sp: stack_top, lr: 0, spsr: cpsr },
            Bank { sp: stack_top, lr: 0, spsr: cpsr },
            Bank { sp: stack_top, lr: 0, spsr: cpsr },
        ];
        let mut r = [0; 16];
        r[0] = argument;
        r[13] = stack_top;
        r[14] = return_to;
        r[15] = entry & !1;
        CpuContext {
            r,
            cpsr,
            banks,
            itstate: 0,
            last_exception: None,
        }
    }

    // ---- register / flag helpers -------------------------------------------------

    #[inline]
    pub fn reg(&self, i: usize) -> u32 {
        self.r[i]
    }

    #[inline]
    fn set_reg(&mut self, i: usize, v: u32) {
        if i == 15 {
            self.branch_to(v);
        } else {
            self.r[i] = v;
        }
    }

    #[inline]
    fn branch_to(&mut self, target: u32) {
        if target & 1 == 1 {
            self.cpsr |= FLAG_T;
            self.r[15] = target & !1;
        } else {
            self.cpsr &= !FLAG_T;
            self.r[15] = target & !3;
        }
    }

    #[inline]
    fn flag(&self, f: u32) -> bool {
        self.cpsr & f != 0
    }

    #[inline]
    fn set_flag(&mut self, f: u32, on: bool) {
        self.cpsr = self.cpsr & !f | if on { f } else { 0 };
    }

    #[inline]
    fn set_nz(&mut self, v: u32) {
        self.cpsr = self.cpsr & !(FLAG_N | FLAG_Z) | v & FLAG_N | ((v == 0) as u32) << 30;
    }

    /// N and Z from `v`, plus carry and overflow.
    #[inline]
    fn set_nzcv(&mut self, v: u32, carry: bool, overflow: bool) {
        self.cpsr = self.cpsr & 0x0fff_ffff
            | v & FLAG_N
            | ((v == 0) as u32) << 30
            | (carry as u32) << 29
            | (overflow as u32) << 28;
    }

    #[inline]
    pub fn thumb(&self) -> bool {
        self.cpsr & FLAG_T != 0
    }

    #[inline]
    pub fn mode(&self) -> u32 {
        self.cpsr & 0x1f
    }

    fn switch_mode(&mut self, new_mode: u32) {
        let old_mode = self.mode();
        if old_mode == new_mode {
            return;
        }
        let old = bank_index(old_mode);
        let new = bank_index(new_mode);
        self.banks[old].sp = self.r[13];
        self.banks[old].lr = self.r[14];
        self.r[13] = self.banks[new].sp;
        self.r[14] = self.banks[new].lr;
        self.cpsr = (self.cpsr & !0x1f) | new_mode;
    }

    /// Enter an exception mode: banked SP/LR, SPSR snapshot, vectors at
    /// `vector_base`. Unused by the HLE boot (services never take a real
    /// exception) but this is the shape the IRQ path needs next.
    #[allow(dead_code)]
    fn exception(&mut self, vector_offset: u32, return_addr: u32, mode: u32) -> Result<(), Fault> {
        let spsr = self.cpsr;
        self.switch_mode(mode);
        let idx = bank_index(mode);
        self.banks[idx].spsr = spsr;
        self.cpsr &= !FLAG_T;
        self.cpsr |= FLAG_I;
        if mode == MODE_FIQ {
            self.cpsr |= FLAG_F;
        }
        self.r[14] = return_addr;
        self.r[15] = self.vector_base + vector_offset;
        self.last_exception = Some((mode, self.r[15]));
        Ok(())
    }

    // ---- conditions and shifts ---------------------------------------------------

    fn cond_passed(&self, cond: u32) -> bool {
        CONDITIONS[cond as usize] >> (self.cpsr >> 28) & 1 != 0
    }

    /// Immediate shift. Returns (result, carry out).
    fn shift_imm(&self, value: u32, kind: u32, amount: u32) -> (u32, bool) {
        let carry = self.flag(FLAG_C);
        match kind {
            0 => {
                if amount == 0 {
                    (value, carry)
                } else {
                    (value << amount, (value >> (32 - amount)) & 1 != 0)
                }
            }
            1 => {
                let n = if amount == 0 { 32 } else { amount };
                if n == 32 {
                    (0, value & 0x8000_0000 != 0)
                } else {
                    (value >> n, (value >> (n - 1)) & 1 != 0)
                }
            }
            2 => {
                let n = if amount == 0 { 32 } else { amount };
                if n >= 32 {
                    let fill = if value & 0x8000_0000 != 0 { u32::MAX } else { 0 };
                    (fill, value & 0x8000_0000 != 0)
                } else {
                    (
                        ((value as i32) >> n) as u32,
                        (value >> (n - 1)) & 1 != 0,
                    )
                }
            }
            _ => {
                if amount == 0 {
                    // RRX
                    let c = if carry { 0x8000_0000 } else { 0 };
                    ((value >> 1) | c, value & 1 != 0)
                } else {
                    let n = amount & 31;
                    if n == 0 {
                        (value, value & 0x8000_0000 != 0)
                    } else {
                        (value.rotate_right(n), (value >> (n - 1)) & 1 != 0)
                    }
                }
            }
        }
    }

    /// Register-specified shift.
    fn shift_reg(&self, value: u32, kind: u32, amount: u32) -> (u32, bool) {
        let carry = self.flag(FLAG_C);
        if amount == 0 {
            return (value, carry);
        }
        match kind {
            0 if amount < 32 => (value << amount, (value >> (32 - amount)) & 1 != 0),
            0 if amount == 32 => (0, value & 1 != 0),
            0 => (0, false),
            1 if amount < 32 => (value >> amount, (value >> (amount - 1)) & 1 != 0),
            1 => (0, value & 0x8000_0000 != 0),
            2 if amount < 32 => (
                ((value as i32) >> amount) as u32,
                (value >> (amount - 1)) & 1 != 0,
            ),
            2 => {
                let fill = if value & 0x8000_0000 != 0 { u32::MAX } else { 0 };
                (fill, value & 0x8000_0000 != 0)
            }
            _ => {
                let n = amount & 31;
                if n == 0 {
                    (value, value & 0x8000_0000 != 0)
                } else {
                    (value.rotate_right(n), (value >> (n - 1)) & 1 != 0)
                }
            }
        }
    }

    // ---- bus accessors ----------------------------------------------------------

    fn read32(&mut self, addr: u32) -> u32 {
        self.bus.read32(addr)
    }
    fn read16(&mut self, addr: u32) -> u32 {
        self.bus.read16(addr)
    }
    fn read8(&mut self, addr: u32) -> u32 {
        self.bus.read8(addr)
    }
    fn write32(&mut self, addr: u32, v: u32) {
        self.bus.write32(addr, v)
    }
    fn write16(&mut self, addr: u32, v: u32) {
        self.bus.write16(addr, v)
    }
    fn write8(&mut self, addr: u32, v: u32) {
        self.bus.write8(addr, v)
    }

    fn push_tail(&mut self, pc: u32, opcode: u32) {
        if self.tail.len() == TAIL_LEN {
            self.tail.pop_front();
        }
        self.tail.push_back((pc, opcode));
    }

    fn in_image(&self, addr: u32) -> bool {
        let delta = addr.wrapping_sub(self.bus.base) as usize;
        delta < (self.image_end.wrapping_sub(self.bus.base)) as usize
    }

    // ---- stepping ---------------------------------------------------------------

    pub fn step(&mut self) -> Result<(), Fault> {
        let pc = self.r[15] & if self.thumb() { !1 } else { !3 };
        if !self.in_image(pc) {
            return Err(Fault::LeftImage { pc, reason: "PC outside the mapped image" });
        }
        self.bus.pc = pc;
        self.instructions += 1;
        let result = if self.thumb() {
            self.step_thumb(pc)
        } else {
            self.step_arm(pc)
        };
        if result.is_ok() {
            return result;
        }
        if let (true, Err(Fault::Unimplemented { pc, opcode, .. })) = (self.lenient, &result) {
            if self.skipped.len() < 512 {
                self.skipped.push((*pc, *opcode));
            }
            return Ok(());
        }
        result
    }

    /// Execute up to `max` instructions with nothing but the CPU acting.
    /// Returns how many, and where the stack pointer went bad if it did.
    ///
    /// It stops early before anything that needs [`Cpu::step`] and the machine
    /// around it (services, mode changes, faults) and after a write
    /// to the timer.
    pub(crate) fn run_batch(&mut self, max: u32, mut sp: u32) -> (u32, Option<(u32, u32)>) {
        let mut done = 0;
        let mut bad_stack = None;
        // Whether to look for translated code at the next instruction.
        let mut arrived = true;
        while done < max {
            if self.thumb() {
                let before = self.r[13];
                if !self.batch_thumb() {
                    break;
                }
                done += 1;
                if self.r[13] != before || self.bus.timer_written {
                    // Rare enough in Thumb code to leave the rest to the caller.
                    if !self.stack_is_sound() {
                        bad_stack = Some((self.bus.pc, before));
                    }
                    sp = self.r[13];
                    if bad_stack.is_some() || self.bus.timer_written {
                        break;
                    }
                }
                arrived = true;
                continue;
            }
            let pc = self.r[15] & !3;
            // Translated code is stale from the moment the guest changes its code.
            if arrived && max - done >= jit::MAX_BLOCK && !self.bus.code_written {
                if let Some(slot) = self.jit.as_mut().and_then(|jit| jit.arrive(pc)) {
                    let left = Jit::call(slot, self, max - done);
                    sp = self.r[13];
                    if left != max - done {
                        self.instructions += (max - done - left) as u64;
                        done = max - left;
                        continue;
                    }
                    // It starts with something only the interpreter can do; the
                    // instruction after that may be translated again.
                } else {
                    arrived = false;
                }
            }
            if !self.in_image(pc) {
                break;
            }
            let ins = self.bus.read32(pc);
            let cond = ins >> 28;
            if cond != 0xe && !self.cond_passed(cond) {
                if cond == 0xf {
                    break;
                }
                self.r[15] = pc.wrapping_add(4);
                self.instructions += 1;
                done += 1;
                continue;
            }
            if needs_step(ins) {
                break;
            }
            self.bus.pc = pc;
            self.r[15] = pc.wrapping_add(4);
            if self.arm_execute(ins, pc).is_err() {
                self.r[15] = pc;
                break;
            }
            self.instructions += 1;
            done += 1;
            arrived |= self.r[15] != pc.wrapping_add(4);
            if self.r[13] != sp {
                if !self.stack_is_sound() {
                    bad_stack = Some((pc, sp));
                    break;
                }
                sp = self.r[13];
            }
            if self.bus.timer_written {
                break;
            }
        }
        (done, bad_stack)
    }

    fn stack_is_sound(&self) -> bool {
        let sp = self.r[13];
        sp & 3 == 0 && (sp.wrapping_sub(self.bus.base) as usize) < self.bus.ram.len()
    }

    /// One Thumb instruction of a batch; `false` when it needs [`Cpu::step`].
    fn batch_thumb(&mut self) -> bool {
        let pc = self.r[15] & !1;
        if !self.in_image(pc) {
            return false;
        }
        let word = self.bus.read16(pc);
        // Of the 32-bit encodings only BL and BLX: the others are not ARMv5 and
        // can change the mode.
        let wide = word >> 11 > 0b11100 && self.bus.read16(pc.wrapping_add(2)) & 0xc000 != 0xc000;
        if word >> 8 == 0xdf || wide {
            return false;
        }
        self.bus.pc = pc;
        let itstate = self.itstate;
        if self.step_thumb(pc).is_err() {
            self.r[15] = pc;
            self.itstate = itstate;
            return false;
        }
        self.instructions += 1;
        true
    }

    fn step_arm(&mut self, pc: u32) -> Result<(), Fault> {
        let ins = self.read32(pc);
        self.push_tail(pc, ins);
        self.r[15] = pc.wrapping_add(4);
        let cond = ins >> 28;
        if cond == 0xf {
            return self.arm_unconditional(ins, pc);
        }
        if !self.cond_passed(cond) {
            return Ok(());
        }
        self.arm_execute(ins, pc)
    }

    #[inline(never)]
    fn step_thumb(&mut self, pc: u32) -> Result<(), Fault> {
        let hw1 = self.read16(pc) as u16;
        self.push_tail(pc, hw1 as u32);
        let mut cond: u32 = 0xe;
        let mut have_it = false;
        if self.itstate != 0 {
            cond = ((self.itstate >> 4) & 0xf) as u32;
            have_it = true;
        } else if hw1 >> 12 == 0xd && ((hw1 >> 8) & 0xf) < 0xe {
            cond = ((hw1 >> 8) & 0xf) as u32;
            have_it = true;
        }
        // consume one IT slot
        if self.itstate != 0 {
            if self.itstate & 0x7 == 0 {
                self.itstate = 0;
            } else {
                self.itstate = (self.itstate & 0xe0) | ((self.itstate << 1) & 0x1f);
            }
        }
        let execute = if have_it { self.cond_passed(cond) } else { true };
        if !execute {
            // still consume the instruction (and any 32-bit second half)
            if (hw1 >> 11) == 0b11101 || (hw1 >> 11) == 0b11110 || (hw1 >> 11) == 0b11111 {
                self.r[15] = pc.wrapping_add(4);
            } else {
                self.r[15] = pc.wrapping_add(2);
            }
            return Ok(());
        }
        self.thumb_execute(hw1, pc)
    }

    // ---- ARM -------------------------------------------------------------------

    fn arm_unconditional(&mut self, ins: u32, pc: u32) -> Result<(), Fault> {
        // BLX (immediate), ARMv5T: `1111 101H imm24`. The H bit is the target's
        // bit 1, and the instruction *always* enters Thumb state (that is the
        // whole point of the encoding) — so T must be forced on rather than
        // derived from the target address. LR keeps the even ARM return address
        // of the instruction after the BLX (ARM ARM A8.8.26).
        if (ins >> 25) & 0x7f == 0b1111101 {
            // offset = SignExtend(imm24:H:'00', 26): H is bit 1 of the target.
            let h = (ins >> 24) & 1;
            let off = (((ins & 0x00ff_ffff) << 2) | (h << 1)) as i32;
            let off = (off << 6) >> 6;
            let target = (pc as i32).wrapping_add(8).wrapping_add(off) as u32;
            self.r[14] = pc.wrapping_add(4);
            self.cpsr |= FLAG_T;
            // The callee is Thumb, so the target is only halfword aligned: bit 1
            // is the encoding's H bit and must survive (`& !1`, not `& !3`).
            self.r[15] = target & !1;
            return Ok(());
        }
        Err(Fault::Unimplemented {
            pc,
            opcode: ins,
            thumb: false,
            note: "unconditional ARM encoding",
        })
    }

    fn arm_execute(&mut self, ins: u32, pc: u32) -> Result<(), Fault> {
        // The bulk of any program first; the rest is told apart below.
        match (ins >> 25) & 7 {
            // Data processing, except the multiply/extra load-store space and
            // the S-less compares (miscellaneous instructions).
            0 if ins & 0x90 != 0x90 && ins & 0x0190_0000 != 0x0100_0000 => {
                return self.arm_data_processing(ins, pc)
            }
            1 if ins & 0x0190_0000 != 0x0100_0000 => return self.arm_data_processing(ins, pc),
            2 | 3 => return self.arm_single_transfer(ins, pc),
            4 => return self.arm_block_transfer(ins, pc),
            _ => {}
        }
        // BX / BLX register
        if ins & 0x0fff_fff0 == 0x012f_ff10 {
            let rm = (ins & 0xf) as usize;
            let target = self.r[rm];
            self.branch_to(target);
            return Ok(());
        }
        if ins & 0x0fff_fff0 == 0x012f_ff30 {
            let rm = (ins & 0xf) as usize;
            let target = self.r[rm];
            self.r[14] = pc.wrapping_add(4);
            self.branch_to(target);
            return Ok(());
        }
        // MRS
        if ins & 0x0fbf_0fff == 0x010f_0000 {
            let rd = ((ins >> 12) & 0xf) as usize;
            let use_spsr = (ins >> 22) & 1 == 1;
            let v = if use_spsr {
                self.banks[bank_index(self.mode())].spsr
            } else {
                self.cpsr
            };
            self.r[rd] = v;
            return Ok(());
        }
        // MSR register
        if ins & 0x0fb0_fff0 == 0x0120_f000 {
            let rm = (ins & 0xf) as usize;
            self.msr(ins, self.r[rm]);
            return Ok(());
        }
        // MSR immediate
        if ins & 0x0fb0_f000 == 0x0320_f000 {
            let val = (ins & 0xff).rotate_right(((ins >> 8) & 0xf) * 2);
            self.msr(ins, val);
            return Ok(());
        }
        // multiplies, SWP/SWPB, and extra load/stores
        if ins & 0x0e00_0090 == 0x0000_0090 {
            if ins & 0x0fb0_0ff0 == 0x0100_0090 {
                return self.arm_swp(ins);
            }
            if ins & 0x0fc0_00f0 == 0x0000_0090 {
                return self.arm_mul(ins, pc);
            }
            if ins & 0x0f80_00f0 == 0x0080_0090 {
                return self.arm_mul_long(ins, pc);
            }
            return self.arm_halfword_transfer(ins, pc);
        }
        // The compare opcodes without S are not compares but the miscellaneous
        // space (CLZ, the DSP multiplies, saturating arithmetic).
        if ins & 0x0d90_0000 == 0x0100_0000 {
            return self.arm_misc(ins, pc);
        }
        // branch
        if ins & 0x0e00_0000 == 0x0a00_0000 {
            let link = (ins >> 24) & 1 == 1;
            let off = ((ins & 0x00ff_ffff) << 2) as i32;
            let off = (off << 6) >> 6;
            let target = (pc as i32).wrapping_add(8).wrapping_add(off) as u32;
            if link {
                self.r[14] = pc.wrapping_add(4);
            }
            self.branch_to(target);
            return Ok(());
        }
        // coprocessor + SVC
        if ins & 0x0f00_0000 == 0x0f00_0000 {
            // BESTA services are called like functions: the host implements the
            // call and returns to the instruction after SVC (PrimeShim patches
            // the same boundary). r0 carries the result.
            return Ok(self.svc(pc, ins & 0x00ff_ffff));
        }
        // coprocessor space (bits 27:25 == 110): CDP/LDC/STC, no architectural
        // effect in this milestone; recorded for diagnostics.
        if ins & 0x0e00_0000 == 0x0c00_0000 {
            if self.bus.cp15.len() < 64 {
                self.bus.cp15.push((0, (ins >> 16) & 0xf, ins & 0xf, (ins >> 5) & 7, ins, pc));
            }
            return Ok(());
        }
        if ins & 0x0f00_0000 == 0x0e00_0000 {
            // MCR/MRC: recorded, no architectural effect in this milestone.
            if ins & 0x10 != 0 {
                let op1 = (ins >> 21) & 0x7;
                let crn = (ins >> 16) & 0xf;
                let rd = ((ins >> 12) & 0xf) as usize;
                let crm = (ins >> 0) & 0xf;
                let op2 = (ins >> 5) & 0x7;
                let read = (ins >> 20) & 1 == 1;
                if read {
                    self.r[rd] = 0;
                } else {
                    if self.bus.cp15.len() < 64 {
                        self.bus.cp15.push((op1, crn, crm, op2, self.r[rd], pc));
                    }
                }
                return Ok(());
            }
            return Err(Fault::Unimplemented {
                pc,
                opcode: ins,
                thumb: false,
                note: "CDP/LDC/STC coprocessor encoding",
            });
        }
        Err(Fault::Unimplemented { pc, opcode: ins, thumb: false, note: "ARM encoding" })
    }

    /// High-level emulation of one BESTA service call: delegated to the
    /// service layer (`svc.rs`), which owns service semantics.
    ///
    /// Out of line: inlined, its stack frame would be paid by every step.
    #[inline(never)]
    fn svc(&mut self, pc: u32, number: u32) {
        self.r[0] = crate::svc::dispatch(self, pc, number);
    }

    fn msr(&mut self, ins: u32, value: u32) {
        let use_spsr = (ins >> 22) & 1 == 1;
        if use_spsr {
            let idx = bank_index(self.mode());
            self.banks[idx].spsr = value;
            return;
        }
        let mask = (ins >> 16) & 0xf;
        let mut cpsr = self.cpsr;
        if mask & 1 != 0 {
            cpsr = (cpsr & 0xffff_ff00) | (value & 0xff);
            self.cpsr = cpsr;
            self.switch_mode(cpsr & 0x1f);
            if cpsr & FLAG_T != 0 {
                self.cpsr |= FLAG_T;
            }
        }
        if mask & 2 != 0 {
            self.cpsr = (self.cpsr & 0xffff_00ff) | (value & 0x0000_ff00);
        }
        if mask & 4 != 0 {
            self.cpsr = (self.cpsr & 0xff00_ffff) | (value & 0x00ff_0000);
        }
        if mask & 8 != 0 {
            self.cpsr = (self.cpsr & 0x00ff_ffff) | (value & 0xff00_0000);
        }
    }

    fn arm_swp(&mut self, ins: u32) -> Result<(), Fault> {
        let byte = (ins >> 22) & 1 == 1;
        let rn = ((ins >> 16) & 0xf) as usize;
        let rd = ((ins >> 12) & 0xf) as usize;
        let rm = (ins & 0xf) as usize;
        let addr = self.r[rn];
        let src = self.r[rm];
        let old = if byte {
            let v = self.read8(addr) & 0xff;
            self.write8(addr, src & 0xff);
            v
        } else {
            let rot = (addr & 3) * 8;
            let v = self.read32(addr & !3).rotate_right(rot);
            self.write32(addr & !3, src);
            v
        };
        if rd != 15 {
            self.r[rd] = old;
        }
        Ok(())
    }

    fn arm_mul(&mut self, ins: u32, _pc: u32) -> Result<(), Fault> {
        let accumulate = (ins >> 21) & 1 == 1;
        let set_flags = (ins >> 20) & 1 == 1;
        let rd = ((ins >> 16) & 0xf) as usize;
        let rn = ((ins >> 12) & 0xf) as usize;
        let rs = ((ins >> 8) & 0xf) as usize;
        let rm = (ins & 0xf) as usize;
        let mut result = self.r[rm].wrapping_mul(self.r[rs]);
        if accumulate {
            result = result.wrapping_add(self.r[rn]);
        }
        self.r[rd] = result;
        if set_flags {
            self.set_nz(result);
        }
        Ok(())
    }

    fn arm_mul_long(&mut self, ins: u32, _pc: u32) -> Result<(), Fault> {
        let signed = (ins >> 22) & 1 == 1;
        let accumulate = (ins >> 21) & 1 == 1;
        let set_flags = (ins >> 20) & 1 == 1;
        let rdhi = ((ins >> 16) & 0xf) as usize;
        let rdlo = ((ins >> 12) & 0xf) as usize;
        let rs = ((ins >> 8) & 0xf) as usize;
        let rm = (ins & 0xf) as usize;
        let (lo, hi) = if signed {
            let a = self.r[rm] as i32 as i64;
            let b = self.r[rs] as i32 as i64;
            let mut product = a * b;
            if accumulate {
                let existing = ((self.r[rdhi] as u64) << 32) | self.r[rdlo] as u64;
                product = product.wrapping_add(existing as i64);
            }
            (product as u64 & 0xffff_ffff, (product as u64 >> 32) & 0xffff_ffff)
        } else {
            let a = self.r[rm] as u64;
            let b = self.r[rs] as u64;
            let mut product = a * b;
            if accumulate {
                let existing = ((self.r[rdhi] as u64) << 32) | self.r[rdlo] as u64;
                product = product.wrapping_add(existing);
            }
            (product & 0xffff_ffff, (product >> 32) & 0xffff_ffff)
        };
        self.r[rdlo] = lo as u32;
        self.r[rdhi] = hi as u32;
        if set_flags {
            self.set_flag(FLAG_N, hi & 0x8000_0000 != 0);
            self.set_flag(FLAG_Z, lo == 0 && hi == 0);
        }
        Ok(())
    }

    /// `cond 00x10xx0`: what is left after BX/BLX, MRS/MSR and the extra
    /// load/stores. Anything unknown faults; it must never pass as a compare.
    #[inline(never)]
    fn arm_misc(&mut self, ins: u32, pc: u32) -> Result<(), Fault> {
        let hi = ((ins >> 16) & 0xf) as usize;
        let lo = ((ins >> 12) & 0xf) as usize;
        let rs = ((ins >> 8) & 0xf) as usize;
        let rm = self.r[(ins & 0xf) as usize];
        // CLZ
        if ins & 0x0fff_0ff0 == 0x016f_0f10 {
            self.r[lo] = rm.leading_zeros();
            return Ok(());
        }
        // QADD / QSUB / QDADD / QDSUB
        if ins & 0x0f90_0ff0 == 0x0100_0050 {
            let mut rn = self.r[hi] as i32;
            if ins & (1 << 22) != 0 {
                rn = self.saturate(rn as i64 * 2);
            }
            let rn = if ins & (1 << 21) != 0 { -(rn as i64) } else { rn as i64 };
            self.r[lo] = self.saturate(rm as i32 as i64 + rn) as u32;
            return Ok(());
        }
        // SMLAxy / SMLAWy / SMULWy / SMLALxy / SMULxy
        if ins & 0x0f90_0090 == 0x0100_0080 {
            let half = |v: u32, top: bool| (if top { v >> 16 } else { v }) as i16 as i64;
            let x = ins & (1 << 5) != 0;
            let rs = half(self.r[rs], ins & (1 << 6) != 0);
            let op = (ins >> 21) & 3;
            match op {
                0b10 => {
                    let acc = ((self.r[hi] as u64) << 32) | self.r[lo] as u64;
                    let sum = acc.wrapping_add((half(rm, x) * rs) as u64);
                    self.r[lo] = sum as u32;
                    self.r[hi] = (sum >> 32) as u32;
                }
                _ => {
                    let wide = op == 0b01;
                    let product = if wide { (rm as i32 as i64 * rs) >> 16 } else { half(rm, x) * rs };
                    let accumulate = op == 0b00 || (wide && !x);
                    let sum = product + if accumulate { self.r[lo] as i32 as i64 } else { 0 };
                    if sum != sum as i32 as i64 {
                        self.cpsr |= FLAG_Q;
                    }
                    self.r[hi] = sum as u32;
                }
            }
            return Ok(());
        }
        Err(Fault::Unimplemented { pc, opcode: ins, thumb: false, note: "ARM miscellaneous encoding" })
    }

    /// Clamp to 32 bits, setting the sticky Q flag when that changes the value.
    fn saturate(&mut self, value: i64) -> i32 {
        let clamped = value.clamp(i32::MIN as i64, i32::MAX as i64);
        if clamped != value {
            self.cpsr |= FLAG_Q;
        }
        clamped as i32
    }

    fn arm_data_processing(&mut self, ins: u32, pc: u32) -> Result<(), Fault> {
        let opcode = (ins >> 21) & 0xf;
        let set_flags = (ins >> 20) & 1 == 1;
        let rn = ((ins >> 16) & 0xf) as usize;
        let rd = ((ins >> 12) & 0xf) as usize;
        let (op2, shifter_carry) = if (ins >> 25) & 1 == 1 {
            let imm = ins & 0xff;
            let rot = ((ins >> 8) & 0xf) * 2;
            let v = imm.rotate_right(rot);
            let c = if rot == 0 { self.flag(FLAG_C) } else { v & 0x8000_0000 != 0 };
            (v, c)
        } else {
            let rm = (ins & 0xf) as usize;
            let value = if rm == 15 { self.r[15].wrapping_add(4) } else { self.r[rm] };
            if (ins >> 4) & 1 == 1 {
                let rs = ((ins >> 8) & 0xf) as usize;
                let amount = self.r[rs] & 0xff;
                self.shift_reg(value, (ins >> 5) & 3, amount)
            } else {
                self.shift_imm(value, (ins >> 5) & 3, (ins >> 7) & 0x1f)
            }
        };
        let a = if rn == 15 { self.r[15].wrapping_add(4) } else { self.r[rn] };
        let carry_in = self.flag(FLAG_C);
        let mut logical = false;
        let result = match opcode {
            0x0 => {
                logical = true;
                a & op2
            }
            0x1 => {
                logical = true;
                a ^ op2
            }
            0x2 => a.wrapping_sub(op2),
            0x3 => op2.wrapping_sub(a),
            0x4 => a.wrapping_add(op2),
            0x5 => a.wrapping_add(op2).wrapping_add(carry_in as u32),
            0x6 => a.wrapping_sub(op2).wrapping_sub(!carry_in as u32),
            0x7 => op2.wrapping_sub(a).wrapping_sub(!carry_in as u32),
            0x8 => {
                // TST
                self.set_nz(a & op2);
                self.set_flag(FLAG_C, shifter_carry);
                return Ok(());
            }
            0x9 => {
                // TEQ
                self.set_nz(a ^ op2);
                self.set_flag(FLAG_C, shifter_carry);
                return Ok(());
            }
            0xa => {
                // CMP
                let (res, c, v) = add_with_carry(a, !op2, true);
                self.set_nzcv(res, c, v);
                return Ok(());
            }
            0xb => {
                // CMN
                let (res, c, v) = add_with_carry(a, op2, false);
                self.set_nzcv(res, c, v);
                return Ok(());
            }
            0xc => {
                logical = true;
                a | op2
            }
            0xd => {
                logical = true;
                op2
            }
            0xe => {
                logical = true;
                a & !op2
            }
            _ => {
                logical = true;
                !op2
            }
        };

        if set_flags {
            if logical {
                self.set_nz(result);
                self.set_flag(FLAG_C, shifter_carry);
            } else {
                let (_, c, v) = match opcode {
                    0x2 => add_with_carry(a, !op2, true),
                    0x3 => add_with_carry(op2, !a, true),
                    0x4 => add_with_carry(a, op2, false),
                    0x5 => add_with_carry(a, op2, carry_in),
                    0x6 => add_with_carry(a, !op2, carry_in),
                    _ => add_with_carry(op2, !a, carry_in),
                };
                self.set_nzcv(result, c, v);
            }
        }
        if rd != 15 {
            self.r[rd] = result;
        } else {
            self.branch_to(result);
        }
        let _ = pc;
        Ok(())
    }

    fn arm_single_transfer(&mut self, ins: u32, pc: u32) -> Result<(), Fault> {
        let reg_offset = (ins >> 25) & 1 == 1;
        let pre = (ins >> 24) & 1 == 1;
        let up = (ins >> 23) & 1 == 1;
        let byte = (ins >> 22) & 1 == 1;
        let writeback = (ins >> 21) & 1 == 1;
        let load = (ins >> 20) & 1 == 1;
        let rn = ((ins >> 16) & 0xf) as usize;
        let rd = ((ins >> 12) & 0xf) as usize;
        let offset = if reg_offset {
            let rm = (ins & 0xf) as usize;
            self.shift_imm(self.r[rm], (ins >> 5) & 3, (ins >> 7) & 0x1f).0
        } else {
            ins & 0xfff
        };
        let base = if rn == 15 { self.r[15].wrapping_add(4) } else { self.r[rn] };
        let addr = if pre {
            if up {
                base.wrapping_add(offset)
            } else {
                base.wrapping_sub(offset)
            }
        } else {
            base
        };
        if load {
            let value = if byte { self.read8(addr) } else { self.read32(addr & !3) };
            if rd == 15 {
                self.branch_to(value);
            } else {
                self.r[rd] = value;
            }
        } else {
            let value = if rd == 15 {
                pc.wrapping_add(8)
            } else {
                self.r[rd]
            };
            if byte {
                self.write8(addr, value);
            } else {
                self.write32(addr & !3, value);
            }
        }
        if !pre || writeback {
            let new_base = if up { base.wrapping_add(offset) } else { base.wrapping_sub(offset) };
            self.r[rn] = new_base;
        }
        Ok(())
    }

    /// A32 "extra load/store": halfword, signed byte/halfword and the dual
    /// (LDRD/STRD) forms share one space (ARM ARM A5.3, `cond 000 P U I W L`).
    ///
    /// `bits 6:5` (SH) with L select the operation:
    /// 01 + L=1 LDRH, 01 + L=0 STRH, 10 + L=1 LDRSB, 10 + L=0 LDRD,
    /// 11 + L=1 LDRSH, 11 + L=0 STRD.
    #[inline(never)]
    fn arm_halfword_transfer(&mut self, ins: u32, _pc: u32) -> Result<(), Fault> {
        let pre = (ins >> 24) & 1 == 1;
        let up = (ins >> 23) & 1 == 1;
        let immediate = (ins >> 22) & 1 == 1;
        let writeback = (ins >> 21) & 1 == 1;
        let load = (ins >> 20) & 1 == 1;
        let rn = ((ins >> 16) & 0xf) as usize;
        let rd = ((ins >> 12) & 0xf) as usize;
        let sh = (ins >> 5) & 3;
        let offset = if immediate {
            ((ins >> 4) & 0xf0) | (ins & 0xf)
        } else {
            self.r[(ins & 0xf) as usize]
        };
        let base = if rn == 15 { self.r[15].wrapping_add(4) } else { self.r[rn] };
        let offset = if up { offset } else { offset.wrapping_neg() };
        let addr = if pre { base.wrapping_add(offset) } else { base };

        match (sh, load) {
            (0b01, true) => {
                let value = self.read16(addr & !1);
                if rd == 15 {
                    self.branch_to(value);
                } else {
                    self.r[rd] = value;
                }
            }
            (0b01, false) => self.write16(addr & !1, self.r[rd] & 0xffff),
            (0b10, true) => {
                // LDRSB
                let v = self.read8(addr) as u8 as i8 as i32;
                self.r[rd] = v as u32;
            }
            (0b11, true) => {
                // LDRSH
                let v = self.read16(addr & !1) as u16 as i16 as i32;
                self.r[rd] = v as u32;
            }
            (0b10, false) => {
                // LDRD: Rt (must be even) receives the pair.
                let low = self.read32(addr & !3);
                let high = self.read32(addr.wrapping_add(4) & !3);
                self.r[rd] = low;
                self.r[rd + 1] = high;
            }
            (0b11, false) => {
                // STRD
                self.write32(addr & !3, self.r[rd]);
                self.write32(addr.wrapping_add(4) & !3, self.r[rd + 1]);
            }
            _ => {
                return Err(Fault::Unimplemented {
                    pc: self.r[15],
                    opcode: ins,
                    thumb: false,
                    note: "ARM extra load/store undefined form",
                })
            }
        }

        if !pre || writeback {
            self.r[rn] = base.wrapping_add(offset);
        }
        Ok(())
    }

    #[inline(never)]
    fn arm_block_transfer(&mut self, ins: u32, _pc: u32) -> Result<(), Fault> {
        let pre = (ins >> 24) & 1 == 1;
        let up = (ins >> 23) & 1 == 1;
        let writeback = (ins >> 21) & 1 == 1;
        let load = (ins >> 20) & 1 == 1;
        let rn = ((ins >> 16) & 0xf) as usize;
        let list = ins & 0xffff;
        let count = list.count_ones();
        if count == 0 {
            return Ok(());
        }
        let base = self.r[rn];
        let start = if up {
            if pre {
                base.wrapping_add(4)
            } else {
                base
            }
        } else if pre {
            base.wrapping_sub(4 * count)
        } else {
            base.wrapping_sub(4 * (count - 1))
        };
        let mut addr = start;
        let mut left = list;
        while left != 0 {
            let i = left.trailing_zeros() as usize;
            left &= left - 1;
            if load {
                let value = self.read32(addr);
                if i == 15 {
                    self.branch_to(value);
                } else {
                    self.r[i] = value;
                }
            } else {
                let value = if i == 15 { start.wrapping_add(4 * count) } else { self.r[i] };
                self.write32(addr, value);
            }
            addr = addr.wrapping_add(4);
        }
        if writeback {
            let new_base = if up {
                base.wrapping_add(4 * count)
            } else {
                base.wrapping_sub(4 * count)
            };
            self.r[rn] = new_base;
        }
        Ok(())
    }

    // ---- Thumb -----------------------------------------------------------------

    fn thumb_execute(&mut self, hw1: u16, pc: u32) -> Result<(), Fault> {
        let i = hw1 as u32;
        self.r[15] = pc.wrapping_add(2);

        // 32-bit encodings
        if (i >> 11) == 0b11101 || (i >> 11) == 0b11110 || (i >> 11) == 0b11111 {
            let hw2 = self.read16(pc.wrapping_add(2)) as u16;
            self.r[15] = pc.wrapping_add(4);
            return self.thumb32_execute(i, hw2 as u32, pc);
        }
        // 0xbf00: hints (mask field 0b0000) and IT (mask != 0) share this space.
        if i >> 8 == 0b1011_1111 {
            if i & 0xf == 0 {
                // NOP/YIELD/WFE/WFI/SEV/DBG: no architectural effect here.
                return Ok(());
            }
            // IT: hw[7:4] = firstcond, hw[3:0] = mask. firstcond 0b1111 is not
            // encodable, so the condition is used verbatim.
            let first = ((i >> 4) & 0xf) as u8;
            let mask = (i & 0xf) as u8;
            self.itstate = (first << 4) | mask;
            return Ok(());
        }
        match i >> 12 {
            0x0 | 0x1 => self.thumb_shift_add(i, pc),
            0x2 | 0x3 => self.thumb_mov_cmp_add_sub(i),
            0x4 => {
                if i >> 11 == 0b01001 {
                    // LDR (literal) T1: 0100 1 Rd imm8
                    self.thumb_ldr_literal(i)
                } else {
                    // 0100 00xx data processing / 0100 01xx hi-register ops, BX, BLX
                    self.thumb_alu(i, pc)
                }
            }
            0x5 => self.thumb_load_store_reg(i),
            0x6 | 0x7 => self.thumb_load_store_imm(i, i >> 12 == 0x7),
            0x8 | 0x9 => {
                if i >> 12 == 0x8 {
                    self.thumb_halfword_imm(i, pc)
                } else {
                    self.thumb_ldr_str_sp(i, pc)
                }
            }
            0xa | 0xb => self.thumb_a_b_group(i, pc),
            0xc => self.thumb_ldm_stm(i),
            0xd => self.thumb_branch_or_svc(i, pc),
            0xe => {
                let imm = ((i & 0x7ff) << 1) as i32;
                let imm = (imm << 20) >> 20;
                self.r[15] = pc.wrapping_add(4).wrapping_add(imm as u32);
                Ok(())
            }
            _ => Err(Fault::Unimplemented { pc, opcode: i, thumb: true, note: "thumb 16-bit group" }),
        }
    }

    /// `0xa000..=0xbfff`: ADR, ADD (SP), CBZ/CBNZ, extends, PUSH/POP, REV, BKPT.
    fn thumb_a_b_group(&mut self, i: u32, pc: u32) -> Result<(), Fault> {
        if i >> 12 == 0xa {
            let rd = ((i >> 8) & 7) as usize;
            let imm = (i & 0xff) * 4;
            self.r[rd] = if i & 0x0800 == 0 {
                // 1010 0 Rd imm8 → ADR: PC relative, word aligned base
                (pc.wrapping_add(4) & !3).wrapping_add(imm)
            } else {
                // 1010 1 Rd imm8 → ADD Rd, SP, #imm8*4
                self.r[13].wrapping_add(imm)
            };
            return Ok(());
        }
        match (i >> 8) & 0xf {
            0x0 => {
                // 1011 0000 x imm7 → ADD/SUB SP, SP, #imm7*4
                let sub = i & 0x80 != 0;
                let imm = (i & 0x7f) * 4;
                self.r[13] = if sub {
                    self.r[13].wrapping_sub(imm)
                } else {
                    self.r[13].wrapping_add(imm)
                };
                Ok(())
            }
            0x1 | 0x3 | 0x9 | 0xb => {
                // 1011 0z01 i imm5 Rn → CBZ (z=0) / CBNZ (z=1)
                let nonzero = i & 0x0800 != 0;
                let rn = (i & 7) as usize;
                let imm = (((i >> 9) & 1) << 6) | (((i >> 3) & 0x1f) << 1);
                let is_zero = self.r[rn] == 0;
                if is_zero != nonzero {
                    self.r[15] = pc.wrapping_add(4).wrapping_add(imm);
                }
                Ok(())
            }
            0x2 => {
                // 1011 0010 op Rm Rd → SXTH/SXTB/UXTH/UXTB
                let op = (i >> 6) & 3;
                let rm = ((i >> 3) & 7) as usize;
                let rd = (i & 7) as usize;
                let v = self.r[rm];
                let res = match op {
                    0 => (v as u16 as i16 as i32) as u32,
                    1 => (v as u8 as i8 as i32) as u32,
                    2 => (v & 0xffff) as u32,
                    _ => (v & 0xff) as u32,
                };
                self.r[rd] = res;
                self.set_nz(res);
                Ok(())
            }
            0x4 | 0x5 => self.thumb_push_pop(i, false),
            0xa => {
                // 1011 1010 xx Rm Rd → REV (00) / REV16 (01) / REVSH (11)
                let rm = ((i >> 3) & 7) as usize;
                let rd = (i & 7) as usize;
                let v = self.r[rm];
                let res = match (i >> 6) & 3 {
                    0 => v.swap_bytes(),
                    1 => ((v & 0x00ff_00ff) << 8) | ((v >> 8) & 0x00ff_00ff),
                    3 => (v as u16).swap_bytes() as i16 as i32 as u32,
                    _ => {
                        return Err(Fault::Unimplemented {
                            pc,
                            opcode: i,
                            thumb: true,
                            note: "thumb rev undefined op",
                        })
                    }
                };
                self.r[rd] = res;
                Ok(())
            }
            0xc | 0xd => self.thumb_push_pop(i, true),
            0xe => {
                // BKPT: nothing to do without a debug model.
                Ok(())
            }
            _ => Err(Fault::Unimplemented {
                pc,
                opcode: i,
                thumb: true,
                note: "thumb 1011 group",
            }),
        }
    }

    fn thumb_push_pop(&mut self, i: u32, load: bool) -> Result<(), Fault> {
        let list = i & 0xff;
        let extra = i & 0x0100 != 0;
        if load {
            let mut addr = self.r[13];
            for r in 0..8 {
                if list & (1 << r) != 0 {
                    self.r[r] = self.read32(addr);
                    addr = addr.wrapping_add(4);
                }
            }
            self.r[13] = addr;
            if extra {
                let target = self.read32(addr);
                self.r[13] = addr.wrapping_add(4);
                self.branch_to(target);
            }
        } else {
            let count = list.count_ones() + extra as u32;
            let mut sp = self.r[13].wrapping_sub(4 * count);
            self.r[13] = sp;
            for r in 0..8 {
                if list & (1 << r) != 0 {
                    self.write32(sp, self.r[r]);
                    sp = sp.wrapping_add(4);
                }
            }
            if extra {
                self.write32(sp, self.r[14]);
            }
        }
        Ok(())
    }

    /// `0x5000..=0x5fff`: load/store with a register offset.
    fn thumb_load_store_reg(&mut self, i: u32) -> Result<(), Fault> {
        let op = (i >> 9) & 7;
        let rm = ((i >> 6) & 7) as usize;
        let rn = ((i >> 3) & 7) as usize;
        let rt = (i & 7) as usize;
        let addr = self.r[rn].wrapping_add(self.r[rm]);
        match op {
            0b000 => self.write32(addr & !3, self.r[rt]),
            0b001 => self.write16(addr & !1, self.r[rt]),
            0b010 => self.write8(addr, self.r[rt]),
            0b011 => {
                let v = self.read8(addr) as u8 as i8 as i32;
                self.r[rt] = v as u32;
            }
            0b100 => self.r[rt] = self.read32(addr & !3),
            0b101 => self.r[rt] = self.read16(addr & !1),
            0b110 => self.r[rt] = self.read8(addr),
            _ => {
                let v = self.read16(addr & !1) as u16 as i16 as i32;
                self.r[rt] = v as u32;
            }
        }
        Ok(())
    }

    /// `0xc000..=0xcfff`: LDMIA / STMIA (16-bit).
    fn thumb_ldm_stm(&mut self, i: u32) -> Result<(), Fault> {
        let load = i & 0x0800 != 0;
        let rn = ((i >> 8) & 7) as usize;
        let list = i & 0xff;
        let mut addr = self.r[rn];
        for r in 0..8 {
            if list & (1 << r) == 0 {
                continue;
            }
            if load {
                self.r[r] = self.read32(addr);
            } else {
                self.write32(addr, self.r[r]);
            }
            addr = addr.wrapping_add(4);
        }
        if !(load && list & (1 << rn) != 0) {
            self.r[rn] = addr;
        }
        Ok(())
    }

    /// `0xd000..=0xdfff`: B<cond>, UDF, SVC.
    fn thumb_branch_or_svc(&mut self, i: u32, pc: u32) -> Result<(), Fault> {
        let cond = (i >> 8) & 0xf;
        match cond {
            0xf => {
                // SVC (formerly SWI): the BESTA service layer implements it.
                self.svc(pc, i & 0xff);
                Ok(())
            }
            0xe => Err(Fault::Unimplemented { pc, opcode: i, thumb: true, note: "UDF" }),
            _ => {
                if self.cond_passed(cond) {
                    let imm = (((i & 0xff) as i32) << 1) as i32;
                    let imm = (imm << 23) >> 23;
                    self.r[15] = pc.wrapping_add(4).wrapping_add(imm as u32);
                }
                Ok(())
            }
        }
    }

    fn thumb_shift_add(&mut self, i: u32, _pc: u32) -> Result<(), Fault> {
        if i & 0x1800 == 0x1800 {
            // 0001 1 op_imm and_sub Rm/imm3 Rn Rd: ADD/SUB (T1 register and
            // immediate forms share bits 8:6 as Rm or as imm3).
            let sub = (i >> 9) & 1 == 1;
            let imm_form = (i >> 10) & 1 == 1;
            let field = (i >> 6) & 7;
            let rn = ((i >> 3) & 7) as usize;
            let rd = (i & 7) as usize;
            let a = self.r[rn];
            let b = if imm_form { field } else { self.r[field as usize] };
            let res = if sub { a.wrapping_sub(b) } else { a.wrapping_add(b) };
            self.r[rd] = res;
            self.set_nz(res);
            let (_, c, v) = add_with_carry(a, if sub { !b } else { b }, sub);
            self.set_flag(FLAG_C, c);
            self.set_flag(FLAG_V, v);
            return Ok(());
        }
        let kind = (i >> 11) & 3;
        let amount = (i >> 6) & 0x1f;
        let rm = ((i >> 3) & 7) as usize;
        let rd = (i & 7) as usize;
        let src = self.r[rm];
        let (res, carry) = match kind {
            0 => {
                if amount == 0 {
                    (src, self.flag(FLAG_C))
                } else {
                    (src << amount, (src >> (32 - amount)) & 1 != 0)
                }
            }
            1 => {
                let n = if amount == 0 { 32 } else { amount };
                if n >= 32 {
                    (0, src & 0x8000_0000 != 0)
                } else {
                    (src >> n, (src >> (n - 1)) & 1 != 0)
                }
            }
            2 => {
                let n = if amount == 0 { 32 } else { amount };
                if n >= 32 {
                    let fill = if src & 0x8000_0000 != 0 { u32::MAX } else { 0 };
                    (fill, src & 0x8000_0000 != 0)
                } else {
                    (((src as i32) >> n) as u32, (src >> (n - 1)) & 1 != 0)
                }
            }
            _ => return Err(Fault::Unimplemented { pc: 0, opcode: i, thumb: true, note: "thumb add/sub" }),
        };
        self.r[rd] = res;
        self.set_nz(res);
        self.set_flag(FLAG_C, carry);
        Ok(())
    }

    fn thumb_mov_cmp_add_sub(&mut self, i: u32) -> Result<(), Fault> {
        let op = (i >> 11) & 3;
        let rd = ((i >> 8) & 7) as usize;
        let imm = i & 0xff;
        match op {
            0 => {
                self.r[rd] = imm;
                self.set_nz(imm);
            }
            1 => {
                let (res, c, v) = add_with_carry(self.r[rd], !imm, true);
                self.set_nz(res);
                self.set_flag(FLAG_C, c);
                self.set_flag(FLAG_V, v);
            }
            2 => {
                let a = self.r[rd];
                let res = a.wrapping_add(imm);
                self.r[rd] = res;
                let (_, c, v) = add_with_carry(a, imm, false);
                self.set_nz(res);
                self.set_flag(FLAG_C, c);
                self.set_flag(FLAG_V, v);
            }
            _ => {
                let a = self.r[rd];
                let res = a.wrapping_sub(imm);
                self.r[rd] = res;
                let (_, c, v) = add_with_carry(a, !imm, true);
                self.set_nz(res);
                self.set_flag(FLAG_C, c);
                self.set_flag(FLAG_V, v);
            }
        }
        Ok(())
    }

    fn thumb_alu(&mut self, i: u32, pc: u32) -> Result<(), Fault> {
        if i & 0xfc00 == 0x4000 {
            let op = (i >> 6) & 0xf;
            let rm = ((i >> 3) & 7) as usize;
            let rdn = (i & 7) as usize;
            let a = self.r[rdn];
            let b = self.r[rm];
            match op {
                0x0 => {
                    self.r[rdn] = a & b;
                    self.set_nz(a & b);
                }
                0x1 => {
                    self.r[rdn] = a ^ b;
                    self.set_nz(a ^ b);
                }
                0x2 => {
                    let (res, c) = self.shift_reg(a, 0, b & 0xff);
                    self.r[rdn] = res;
                    self.set_nz(res);
                    self.set_flag(FLAG_C, c);
                }
                0x3 => {
                    let (res, c) = self.shift_reg(a, 1, b & 0xff);
                    self.r[rdn] = res;
                    self.set_nz(res);
                    self.set_flag(FLAG_C, c);
                }
                0x4 => {
                    let (res, c) = self.shift_reg(a, 2, b & 0xff);
                    self.r[rdn] = res;
                    self.set_nz(res);
                    self.set_flag(FLAG_C, c);
                }
                0x5 => {
                    let carry = self.flag(FLAG_C);
                    let (res, c, v) = add_with_carry(a, b, carry);
                    self.r[rdn] = res;
                    self.set_nz(res);
                    self.set_flag(FLAG_C, c);
                    self.set_flag(FLAG_V, v);
                }
                0x6 => {
                    let carry = self.flag(FLAG_C);
                    let (res, c, v) = add_with_carry(a, !b, carry);
                    self.r[rdn] = res;
                    self.set_nz(res);
                    self.set_flag(FLAG_C, c);
                    self.set_flag(FLAG_V, v);
                }
                0x7 => {
                    let (res, c) = self.shift_reg(a, 3, b & 0xff);
                    self.r[rdn] = res;
                    self.set_nz(res);
                    self.set_flag(FLAG_C, c);
                }
                0x8 => {
                    // TST
                    self.set_nz(a & b);
                }
                0x9 => {
                    // RSB: b - a
                    let res = b.wrapping_sub(a);
                    self.r[rdn] = res;
                    let (_, c, v) = add_with_carry(b, !a, true);
                    self.set_nz(res);
                    self.set_flag(FLAG_C, c);
                    self.set_flag(FLAG_V, v);
                }
                0xa => {
                    // CMP: a - b
                    let (res, c, v) = add_with_carry(a, !b, true);
                    self.set_nz(res);
                    self.set_flag(FLAG_C, c);
                    self.set_flag(FLAG_V, v);
                }
                0xb => {
                    // CMN: a + b
                    let (res, c, v) = add_with_carry(a, b, false);
                    self.set_nz(res);
                    self.set_flag(FLAG_C, c);
                    self.set_flag(FLAG_V, v);
                }
                0xc => {
                    self.r[rdn] = a | b;
                    self.set_nz(a | b);
                }
                0xd => {
                    let res = a.wrapping_mul(b);
                    self.r[rdn] = res;
                    self.set_nz(res);
                }
                0xe => {
                    self.r[rdn] = a & !b;
                    self.set_nz(a & !b);
                }
                _ => {
                    // MVN
                    self.r[rdn] = !b;
                    self.set_nz(!b);
                }
            }
            return Ok(());
        }
        // 010001: high register ops / BX / BLX
        let op = (i >> 8) & 3;
        let rm = ((i >> 3) & 0xf) as usize;
        let rdn = ((i & 0x7) | ((i >> 4) & 0x8)) as usize;
        // Reading PC as an operand yields Align(pc + 4, 4) in every Thumb form
        // (ARM ARM A5.1.2). The firmware's relocation-table walk is built on
        // `ldr rX, [pc, #n] ; add rX, pc`, so this must be exact.
        let operand = |cpu: &Self| -> u32 {
            if rm == 15 {
                pc.wrapping_add(4) & !3
            } else {
                cpu.r[rm]
            }
        };
        match op {
            0 => {
                let res = self.r[rdn].wrapping_add(operand(self));
                self.set_reg(rdn, res);
            }
            1 => {
                let (res, c, v) = add_with_carry(self.r[rdn], !operand(self), true);
                self.set_nz(res);
                self.set_flag(FLAG_C, c);
                self.set_flag(FLAG_V, v);
            }
            2 => {
                let v = operand(self);
                self.set_reg(rdn, v);
            }
            _ => {
                let target = self.r[rm];
                if i & 0x80 != 0 {
                    // BLX (register): the return address is a Thumb address.
                    self.r[14] = pc.wrapping_add(2) | 1;
                }
                self.branch_to(target);
            }
        }
        Ok(())
    }

    fn thumb_ldr_literal(&mut self, i: u32) -> Result<(), Fault> {
        let rd = ((i >> 8) & 7) as usize;
        let imm = (i & 0xff) * 4;
        let pc_val = self.r[15].wrapping_add(2) & !3;
        self.r[rd] = self.read32(pc_val.wrapping_add(imm) & !3);
        Ok(())
    }

    fn thumb_load_store_imm(&mut self, i: u32, byte: bool) -> Result<(), Fault> {
        let load = (i >> 11) & 1 == 1;
        let imm = (i >> 6) & 0x1f;
        let rn = ((i >> 3) & 7) as usize;
        let rd = (i & 7) as usize;
        let offset = if byte { imm } else { imm * 4 };
        let addr = self.r[rn].wrapping_add(offset);
        if load {
            let v = if byte { self.read8(addr) } else { self.read32(addr & !3) };
            self.r[rd] = v;
        } else if byte {
            self.write8(addr, self.r[rd]);
        } else {
            self.write32(addr & !3, self.r[rd]);
        }
        Ok(())
    }

    fn thumb_halfword_imm(&mut self, i: u32, _pc: u32) -> Result<(), Fault> {
        let load = (i >> 11) & 1 == 1;
        let imm = ((i >> 6) & 0x1f) * 2;
        let rn = ((i >> 3) & 7) as usize;
        let rd = (i & 7) as usize;
        let addr = self.r[rn].wrapping_add(imm);
        if load {
            self.r[rd] = self.read16(addr & !1);
        } else {
            self.write16(addr & !1, self.r[rd] & 0xffff);
        }
        Ok(())
    }

    fn thumb_ldr_str_sp(&mut self, i: u32, _pc: u32) -> Result<(), Fault> {
        let load = (i >> 11) & 1 == 1;
        let rd = ((i >> 8) & 7) as usize;
        let imm = (i & 0xff) * 4;
        let addr = self.r[13].wrapping_add(imm);
        if load {
            self.r[rd] = self.read32(addr & !3);
        } else {
            self.write32(addr & !3, self.r[rd]);
        }
        Ok(())
    }

    fn thumb32_execute(&mut self, hw1: u32, hw2: u32, pc: u32) -> Result<(), Fault> {
        let full = (hw1 << 16) | hw2;

        // ---- branch and miscellaneous control (ARM ARM A5.3.4) -------------------
        //
        // Everything in this group starts with hw1 = 11110 and has hw2[15] set:
        //
        //   hw1: 11110 S imm10H            (hw1[10] = S, hw1[9:0] = imm10H)
        //   hw2: <op> J1 <b12> J2 imm11    (hw2[13]=J1, hw2[11]=J2, hw2[10:0]=imm11)
        //
        //   hw2[15:14]  hw2[12]  encoding
        //   10          1        B.W (T3), unconditional, stays in Thumb
        //   10          0        B.W (T4), conditional, cond = hw1[9:6]
        //   11          1        BL (T1),   stays in Thumb
        //   11          0        BLX (T2),  switches to A32 (hw2[0] is the legacy
        //                                     Thumb-1 `H` halfword bit, 0 for A32)
        //
        // hw1 = 11110 also covers MRS/MSR/hints/CPS (`11110 0 1111x`, i.e.
        // hw1[9:6] == 0b1111); those carry hw2[15:12] = 1000 there and are left
        // to the dedicated decode below, so this block only *returns* when it
        // really consumed a branch.
        if (hw1 & 0xf800) == 0xf000 && (hw2 & 0x8000) != 0 {
            let branch_class = hw2 & 0xd000;
            let cond = (hw1 >> 6) & 0xf;
            // B.W (T4) is the only form whose condition lives in hw1[9:6]; the
            // other three reuse those bits as imm10H[9:6].
            let is_cond_branch = branch_class == 0x8000 && cond < 0xe;
            if branch_class != 0x8000 || is_cond_branch {
                let s = (hw1 >> 10) & 1;
                let j1 = (hw2 >> 13) & 1;
                let j2 = (hw2 >> 11) & 1;
                let i1 = !(j1 ^ s) & 1;
                let i2 = !(j2 ^ s) & 1;
                let imm_hi = if branch_class == 0x8000 { hw1 & 0x3f } else { hw1 & 0x3ff };
                let imm = (s << 24)
                    | (i1 << 23)
                    | (i2 << 22)
                    | (imm_hi << 12)
                    | ((hw2 & 0x7ff) << 1);
                let off = ((imm << 7) as i32) >> 7;
                let target = pc.wrapping_add(4).wrapping_add(off as u32);
                let link = branch_class & 0x4000 != 0;
                let stays_thumb = branch_class & 0x1000 != 0;
                if link {
                    self.r[14] = pc.wrapping_add(4) | 1;
                }
                if !stays_thumb && link {
                    // BLX (T2): the callee runs in A32, so PC bit1 must be clear.
                    self.r[15] = target & !3;
                    self.cpsr &= !FLAG_T;
                    return Ok(());
                }
                if link || branch_class == 0x9000 || self.cond_passed(cond) {
                    self.r[15] = target & !1;
                }
                return Ok(());
            }
        }

        // ---- load/store single (T3 imm12 / T4 imm8 / literal) --------------------
        if (full & 0xfe00_0000) == 0xf800_0000 {
            return self.thumb32_load_store(full, pc);
        }

        // ---- load/store multiple, dual, exclusive --------------------------------
        if (full & 0xfe00_0000) == 0xe800_0000 {
            return self.thumb32_multiple(full, pc);
        }

        // ---- data processing, shifted register (T2) ------------------------------
        if (full & 0xfe00_0000) == 0xea00_0000 {
            return self.thumb32_shifted_reg(full, pc);
        }

        // ---- data processing: modified immediate (T3) / plain binary immediate --
        // hw1[9] = 0 → modified immediate, hw1[9:8] = 10 → plain binary immediate.
        // hw1[11:8] = 0011 (0xf3xx) is the miscellaneous control group instead.
        if (full & 0xf800_0000) == 0xf000_0000 && (hw1 & 0x0300) != 0x0300 {
            return self.thumb32_mod_imm(hw1, hw2, pc);
        }

        // ---- coprocessor / VFP / MRS / MSR / hints / barriers --------------------
        if (full & 0xff00_0000) == 0xf300_0000 {
            // MRS (T1): 1111 0011 111x 1111 | 10(0)0 Rd (0)000 0000 0000
            // hw1[8] selects SPSR instead of APSR/CPSR.
            if (hw1 & 0xffef) == 0xf3ef && (hw2 & 0xf0ff) == 0x8000 {
                let use_spsr = (hw1 >> 4) & 1 == 1;
                let value = if use_spsr {
                    self.banks[bank_index(self.mode())].spsr
                } else {
                    self.cpsr
                };
                let rd = ((hw2 >> 8) & 0xf) as usize;
                self.r[rd] = value;
                return Ok(());
            }
            // MSR (T1, register): 1111 0011 100x Rn | 10(0)0 (0)000 (0)mask 0000 0000
            // mask[3] = NZCVQ, mask[0] = the GE bits (ARM ARM A7.7.77).
            if (hw1 & 0xfff0) == 0xf380 || (hw1 & 0xfff0) == 0xf390 {
                if (hw2 & 0xf000) == 0x8000 {
                    let use_spsr = (hw1 & 0x0010) != 0;
                    let value = self.r[(hw1 & 0xf) as usize];
                    let mask = (hw2 >> 8) & 0xf;
                    let mut target = if use_spsr {
                        self.banks[bank_index(self.mode())].spsr
                    } else {
                        self.cpsr
                    };
                    if mask & 8 != 0 {
                        // Only the application-visible flags are writable here.
                        target = (target & !0xf800_0000) | (value & 0xf800_0000);
                    }
                    if mask & 1 != 0 {
                        target = (target & !0x000f_0000) | (value & 0x000f_0000);
                    }
                    if use_spsr {
                        self.banks[bank_index(self.mode())].spsr = target;
                    } else {
                        self.cpsr = target;
                    }
                }
                return Ok(());
            }
            // CPS (T1): 1111 0011 1010 1111 | 1000 0 (imod) A I F ... 
            // imod 0b10 = interrupt enable, 0b11 = interrupt disable.
            if hw1 == 0xf3af && (hw2 & 0xe000) == 0x8000 && (hw2 & 0x0300) != 0 {
                let imod = (hw2 >> 8) & 3;
                let a = hw2 & 0x0080 != 0;
                let i = hw2 & 0x0040 != 0;
                let f = hw2 & 0x0020 != 0;
                let disabled = imod == 0b11;
                if a {
                    self.set_flag(FLAG_A, disabled);
                }
                if i {
                    self.set_flag(FLAG_I, disabled);
                }
                if f {
                    self.set_flag(FLAG_F, disabled);
                }
                return Ok(());
            }
            // hints, barriers, coprocessor space: architectural no-ops here
            return Ok(());
        }

        if self.lenient {
            if self.skipped.len() < 512 {
                self.skipped.push((pc, full));
            }
            return Ok(());
        }
        Err(Fault::Unimplemented { pc, opcode: full, thumb: true, note: "thumb-2 32-bit encoding" })
    }

    /// Thumb-2 load/store single data item (ARM ARM A5.3.6).
    ///
    /// hw1 = `1111 1000 S 0 0 op(2) L Rn`:
    /// - `hw1[8]` (S) = 1 marks the signed byte/halfword loads (LDRSB/LDRSH)
    /// - `hw1[7]` = 1 selects the imm12 form (T3), 0 the imm8 indexed form (T4)
    /// - `hw1[6:5]` = 00 byte, 01 halfword, 10 word
    /// - `hw1[4]` (L) = load
    ///
    /// T3: `hw2 = Rt imm12` (always offset addressing, U = 1).
    /// T4: `hw2 = Rt 1 P U W imm8` (pre/post indexed, optional writeback).
    fn thumb32_load_store(&mut self, full: u32, _pc: u32) -> Result<(), Fault> {
        let hw1 = (full >> 16) & 0xffff;
        let hw2 = full & 0xffff;
        let load = (hw1 >> 4) & 1 == 1;
        let signed = (hw1 >> 8) & 1 == 1;
        let size = (hw1 >> 5) & 3;
        let indexed = (hw1 >> 7) & 1 == 0;
        let rn = (hw1 & 0xf) as usize;
        let rt = ((hw2 >> 12) & 0xf) as usize;

        // Base: PC reads as Align(pc + 4, 4) for the literal forms.
        let base = if rn == 15 { self.r[15] & !3 } else { self.r[rn] };

        let (address, writeback) = if indexed {
            let p = (hw2 >> 10) & 1 == 1;
            let u = (hw2 >> 9) & 1 == 1;
            let w = (hw2 >> 8) & 1 == 1;
            let offset = hw2 & 0xff;
            let offset = if u { offset } else { offset.wrapping_neg() };
            let address = if p { base.wrapping_add(offset) } else { base };
            (address, if w { Some(base.wrapping_add(offset)) } else { None })
        } else {
            let offset = hw2 & 0xfff;
            (base.wrapping_add(offset), None)
        };

        if !load {
            // Only plain stores exist in this group; S must be 0 and Rt != PC.
            if signed || rt == 15 {
                return Err(Fault::Unimplemented {
                    pc: self.r[15],
                    opcode: full,
                    thumb: true,
                    note: "thumb-2 store undefined form",
                });
            }
            match size {
                0 => self.write8(address, self.r[rt]),
                1 => self.write16(address & !1, self.r[rt]),
                _ => self.write32(address & !3, self.r[rt]),
            }
            if let Some(wb) = writeback {
                self.r[rn] = wb;
            }
            return Ok(());
        }

        // Rt == 15 is the PLD/PLI hint space for the imm12 forms.
        if rt == 15 && size == 0 {
            return Ok(());
        }
        let value = match (size, signed) {
            (0, false) => self.read8(address),
            (0, true) => (self.read8(address) as u8 as i8 as i32) as u32,
            (1, false) => self.read16(address & !1),
            (1, true) => (self.read16(address & !1) as u16 as i16 as i32) as u32,
            _ => self.read32(address & !3),
        };
        if rt == 15 {
            self.branch_to(value);
        } else {
            self.r[rt] = value;
        }
        if let Some(wb) = writeback {
            self.r[rn] = wb;
        }
        Ok(())
    }

    /// Thumb-2 load/store multiple, dual and table branch (ARM ARM A5.3.6).
    fn thumb32_multiple(&mut self, full: u32, _pc: u32) -> Result<(), Fault> {
        let hw1 = (full >> 16) & 0xffff;
        let hw2 = full & 0xffff;
        let load = (hw1 >> 4) & 1 == 1;
        let rn = (hw1 & 0xf) as usize;

        // TBB/TBH: hw1 = 1110 1000 1101 Rn, hw2 = 1111 0000 00 0 Rm (+ bit 4 = halfword)
        if (hw1 & 0xfff0) == 0xe8d0 && (hw2 & 0xffe0) == 0xf000 {
            let rm = (hw2 & 0xf) as usize;
            let halfword = (hw2 >> 4) & 1 == 1;
            let index = if halfword {
                self.read16(self.r[rn].wrapping_add(self.r[rm] << 1) & !1)
            } else {
                self.read8(self.r[rn].wrapping_add(self.r[rm]))
            };
            // The table entry is a halfword-scaled forward offset from pc + 4.
            self.r[15] = self.r[15].wrapping_add(index << 1);
            return Ok(());
        }

        // LDM/STM (T2): 1110 1000 10 W L Rn with the list in hw2.
        if (hw1 & 0xffc0) == 0xe880 {
            let list = hw2;
            let writeback = (hw1 >> 5) & 1 == 1;
            if list == 0 {
                // An empty list is a hint/branch-table encoding in ARMv7; ignore.
                return Ok(());
            }
            let base = self.r[rn];
            let mut addr = base;
            for i in 0..16 {
                if list & (1 << i) == 0 {
                    continue;
                }
                if load {
                    let value = self.read32(addr);
                    if i == 15 {
                        self.branch_to(value);
                    } else {
                        self.r[i] = value;
                    }
                } else {
                    self.write32(addr, self.r[i]);
                }
                addr = addr.wrapping_add(4);
            }
            // ARMv7: when the base is in the load list the loaded value wins.
            if writeback && !(load && (list & (1 << rn)) != 0) {
                self.r[rn] = base.wrapping_add(4 * list.count_ones());
            }
            return Ok(());
        }

        // LDRD/STRD (immediate): 1110 100 P U 1 W L Rn | Rt Rt2 imm8
        if (full & 0xfe40_0000) == 0xe840_0000 {
            let pre = (full >> 24) & 1 == 1;
            let up = (full >> 23) & 1 == 1;
            let writeback = (full >> 21) & 1 == 1;
            let offset = (((full >> 4) & 0xf0) | (full & 0xf)) * 4;
            let offset = if up { offset } else { offset.wrapping_neg() };
            let base = self.r[rn];
            let address = if pre { base.wrapping_add(offset) } else { base };
            let rt = ((full >> 12) & 0xf) as usize;
            let rt2 = ((full >> 8) & 0xf) as usize;
            if load {
                let v1 = self.read32(address & !3);
                let v2 = self.read32(address.wrapping_add(4) & !3);
                self.r[rt] = v1;
                self.r[rt2] = v2;
            } else {
                self.write32(address & !3, self.r[rt]);
                self.write32(address.wrapping_add(4) & !3, self.r[rt2]);
            }
            if writeback {
                self.r[rn] = base.wrapping_add(offset);
            }
            return Ok(());
        }

        Err(Fault::Unimplemented {
            pc: self.r[15],
            opcode: full,
            thumb: true,
            note: "thumb-2 multiple/dual",
        })
    }

    fn thumb32_shifted_reg(&mut self, full: u32, _pc: u32) -> Result<(), Fault> {
        let op = (full >> 21) & 0xf;
        let set_flags = (full >> 20) & 1 == 1;
        let rn = ((full >> 16) & 0xf) as usize;
        let rd = ((full >> 8) & 0xf) as usize;
        let rm = (full & 0xf) as usize;
        // hw2[15] = 1 is "data processing (register)" (shift by Rs), which has a
        // different operand layout; leave it undecoded instead of mis-reading it.
        if (full & 0x0000_8000) != 0 {
            return Err(Fault::Unimplemented {
                pc: self.r[15],
                opcode: full,
                thumb: true,
                note: "thumb-2 data-processing (register)",
            });
        }
        let shift_type = (full >> 4) & 3;
        let amount = ((full >> 12) & 0x7) << 2 | ((full >> 6) & 3);
        let (op2, shifter_carry) = self.shift_imm(self.r[rm], shift_type, amount);
        // PC reads as Align(pc + 4, 4); r[15] already holds pc + 4 here.
        let a = if rn == 15 { self.r[15] & !3 } else { self.r[rn] };
        let carry_in = self.flag(FLAG_C);
        let logical = matches!(op, 0x0 | 0x1 | 0x2 | 0x3 | 0x4);
        let result = match op {
            0x0 => a & op2,
            0x1 => a & !op2,
            0x2 if rn == 15 => op2, // MOV (register)
            0x2 => a | op2,
            0x3 if rn == 15 => !op2, // MVN (register)
            0x3 => a | !op2,
            0x4 => a ^ op2,
            0x8 if rn == 15 => op2, // MOV
            0x8 => a.wrapping_add(op2),
            0xa => a.wrapping_add(op2).wrapping_add(carry_in as u32),
            0xb => a.wrapping_sub(op2).wrapping_sub(!carry_in as u32),
            0xd => a.wrapping_sub(op2),
            0xe => op2.wrapping_sub(a),
            _ => {
                return Err(Fault::Unimplemented {
                    pc: self.r[15],
                    opcode: full,
                    thumb: true,
                    note: "thumb-2 shifted-reg op",
                })
            }
        };
        if set_flags {
            if logical {
                self.set_nz(result);
                self.set_flag(FLAG_C, shifter_carry);
            } else {
                let (_, c, v) = arithmetic_flags(op, a, op2, carry_in);
                self.set_nzcv(result, c, v);
            }
        }
        if rd != 15 {
            self.r[rd] = result;
        } else {
            self.branch_to(result);
        }
        Ok(())
    }

    /// Thumb-2 data processing, hw1[9] = 0: modified immediate (ARM ARM A7.7.75).
    fn thumb32_mod_imm(&mut self, hw1: u32, hw2: u32, pc: u32) -> Result<(), Fault> {
        // hw1[9] = 1 belongs to "plain binary immediate" (MOVW/MOVT/ADDW/SUBW),
        // which shares the 11110 0x mask but not the operand expansion.
        if (hw1 >> 9) & 1 == 1 {
            return self.thumb32_plain_imm(hw1, hw2, pc);
        }
        let op = (hw1 >> 5) & 0xf;
        let set_flags = (hw1 >> 4) & 1 == 1;
        let rn = (hw1 & 0xf) as usize;
        let rd = ((hw2 >> 8) & 0xf) as usize;
        let imm = ((hw1 >> 10) & 1) << 11 | ((hw2 >> 12) & 0x7) << 8 | (hw2 & 0xff);
        let (op2, expand_carry) = thumb_expand_imm_carry(imm);
        // PC reads as Align(pc + 4, 4); r[15] already holds pc + 4 here.
        let a = if rn == 15 { self.r[15] & !3 } else { self.r[rn] };
        let carry_in = self.flag(FLAG_C);
        let logical = matches!(op, 0x0 | 0x1 | 0x2 | 0x3 | 0x4);
        let result = match op {
            0x0 => a & op2,             // AND
            0x1 => a & !op2,            // BIC
            0x2 if rn == 15 => op2,     // MOV.W  (ORR with Rn = PC)
            0x2 => a | op2,             // ORR
            0x3 if rn == 15 => !op2,    // MVN.W  (ORN with Rn = PC)
            0x3 => a | !op2,            // ORN
            0x4 => a ^ op2,             // EOR
            0x8 => a.wrapping_add(op2), // ADD
            0xa => a.wrapping_add(op2).wrapping_add(carry_in as u32), // ADC
            0xb => a.wrapping_sub(op2).wrapping_sub(!carry_in as u32), // SBC
            0xd => a.wrapping_sub(op2), // SUB
            0xe => op2.wrapping_sub(a), // RSB
            _ => {
                return Err(Fault::Unimplemented {
                    pc,
                    opcode: (hw1 << 16) | hw2,
                    thumb: true,
                    note: "thumb-2 modified-immediate op",
                })
            }
        };
        if set_flags {
            if logical {
                self.set_nz(result);
                self.set_flag(FLAG_C, expand_carry);
            } else {
                let (_, c, v) = arithmetic_flags(op, a, op2, carry_in);
                self.set_nzcv(result, c, v);
            }
        }
        if rd != 15 {
            self.r[rd] = result;
        } else {
            self.branch_to(result);
        }
        Ok(())
    }

    /// Thumb-2 data processing, hw1[9] = 1: plain binary immediate.
    fn thumb32_plain_imm(&mut self, hw1: u32, hw2: u32, pc: u32) -> Result<(), Fault> {
        let full = (hw1 << 16) | hw2;
        let i = (hw1 >> 10) & 1;
        let imm4 = hw1 & 0xf;
        let imm3 = (hw2 >> 12) & 0x7;
        let imm8 = hw2 & 0xff;
        let imm16 = (imm4 << 12) | (i << 11) | (imm3 << 8) | imm8;
        let imm12 = (i << 11) | (imm3 << 8) | imm8;
        let rn = (hw1 & 0xf) as usize;
        let rd = ((hw2 >> 8) & 0xf) as usize;
        match (hw1 >> 4) & 0xf {
            0x4 => {
                // MOVW: Rd = imm16
                self.r[rd] = imm16;
                Ok(())
            }
            0xc => {
                // MOVT: Rd<31:16> = imm16
                self.r[rd] = (self.r[rd] & 0x0000_ffff) | (imm16 << 16);
                Ok(())
            }
            0x0 => {
                // ADDW: Rd = Rn + imm12, flags unchanged
                let a = if rn == 15 { self.r[15] & !3 } else { self.r[rn] };
                self.r[rd] = a.wrapping_add(imm12);
                Ok(())
            }
            0xa => {
                // SUBW: Rd = Rn - imm12, flags unchanged
                let a = if rn == 15 { self.r[15] & !3 } else { self.r[rn] };
                self.r[rd] = a.wrapping_sub(imm12);
                Ok(())
            }
            _ => Err(Fault::Unimplemented {
                pc,
                opcode: full,
                thumb: true,
                note: "thumb-2 plain binary immediate op",
            }),
        }
    }
}

/// Thumb-2 modified-immediate expansion (ARM ARM A5.3.2).
///
/// Returns the expanded value and the carry-out that the logical forms use as
/// their C result: for the unrotated patterns the carry is unchanged, for the
/// rotated pattern it is the last bit rotated out.
fn thumb_expand_imm_carry(imm12: u32) -> (u32, bool) {
    if (imm12 >> 10) & 3 == 0 {
        let imm8 = imm12 & 0xff;
        let value = match (imm12 >> 8) & 3 {
            0 => imm8,
            1 => (imm8 << 16) | imm8,
            2 => (imm8 << 24) | (imm8 << 8),
            _ => (imm8 << 24) | (imm8 << 16) | (imm8 << 8) | imm8,
        };
        (value, false)
    } else {
        let unrotated = 0x80 | (imm12 & 0x7f);
        let rot = (imm12 >> 7) & 0x1f;
        if rot == 0 {
            (unrotated, false)
        } else {
            (unrotated.rotate_right(rot), unrotated & 1 != 0)
        }
    }
}

/// Carry-in and operands for the flag-setting ADD/ADC/SUB/SBC/RSB forms.
///
/// ARM computes subtraction as `a + !b + 1` (so C = NOT borrow), while SBC adds
/// the incoming carry instead of 1.
fn arithmetic_flags(op: u32, a: u32, op2: u32, carry_in: bool) -> (u32, bool, bool) {
    match op {
        0xa => add_with_carry(a, op2, carry_in),  // ADC
        0xb => add_with_carry(a, !op2, carry_in), // SBC
        0xd => add_with_carry(a, !op2, true),     // SUB / CMP
        0xe => add_with_carry(op2, !a, true),     // RSB
        _ => add_with_carry(a, op2, false),       // ADD / CMN
    }
}

/// Services, coprocessor instructions and MSR, which can change the mode.
#[inline]
fn needs_step(ins: u32) -> bool {
    let msr = ins & 0x0db0_f000 == 0x0120_f000;
    let bx = ins & 0x0fff_ffd0 == 0x012f_ff10; // BX and BLX share those bits
    ins & 0x0c00_0000 == 0x0c00_0000 || (msr && !bx)
}

/// `a + b + carry` with ARM C/V flag semantics.
fn add_with_carry(a: u32, b: u32, carry: bool) -> (u32, bool, bool) {
    let unsigned = (a as u64) + (b as u64) + carry as u64;
    let result = unsigned as u32;
    let c = unsigned > 0xffff_ffff;
    let sa = (a as i32) as i64;
    let sb = (b as i32) as i64;
    let sres = sa + sb + carry as i64;
    let v = sres > i32::MAX as i64 || sres < i32::MIN as i64;
    (result, c, v)
}

#[cfg(test)]
mod context_tests {
    use super::*;

    fn cpu() -> Cpu {
        Cpu::new(Bus::new(0x1000, vec![0; 0x1000]), 0x1000, 0x1000)
    }

    #[test]
    fn context_round_trip_preserves_banks_itstate_and_exception_state() {
        let mut cpu = cpu();
        cpu.r[0] = 0xfeed_beef;
        cpu.r[13] = 0x1f00;
        cpu.r[14] = 0x1234_5678;
        cpu.r[15] = 0x1abc;
        cpu.cpsr = MODE_SVC | FLAG_T | FLAG_N | FLAG_C;
        cpu.banks[2] = Bank { sp: 0x1d00, lr: 0xdead_beef, spsr: 0x6000_0092 };
        cpu.banks[5] = Bank { sp: 0x1c00, lr: 0xcafe_0001, spsr: 0x2000_0013 };
        cpu.itstate = 0x9c;
        cpu.last_exception = Some((MODE_IRQ, 0x18));
        let expected = cpu.save_context();

        cpu.r = [0xaaaa_aaaa; 16];
        cpu.cpsr = MODE_USR;
        cpu.banks = [Bank::default(); 6];
        cpu.itstate = 0;
        cpu.last_exception = None;
        cpu.restore_context(expected);

        assert_eq!(cpu.save_context(), expected);
        assert_eq!(cpu.bus.pc, 0x1abc, "bus instruction address follows restored PC");
    }

    #[test]
    fn new_thread_context_sets_argument_stack_and_interworking_state() {
        let mut cpu = cpu();
        cpu.cpsr = MODE_SVC | FLAG_C;
        let thumb = cpu.new_thread_context(0x1801, 0xfeed, 0x1f00, 0xffff_0100);
        assert_eq!(thumb.r[0], 0xfeed);
        assert_eq!(thumb.r[13], 0x1f00);
        assert_eq!(thumb.r[14], 0xffff_0100);
        assert_eq!(thumb.r[15], 0x1800);
        assert_eq!(thumb.cpsr & (0x1f | FLAG_T), MODE_SVC | FLAG_T);
        assert!(thumb.r[1..13].iter().all(|value| *value == 0));
        assert_eq!(thumb.banks[2].sp, 0x1f00);

        let arm = cpu.new_thread_context(0x1800, 7, 0x1e00, 0xffff_0100);
        assert_eq!(arm.r[15], 0x1800);
        assert_eq!(arm.cpsr & FLAG_T, 0);
        assert_eq!(arm.cpsr & FLAG_C, FLAG_C);
    }

    #[test]
    fn context_restore_does_not_rewind_shared_machine_state() {
        let mut cpu = cpu();
        let saved = cpu.save_context();
        cpu.bus.write32(0x1100, 0x8765_4321);
        cpu.instructions = 17;
        cpu.restore_context(saved);

        assert_eq!(cpu.bus.read32(0x1100), 0x8765_4321);
        assert_eq!(cpu.instructions, 17);
    }
}
