//! Hot ARM code translated to WebAssembly.
//!
//! [`Jit`] counts how often the interpreter arrives at each branch target. The
//! host regularly asks for a module with the code that became hot
//! ([`Jit::build`]), instantiates it, and confirms with [`Jit::install`]; from
//! then on `Cpu::run_batch` calls the generated functions. Nothing here calls
//! the host, and a host that never asks simply keeps interpreting.
//!
//! Generated code must be indistinguishable from the interpreter. It therefore
//! only does what is always the same: arithmetic, branches, and loads and stores
//! that hit RAM. Whatever else comes up (devices, services, Thumb, mode changes,
//! a stack pointer that needs repair, a store into code), it leaves *before* that
//! instruction and the interpreter takes over. Every instruction is counted, so
//! time passes exactly as it does when interpreting.
//!
//! One function covers a region: everything reachable from a hot target through
//! direct branches, and past calls. Its shape is
//!
//! ```text
//! (func (param $cpu) (param $state) (param $budget) (result budget left)
//!   load the registers and flags the region uses into locals
//!   block $exit
//!     loop $top
//!       block $bN .. block $b0   br_table $state   end
//!       code 0  end
//!       code 1  end ..            ;; forward: br $bK, backward: $state = K, br $top
//!     end
//!   end
//!   store them back)
//! ```

use crate::cpu::Cpu;
use std::collections::{BTreeMap, BTreeSet};
use std::mem::offset_of;

/// Arrivals at a branch target before it is worth translating.
const HOT: u32 = 100;
/// Limits of one region: instructions and blocks (an entry state has 8 bits).
const MAX_REGION: usize = 200;
const MAX_BLOCKS: usize = 250;
/// A block only starts when the budget covers all of it, so keep them short.
pub(crate) const MAX_BLOCK: u32 = 40;
/// Regions per module; the rest waits for the next [`Jit::build`].
const MAX_MODULE: usize = 64;

/// A slot is a counter, or one of these.
const COMPILED: u32 = 1 << 31;
const WAITING: u32 = 1 << 30;
/// Compiled slots: function index above, entry state below.
const STATE_BITS: u32 = 8;

/// A generated function: `(cpu, state, budget) -> budget left`.
type Code = unsafe extern "C" fn(*mut Cpu, u32, u32) -> u32;

/// A module to instantiate. It imports `e.m`, the memory the machine lives in,
/// and `e.t`, the function table, and fills `count` entries from `first` up.
pub struct Module {
    pub bytes: Vec<u8>,
    pub first: u32,
    pub count: u32,
}

pub struct Jit {
    base: u32,
    /// One per word of the read-only code.
    slots: Vec<u32>,
    queue: Vec<u32>,
    /// What the module under construction will provide: code word -> slot.
    building: BTreeMap<u32, u32>,
    first: u32,
    /// Function table index for the next region.
    next: u32,
}

impl Jit {
    /// `table` is the first free index of the host's function table. `None`
    /// when the image does not say which part of it is read-only code.
    pub fn new(cpu: &Cpu, table: u32) -> Option<Jit> {
        let words = cpu.bus.code_len / 4;
        (words > 0).then(|| Jit {
            base: cpu.bus.base,
            slots: vec![0; words],
            queue: Vec::new(),
            building: BTreeMap::new(),
            first: table,
            next: table,
        })
    }

    /// Regions translated so far.
    pub fn regions(&self) -> u32 {
        self.next - self.first
    }

    /// The interpreter arrived at `pc`: the compiled slot for it, if any.
    #[inline]
    pub(crate) fn arrive(&mut self, pc: u32) -> Option<u32> {
        let slot = self.slots.get_mut((pc.wrapping_sub(self.base) >> 2) as usize)?;
        if *slot & COMPILED != 0 {
            return Some(*slot);
        }
        if *slot & WAITING == 0 {
            *slot += 1;
            if *slot == HOT {
                *slot = WAITING;
                self.queue.push(pc);
            }
        }
        None
    }

    /// Run the code of a compiled slot. Returns the budget left.
    #[inline]
    pub(crate) fn call(slot: u32, cpu: *mut Cpu, budget: u32) -> u32 {
        if cfg!(not(target_arch = "wasm32")) {
            return budget;
        }
        let index = (slot & !COMPILED) >> STATE_BITS;
        // SAFETY: a slot is only marked compiled by `install`, after the host
        // put a function of this type at that index of the table.
        unsafe {
            let code = std::mem::transmute::<usize, Code>(index as usize);
            code(cpu, slot & ((1 << STATE_BITS) - 1), budget)
        }
    }

    /// Translate what became hot. `None` when there is nothing, or when the
    /// previous module is not installed yet.
    pub fn build(&mut self, cpu: &Cpu) -> Option<Module> {
        if !self.building.is_empty() {
            return None;
        }
        let first = self.next;
        let mut functions = Vec::new();
        while functions.len() < MAX_MODULE {
            let Some(pc) = self.queue.pop() else { break };
            if self.provided(self.word(pc)) {
                continue;
            }
            let region = Region::discover(cpu, pc);
            // Without a single translatable instruction at `pc` it stays
            // `WAITING`, i.e. interpreted.
            if region.blocks[&pc] == 0 {
                continue;
            }
            let index = first + functions.len() as u32;
            for (state, (&start, &len)) in region.blocks.iter().enumerate() {
                let word = self.word(start);
                if len > 0 && !self.provided(word) {
                    self.building.insert(word, COMPILED | index << STATE_BITS | state as u32);
                }
            }
            functions.push(Function::new(cpu, &region).finish());
        }
        if functions.is_empty() {
            return None;
        }
        let count = functions.len() as u32;
        self.next = first + count;
        Some(Module { bytes: module(&functions, first), first, count })
    }

    /// The module of the last [`Jit::build`] is instantiated: use it.
    pub fn install(&mut self) {
        for (word, slot) in std::mem::take(&mut self.building) {
            self.slots[word as usize] = slot;
        }
    }

    fn provided(&self, word: u32) -> bool {
        self.slots[word as usize] & COMPILED != 0 || self.building.contains_key(&word)
    }

    fn word(&self, pc: u32) -> u32 {
        (pc - self.base) / 4
    }
}

// ------------------------------------------------------------------ regions

/// Basic blocks by address, with the number of instructions translated. That
/// can be 0: such a block is an exit.
struct Region {
    blocks: BTreeMap<u32, u32>,
}

/// How an instruction takes part in control flow.
enum Flow {
    Next,
    /// Direct branch; `true` when it can also fall through.
    Jump(u32, bool),
    /// A call or computed branch; `true` when execution comes back or falls
    /// through to the next instruction.
    Leave(bool),
    /// Left to the interpreter.
    Unsupported,
}

fn word_at(cpu: &Cpu, pc: u32) -> Option<u32> {
    let at = pc.wrapping_sub(cpu.bus.base) as usize;
    let bytes = cpu.bus.ram[..cpu.bus.code_len].get(at..at.wrapping_add(4))?;
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

fn bit(ins: u32, n: u32) -> bool {
    ins >> n & 1 != 0
}

fn field(ins: u32, n: u32) -> u32 {
    ins >> n & 0xf
}

fn branch_target(ins: u32, pc: u32) -> u32 {
    pc.wrapping_add(8).wrapping_add((((ins << 8) as i32) >> 6) as u32)
}

/// Mirrors the dispatch order of `Cpu::arm_execute`.
fn flow(ins: u32, pc: u32) -> Flow {
    use Flow::*;
    let cond = ins >> 28;
    let conditional = cond != 0xe;
    if cond == 0xf {
        return Unsupported;
    }
    let (rn, rd, rs, rm) = (field(ins, 16), field(ins, 12), field(ins, 8), field(ins, 0));
    let supported = |ok: bool| if ok { Next } else { Unsupported };
    match ins >> 25 & 7 {
        0 if ins & 0x90 != 0x90 && ins & 0x0190_0000 != 0x0100_0000 => {
            let by_register = bit(ins, 4);
            let logical = matches!(ins >> 21 & 0xf, 0 | 1 | 8 | 9 | 0xc..=0xf);
            if by_register && (rs == 15 || (logical && bit(ins, 20))) {
                return Unsupported;
            }
            data_flow(ins, rd, conditional)
        }
        1 if ins & 0x0190_0000 != 0x0100_0000 => data_flow(ins, rd, conditional),
        2 | 3 => {
            let writeback = !bit(ins, 24) || bit(ins, 21);
            let load = bit(ins, 20);
            if (writeback && rn == 15) || (bit(ins, 25) && rm == 15) || (writeback && load && rn == rd) {
                Unsupported
            } else if load && rd == 15 {
                Leave(conditional)
            } else {
                Next
            }
        }
        4 => {
            let (load, writeback) = (bit(ins, 20), bit(ins, 21));
            if ins & 0xffff == 0 || rn == 15 || (load && writeback && bit(ins, rn)) {
                Unsupported
            } else if load && bit(ins, 15) {
                Leave(conditional)
            } else {
                Next
            }
        }
        5 if bit(ins, 24) => Leave(true),
        5 => Jump(branch_target(ins, pc), conditional),
        // BX, BLX register.
        0 if ins & 0x0fff_fff0 == 0x012f_ff10 && rm != 15 => Leave(conditional),
        0 if ins & 0x0fff_fff0 == 0x012f_ff30 && rm != 15 => Leave(true),
        0 if ins & 0x90 == 0x90 => {
            if ins & 0x0fc0_00f0 == 0x0000_0090 || ins & 0x0f80_00f0 == 0x0080_0090 {
                // MUL, MLA and the long multiplies.
                let no_pc = rn != 15 && rd != 15 && rs != 15 && rm != 15;
                return supported(no_pc && rn != 13 && rd != 13);
            }
            if ins & 0x60 == 0 {
                return Unsupported; // SWP and undefined forms
            }
            let writeback = !bit(ins, 24) || bit(ins, 21);
            let pair = !bit(ins, 20) && bit(ins, 6);
            let load = bit(ins, 20) || ins & 0x60 == 0x40;
            let loads_base = load && (rn == rd || pair && rn == rd + 1);
            supported(
                rd != 15
                    && !(pair && rd >= 12)
                    && !(load && rd == 13)
                    && (bit(ins, 22) || rm != 15)
                    && !(writeback && (rn == 15 || rn == 13 || loads_base)),
            )
        }
        // CLZ and SMULxy.
        0 if ins & 0x0fff_0ff0 == 0x016f_0f10 => supported(rd != 15 && rd != 13 && rm != 15),
        0 if ins & 0x0ff0_0090 == 0x0160_0080 => {
            supported(rn != 15 && rn != 13 && rs != 15 && rm != 15)
        }
        _ => Unsupported,
    }
}

fn data_flow(ins: u32, rd: u32, conditional: bool) -> Flow {
    let compare = ins >> 23 & 3 == 2;
    match (rd, bit(ins, 20)) {
        (15, true) if !compare => Flow::Unsupported,
        (15, false) => Flow::Leave(conditional),
        _ => Flow::Next,
    }
}

impl Region {
    fn discover(cpu: &Cpu, entry: u32) -> Region {
        let mut leaders = BTreeSet::from([entry]);
        let mut seen = BTreeSet::new();
        let mut work = vec![entry];
        while let Some(mut pc) = work.pop() {
            while seen.len() < MAX_REGION && seen.insert(pc) {
                let Some(ins) = word_at(cpu, pc) else { break };
                let next = pc.wrapping_add(4);
                let mut lead = |target: u32| {
                    if word_at(cpu, target).is_some()
                        && leaders.len() < MAX_BLOCKS
                        && leaders.insert(target)
                    {
                        work.push(target);
                    }
                };
                match flow(ins, pc) {
                    Flow::Next => {
                        pc = next;
                        continue;
                    }
                    Flow::Jump(target, falls) => {
                        if falls {
                            lead(next);
                        }
                        lead(target);
                    }
                    Flow::Leave(true) | Flow::Unsupported => lead(next),
                    Flow::Leave(false) => {}
                }
                break;
            }
        }
        // Cut the code at the leaders, and where a block gets too long.
        let mut blocks = BTreeMap::new();
        let mut work: Vec<u32> = leaders.iter().copied().collect();
        while let Some(start) = work.pop() {
            let mut len = 0;
            loop {
                let pc = start.wrapping_add(4 * len);
                // Not seen: the region was full. The block then ends in an exit.
                if (len > 0 && leaders.contains(&pc)) || !seen.contains(&pc) {
                    break;
                }
                if len == MAX_BLOCK {
                    if leaders.len() < MAX_BLOCKS {
                        leaders.insert(pc);
                        work.push(pc);
                    }
                    break;
                }
                let Some(ins) = word_at(cpu, pc) else { break };
                match flow(ins, pc) {
                    Flow::Next => len += 1,
                    Flow::Unsupported => break,
                    _ => {
                        len += 1;
                        break;
                    }
                }
            }
            blocks.insert(start, len);
        }
        Region { blocks }
    }
}

// ------------------------------------------------------------------ wasm encoding

mod op {
    pub const BLOCK: u8 = 0x02;
    pub const LOOP: u8 = 0x03;
    pub const IF: u8 = 0x04;
    pub const END: u8 = 0x0b;
    pub const BR: u8 = 0x0c;
    pub const BR_IF: u8 = 0x0d;
    pub const BR_TABLE: u8 = 0x0e;
    pub const SELECT: u8 = 0x1b;
    pub const GET: u8 = 0x20;
    pub const SET: u8 = 0x21;
    pub const TEE: u8 = 0x22;
    pub const LOAD: u8 = 0x28;
    pub const LOAD8_S: u8 = 0x2c;
    pub const LOAD8_U: u8 = 0x2d;
    pub const LOAD16_S: u8 = 0x2e;
    pub const LOAD16_U: u8 = 0x2f;
    pub const STORE: u8 = 0x36;
    pub const STORE8: u8 = 0x3a;
    pub const STORE16: u8 = 0x3b;
    pub const CONST: u8 = 0x41;
    pub const CONST64: u8 = 0x42;
    pub const EQZ: u8 = 0x45;
    pub const LT_U: u8 = 0x49;
    pub const GT_U: u8 = 0x4b;
    pub const GE_S: u8 = 0x4e;
    pub const GE_U: u8 = 0x4f;
    pub const CLZ: u8 = 0x67;
    pub const ADD: u8 = 0x6a;
    pub const SUB: u8 = 0x6b;
    pub const MUL: u8 = 0x6c;
    pub const AND: u8 = 0x71;
    pub const OR: u8 = 0x72;
    pub const XOR: u8 = 0x73;
    pub const SHL: u8 = 0x74;
    pub const SHR_S: u8 = 0x75;
    pub const SHR_U: u8 = 0x76;
    pub const ROTR: u8 = 0x78;
    pub const ADD64: u8 = 0x7c;
    pub const MUL64: u8 = 0x7e;
    pub const OR64: u8 = 0x84;
    pub const SHL64: u8 = 0x86;
    pub const SHR_U64: u8 = 0x88;
    pub const WRAP: u8 = 0xa7;
    pub const EXTEND_S: u8 = 0xac;
    pub const EXTEND_U: u8 = 0xad;
    pub const EXTEND16_S: u8 = 0xc1;
    /// Types: a block without result, and the two integers.
    pub const VOID: u8 = 0x40;
    pub const I32: u8 = 0x7f;
    pub const I64: u8 = 0x7e;
    pub const FUNC: u8 = 0x60;
    pub const FUNCREF: u8 = 0x70;
}

fn unsigned(out: &mut Vec<u8>, mut value: u32) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn signed(out: &mut Vec<u8>, mut value: i32) {
    loop {
        let byte = value as u8 & 0x7f;
        value >>= 7;
        if (value == 0 && byte & 0x40 == 0) || (value == -1 && byte & 0x40 != 0) {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

fn section(out: &mut Vec<u8>, id: u8, body: &[u8]) {
    out.push(id);
    unsigned(out, body.len() as u32);
    out.extend(body);
}

fn module(functions: &[Vec<u8>], first: u32) -> Vec<u8> {
    let count = functions.len() as u32;
    let mut out = b"\0asm\x01\0\0\0".to_vec();
    section(&mut out, 1, &[1, op::FUNC, 3, op::I32, op::I32, op::I32, 1, op::I32]);
    let memory = [1, b'e', 1, b'm', 2, 0, 1]; // at least one page
    let table = [1, b'e', 1, b't', 1, op::FUNCREF, 0, 0];
    section(&mut out, 2, &[&[2][..], &memory, &table].concat());
    let mut body = Vec::new();
    unsigned(&mut body, count);
    body.resize(body.len() + functions.len(), 0); // all of type 0
    section(&mut out, 3, &body);
    // One active element segment puts them all into the table.
    let mut body = vec![1, 0, op::CONST];
    signed(&mut body, first as i32);
    body.push(op::END);
    unsigned(&mut body, count);
    for i in 0..count {
        unsigned(&mut body, i);
    }
    section(&mut out, 9, &body);
    let mut body = Vec::new();
    unsigned(&mut body, count);
    for function in functions {
        unsigned(&mut body, function.len() as u32);
        body.extend(function);
    }
    section(&mut out, 10, &body);
    out
}

// ------------------------------------------------------------------ translation

// Locals, the first three being the parameters.
const CPU: u32 = 0;
const STATE: u32 = 1;
const BUDGET: u32 = 2;
/// r0 to r14.
const REGS: u32 = 3;
/// Flags, each in the form that is cheapest to produce: N is the sign of `N`,
/// Z is `Z == 0`, C is 0 or 1, V is the sign of `V`.
const N: u32 = 18;
const Z: u32 = 19;
const C: u32 = 20;
const V: u32 = 21;
/// Scratch.
const A: u32 = 22;
const B: u32 = 23;
const T: u32 = 24;
const AT: u32 = 25;
const SP: u32 = 26;
/// Where to continue; bit 0 set means Thumb.
const PC: u32 = 27;
const WIDE: u32 = 28;

const SIGN: u32 = 1 << 31;

/// Carry out of the shifter.
enum Carry {
    Unchanged,
    Known(bool),
    /// Bit `n` of the unshifted operand.
    Bit(u32, u32),
}

struct Function<'a> {
    cpu: &'a Cpu,
    region: &'a Region,
    starts: Vec<u32>,
    code: Vec<u8>,
    /// Labels between here and the innermost `$b` block.
    nested: u32,
    /// The block being translated, and the instruction in it.
    index: usize,
    pc: u32,
    /// Instructions of the block from `pc` on, not executed if it leaves here.
    rest: u32,
    used: u32,
    written: u32,
    flags_written: bool,
    /// Address of guest RAM in the wasm memory.
    ram: u32,
}

impl<'a> Function<'a> {
    fn new(cpu: &'a Cpu, region: &'a Region) -> Self {
        Function {
            cpu,
            region,
            starts: region.blocks.keys().copied().collect(),
            code: Vec::new(),
            nested: 0,
            index: 0,
            pc: 0,
            rest: 0,
            used: 0,
            written: 0,
            flags_written: false,
            ram: cpu.bus.ram.as_ptr() as usize as u32,
        }
    }

    /// The complete function body.
    fn finish(mut self) -> Vec<u8> {
        for index in 0..self.starts.len() {
            self.index = index;
            self.block();
            self.op(op::END); // of the next block's `$b`, or of `$top`
        }
        let blocks = std::mem::take(&mut self.code);
        let count = self.starts.len() as u32;
        let cpsr = offset_of!(Cpu, cpsr) as u32;

        self.code.extend([2, (PC - BUDGET) as u8, op::I32, 1, op::I64]);
        let (used, written) = (self.used, self.written);
        for reg in (0..15).filter(|r| bit(used, *r)) {
            self.get(CPU).memory(op::LOAD, 2, register_offset(reg)).set(REGS + reg);
        }
        self.get(CPU).memory(op::LOAD, 2, cpsr).tee(N);
        self.constant(1 << 30).op(op::AND).op(op::EQZ).set(Z);
        self.get(N).constant(29).op(op::SHR_U).constant(1).op(op::AND).set(C);
        self.get(N).constant(3).op(op::SHL).set(V);
        self.op(op::BLOCK).op(op::VOID).op(op::LOOP).op(op::VOID);
        for _ in 0..count {
            self.op(op::BLOCK).op(op::VOID);
        }
        self.get(STATE).indexed(op::BR_TABLE, count - 1);
        for i in 0..count {
            unsigned(&mut self.code, i);
        }
        self.op(op::END);
        self.code.extend(blocks);
        self.op(op::END);

        for reg in (0..15).filter(|r| bit(written, *r)) {
            self.get(CPU).get(REGS + reg).memory(op::STORE, 2, register_offset(reg));
        }
        // As `Cpu::branch_to`: bit 0 selects Thumb, otherwise align to words.
        self.get(CPU).get(PC);
        self.get(PC).constant(1).op(op::AND).constant(1).op(op::SHL).constant(!3).op(op::OR);
        self.op(op::AND).memory(op::STORE, 2, register_offset(15));
        self.get(CPU).get(CPU).memory(op::LOAD, 2, cpsr);
        if self.flags_written {
            self.constant(0x0fff_ffff).op(op::AND);
            self.get(N).constant(SIGN).op(op::AND).op(op::OR);
            self.get(Z).op(op::EQZ).constant(30).op(op::SHL).op(op::OR);
            self.get(C).constant(29).op(op::SHL).op(op::OR);
            self.get(V).constant(31).op(op::SHR_U).constant(28).op(op::SHL).op(op::OR);
        }
        self.get(PC).constant(1).op(op::AND).constant(5).op(op::SHL).op(op::OR);
        self.memory(op::STORE, 2, cpsr);
        self.get(BUDGET).op(op::END);
        self.code
    }

    // ---- emitting ---------------------------------------------------------

    fn op(&mut self, op: u8) -> &mut Self {
        self.code.push(op);
        self
    }

    fn constant(&mut self, value: u32) -> &mut Self {
        self.code.push(op::CONST);
        signed(&mut self.code, value as i32);
        self
    }

    fn constant64(&mut self, value: i32) -> &mut Self {
        self.code.push(op::CONST64);
        signed(&mut self.code, value);
        self
    }

    fn indexed(&mut self, op: u8, index: u32) -> &mut Self {
        self.code.push(op);
        unsigned(&mut self.code, index);
        self
    }

    fn get(&mut self, local: u32) -> &mut Self {
        self.indexed(op::GET, local)
    }

    fn set(&mut self, local: u32) -> &mut Self {
        self.indexed(op::SET, local)
    }

    fn tee(&mut self, local: u32) -> &mut Self {
        self.indexed(op::TEE, local)
    }

    /// `align` is the log2 the engine may assume; the guest promises nothing,
    /// so RAM accesses pass 0.
    fn memory(&mut self, op: u8, align: u32, offset: u32) -> &mut Self {
        self.indexed(op, align);
        unsigned(&mut self.code, offset);
        self
    }

    /// Push a guest register; r15 reads as the instruction's address plus 8.
    fn reg(&mut self, reg: u32) -> &mut Self {
        if reg == 15 {
            return self.constant(self.pc.wrapping_add(8));
        }
        self.used |= 1 << reg;
        self.get(REGS + reg)
    }

    /// Pop into a guest register. It counts as used too, because every exit of
    /// the region stores it.
    fn set_reg(&mut self, reg: u32) -> &mut Self {
        self.used |= 1 << reg;
        self.written |= 1 << reg;
        self.set(REGS + reg)
    }

    fn begin_if(&mut self) {
        self.op(op::IF).op(op::VOID);
        self.nested += 1;
    }

    fn end_if(&mut self) {
        self.op(op::END);
        self.nested -= 1;
    }

    // ---- leaving ----------------------------------------------------------

    /// Label depth of `$top`; `$exit` is one further out.
    fn top(&self) -> u32 {
        (self.starts.len() - 1 - self.index) as u32 + self.nested
    }

    /// Leave the function; `PC` is set.
    fn leave(&mut self) {
        let depth = self.top() + 1;
        self.indexed(op::BR, depth);
    }

    /// Leave before the current instruction.
    fn bail(&mut self) {
        let (pc, rest) = (self.pc, self.rest);
        self.get(BUDGET).constant(rest).op(op::ADD).set(BUDGET);
        self.constant(pc).set(PC);
        self.leave();
    }

    /// Pop a condition and [`Self::bail`] if it holds.
    fn bail_if(&mut self) {
        self.begin_if();
        self.bail();
        self.end_if();
    }

    /// Continue at guest address `target`.
    fn go(&mut self, target: u32) {
        match self.starts.binary_search(&target) {
            Ok(to) if to > self.index => {
                let depth = (to - self.index - 1) as u32 + self.nested;
                self.indexed(op::BR, depth);
            }
            Ok(to) => {
                let depth = self.top();
                self.constant(to as u32).set(STATE).indexed(op::BR, depth);
            }
            Err(_) => {
                self.constant(target).set(PC);
                self.leave();
            }
        }
    }

    // ---- blocks -----------------------------------------------------------

    fn block(&mut self) {
        let start = self.starts[self.index];
        let len = self.region.blocks[&start];
        let end = start.wrapping_add(4 * len);
        self.pc = start;
        self.rest = 0;
        if len == 0 {
            self.bail();
            return;
        }
        // A block that jumps back to itself is the hottest shape there is.
        let last = word_at(self.cpu, end - 4).unwrap_or(0);
        let own_loop = matches!(flow(last, end - 4), Flow::Jump(target, _) if target == start);
        if own_loop {
            self.op(op::LOOP).op(op::VOID);
            self.nested += 1;
        }
        self.get(BUDGET).constant(len).op(op::LT_U);
        self.bail_if();
        self.get(BUDGET).constant(len).op(op::SUB).set(BUDGET);

        // Whether execution can reach the end of the block.
        let mut open = true;
        for i in 0..len {
            self.pc = start + 4 * i;
            self.rest = len - i;
            let ins = word_at(self.cpu, self.pc).unwrap_or(0);
            let conditional = ins >> 28 != 0xe;
            if own_loop && i == len - 1 {
                let depth = self.nested - 1;
                if conditional {
                    self.condition(ins >> 28);
                }
                self.indexed(if conditional { op::BR_IF } else { op::BR }, depth);
                open = conditional;
                break;
            }
            if conditional {
                self.condition(ins >> 28);
                self.begin_if();
            }
            let leaves = self.instruction(ins);
            if conditional {
                self.end_if();
            } else {
                open = !leaves;
            }
        }
        if own_loop {
            self.nested -= 1;
            self.op(op::END);
        }
        // Falling into the block that comes next needs no branch.
        if open && self.starts.get(self.index + 1) != Some(&end) {
            self.go(end);
        }
    }

    /// Push whether condition code `cond` holds (non-zero).
    fn condition(&mut self, cond: u32) {
        let inverted = cond & 1 != 0;
        match cond >> 1 {
            0 => {
                // Z itself is the inverted answer.
                self.get(Z);
                if !inverted {
                    self.op(op::EQZ);
                }
                return;
            }
            1 => self.get(C),
            2 => self.get(N).constant(31).op(op::SHR_U),
            3 => self.get(V).constant(31).op(op::SHR_U),
            4 => self.constant(0).get(C).get(Z).op(op::EQZ).op(op::SELECT),
            5 => self.get(N).get(V).op(op::XOR).constant(0).op(op::GE_S),
            _ => {
                self.constant(0);
                self.get(N).get(V).op(op::XOR).constant(0).op(op::GE_S);
                self.get(Z).op(op::EQZ).op(op::SELECT)
            }
        };
        if inverted {
            self.op(op::EQZ);
        }
    }

    /// Translate one instruction that [`flow`] accepted. `true` when it always
    /// leaves the block.
    fn instruction(&mut self, ins: u32) -> bool {
        let rm = field(ins, 0);
        match ins >> 25 & 7 {
            0 if ins & 0x90 != 0x90 && ins & 0x0190_0000 != 0x0100_0000 => {
                return self.data_processing(ins)
            }
            1 => return self.data_processing(ins),
            2 | 3 => return self.single_transfer(ins),
            4 => return self.block_transfer(ins),
            5 => {
                let target = branch_target(ins, self.pc);
                if bit(ins, 24) {
                    // The callee is another region's business.
                    self.constant(self.pc.wrapping_add(4)).set_reg(14);
                    self.constant(target).set(PC);
                    self.leave();
                } else {
                    self.go(target);
                }
                return true;
            }
            _ if ins & 0x0fff_ffd0 == 0x012f_ff10 => {
                self.reg(rm).set(PC);
                if bit(ins, 5) {
                    self.constant(self.pc.wrapping_add(4)).set_reg(14);
                }
                self.leave();
                return true;
            }
            _ if ins & 0x0fc0_00f0 == 0x0000_0090 => {
                let (rd, rn, rs) = (field(ins, 16), field(ins, 12), field(ins, 8));
                self.reg(rm).reg(rs).op(op::MUL);
                if bit(ins, 21) {
                    self.reg(rn).op(op::ADD);
                }
                self.set_reg(rd);
                if bit(ins, 20) {
                    self.flags_written = true;
                    self.reg(rd).tee(N).set(Z);
                }
            }
            _ if ins & 0x0f80_00f0 == 0x0080_0090 => {
                let (hi, lo, rs) = (field(ins, 16), field(ins, 12), field(ins, 8));
                let extend = if bit(ins, 22) { op::EXTEND_S } else { op::EXTEND_U };
                self.reg(rm).op(extend).reg(rs).op(extend).op(op::MUL64);
                if bit(ins, 21) {
                    self.reg(hi).op(op::EXTEND_U).constant64(32).op(op::SHL64);
                    self.reg(lo).op(op::EXTEND_U).op(op::OR64).op(op::ADD64);
                }
                self.tee(WIDE).op(op::WRAP).set(A);
                self.get(WIDE).constant64(32).op(op::SHR_U64).op(op::WRAP).set(B);
                self.get(A).set_reg(lo).get(B).set_reg(hi);
                if bit(ins, 20) {
                    self.flags_written = true;
                    self.get(B).set(N).get(A).get(B).op(op::OR).set(Z);
                }
            }
            _ if ins & 0x0fff_0ff0 == 0x016f_0f10 => {
                self.reg(rm).op(op::CLZ).set_reg(field(ins, 12));
            }
            _ if ins & 0x0ff0_0090 == 0x0160_0080 => {
                for (reg, top) in [(rm, bit(ins, 5)), (field(ins, 8), bit(ins, 6))] {
                    self.reg(reg);
                    if top {
                        self.constant(16).op(op::SHR_S);
                    } else {
                        self.op(op::EXTEND16_S);
                    }
                }
                self.op(op::MUL).set_reg(field(ins, 16));
            }
            _ => self.halfword_transfer(ins),
        }
        false
    }

    // ---- data processing --------------------------------------------------

    /// Push `reg` shifted by a constant, as `Cpu::shift_imm`.
    fn shift_immediate(&mut self, reg: u32, ins: u32) -> Carry {
        let amount = ins >> 7 & 0x1f;
        self.reg(reg);
        let bit = match (ins >> 5 & 3, amount) {
            (0, 0) => return Carry::Unchanged,
            (0, n) => {
                self.constant(n).op(op::SHL);
                32 - n
            }
            (1, 0) => {
                self.constant(0).op(op::AND);
                31
            }
            (2, 0) => {
                self.constant(31).op(op::SHR_S);
                31
            }
            (3, 0) => {
                // RRX
                self.constant(1).op(op::SHR_U).get(C).constant(31).op(op::SHL).op(op::OR);
                0
            }
            (kind, n) => {
                self.constant(n).op([0, op::SHR_U, op::SHR_S, op::ROTR][kind as usize]);
                n - 1
            }
        };
        Carry::Bit(reg, bit)
    }

    /// Push the second operand.
    fn operand(&mut self, ins: u32) -> Carry {
        let rm = field(ins, 0);
        if bit(ins, 25) {
            let rotate = field(ins, 8) * 2;
            let value = (ins & 0xff).rotate_right(rotate);
            self.constant(value);
            return if rotate == 0 { Carry::Unchanged } else { Carry::Known(value & SIGN != 0) };
        }
        if !bit(ins, 4) {
            return self.shift_immediate(rm, ins);
        }
        // By register; `flow` made sure nobody needs the carry. Wasm shifts by
        // the amount modulo 32, ARM by its low byte.
        self.reg(field(ins, 8)).constant(0xff).op(op::AND).set(T);
        self.reg(rm);
        match ins >> 5 & 3 {
            kind @ (0 | 1) => {
                self.get(T).op(if kind == 0 { op::SHL } else { op::SHR_U });
                self.constant(0).get(T).constant(32).op(op::LT_U).op(op::SELECT);
            }
            2 => {
                self.get(T).constant(31).get(T).constant(32).op(op::LT_U).op(op::SELECT);
                self.op(op::SHR_S);
            }
            _ => {
                self.get(T).op(op::ROTR);
            }
        }
        Carry::Unchanged
    }

    fn data_processing(&mut self, ins: u32) -> bool {
        let opcode = ins >> 21 & 0xf;
        let (rn, rd) = (field(ins, 16), field(ins, 12));
        let compare = opcode >> 2 == 2;

        // A = first operand, B = second, T = result.
        let carry = self.operand(ins);
        self.set(B).reg(rn).set(A);
        match opcode {
            0x0 | 0x8 => self.get(A).get(B).op(op::AND),
            0x1 | 0x9 => self.get(A).get(B).op(op::XOR),
            0x2 | 0xa => self.get(A).get(B).op(op::SUB),
            0x3 => self.get(B).get(A).op(op::SUB),
            0x4 | 0xb => self.get(A).get(B).op(op::ADD),
            0x5 => self.get(A).get(B).op(op::ADD).get(C).op(op::ADD),
            0x6 => self.get(A).get(B).op(op::SUB).get(C).op(op::EQZ).op(op::SUB),
            0x7 => self.get(B).get(A).op(op::SUB).get(C).op(op::EQZ).op(op::SUB),
            0xc => self.get(A).get(B).op(op::OR),
            0xd => self.get(B),
            0xe => self.get(A).get(B).constant(!0).op(op::XOR).op(op::AND),
            _ => self.get(B).constant(!0).op(op::XOR),
        };
        self.set(T);
        if !compare && rd == 13 {
            self.check_stack(T, !keeps_alignment(ins));
        }
        if bit(ins, 20) {
            self.flags_written = true;
            match (opcode, carry) {
                (2..=7 | 0xa | 0xb, _) => self.arithmetic_flags(opcode),
                (_, Carry::Unchanged) => {}
                (_, Carry::Known(on)) => {
                    self.constant(on as u32).set(C);
                }
                (_, Carry::Bit(reg, n)) => {
                    self.reg(reg).constant(n).op(op::SHR_U).constant(1).op(op::AND).set(C);
                }
            }
            self.get(T).tee(N).set(Z);
        }
        if compare {
            return false;
        }
        self.get(T);
        if rd == 15 {
            self.set(PC);
            self.leave();
            return true;
        }
        self.set_reg(rd);
        false
    }

    /// C and V of the addition or subtraction that made `T` out of `A` and `B`.
    fn arithmetic_flags(&mut self, opcode: u32) {
        let (x, y, subtract) = match opcode {
            0x2 | 0x6 | 0xa => (A, B, true),
            0x3 | 0x7 => (B, A, true),
            _ => (A, B, false),
        };
        match opcode {
            0x2 | 0x3 | 0xa => {
                self.get(x).get(y).op(op::GE_U).set(C);
            }
            0x4 | 0xb => {
                self.get(T).get(x).op(op::LT_U).set(C);
            }
            _ => {
                // With a carry-in, for x + y' (y' is !y when subtracting):
                // (x & y') | ((x | y') & !result), bit 31.
                let invert = if subtract { !0 } else { 0 };
                self.get(x).get(y).constant(invert).op(op::XOR).op(op::AND);
                self.get(x).get(y).constant(invert).op(op::XOR).op(op::OR);
                self.get(T).constant(!0).op(op::XOR).op(op::AND).op(op::OR);
                self.constant(31).op(op::SHR_U).set(C);
            }
        }
        // x - y overflows when x differs in sign from both y and the result,
        // x + y when the result differs from both x and y.
        self.get(x).get(T).op(op::XOR);
        self.get(y).get(if subtract { x } else { T }).op(op::XOR);
        self.op(op::AND).set(V);
    }

    // ---- memory -----------------------------------------------------------

    /// The machine repairs a stack pointer that leaves RAM or loses its
    /// alignment; let the interpreter run into that.
    fn check_stack(&mut self, local: u32, alignment: bool) {
        let (base, len) = (self.cpu.bus.base, self.cpu.bus.ram.len() as u32);
        self.get(local).constant(base).op(op::SUB).constant(len).op(op::GE_U);
        if alignment {
            self.get(local).constant(3).op(op::AND).op(op::OR);
        }
        self.bail_if();
    }

    /// Pop a guest address and leave its offset into RAM in `AT`, bailing out
    /// unless all of `bytes` are RAM and, for stores, not code.
    fn ram_offset(&mut self, bytes: u32, store: bool) {
        let (base, len) = (self.cpu.bus.base, self.cpu.bus.ram.len() as u32);
        let floor = if store { self.cpu.bus.code_len as u32 } else { 0 };
        self.constant(base).op(op::SUB).tee(AT);
        if store {
            self.constant(floor).op(op::SUB);
        }
        self.constant(len - bytes - floor).op(op::GT_U);
        self.bail_if();
    }

    /// Push what is in RAM at `AT + offset`.
    fn load(&mut self, op: u8, offset: u32) -> &mut Self {
        let at = self.ram + offset;
        self.get(AT).memory(op, 0, at)
    }

    /// Store register `reg` at `AT + offset`.
    fn store(&mut self, op: u8, offset: u32, reg: u32) {
        let at = self.ram + offset;
        self.get(AT).reg(reg).memory(op, 0, at);
    }

    /// Pop an offset; `A` becomes the base register, `B` base plus or minus it.
    fn addresses(&mut self, rn: u32, up: bool) {
        self.set(B).reg(rn).tee(A).get(B).op(if up { op::ADD } else { op::SUB }).set(B);
    }

    fn single_transfer(&mut self, ins: u32) -> bool {
        let (by_register, pre, up) = (bit(ins, 25), bit(ins, 24), bit(ins, 23));
        let (byte, load) = (bit(ins, 22), bit(ins, 20));
        let writeback = !pre || bit(ins, 21);
        let (rn, rd) = (field(ins, 16), field(ins, 12));
        if load && rn == 15 && rd < 13 && !by_register && !byte {
            // A literal: the code never changes, so neither does this.
            let (base, offset) = (self.pc.wrapping_add(8), ins & 0xfff);
            let at = if up { base.wrapping_add(offset) } else { base.wrapping_sub(offset) };
            if let Some(value) = word_at(self.cpu, at & !3) {
                self.constant(value).set_reg(rd);
                return false;
            }
        }
        if by_register {
            self.shift_immediate(field(ins, 0), ins);
        } else {
            self.constant(ins & 0xfff);
        }
        self.addresses(rn, up);
        if writeback && rn == 13 {
            self.check_stack(B, by_register || ins & 3 != 0);
        }
        self.get(if pre { B } else { A });
        if !byte {
            self.constant(!3).op(op::AND);
        }
        self.ram_offset(if byte { 1 } else { 4 }, !load);
        if load {
            self.load(if byte { op::LOAD8_U } else { op::LOAD }, 0).set(T);
            if rd == 13 {
                self.check_stack(T, true);
            }
        } else {
            self.store(if byte { op::STORE8 } else { op::STORE }, 0, rd);
        }
        if writeback {
            self.get(B).set_reg(rn);
        }
        if !load {
            return false;
        }
        self.get(T);
        if rd == 15 {
            self.set(PC);
            self.leave();
            return true;
        }
        self.set_reg(rd);
        false
    }

    fn halfword_transfer(&mut self, ins: u32) {
        let (pre, up) = (bit(ins, 24), bit(ins, 23));
        let (rn, rd) = (field(ins, 16), field(ins, 12));
        if bit(ins, 22) {
            self.constant(ins >> 4 & 0xf0 | ins & 0xf);
        } else {
            self.reg(field(ins, 0));
        }
        self.addresses(rn, up);
        self.get(if pre { B } else { A });
        match (ins >> 5 & 3, bit(ins, 20)) {
            (1, false) => {
                self.constant(!1).op(op::AND).ram_offset(2, true);
                self.store(op::STORE16, 0, rd);
            }
            (2, true) => {
                self.ram_offset(1, false);
                self.load(op::LOAD8_S, 0).set_reg(rd);
            }
            (_, true) => {
                self.constant(!1).op(op::AND).ram_offset(2, false);
                self.load(if bit(ins, 6) { op::LOAD16_S } else { op::LOAD16_U }, 0).set_reg(rd);
            }
            (2, false) => {
                self.constant(!3).op(op::AND).ram_offset(8, false);
                self.load(op::LOAD, 0).set_reg(rd);
                self.load(op::LOAD, 4).set_reg(rd + 1);
            }
            _ => {
                self.constant(!3).op(op::AND).ram_offset(8, true);
                self.store(op::STORE, 0, rd);
                self.store(op::STORE, 4, rd + 1);
            }
        }
        if !pre || bit(ins, 21) {
            self.get(B).set_reg(rn);
        }
    }

    fn block_transfer(&mut self, ins: u32) -> bool {
        let (pre, up, load) = (bit(ins, 24), bit(ins, 23), bit(ins, 20));
        let writeback = bit(ins, 21);
        let rn = field(ins, 16);
        let list = ins & 0xffff;
        let bytes = 4 * list.count_ones();
        let first = match (up, pre) {
            (true, true) => 4,
            (true, false) => 0,
            (false, true) => bytes.wrapping_neg(),
            (false, false) => 4u32.wrapping_sub(bytes),
        };
        // A = first address, B = the base afterwards.
        self.reg(rn).constant(if up { bytes } else { bytes.wrapping_neg() }).op(op::ADD).set(B);
        self.reg(rn).constant(first).op(op::ADD).tee(A).ram_offset(bytes, !load);
        if writeback && rn == 13 {
            self.check_stack(B, false);
        }
        if load && bit(list, 13) {
            self.load(op::LOAD, 4 * (list & 0x1fff).count_ones()).set(SP);
            self.check_stack(SP, true);
        }
        for (slot, reg) in (0..).step_by(4).zip((0..16).filter(|r| bit(list, *r))) {
            match (load, reg) {
                (true, 13) => self.get(SP).set_reg(13),
                (true, 15) => self.load(op::LOAD, slot).set(PC),
                (true, _) => self.load(op::LOAD, slot).set_reg(reg),
                (false, 15) => {
                    // What the interpreter stores for r15.
                    let at = self.ram + slot;
                    self.get(AT).get(A).constant(bytes).op(op::ADD).memory(op::STORE, 0, at)
                }
                (false, _) => {
                    self.store(op::STORE, slot, reg);
                    continue;
                }
            };
        }
        if writeback {
            self.get(B).set_reg(rn);
        }
        if load && bit(list, 15) {
            self.leave();
            return true;
        }
        false
    }
}

fn register_offset(reg: u32) -> u32 {
    offset_of!(Cpu, r) as u32 + 4 * reg
}

/// `add/sub sp, sp, #n` with `n` a multiple of 4.
fn keeps_alignment(ins: u32) -> bool {
    let value = (ins & 0xff).rotate_right(field(ins, 8) * 2);
    matches!(ins >> 21 & 0xf, 2 | 4) && bit(ins, 25) && field(ins, 16) == 13 && value & 3 == 0
}
