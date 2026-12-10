//! Native harness: boot an HP Prime image, report how far it gets, and explain
//! *why* it stopped.
//!
//! # One-command diagnosis
//!
//! ```text
//! cargo run --release -p prime-cli -- <image> --lenient
//! ```
//!
//! On a fault the harness always prints
//!
//! 1. a fault snapshot (kind, pc, opcode, mode, cpsr, r0-r15),
//!    plus the **stack-pointer watch** — every instruction that changed `r13`
//!    (`pc`, old, raw new, repaired value, mode) with the first write that left
//!    DRAM called out, and for a load into sp the address it read and who last
//!    wrote that address;
//! 2. a `why:` section that re-runs the machine deterministically and walks the
//!    definition chain of the value that became `pc` (including the memory read
//!    and its last writer), and
//! 3. the last 16 instructions with their real instruction word *and* a decoded
//!    mnemonic hint.
//!
//! Useful switches:
//!
//! | flag | meaning |
//! |------|---------|
//! | `--regs` | print the register snapshot even when the run stopped normally |
//! | `--no-why` | skip the provenance pass |
//! | `--no-gates` | disable the BESTA syscall-gate return model |
//! | `--no-stack-guard` | reproduce NULL-stack faults (no per-mode sp repair) |
//! | `--zero-low` | A/B: force low-address reads to 0 (measures the register file) |
//! | `--no-init-frame` | A/B: boot on an empty stack (no synthesised process frame) |
//! | `--no-audit` | skip the instruction-set audit pass (it re-runs the image) |
//! | `--watch REG` | log every write to `sp`, `lr`, `pc` or `r0-r15` |
//! | `--tail N` | how many trailing instructions to print (default 16 on fault) |
//! | `--trace N` | print the first N instructions with registers |
//! | `--trace-all` | dump every instruction to `analysis-trace.txt` |
//! | `--dump ADDR:LEN` | hex dump of emulated memory (both hex) |
//! | `--steps-per-tick N` | instructions per timer tick, i.e. the timer ratio (default 80) |
//! | `--feed PATH` | replay a recorded feed (refused if it names another workspace or image) |
//! | `--feed-write PATH` | write the feed this run used |
//! | `--pack-disk DIR OUT` | pack DIR as a factory-fresh disk archive for the web page, and exit |
//!
//! # Case study: "why is pc 0?"
//!
//! The first `pc=0` wall (1,424 instructions, `LeftImage` at `0x00000000`) had
//! two layers, and both are visible in a single run of this harness:
//!
//! 1. **Root cause — the BESTA syscall gate was not modelled.** The firmware
//!    never inlines a service call: every SDKLIB entry is a 12-byte ARM veneer
//!    `push {r0}; push {lr}; svc #n`, and the *handler* owns the return
//!    (`sp += 8`, `pc = lr`). Returning to `pc+4` instead falls into the next
//!    veneer, so the interpreter walked 461 gates (1,387 of the 1,424
//!    instructions), leaking 8 bytes of stack per gate, and ended up executing
//!    unrelated code. See `prime_core::soc` and `prime_core::svc`.
//! 2. **Immediate cause — a mis-decoded word.** In the code the walk dragged in,
//!    `ldr r3,[pc,#0x11c]` (`0x4b47` at `0x30800110`) was decoded as `blx r8`
//!    because the Thumb `0100 1` (LDR literal) group fell through to the
//!    high-register/BX handler. `r8` had never been written, so the branch
//!    target was the power-on value 0 → `pc=0`.
//!
//! The lesson generalises: `pc=0` is *never* an MMIO or low-register read in
//! this firmware — it is a register that was never written. The `why:` section
//! therefore reports, in order:
//!
//! * the last control transfer and whether the encoding is even a branch,
//! * which register supplied the target and the instruction that defined it,
//! * the memory read behind that definition and who last wrote that address,
//! * an instruction-set audit (a branch that did not switch ARM/Thumb as its
//!   encoding demands), and
//! * stack depth/health (a frame that ran off the stack shows up as `pc` being
//!   popped from an unwritten slot).

use prime_core::feed::{image_fingerprint, Feed, FEED_VERSION};
use prime_core::soc::{FaultSnapshot, StopReason};
use prime_core::vfs::Vfs;
use prime_core::{Fault, Soc};
use std::collections::VecDeque;
use std::env;
use std::fs;
use std::path::Path;

// ---------------------------------------------------------------------------
// Minimal decoder: enough to say what an instruction *is* in the fault report.
// ---------------------------------------------------------------------------

const COND: [&str; 16] = [
    "eq", "ne", "cs", "cc", "mi", "pl", "vs", "vc", "hi", "ls", "ge", "lt", "gt", "le", "", "",
];

#[derive(Default)]
struct Decoded {
    hint: String,
    /// Register whose value becomes pc (indirect branch/call).
    pc_src: Option<usize>,
    /// Any kind of control transfer.
    is_branch: bool,
    /// Effective address of the memory operand: (addr, size, is_load).
    mem: Option<(u32, u8, bool)>,
    /// Destination register of a load (so provenance can follow the value).
    load_rt: Option<usize>,
    /// Address the instruction loads `r13` from, when it does.
    sp_addr: Option<u32>,
    /// `svc #imm` if this is a service call.
    svc: Option<u32>,
    /// Thumb-ness the encoding *requires* after the step (`None` = unchanged).
    mode_after: Option<bool>,
}

fn decode(pc: u32, word: u32, wide: bool, thumb: bool, r: &[u32; 16]) -> Decoded {
    if thumb {
        if wide {
            decode_thumb32(pc, word, r)
        } else {
            decode_thumb16(pc, word & 0xffff, r)
        }
    } else {
        decode_arm(pc, word, r)
    }
}

fn hi(r: &[u32; 16], n: usize) -> u32 {
    r[n]
}

fn decode_thumb16(pc: u32, i: u32, r: &[u32; 16]) -> Decoded {
    let mut d = Decoded { hint: String::new(), ..Default::default() };
    let rd = (i & 7) as usize;
    let rn = ((i >> 3) & 7) as usize;
    let imm5 = (i >> 6) & 0x1f;
    match i >> 13 {
        0 => {
            let kind = match (i >> 11) & 3 {
                0 => "lsls",
                1 => "lsrs",
                2 => "asrs",
                _ => {
                    let sub = i & 0x0200 != 0;
                    d.hint = format!(
                        "{}s r{},r{},r{}",
                        if sub { "sub" } else { "add" },
                        rd,
                        rn,
                        (i >> 6) & 7
                    );
                    return d;
                }
            };
            d.hint = format!("{kind} r{rd},r{rn},#{imm5}");
        }
        1 => {
            // Format 2 (`001 op Rd imm8`) encodes its register in bits 10:8;
            // the `rd` binding above reads the immediate's low three bits.
            let rd = ((i >> 8) & 7) as usize;
            let op = (i >> 11) & 3;
            let imm = i & 0xff;
            let name = ["movs", "cmp", "adds", "subs"][op as usize];
            d.hint = format!("{name} r{rd},#{imm:#x}");
        }
        2 => {
            if i & 0xfc00 == 0x4000 {
                let ops = [
                    "ands", "eors", "lsls", "lsrs", "asrs", "adcs", "sbcs", "rors", "tst", "rsbs",
                    "cmp", "cmn", "orrs", "muls", "bics", "mvns",
                ];
                d.hint = format!("{} r{},r{}", ops[((i >> 6) & 0xf) as usize], rd, rn);
            } else if i & 0xfc00 == 0x4400 {
                let rm = ((i >> 3) & 0xf) as usize;
                let rdn = ((i & 7) | ((i >> 4) & 8)) as usize;
                let op = (i >> 8) & 3;
                d.hint = match op {
                    0 => format!("add r{rdn},r{rm}"),
                    1 => format!("cmp r{rdn},r{rm}"),
                    2 => format!("mov r{rdn},r{rm}"),
                    _ => {
                        d.is_branch = true;
                        d.pc_src = Some(rm);
                        d.mode_after = Some(r[rm] & 1 == 1);
                        if i & 0x80 != 0 {
                            format!("blx r{rm} -> 0x{:08x}", r[rm])
                        } else {
                            format!("bx r{rm} -> 0x{:08x}", r[rm])
                        }
                    }
                };
                if op == 2 && rdn == 15 {
                    d.is_branch = true;
                    d.pc_src = Some(rm);
                }
            } else if i & 0xf800 == 0x4800 {
                // LDR (literal), T1: 01001 Rt imm8
                let rt = ((i >> 8) & 7) as usize;
                let addr = ((pc.wrapping_add(4)) & !3).wrapping_add((i & 0xff) * 4);
                d.hint = format!("ldr r{rt},[pc,#{}]  ; [0x{addr:08x}]", (i & 0xff) * 4);
                d.mem = Some((addr, 4, true));
                d.load_rt = Some(rt);
            } else {
                d.hint = "? (thumb 010-group)".into();
            }
        }
        3 => {
            // 0x6xxx: word, 0x7xxx: byte; bit 11 selects load vs store.
            let base = hi(r, rn);
            let load = i & 0x0800 != 0;
            let byte = i & 0x1000 != 0;
            let off = if byte { (i >> 6) & 0x1f } else { ((i >> 6) & 0x1f) * 4 };
            let addr = base.wrapping_add(off);
            d.hint = format!(
                "{} r{rd},[r{rn},#{}]",
                match (load, byte) {
                    (true, false) => "ldr",
                    (false, false) => "str",
                    (true, true) => "ldrb",
                    (false, true) => "strb",
                },
                off
            );
            d.mem = Some((addr, if byte { 1 } else { 4 }, load));
            if load {
                d.load_rt = Some(rd);
            }
        }
        4 => {
            if i & 0xf000 == 0x8000 {
                let addr = hi(r, rn).wrapping_add(((i >> 6) & 0x1f) * 2);
                if i & 0x0800 != 0 {
                    d.hint = format!("ldrh r{rd},[r{rn},#{}]", ((i >> 6) & 0x1f) * 2);
                    d.mem = Some((addr, 2, true));
                    d.load_rt = Some(rd);
                } else {
                    d.hint = format!("strh r{rd},[r{rn},#{}]", ((i >> 6) & 0x1f) * 2);
                    d.mem = Some((addr, 2, false));
                }
            } else {
                let addr = hi(r, 13).wrapping_add((i & 0xff) * 4);
                if i & 0x0800 != 0 {
                    d.hint = format!("ldr r{rd},[sp,#{}]", (i & 0xff) * 4);
                    d.mem = Some((addr, 4, true));
                    d.load_rt = Some(rd);
                } else {
                    d.hint = format!("str r{rd},[sp,#{}]", (i & 0xff) * 4);
                    d.mem = Some((addr, 4, false));
                }
            }
        }
        5 => {
            if i & 0xff00 == 0xb000 {
                let sub = i & 0x80 != 0;
                d.hint = format!("{} sp,#{}", if sub { "sub" } else { "add" }, (i & 0x7f) * 4);
            } else if i & 0xfe00 == 0xb400 || i & 0xfe00 == 0xbc00 {
                let list = i & 0xff;
                let extra = i & 0x0100 != 0;
                let push = i & 0x0800 == 0;
                let mut names = String::new();
                for bit in 0..8 {
                    if list & (1 << bit) != 0 {
                        names.push_str(&format!("r{bit},"));
                    }
                }
                if extra {
                    names.push_str(if push { "lr," } else { "pc," });
                }
                names.pop();
                d.hint = format!("{} {{{names}}}", if push { "push" } else { "pop" });
                if push && extra {
                    d.pc_src = Some(14);
                }
                if !push && extra {
                    d.is_branch = true;
                    d.mem = Some((hi(r, 13).wrapping_add(4 * list.count_ones()), 4, true));
                }
                if !push && list & (1 << 13) != 0 {
                    let before = (list & 0x1fff).count_ones();
                    d.sp_addr = Some(hi(r, 13).wrapping_add(4 * before));
                }
            } else if i & 0xff00 == 0xbf00 {
                if i & 0xf == 0 {
                    d.hint = "nop".into();
                } else {
                    d.hint = "it".into();
                }
            } else {
                d.hint = "? (thumb misc)".into();
            }
        }
        6 => {
            if i & 0xf000 == 0xd000 {
                if i & 0x0f00 == 0x0f00 {
                    let n = i & 0xff;
                    d.hint = format!("svc #{n:#x}");
                    d.svc = Some(n);
                } else if i & 0x0f00 == 0x0e00 {
                    d.hint = format!("udf #{}", i & 0xff);
                } else {
                    let cond = ((i >> 8) & 0xf) as usize;
                    let off = ((((i & 0xff) as i32) << 1) << 23) >> 23;
                    let target = pc.wrapping_add(4).wrapping_add(off as u32);
                    d.hint = format!("b{} 0x{target:08x}", COND[cond]);
                    d.is_branch = true;
                }
            } else {
                let load = i & 0x0800 != 0;
                let mut names = String::new();
                for bit in 0..8 {
                    if i & (1 << bit) != 0 {
                        names.push_str(&format!("r{bit},"));
                    }
                }
                names.pop();
                d.hint = format!("{} r{rn}!,{{{names}}}", if load { "ldmia" } else { "stmia" });
            }
        }
        _ => {
            if i & 0xf800 == 0xe000 {
                let imm = (((i & 0x7ff) as i32) << 1) as i32;
                let off = (imm << 20) >> 20;
                let target = pc.wrapping_add(4).wrapping_add(off as u32);
                d.hint = format!("b 0x{target:08x}");
                d.is_branch = true;
            } else {
                d.hint = "?".into();
            }
        }
    }
    d
}

fn decode_thumb32(pc: u32, word: u32, r: &[u32; 16]) -> Decoded {
    let hw1 = word >> 16;
    let hw2 = word & 0xffff;
    let mut d = Decoded { hint: String::new(), ..Default::default() };
    let rn = (hw1 & 0xf) as usize;
    let rd = ((hw2 >> 8) & 0xf) as usize;
    // BL / BLX (T1)
    if (hw1 >> 11) == 0b11110 && (hw2 & 0xc000) == 0xc000 {
        let link_arm = hw2 & 0x1000 == 0;
        let s = (hw1 >> 10) & 1;
        let j1 = (hw2 >> 13) & 1;
        let j2 = (hw2 >> 11) & 1;
        let i1 = (1 ^ (j1 ^ s)) & 1;
        let i2 = (1 ^ (j2 ^ s)) & 1;
        let imm = (s << 24) | (i1 << 23) | (i2 << 22) | ((hw1 & 0x3ff) << 12) | ((hw2 & 0x7ff) << 1);
        let off = ((imm << 7) as i32) >> 7;
        let target = pc.wrapping_add(4).wrapping_add(off as u32);
        d.hint = format!(
            "{} 0x{target:08x}{}",
            if link_arm { "blx" } else { "bl" },
            if link_arm { "  (enters arm)" } else { "" }
        );
        d.is_branch = true;
        if link_arm {
            d.mode_after = Some(false);
        }
        return d;
    }
    // B.W (T3/T4)
    if (hw1 & 0xf800) == 0xf000 && (hw2 & 0x8000) != 0 && (hw2 & 0xd000) == 0x8000 {
        let cond = ((hw1 >> 6) & 0xf) as usize;
        let s = (hw1 >> 10) & 1;
        let j1 = (hw2 >> 13) & 1;
        let j2 = (hw2 >> 11) & 1;
        let i1 = (1 ^ (j1 ^ s)) & 1;
        let i2 = (1 ^ (j2 ^ s)) & 1;
        let imm = (s << 24) | (i1 << 23) | (i2 << 22) | ((hw1 & 0x3f) << 12) | ((hw2 & 0x7ff) << 1);
        let off = ((imm << 7) as i32) >> 7;
        let target = pc.wrapping_add(4).wrapping_add(off as u32);
        d.hint = format!("b{} 0x{target:08x}", if cond == 0xe { "" } else { COND[cond] });
        d.is_branch = true;
        return d;
    }
    let full = word;
    // load/store single (T3 imm12 / T4 imm8)
    if (full & 0xfe00_0000) == 0xf800_0000 {
        let load = hw1 & 0x0010 != 0;
        let size = match (hw1 >> 5) & 7 {
            0 => 1,
            1 => 2,
            _ => 4,
        };
        if load {
            d.load_rt = Some(rd);
        }
        if hw1 & 0x0200 == 0 {
            let addr = hi(r, rn).wrapping_add(hw2 & 0xfff);
            d.hint = format!(
                "{} r{rd},[r{rn},#{}]",
                if load { "ldr" } else { "str" },
                hw2 & 0xfff
            );
            d.mem = Some((addr, size, load));
        } else {
            d.hint = format!("{} r{rd},[r{rn},r{}]", if load { "ldr" } else { "str" }, hw2 & 0xf);
        }
        return d;
    }
    if (full & 0xfe00_0000) == 0xe800_0000 {
        d.hint = "ldm/stm/dual/exclusive".into();
        return d;
    }
    if hw1 & 0xfb00 == 0xf200 {
        d.hint = if hw1 & 0x0080 != 0 { "movt".into() } else { "movw".into() };
        return d;
    }
    if hw1 & 0xfb00 == 0xf100 {
        d.hint = format!("add/sub.w r{rd},r{rn},#imm");
        return d;
    }
    d.hint = format!("? (thumb32 {full:08x})");
    d
}

fn decode_arm(pc: u32, ins: u32, r: &[u32; 16]) -> Decoded {
    let cond = (ins >> 28) as usize;
    let sfx = if cond == 0xe { "" } else { COND[cond] };
    let mut d = Decoded { hint: String::new(), ..Default::default() };
    if ins & 0x0fff_fff0 == 0x012f_ff10 {
        let rm = (ins & 0xf) as usize;
        d.hint = format!("bx{sfx} r{rm} -> 0x{:08x}", hi(r, rm));
        d.is_branch = true;
        d.pc_src = Some(rm);
        // A conditional BX only switches state when its condition passes, and
        // this pass has no cpsr: leave the mode unknown rather than guessing,
        // otherwise every not-taken `bxeq` reads as a wrong-state run.
        if cond == 0xe {
            d.mode_after = Some(hi(r, rm) & 1 == 1);
        }
        return d;
    }
    if ins & 0x0fff_fff0 == 0x012f_ff30 {
        let rm = (ins & 0xf) as usize;
        d.hint = format!("blx{sfx} r{rm} -> 0x{:08x}", hi(r, rm));
        d.is_branch = true;
        d.pc_src = Some(rm);
        if cond == 0xe {
            d.mode_after = Some(hi(r, rm) & 1 == 1);
        }
        return d;
    }
    if ins & 0x0f00_0000 == 0x0f00_0000 {
        d.hint = format!("svc{sfx} #{:#x}", ins & 0x00ff_ffff);
        d.svc = Some(ins & 0x00ff_ffff);
        return d;
    }
    // BLX (immediate): cond=1111, bits 27..25 = 101. Always enters Thumb.
    if (ins >> 25) & 0x7f == 0b1111_101 {
        let off = (((ins & 0x00ff_ffff) << 2) as i32) << 6 >> 6;
        let target = pc.wrapping_add(8).wrapping_add(off as u32);
        d.hint = format!("blx 0x{target:08x}  (enters thumb)");
        d.is_branch = true;
        d.mode_after = Some(true);
        return d;
    }
    // B / BL
    if ins & 0x0e00_0000 == 0x0a00_0000 {
        let link = ins & 0x0100_0000 != 0;
        let off = (((ins & 0x00ff_ffff) << 2) as i32) << 6 >> 6;
        let target = pc.wrapping_add(8).wrapping_add(off as u32);
        d.hint = format!("{}{sfx} 0x{target:08x}", if link { "bl" } else { "b" });
        d.is_branch = true;
        return d;
    }
    // push/pop (STMDB sp! / LDMIA sp!)
    if ins & 0xffff_0000 == 0xe92d_0000 || ins & 0xffff_0000 == 0xe8bd_0000 {
        let load = ins & 0x0010_0000 != 0;
        let list = ins & 0xffff;
        let count = list.count_ones() * 4;
        let sp = hi(r, 13);
        let mut names = String::new();
        for bit in 0..16 {
            if list & (1 << bit) != 0 {
                names.push_str(&format!("r{bit},"));
            }
        }
        names.pop();
        d.hint = format!("{} {{{names}}}", if load { "pop" } else { "push" });
        if load && list & 0x8000 != 0 {
            let mut a = sp;
            for bit in 0..15 {
                if list & (1 << bit) != 0 {
                    a = a.wrapping_add(4);
                }
            }
            d.is_branch = true;
            d.mem = Some((a, 4, true));
        }
        if !load && list & 0x4000 != 0 {
            d.pc_src = Some(14);
        }
        let _ = count;
        return d;
    }
    // LDM/STM
    if ins & 0x0e00_0000 == 0x0800_0000 {
        let load = ins & 0x0010_0000 != 0;
        let rn = ((ins >> 16) & 0xf) as usize;
        let list = ins & 0xffff;
        let base = hi(r, rn);
        let pre = ins & 0x0100_0000 != 0;
        let mut addr = if pre {
            base.wrapping_add(4)
        } else {
            base
        };
        let mut pc_from_mem = None;
        let mut sp_from_mem = None;
        for bit in 0..16 {
            if list & (1 << bit) != 0 {
                if bit == 15 && load {
                    pc_from_mem = Some(addr);
                }
                if bit == 13 && load {
                    sp_from_mem = Some(addr);
                }
                addr = addr.wrapping_add(4);
            }
        }
        d.sp_addr = sp_from_mem;
        d.hint = format!(
            "{} rn=r{rn} list={list:#06x}",
            if load { "ldm" } else { "stm" }
        );
        if load {
            if let Some(a) = pc_from_mem {
                d.is_branch = true;
                d.mem = Some((a, 4, true));
            }
        }
        return d;
    }
    // single data transfer
    if ins & 0x0c00_0000 == 0x0400_0000 {
        let load = ins & 0x0010_0000 != 0;
        let byte = ins & 0x0040_0000 != 0;
        let rn = ((ins >> 16) & 0xf) as usize;
        let rd = ((ins >> 12) & 0xf) as usize;
        let up = ins & 0x0080_0000 != 0;
        let pre = ins & 0x0100_0000 != 0;
        let imm = ins & 0xfff;
        let base = hi(r, rn);
        let addr = if up {
            base.wrapping_add(imm)
        } else {
            base.wrapping_sub(imm)
        };
        let ea = if pre { addr } else { base };
        d.hint = format!(
            "{} r{rd},[r{rn},#{}]",
            if byte {
                if load { "ldrb" } else { "strb" }
            } else if load {
                "ldr"
            } else {
                "str"
            },
            if up { imm as i32 } else { -(imm as i32) }
        );
        d.mem = Some((ea, if byte { 1 } else { 4 }, load));
        if load {
            d.load_rt = Some(rd);
            if rd == 13 {
                d.sp_addr = Some(ea);
            }
            if rd == 15 {
                d.is_branch = true;
            }
        }
        return d;
    }
    // SWP / SWPB (`cond 0001 0B00 Rn Rd 0000 1001 Rm`)
    if ins & 0x0fb0_0ff0 == 0x0100_0090 {
        let byte = ins & 0x0040_0000 != 0;
        let rn = ((ins >> 16) & 0xf) as usize;
        let rd = ((ins >> 12) & 0xf) as usize;
        let rm = (ins & 0xf) as usize;
        let ea = hi(r, rn);
        d.hint = format!(
            "{}{sfx} r{rd},r{rm},[r{rn}]",
            if byte { "swpb" } else { "swp" }
        );
        d.mem = Some((ea, if byte { 1 } else { 4 }, true));
        d.load_rt = Some(rd);
        return d;
    }
    // multiply / multiply-accumulate (`mul rd, rm, rs`)
    if ins & 0x0fc0_00f0 == 0x0000_0090 {
        let acc = ins & 0x0020_0000 != 0;
        let rd = ((ins >> 16) & 0xf) as usize;
        let rn = ((ins >> 12) & 0xf) as usize;
        let rs = ((ins >> 8) & 0xf) as usize;
        let rm = (ins & 0xf) as usize;
        d.hint = if acc {
            format!("mla{sfx} r{rd},r{rm},r{rs},r{rn}")
        } else {
            format!("mul{sfx} r{rd},r{rm},r{rs}")
        };
        return d;
    }
    // halfword / signed byte transfers (they hide in the data-processing hole)
    if ins & 0x0e00_0090 == 0x0000_0090 {
        let pre = ins & 0x0100_0000 != 0;
        let up = ins & 0x0080_0000 != 0;
        let load = ins & 0x0010_0000 != 0;
        let rn = ((ins >> 16) & 0xf) as usize;
        let rd = ((ins >> 12) & 0xf) as usize;
        let op = (ins >> 5) & 3;
        // For the extra load/store group bit 22 is *immediate* (the opposite of
        // the word/byte group's bit 25), which is easy to get backwards.
        let reg_off = ins & 0x0040_0000 == 0;
        let off = ((ins >> 4) & 0xf0) | (ins & 0xf);
        let name = match (op, load) {
            (1, true) => "ldrh",
            (1, false) => "strh",
            (2, true) => "ldrsb",
            (2, false) => "ldrd",
            (3, true) => "ldrsh",
            _ => "ldr??",
        };
        let base = hi(r, rn);
        let ea = if up {
            base.wrapping_add(off)
        } else {
            base.wrapping_sub(off)
        };
        let operand = if reg_off {
            if up {
                format!(",r{}", ins & 0xf)
            } else {
                format!(",-r{}", ins & 0xf)
            }
        } else if off == 0 {
            String::new()
        } else {
            format!(",#{}{off}", if up { "" } else { "-" })
        };
        d.hint = format!(
            "{name}{sfx} r{rd},[r{rn}{operand}]{}",
            if pre { "" } else { "!" }
        );
        if load {
            d.mem = Some((ea, if op == 1 { 2 } else { 1 }, true));
            d.load_rt = Some(rd);
            if rd == 15 {
                d.is_branch = true;
            }
        }
        return d;
    }
    // data processing
    if ins & 0x0c00_0000 == 0 {
        let imm = ins & 0x0200_0000 != 0;
        let opc = (ins >> 21) & 0xf;
        let names = [
            "and", "eor", "sub", "rsb", "add", "adc", "sbc", "rsc", "tst", "teq", "cmp", "cmn",
            "orr", "mov", "bic", "mvn",
        ];
        let rd = ((ins >> 12) & 0xf) as usize;
        let rn = ((ins >> 16) & 0xf) as usize;
        let operand2 = ins & 0xfff;
        let name = names[opc as usize];
        let no_rn = matches!(opc, 8..=11 | 13 | 15);
        let sets = ins & 0x0010_0000 != 0;
        let s_suffix = if sets && !no_rn { "s" } else { "" };
        let rm = operand2 & 0xf;
        let operand = if imm {
            // imm8 rotated right by 2*rot
            let rot = ((operand2 >> 8) & 0xf) * 2;
            let value = (operand2 & 0xff).rotate_right(rot);
            format!("#{value:#x}")
        } else if operand2 & 0x10 == 0 {
            let kind = (operand2 >> 5) & 3;
            let amount = (operand2 >> 7) & 0x1f;
            let kind = ["lsl", "lsr", "asr", "ror"][kind as usize];
            if amount == 0 && kind == "lsl" {
                format!("r{rm}")
            } else {
                format!("r{rm},{kind} #{amount}")
            }
        } else {
            let kind = (operand2 >> 5) & 3;
            let kind = ["lsl", "lsr", "asr", "ror"][kind as usize];
            format!("r{rm},{kind} r{}", (operand2 >> 8) & 0xf)
        };
        d.hint = if no_rn {
            // TST/TEQ/CMP/CMN (opc 8..=11) name their one register in Rn;
            // MOV/MVN (13/15) use Rd.  The Rd field of a test op is SBZ.
            let reg = if matches!(opc, 8..=11) { rn } else { rd };
            format!("{name}{sfx}{s_suffix} r{reg},{operand}")
        } else {
            format!("{name}{sfx}{s_suffix} r{rd},r{rn},{operand}")
        };
        if rd == 15 && matches!(opc, 12 | 13 | 14 | 4 | 2 | 0 | 1) {
            d.is_branch = true;
            if !imm {
                d.pc_src = Some((operand2 & 0xf) as usize);
            }
        }
        return d;
    }
    d.hint = format!("? (arm {ins:08x})");
    d
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn in_image(soc: &Soc, addr: u32) -> bool {
    let delta = addr.wrapping_sub(soc.cpu.bus.base) as usize;
    delta < soc.cpu.image_end.wrapping_sub(soc.cpu.bus.base) as usize
}

/// Read the full instruction word at `pc` (16-bit word is returned unshifted).
fn fetch(soc: &mut Soc, pc: u32, thumb: bool) -> (u32, bool) {
    if !in_image(soc, pc) {
        return (0, false);
    }
    if thumb {
        let hw1 = soc.cpu.bus.read16(pc) & 0xffff;
        if (hw1 >> 11) == 0b11101 || (hw1 >> 11) == 0b11110 || (hw1 >> 11) == 0b11111 {
            let hw2 = soc.cpu.bus.read16(pc.wrapping_add(2)) & 0xffff;
            ((hw1 << 16) | hw2, true)
        } else {
            (hw1, false)
        }
    } else {
        (soc.cpu.bus.read32(pc), false)
    }
}

fn hex(v: u32) -> String {
    format!("0x{v:08x}")
}

/// Format an instruction word: 8 digits unless it is a 16-bit Thumb encoding.
fn fmt_word(word: u32, thumb: bool, wide: bool) -> String {
    if thumb && !wide {
        format!("0x{:04x}", word & 0xffff)
    } else {
        format!("0x{word:08x}")
    }
}

fn where_is(soc: &Soc, v: u32) -> &'static str {
    if v < prime_core::bus::LOW_WINDOW {
        "low-reg"
    } else if in_image(soc, v) {
        "image"
    } else {
        let delta = v.wrapping_sub(soc.cpu.bus.base) as usize;
        if delta < soc.cpu.bus.ram.len() {
            "ram"
        } else {
            "unmapped"
        }
    }
}

fn print_snapshot(soc: &Soc, snap: &FaultSnapshot, title: &str, stop: &StopReason) {
    println!("{title}");
    match stop {
        StopReason::Budget => println!("  stop       : instruction budget reached"),
        StopReason::Fault(Fault::Unimplemented { pc, opcode, thumb, note }) => {
            println!("  kind       : Unimplemented ({note})");
            println!("  pc         : 0x{pc:08x}   opcode 0x{opcode:08x} ({})", if *thumb { "thumb" } else { "arm" });
        }
        StopReason::Fault(Fault::LeftImage { pc, reason }) => {
            println!("  kind       : LeftImage ({reason})");
            println!("  pc         : 0x{pc:08x}");
        }
    }
    println!(
        "  mode       : {}  thumb={}  cpsr=0x{:08x}  flags={}  irq={} fiq={}",
        snap.mode_name(),
        if snap.thumb { "true" } else { "false" },
        snap.cpsr,
        snap.flags(),
        if snap.cpsr & (1 << 7) != 0 { "masked" } else { "open" },
        if snap.cpsr & (1 << 6) != 0 { "masked" } else { "open" },
    );
    if snap.opcode != 0 || in_image(soc, snap.pc) {
        println!(
            "  opcode     : 0x{:08x} ({} bytes)",
            snap.opcode,
            if snap.opcode_16 { 2 } else { 4 }
        );
    } else {
        println!("  opcode     : none — pc 0x{:08x} is outside the image", snap.pc);
    }
    println!("  steps      : {}", snap.steps);
    println!("  registers  :");
    for row in 0..4 {
        let mut line = String::from("   ");
        for col in 0..4 {
            let n = row * 4 + col;
            line.push_str(&format!(" r{:<2}={:>10}", n, hex(snap.r[n])));
        }
        println!("{line}");
    }
    println!(
        "    sp ={}  lr ={}  pc ={}",
        hex(snap.r[13]),
        hex(snap.r[14]),
        hex(snap.r[15])
    );
    // Annotations: which registers point where.
    let mut notes = Vec::new();
    for n in 0..13 {
        let v = snap.r[n];
        if v == 0 {
            continue;
        }
        if v < prime_core::bus::LOW_WINDOW {
            notes.push(format!("r{n}->low {v:#06x}"));
        }
    }
    if notes.len() > 6 {
        notes.truncate(6);
    }
    if in_image(soc, snap.r[13]) || (snap.r[13] & 3) == 0 {
        notes.push(format!("sp->{}", where_is(soc, snap.r[13])));
    }
    if snap.r[14] != 0 {
        notes.push(format!("lr->{}", where_is(soc, snap.r[14])));
    }
    if !notes.is_empty() {
        println!("  pointers   : {}", notes.join("  "));
    }
}

/// Which way round the core is confused.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum WrongClass {
    /// ARM state, but the words are Thumb-encoded.
    ArmExecutingThumb,
    /// Thumb state, but the words are ARM-encoded.
    ThumbExecutingArm,
}

impl WrongClass {
    fn of(expected_thumb: bool) -> Self {
        if expected_thumb {
            // The encoding wanted Thumb; we stayed in ARM.
            WrongClass::ArmExecutingThumb
        } else {
            WrongClass::ThumbExecutingArm
        }
    }

}

#[derive(Clone)]
struct AuditSite {
    steps: u64,
    pc: u32,
    word: u32,
    wide: bool,
    thumb: bool,
    hint: String,
    expected_thumb: bool,
    actual_thumb: bool,
}

/// One executed instruction as the classifier sees it: borrowed, so a walk of
/// ten million steps does not allocate a report site per step (the owned
/// [`AuditSite`] is built only when something is actually recorded).
#[derive(Clone, Copy)]
struct SiteRef<'a> {
    steps: u64,
    pc: u32,
    word: u32,
    wide: bool,
    thumb: bool,
    hint: &'a str,
}

/// What a step executed, as far as the callback-delivery boundary is concerned.
///
/// The boundary sits at [`Soc::step`]'s entry, before any fetch (spec §8.4), so
/// a step is not always "the instruction the audit decoded":
///
/// * `Delivery` — the step stacked a `CallbackFrame` and ran the handler's
///   first instruction; the decoded instruction did **not** execute;
/// * `Handler` — an instruction of the handler, under the open frame;
/// * `Resume` — the step popped the frame and executed the *preempted*
///   instruction, which is the one classification resumes on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum StepKind {
    Flow,
    Delivery,
    Handler,
    Resume,
}

impl StepKind {
    /// A delivery is a legitimate mode-state save/restore — the whole machine,
    /// cpsr included, is stacked and restored verbatim (spec §8.4) — so the
    /// instructions it runs are evidence about the *handler's* mode, not about
    /// the mode the interrupted instruction asked for. Exempting them is what
    /// removes the P2 false positive; every other kind is classified.
    fn exempt(self) -> bool {
        matches!(self, StepKind::Delivery | StepKind::Handler)
    }
}

/// The audit's classification core: the wrong-state windows and the counters
/// they feed.
///
/// Split from the walk so the decisions — including the delivery exemption and
/// its *scope* — are testable against synthetic facts, without a machine.
#[derive(Default)]
struct AuditWalk {
    report: AuditReport,
    /// The open wrong-state window, if any.
    wrong: Option<WrongClass>,
}

impl AuditWalk {
    /// One instruction is about to execute: count it, and apply the audit's
    /// standing proofs of a wrong state before the step runs.
    fn before_step(&mut self, site: SiteRef, kind: StepKind) {
        self.report.executed += 1;
        match kind {
            StepKind::Delivery => {
                self.report.preemptions += 1;
                self.report.exempt += 1;
                return;
            }
            StepKind::Handler => {
                self.report.exempt += 1;
                return;
            }
            StepKind::Flow | StepKind::Resume => {}
        }
        // Un-aligned ARM pc is impossible: the code there cannot be ARM. (The
        // pc is the audit's own masked pc, so the test cannot fire today — kept
        // exactly as it was, because the delivery fix must change nothing but
        // the boundary; making it live is a separate decision, recorded in the
        // batch ledger.)
        if !site.thumb && site.pc & 3 != 0 && self.wrong != Some(WrongClass::ArmExecutingThumb) {
            self.wrong = Some(WrongClass::ArmExecutingThumb);
            self.report.sites.push(AuditSite {
                steps: site.steps,
                pc: site.pc,
                word: site.word,
                wide: site.wide,
                thumb: site.thumb,
                hint: "pc is not 4-byte aligned but the core is in ARM state".into(),
                expected_thumb: true,
                actual_thumb: false,
            });
        }
        if let Some(class) = self.wrong {
            match class {
                WrongClass::ArmExecutingThumb => self.report.wrong_arm += 1,
                WrongClass::ThumbExecutingArm => self.report.wrong_thumb += 1,
            }
            if self.report.first_wrong.is_none() {
                self.report.first_wrong = Some((site.steps, site.pc));
            }
            self.report.last_wrong = Some((site.steps, site.pc));
        }
    }

    /// The step has run: classify the mode it produced against the mode the
    /// executed instruction's encoding demands (`expected`), if it demands one.
    fn after_step(
        &mut self,
        site: SiteRef,
        kind: StepKind,
        expected: Option<bool>,
        actual: bool,
        entered_exception: bool,
    ) {
        if kind.exempt() {
            return;
        }
        if let Some(expected) = expected {
            if expected != actual {
                self.report.mismatches += 1;
                if self.report.sites.len() < 16 {
                    self.report.sites.push(AuditSite {
                        steps: site.steps,
                        pc: site.pc,
                        word: site.word,
                        wide: site.wide,
                        thumb: site.thumb,
                        hint: site.hint.to_string(),
                        expected_thumb: expected,
                        actual_thumb: actual,
                    });
                }
                self.wrong = Some(WrongClass::of(expected));
            } else {
                // The encoding asked for a mode and got it: state is consistent.
                self.wrong = None;
            }
        } else if entered_exception {
            // Hardware switched mode; trust it until proven otherwise.
            self.wrong = None;
        }
    }
}

/// Instruction-set audit: how much of the run executed in a state its encoding
/// did not ask for.
///
/// This is the regression signal for mode-switching fixes: a correct core keeps
/// it at 0. It walks the machine exactly like [`Soc::run`] as to the options
/// (same switches, fresh boot — [`Soc::boot`] installs its default init frame
/// on both paths, soc.rs:459-470), but without the run site's flag-controlled
/// [`Soc::install_init_frame`] call on top of that frame (the `--no-init-frame`
/// switch, at its run site) — and classifies every instruction:
///
/// * a branch whose encoding demands a mode the core did not enter starts a
///   "wrong state" window;
/// * every instruction executed inside that window is counted;
/// * a later correct mode switch (or a hardware exception) closes the window.
///
/// A pc that is not 4-byte aligned while in ARM state is also treated as proof
/// of the wrong state, because ARM cannot execute there at all.
///
/// **The callback-delivery boundary is exempt.** A timer callback is delivered
/// at `Soc::step`'s entry, so it preempts the decoded instruction; the handler
/// then runs in *its own* mode (the firmware's deadline ISR is ARM code,
/// entered in ARM state by the interworking rule) under a stacked
/// [`prime_core::soc::CallbackFrame`] that restores the interrupted mode
/// verbatim on return. The boundary is therefore a legitimate mode-state
/// save/restore: a delivery neither opens a window nor has its handler's
/// instructions counted as one
/// (`docs/evidence/2026-12-06-p2-time-delivery.md`, "One instruction-set-audit
/// caveat"), and classification resumes on the preempted instruction at the
/// sentinel return. Only that boundary is exempt — a genuine wrong switch, or
/// the un-aligned-ARM-pc proof, still opens the window exactly as before.
fn audit_pass(
    image: &[u8],
    max_steps: u64,
    lenient: bool,
    gates: bool,
    stack_guard: bool,
    zero_low: bool,
    entry: Option<u32>,
    force_thumb: bool,
) -> Option<AuditReport> {
    let mut soc = Soc::boot(image).ok()?;
    audit_prepare(&mut soc, lenient, gates, stack_guard, zero_low, entry, force_thumb);
    Some(audit_walk(&mut soc, max_steps))
}

/// Configure a freshly booted machine exactly like the run the audit mirrors
/// (`Soc::run`'s options): the audit must walk the *same* machine, so every
/// switch the run honours is set here and nowhere else.
fn audit_prepare(
    soc: &mut Soc,
    lenient: bool,
    gates: bool,
    stack_guard: bool,
    zero_low: bool,
    entry: Option<u32>,
    force_thumb: bool,
) {
    soc.cpu.lenient = lenient;
    soc.besta_gates = gates;
    soc.stack_guard = stack_guard;
    soc.cpu.bus.low_reads_zero = zero_low;
    prime_core::svc::set_gate_return(gates);
    if let Some(e) = entry {
        soc.cpu.r[15] = e;
    }
    if force_thumb {
        soc.cpu.cpsr |= 1 << 5;
    }
}

/// Walk `max_steps` instructions of an already prepared machine, classifying
/// each one: the checkable core of the audit, split from the boot so a test can
/// seed a machine state the bare boot only reaches by chance (a callback
/// delivery landing on a mode-switching instruction) and read the finished
/// machine back.
fn audit_walk(soc: &mut Soc, max_steps: u64) -> AuditReport {
    let mut walk = AuditWalk::default();
    let mut steps = 0u64;
    while steps < max_steps {
        let thumb = soc.cpu.thumb();
        let pc = soc.cpu.r[15] & if thumb { !1u32 } else { !3u32 };
        let (word, wide) = fetch(soc, pc, thumb);
        let d = decode(pc, word, wide, thumb, &soc.cpu.r);
        let step_no = soc.cpu.instructions;

        // The delivery boundary is at `Soc::step`'s entry, before any fetch
        // (spec §8.4). Detect its two entries *before* stepping, because they
        // decide what this step executes:
        //
        //  * a step whose entry pc is the sentinel pops the frame and executes
        //    the **preempted** instruction — that is the site to classify, not
        //    the word at the sentinel, so classification resumes exactly where
        //    the interruption halted the flow;
        //  * a step that delivers stacks a frame and executes the handler's
        //    first instruction instead of the decoded one (detected after the
        //    step, by the frame count).
        let frames = soc.callback_frames.len();
        let frame = soc.callback_frames.last().copied();
        let at_return =
            frame.is_some() && soc.cpu.r[15] == prime_core::timer::TIMER_CALLBACK_RETURN;
        let resume = if at_return {
            frame.map(|f| {
                let fthumb = f.cpsr & (1 << 5) != 0;
                let fpc = f.r[15] & if fthumb { !1u32 } else { !3u32 };
                let (fword, fwide) = fetch(soc, fpc, fthumb);
                (fpc, fword, fwide, fthumb, decode(fpc, fword, fwide, fthumb, &f.r))
            })
        } else {
            None
        };

        let exception_before = soc.cpu.last_exception;
        let result = soc.step();
        // Which class of step just ran: a delivery took the decoded
        // instruction's place; a sentinel entry ran the preempted one; a step
        // under an open frame is handler code; anything else is the flow.
        let kind = if soc.callback_frames.len() > frames {
            StepKind::Delivery
        } else if at_return {
            StepKind::Resume
        } else if !soc.callback_frames.is_empty() {
            StepKind::Handler
        } else {
            StepKind::Flow
        };
        let (site, expected) = match &resume {
            Some((rpc, rword, rwide, rthumb, rd)) => (
                SiteRef {
                    steps: step_no,
                    pc: *rpc,
                    word: *rword,
                    wide: *rwide,
                    thumb: *rthumb,
                    hint: &rd.hint,
                },
                rd.mode_after,
            ),
            None => (
                SiteRef {
                    steps: step_no,
                    pc,
                    word,
                    wide,
                    thumb,
                    hint: &d.hint,
                },
                d.mode_after,
            ),
        };

        walk.before_step(site, kind);
        if result.is_err() {
            break;
        }
        steps += 1;
        walk.after_step(
            site,
            kind,
            expected,
            soc.cpu.thumb(),
            soc.cpu.last_exception != exception_before,
        );
    }
    walk.report.ran = steps;
    walk.report.undecoded = soc.cpu.skipped.len();
    walk.report
}

#[derive(Clone, Default)]
struct AuditReport {
    /// Instructions executed by the audit pass.
    executed: u64,
    ran: u64,
    /// Words the core could not decode (lenient mode skipped them): the
    /// "data executed as code" signal.
    undecoded: usize,
    wrong_arm: u64,
    wrong_thumb: u64,
    mismatches: u64,
    /// Steps at which a timer callback was delivered: each one preempted the
    /// instruction the audit had just decoded.
    preemptions: u64,
    /// Instructions executed by a delivered handler (the delivery step's first
    /// handler instruction included) — exempt from the wrong-state windows.
    exempt: u64,
    first_wrong: Option<(u64, u32)>,
    last_wrong: Option<(u64, u32)>,
    sites: Vec<AuditSite>,
}

fn print_audit(a: &AuditReport) {
    let wrong = a.wrong_arm + a.wrong_thumb;
    println!("\n=== INSTRUCTION-SET AUDIT ========================================");
    println!("  executed     : {} instructions ({} stepped)", a.executed, a.ran);
    println!(
        "  undecoded    : {} word(s) skipped by lenient mode (data executed as code / missing encodings)",
        a.undecoded
    );
    println!(
        "  preemptions  : {} callback delivery(ies) preempted the decoded instruction",
        a.preemptions
    );
    println!(
        "                 ({} handler instruction(s) exempt — a delivery is a mode-state\n\
         \x20                save/restore, never a wrong-state window)",
        a.exempt
    );
    if wrong == 0 {
        println!("  wrong state  : 0 — every instruction executed in the state its encoder intended");
        println!("  verdict      : CLEAN (regression signal for mode-switch fixes)");
        return;
    }
    let pct = if a.executed == 0 {
        0.0
    } else {
        100.0 * wrong as f64 / a.executed as f64
    };
    println!(
        "  wrong state  : {wrong} of {} instructions ({pct:.1}%)",
        a.executed
    );
    println!(
        "                 arm-executing-thumb={}  thumb-executing-arm={}",
        a.wrong_arm, a.wrong_thumb
    );
    if let Some((step, pc)) = a.first_wrong {
        println!("  first wrong  : step {step} pc=0x{pc:08x}");
    }
    if let Some((step, pc)) = a.last_wrong {
        println!("  last wrong   : step {step} pc=0x{pc:08x}");
    }
    println!("  bad switches : {}", a.mismatches);
    for s in &a.sites {
        println!(
            "    step {:>6} pc=0x{:08x} {:<10} {} {}",
            s.steps,
            s.pc,
            fmt_word(s.word, s.thumb, s.wide),
            if s.thumb { "T" } else { "A" },
            s.hint
        );
        println!(
            "      encoding requires {} state, the core {}{} state",
            if s.expected_thumb { "thumb" } else { "arm" },
            if s.actual_thumb == s.expected_thumb {
                "was already in"
            } else {
                "stayed in"
            },
            match (s.actual_thumb, s.expected_thumb) {
                (false, true) => " arm",
                (true, false) => " thumb",
                _ => "",
            }
        );
    }
    println!(
        "  verdict      : THE CORE IS MIXING INSTRUCTION SETS — any pc=0 after this point can be\n\
         \x20                downstream of it; fix the switch above and expect this count to drop to 0."
    );
}


/// Smallest period that repeats to the end of `pcs`, with at least two full
/// cycles behind it. Returns `(period, complete_cycles)`.
fn detect_loop(pcs: &[u32]) -> Option<(usize, usize)> {
    let n = pcs.len();
    for p in 1..=n / 3 {
        let mut matched = 0usize;
        let mut i = n;
        while i > p {
            if pcs[i - 1] != pcs[i - 1 - p] {
                break;
            }
            matched += 1;
            i -= 1;
        }
        if matched >= 2 * p {
            return Some((p, matched / p));
        }
    }
    None
}

/// Where a non-faulting run ends up: a spin loop, a budget, or real progress.
///
/// A run that stops without a fault is the normal case now, and "4,000,000
/// instructions" says nothing on its own — it can mean the OS booted and is
/// idle, or that it is stuck on a device read that always returns 0. The loop
/// period is the difference between those two, so it belongs in the report.
fn print_wall(soc: &mut Soc, report: &prime_core::RunReport) {
    println!("\n=== WHERE THE RUN ENDED ==========================================");
    println!(
        "  stop        : {} at pc=0x{:08x} after {} instructions",
        match &report.stop {
            StopReason::Budget => "instruction budget reached (no fault)".to_string(),
            StopReason::Fault(f) => format!("fault: {f:?}"),
        },
        report.pc,
        report.steps
    );
    if let Some((pc, id)) = report.svc_last {
        println!("  last svc    : #0x{id:05x} from pc=0x{pc:08x}");
    }
    if !report.svc_by_id.is_empty() {
        let list: Vec<String> = report
            .svc_by_id
            .iter()
            .take(6)
            .map(|(id, n)| format!("#0x{id:05x} x{n}"))
            .collect();
        println!("  services    : {} retired  [{}]", report.svc_total, list.join(", "));
    }

    let tail = soc.cpu.tail.clone();
    let pcs: Vec<u32> = tail.iter().map(|(pc, _)| *pc).collect();
    match detect_loop(&pcs) {
        Some((period, cycles)) => {
            let start = pcs.len() - period;
            println!(
                "  verdict     : REPEATING PATTERN — the last {} instructions are {} complete cycle(s) of {}",
                pcs.len(),
                cycles,
                period
            );
            println!(
                "                (a caller that invokes the same routine twice looks like this too;
                                  the proof of a stuck run is re-running with a bigger --steps and
                                  seeing the same pc, service mix and MMIO set)"
            );
            println!("  loop body   :");
            let mut seen: Vec<u32> = Vec::new();
            for pc in &pcs[start..] {
                if seen.contains(pc) {
                    continue;
                }
                seen.push(*pc);
            }
            for pc in seen.iter().take(16) {
                let w32 = if in_image(soc, *pc) { soc.cpu.bus.read32(*pc) } else { 0 };
                let stored = tail
                    .iter()
                    .rev()
                    .find(|(p, _)| p == pc)
                    .map(|(_, s)| *s)
                    .unwrap_or(0);
                let thumb = w32 != stored;
                let (word, wide) = fetch(soc, *pc, thumb);
                let word = if word == 0 { stored } else { word };
                let d = decode(*pc, word, wide, thumb, &soc.cpu.r);
                println!(
                    "    0x{pc:08x} {:<10} {}  {}",
                    fmt_word(word, thumb, wide),
                    if thumb { "T" } else { "A" },
                    d.hint
                );
            }
            // What the loop is waiting on, if anything.
            let polls: Vec<String> = report
                .first_mmio
                .iter()
                .filter(|t| seen.contains(&t.pc))
                .take(6)
                .map(|t| format!("0x{:08x}@0x{:08x}", t.addr, t.pc))
                .collect();
            if !polls.is_empty() {
                println!("  loop polls  : {}", polls.join(", "));
            }
        }
        None => println!(
            "  verdict     : no loop in the last {} instructions — forward progress when the budget ran out",
            pcs.len()
        ),
    }
}

/// Print the synthesised initial stack frame (or say why there is none).
fn print_init_frame(report: &prime_core::RunReport) {
    println!("
=== INITIAL STACK FRAME ==========================================");
    match &report.init_frame {
        Some(f) => {
            println!(
                "  base      : 0x{:08x}   {} byte(s) reserved above the boot sp",
                f.base, f.bytes
            );
            println!("  veneer    : 0x{:08x}   Thumb 'movs r0,#0 ; bx lr'", f.veneer);
            for slot in &f.slots {
                println!(
                    "  0x{:08x} = 0x{:08x}   {}",
                    slot.addr, slot.value, slot.role
                );
            }
        }
        None => println!("  (not installed - --no-init-frame, or no room above the boot sp)"),
    }
}

fn print_sp_watch(soc: &Soc, report: &prime_core::RunReport) {
    println!("\n=== SP WATCH =====================================================");
    println!("  boot sp    : 0x{:08x}   DRAM 0x{:08x}..0x{:08x}",
        report.sp_boot,
        soc.cpu.bus.base,
        soc.cpu.bus.base.wrapping_add(soc.cpu.bus.ram.len() as u32));
    let names = ["usr/sys", "fiq", "irq", "svc", "abt", "und"];
    let stacks: Vec<String> = report
        .mode_stacks
        .iter()
        .enumerate()
        .map(|(i, v)| format!("{}={:#010x}", names[i], v))
        .collect();
    println!("  per-mode   : {}", stacks.join(" "));
    println!("  repairs    : {}", report.stack_repairs);
    if let Some(bad) = report.sp_first_bad {
        let (hint, wide) = sp_hint(soc, bad);
        println!(
            "  first bad  : step {} pc=0x{:08x} {} \"{}\"",
            bad.steps,
            bad.pc,
            if bad.thumb { format!("0x{:04x}", bad.opcode & 0xffff) } else { format!("0x{:08x}", bad.opcode) },
            hint
        );
        println!(
            "               sp 0x{:08x} -> 0x{:08x} (mode {}){}{}",
            bad.old,
            bad.raw,
            mode_name(bad.mode),
            if bad.raw == 0 {
                "   <-- NULL stack".to_string()
            } else if !soc.in_dram(bad.raw) {
                "   <-- outside DRAM".to_string()
            } else {
                String::new()
            },
            if bad.repaired_to != 0 {
                format!("   [guard installed 0x{:08x}]", bad.repaired_to)
            } else {
                String::new()
            }
        );
        let _ = wide;
        // If the writer was a load into sp, show where the value came from.
        let d = decode(bad.pc, bad.opcode, !bad.opcode_16, bad.thumb, &soc.cpu.r);
        let load_from = d.sp_addr.map(|a| (a, 4u8)).or(match d.mem {
            Some((a, size, true)) => Some((a, size)),
            _ => None,
        });
        if let Some((addr, size)) = load_from {
            println!(
                "               that instruction loads r13 from 0x{addr:08x} ({} byte(s))",
                size
            );
            match soc.cpu.bus.last_writer(addr) {
                Some((v, pc, _)) => println!(
                    "               last write to 0x{addr:08x}: pc=0x{pc:08x} -> 0x{v:08x}"
                ),
                None if addr < prime_core::bus::LOW_WINDOW => println!(
                    "               last write to 0x{addr:08x}: none — low-register slot still at its reset value 0"
                ),
                None => println!("               last write to 0x{addr:08x}: none recorded"),
            }
        }
        // The transition into the bad value is what matters: show the change
        // immediately before it too.
        if let Some(pos) = report.sp_watch.iter().position(|e| e.steps == bad.steps) {
            if pos > 0 {
                let prev = report.sp_watch[pos - 1];
                let (ph, _) = sp_hint(soc, prev);
                println!(
                    "  before     : step {} pc=0x{:08x} \"{}\"  sp 0x{:08x} -> 0x{:08x}",
                    prev.steps, prev.pc, ph, prev.old, prev.new
                );
            }
        }
    } else {
        println!("  first bad  : none — sp stayed inside DRAM the whole run");
    }
    let n = report.sp_watch.len();
    if n > 0 {
        println!("  last {n} r13 changes (oldest first):");
        for e in &report.sp_watch {
            let (hint, _) = sp_hint(soc, *e);
            let mark = if e.bad {
                "!"
            } else if e.exception {
                "x"
            } else {
                " "
            };
            println!(
                "   {mark} step {:>6} pc=0x{:08x} {:<10} {:<4} \"{}\" 0x{:08x} -> 0x{:08x}{}",
                e.steps,
                e.pc,
                if e.thumb {
                    format!("0x{:04x}", e.opcode & 0xffff)
                } else {
                    format!("0x{:08x}", e.opcode)
                },
                mode_name(e.mode),
                hint,
                e.old,
                e.raw,
                if e.repaired_to != 0 {
                    format!("  (guard -> 0x{:08x})", e.repaired_to)
                } else {
                    String::new()
                }
            );
        }
    }
}

fn mode_name(mode: u32) -> &'static str {
    match mode {
        0x10 => "usr",
        0x11 => "fiq",
        0x12 => "irq",
        0x13 => "svc",
        0x17 => "abt",
        0x1b => "und",
        0x1f => "sys",
        _ => "?",
    }
}

fn sp_hint(soc: &Soc, e: prime_core::soc::SpEvent) -> (String, bool) {
    let d = decode(e.pc, e.opcode, !e.opcode_16, e.thumb, &soc.cpu.r);
    (d.hint, !e.opcode_16)
}

fn print_tail(soc: &mut Soc, n: usize) {
    let tail = soc.cpu.tail.clone();
    let start = tail.len().saturating_sub(n);
    println!("\nlast {} instructions (oldest first):", tail.len() - start);
    for (pc, stored) in tail.iter().skip(start) {
        // `Cpu::tail` stores the *whole* word for ARM and the first halfword for
        // Thumb; recover the true width by re-reading memory.
        let w32 = if in_image(soc, *pc) { soc.cpu.bus.read32(*pc) } else { 0 };
        let thumb = w32 != *stored;
        let (word, wide) = fetch(soc, *pc, thumb);
        let word = if word == 0 { *stored } else { word };
        let d = decode(*pc, word, wide, thumb, &soc.cpu.r);
        println!(
            "  pc=0x{pc:08x} {:<10} {}  {}",
            fmt_word(word, thumb, wide),
            if thumb { "T" } else { "A" },
            d.hint
        );
    }
}

// ---------------------------------------------------------------------------
// Provenance pass: where did the pc value come from?
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct Def {
    steps: u64,
    pc: u32,
    word: u32,
    wide: bool,
    thumb: bool,
    hint: String,
    value: u32,
    mem: Option<(u32, u8, u32)>, // (addr, size, value read)
}

#[derive(Clone)]
struct Transfer {
    steps: u64,
    pc: u32,
    word: u32,
    wide: bool,
    thumb: bool,
    to: u32,
    hint: String,
    pc_src: Option<usize>,
    candidates: Vec<usize>,
    is_branch: bool,
    /// Memory operand of the transfer (a popped/branched-through pointer).
    mem: Option<(u32, u8)>,
}

#[derive(Clone)]
struct SvcEvent {
    steps: u64,
    pc: u32,
    number: u32,
    lr: u32,
    sp: u32,
    gate: bool,
    /// True when the call continued at the pushed return address (`pc -> lr`).
    returned: bool,
}

/// A branch that changed the instruction set the encoding did not ask for.
#[derive(Clone)]
struct ModeEvent {
    steps: u64,
    pc: u32,
    word: u32,
    wide: bool,
    thumb: bool,
    hint: String,
    expected_thumb: bool,
    actual_thumb: bool,
}

struct WhyReport {
    transfers: Vec<Transfer>,
    svcs: Vec<SvcEvent>,
    defs: [Option<Def>; 16],
    fault: Option<Fault>,
    steps: u64,
    gate_returns: u64,
    /// Last writes to sp, oldest first.
    sp_chain: Vec<Def>,
    /// First write that left sp outside the DRAM window.
    sp_first_bad: Option<Def>,
    /// Writes to the register named by `--watch`.
    watch: Vec<Def>,
    /// Mode transitions that disagree with the encoding.
    mode_bugs: Vec<ModeEvent>,
    /// sp at boot and the highest value ever seen.
    sp_boot: u32,
    sp_max: Option<Def>,
}

/// Is `addr` inside the modelled DRAM window?
fn in_ram(soc: &Soc, addr: u32) -> bool {
    let delta = addr.wrapping_sub(soc.cpu.bus.base) as usize;
    delta < soc.cpu.bus.ram.len()
}

fn is_gate_svc(soc: &mut Soc, pc: u32, thumb: bool) -> bool {
    if thumb || pc < 8 {
        return false;
    }
    let w = soc.cpu.bus.read32(pc);
    (w & 0x0f00_0000) == 0x0f00_0000
        && soc.cpu.bus.read32(pc - 8) == 0xe92d_0001
        && soc.cpu.bus.read32(pc - 4) == 0xe92d_4000
}

fn why_analysis(
    image: &[u8],
    max_steps: u64,
    lenient: bool,
    gates: bool,
    entry: Option<u32>,
    force_thumb: bool,
    watch_reg: Option<usize>,
    stack_guard: bool,
    zero_low: bool,
) -> Option<(Soc, WhyReport)> {
    let mut soc = Soc::boot(image).ok()?;
    soc.cpu.lenient = lenient;
    soc.besta_gates = gates;
    soc.stack_guard = stack_guard;
    soc.cpu.bus.low_reads_zero = zero_low;
    // The service layer may own the gate return; `--no-gates` takes it back so
    // the old "fall through into the next gate" behaviour can be reproduced.
    prime_core::svc::set_gate_return(gates);
    if let Some(e) = entry {
        soc.cpu.r[15] = e;
    }
    if force_thumb {
        soc.cpu.cpsr |= 1 << 5;
    }
    soc.cpu.bus.trace = true;
    let mut defs: [Option<Def>; 16] = Default::default();
    let mut transfers: VecDeque<Transfer> = VecDeque::new();
    let mut svcs: Vec<SvcEvent> = Vec::new();
    let mut sp_chain: VecDeque<Def> = VecDeque::new();
    let mut sp_first_bad: Option<Def> = None;
    let mut watch: VecDeque<Def> = VecDeque::new();
    let mut mode_bugs: Vec<ModeEvent> = Vec::new();
    let sp_boot = soc.cpu.r[13];
    let mut sp_max: Option<Def> = None;
    let mut fault = None;
    let mut steps = 0u64;
    while steps < max_steps {
        let thumb = soc.cpu.thumb();
        let pc = soc.cpu.r[15] & if thumb { !1u32 } else { !3u32 };
        let (word, wide) = fetch(&mut soc, pc, thumb);
        let d = decode(pc, word, wide, thumb, &soc.cpu.r);
        let pre = soc.cpu.r;
        let step_no = soc.cpu.instructions;
        let gate = d.svc.is_some() && is_gate_svc(&mut soc, pc, thumb);
        let svc_number = d.svc;
        match soc.step() {
            Ok(()) => {}
            Err(f) => {
                fault = Some(f);
                break;
            }
        }
        steps += 1;
        let post = soc.cpu.r;
        if let Some(n) = svc_number {
            if svcs.len() < 8 {
                // The gate's return address is the word it pushed (lr).
                let returned = post[15] == soc.cpu.bus.read32(pre[13]);
                svcs.push(SvcEvent {
                    steps: step_no,
                    pc,
                    number: n,
                    lr: pre[14],
                    sp: pre[13],
                    gate,
                    returned,
                });
            }
        }
        for reg in 0..15 {
            if post[reg] != pre[reg] {
                let mem = match d.mem {
                    Some((addr, size, true)) if d.load_rt == Some(reg) => Some((addr, size, post[reg])),
                    _ => None,
                };
                let def = Def {
                    steps: step_no,
                    pc,
                    word,
                    wide,
                    thumb,
                    hint: d.hint.clone(),
                    value: post[reg],
                    mem,
                };
                if reg == 13 {
                    if sp_chain.len() >= 8 {
                        sp_chain.pop_front();
                    }
                    sp_chain.push_back(def.clone());
                    // A stack pointer outside DRAM (or unaligned) is fatal.
                    if sp_first_bad.is_none()
                        && (!in_ram(&soc, post[13]) || post[13] & 3 != 0)
                    {
                        sp_first_bad = Some(def.clone());
                    }
                    let highest = sp_max.as_ref().map(|d| d.value).unwrap_or(sp_boot);
                    if post[13] > highest {
                        sp_max = Some(def.clone());
                    }
                }
                if let Some(w) = watch_reg {
                    if reg == w {
                        if watch.len() >= 64 {
                            watch.pop_front();
                        }
                        watch.push_back(def.clone());
                    }
                }
                defs[reg] = Some(def);
            }
        }
        if let Some(expected) = d.mode_after {
            let actual = soc.cpu.thumb();
            if expected != actual && mode_bugs.len() < 8 {
                mode_bugs.push(ModeEvent {
                    steps: step_no,
                    pc,
                    word,
                    wide,
                    thumb,
                    hint: d.hint.clone(),
                    expected_thumb: expected,
                    actual_thumb: actual,
                });
            }
        }
        let natural = pc.wrapping_add(if thumb { if wide { 4 } else { 2 } } else { 4 });
        if post[15] != natural {
            let target = post[15];
            let mut candidates = Vec::new();
            for reg in 0..15 {
                let v = pre[reg];
                if v == target || (v & !1) == target || (v & !3) == target {
                    candidates.push(reg);
                }
            }
            if transfers.len() >= 32 {
                transfers.pop_front();
            }
            transfers.push_back(Transfer {
                steps: step_no,
                pc,
                word,
                wide,
                to: target,
                hint: d.hint.clone(),
                pc_src: d.pc_src,
                candidates,
                is_branch: d.is_branch,
                thumb,
                mem: d.mem.map(|(a, sz, _)| (a, sz)).or(d.sp_addr.map(|a| (a, 4))),
            });
        }
    }
    if transfers.is_empty() && fault.is_none() {
        return None;
    }
    // Describe where a register came from, one hop deep.
    let mut resolved: [Option<Def>; 16] = Default::default();
    for r in 0..16 {
        resolved[r] = defs[r].clone();
    }
    let report = WhyReport {
        transfers: transfers.into_iter().collect(),
        svcs,
        defs: resolved,
        fault,
        steps,
        gate_returns: soc.gate_returns,
        sp_chain: sp_chain.into_iter().collect(),
        sp_first_bad,
        watch: watch.into_iter().collect(),
        mode_bugs,
        sp_boot,
        sp_max,
    };
    Some((soc, report))
}

fn describe_def(soc: &Soc, d: &Def) -> String {
    let mut out = format!(
        "step {} pc=0x{:08x} {:<10} \"{}\" -> 0x{:08x}",
        d.steps,
        d.pc,
        fmt_word(d.word, d.thumb, d.wide),
        d.hint,
        d.value
    );
    if let Some((addr, size, value)) = d.mem {
        out.push_str(&format!(
            "\n        read {} byte(s) from 0x{addr:08x} -> 0x{value:08x}",
            size
        ));
        match soc.cpu.bus.last_writer(addr) {
            Some((v, pc, sz)) => out.push_str(&format!(
                "\n        last writer of 0x{addr:08x}: pc=0x{pc:08x} wrote 0x{v:08x} ({sz} byte(s))"
            )),
            None => out.push_str(&format!(
                "\n        last writer of 0x{addr:08x}: none — address is at its reset value{}",
                if addr < prime_core::bus::LOW_WINDOW {
                    " (low-register slot, never written)"
                } else {
                    ""
                }
            )),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// main
// ---------------------------------------------------------------------------

fn main() {
    let mut args = env::args().skip(1);
    let mut path: Option<String> = None;
    let mut max_steps: u64 = 2_000_000;
    let mut trace: u64 = 0;
    let mut entry_override: Option<u32> = None;
    let mut force_thumb = false;
    let mut tail: Option<usize> = None;
    let mut trace_all = false;
    let mut lenient = false;
    let mut regs = false;
    let mut why = true;
    let mut gates = true;
    let mut watch_reg: Option<usize> = None;
    let mut stack_guard = true;
    let mut zero_low = false;
    let mut init_frame = true;
    let mut audit = true;
    let mut hle_report = false;
    let mut dump: Option<(u32, u32)> = None;
    let mut feed_path: Option<String> = None;
    let mut feed_write: Option<String> = None;
    // `--steps` when it was given: the flag, not the default, is what may
    // override a feed's recorded budget (`feed_budget`).
    let mut steps_flag: Option<u64> = None;
    let mut steps_per_tick: Option<u32> = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--steps" => {
                let v = args
                    .next()
                    .and_then(|v| v.parse::<u64>().ok())
                    .expect("--steps needs a number");
                steps_flag = Some(v);
                max_steps = v;
            }
            "--steps-per-tick" => {
                let v = args.next().expect("--steps-per-tick needs a number");
                steps_per_tick = Some(match parse_steps_per_tick(&v) {
                    Ok(n) => n,
                    Err(err) => {
                        eprintln!("{err}");
                        std::process::exit(2);
                    }
                });
            }
            "--trace" => {
                trace = args.next().and_then(|v| v.parse::<u64>().ok()).expect("--trace needs a number");
            }
            "--entry" => {
                let v = args.next().expect("--entry needs a hex address");
                entry_override =
                    Some(u32::from_str_radix(v.trim_start_matches("0x"), 16).expect("bad hex"));
            }
            "--thumb" => force_thumb = true,
            "--trace-all" => trace_all = true,
            "--lenient" => lenient = true,
            "--regs" => regs = true,
            "--why" => why = true,
            "--no-why" => why = false,
            "--no-gates" => gates = false,
            "--no-stack-guard" => stack_guard = false,
            "--zero-low" => zero_low = true,
            "--no-init-frame" => init_frame = false,
            "--no-audit" => audit = false,
            "--hle-report" => hle_report = true,
            "--gates" => gates = true,
            "--tail" => {
                tail = Some(args.next().and_then(|v| v.parse::<usize>().ok()).unwrap_or(32));
            }
            "--watch" => {
                let v = args.next().expect("--watch needs a register (sp, lr, pc or r0-r15)");
                watch_reg = Some(match v.to_ascii_lowercase().as_str() {
                    "sp" => 13,
                    "lr" => 14,
                    "pc" => 15,
                    other => {
                        let digits = other.trim_start_matches('r');
                        digits.parse::<usize>().expect("--watch expects sp, lr, pc or r0-r15")
                    }
                });
            }
            "--dump" => {
                let v = args.next().expect("--dump needs ADDR:LEN in hex");
                let (a, l) = v.split_once(':').expect("--dump expects ADDR:LEN");
                dump = Some((
                    u32::from_str_radix(a.trim_start_matches("0x"), 16).expect("bad hex addr"),
                    u32::from_str_radix(l.trim_start_matches("0x"), 16).expect("bad hex len"),
                ));
            }
            "--feed" => {
                feed_path = Some(args.next().expect("--feed needs a path"));
            }
            "--feed-write" => {
                feed_write = Some(args.next().expect("--feed-write needs a path"));
            }
            "--pack-disk" => {
                let dir = args.next().expect("--pack-disk needs a directory");
                let out = args.next().expect("--pack-disk needs an output path");
                let mut vfs = prime_core::Vfs::from_dir(std::path::Path::new(&dir))
                    .unwrap_or_else(|e| panic!("cannot read {dir}: {e}"));
                vfs.forget_settings();
                let archive = vfs.to_archive(None);
                fs::write(&out, &archive).unwrap_or_else(|e| panic!("cannot write {out}: {e}"));
                println!("disk   : {dir} -> {out} ({} bytes)", archive.len());
                return;
            }
            "-h" | "--help" => {
                println!(
                    "usage: prime-run <image> [--steps N] [--lenient] [--regs] [--no-why]\n\
                     \x20                [--tail N] [--trace N] [--trace-all] [--no-gates]\n\
                     \x20                [--watch REG] [--entry HEX] [--thumb] [--dump ADDR:LEN]\n\
                     \x20                [--hle-report] [--steps-per-tick N]\n\
                     \x20                [--feed PATH] [--feed-write PATH]\n\
                     \x20      prime-run --pack-disk DIR OUT"
                );
                return;
            }
            other => path = Some(other.to_string()),
        }
    }

    let path = path.expect("usage: prime-run <image> [--steps N]");
    let image = fs::read(&path).expect("cannot read image");

    // ---- replay feed ------------------------------------------------------
    // Recorded input, not a switch on the emulator: `--feed` replays a recorded
    // machine identity and `--feed-write` records the one this run used. Both
    // are no-ops without the flag, so an unflagged run prints exactly what it
    // always did and loads nothing.
    let mut feed = Feed::default_for_boot();
    let image_fnv = image_fingerprint(&image);
    feed.image_fnv = image_fnv;
    feed.steps = max_steps;
    if let Some(p) = &feed_path {
        let text = match fs::read_to_string(p) {
            Ok(text) => text,
            Err(err) => {
                eprintln!("cannot read feed {p}: {err}");
                std::process::exit(2);
            }
        };
        // The workspace half of the check is the *loaded* tree, hashed by the
        // one FNV both sides share, so a feed recorded against other disk
        // contents is refused before boot instead of replayed against the wrong
        // disk (review focus 5). Walking the host tree is this harness's job;
        // prime-core never does it while the machine runs.
        let workspace_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../workspace");
        let workspace_fnv = match Vfs::from_dir(&workspace_dir) {
            Ok(vfs) => vfs.fingerprint(),
            Err(err) => {
                eprintln!("cannot load workspace {}: {err}", workspace_dir.display());
                std::process::exit(2);
            }
        };
        let recorded = match Feed::decode_checked(&text, workspace_fnv) {
            Ok(recorded) => recorded,
            Err(err) => {
                eprintln!("feed refused: {err}");
                std::process::exit(2);
            }
        };
        // The rest of the recorded identity, refused through the same path: if
        // the feed pins another image, replaying this one is another machine.
        if let Err(err) = check_feed_image(&recorded, image_fnv) {
            eprintln!("feed refused: {err}");
            std::process::exit(2);
        }
        // The recorded budget is an input like the ratio: adopted when the flag
        // is absent, and an explicit override is called out, not silent.
        let (budget, note) = feed_budget(steps_flag, recorded.steps, max_steps);
        if let Some(note) = note {
            eprintln!("{note}");
        }
        max_steps = budget;
        feed = recorded;
        // The record this run writes back describes the run it performed.
        feed.steps = budget;
    }
    // The flag overrides the feed's ratio; either way the run records the ratio
    // it actually used (`--feed-write`), applied to the timer before the first
    // instruction below.
    if let Some(n) = steps_per_tick {
        feed.ticks_per_step = n;
    }

    let mut soc = match Soc::boot(&image) {
        Ok(soc) => soc,
        Err(err) => {
            eprintln!("load failed: {err}");
            std::process::exit(2);
        }
    };

    println!("image      : {path}");
    println!(
        "header     : total={} code_end=0x{:x} aux=0x{:x} version={}",
        soc.image.header_total,
        soc.image.header_code_end,
        soc.image.header_aux,
        soc.image.header_version
    );
    println!(
        "payload    : {} bytes at 0x{:08x} (from file offset 0x{:x})",
        soc.image.payload_len, soc.image.load_base, soc.image.payload_offset
    );
    soc.cpu.lenient = lenient;
    soc.besta_gates = gates;
    soc.stack_guard = stack_guard;
    soc.cpu.bus.low_reads_zero = zero_low;
    // The service layer may own the gate return; `--no-gates` takes it back so
    // the old "fall through into the next gate" behaviour can be reproduced.
    prime_core::svc::set_gate_return(gates);
    // Before the first instruction: synthesise the process frame Linux would
    // have handed the firmware, so the callback slot is not a bare boot sp.
    soc.init_frame = init_frame;
    soc.install_init_frame();
    if let Some(e) = entry_override {
        soc.cpu.r[15] = e;
    }
    if force_thumb {
        soc.cpu.cpsr |= 1 << 5;
    }
    println!(
        "entry      : 0x{:08x} ({})   besta-gates={}",
        soc.cpu.r[15],
        if soc.cpu.thumb() { "thumb" } else { "arm" },
        gates
    );
    println!();

    // The feed is the run's *input*, so it is pushed into the service layer and
    // the timer block before the first instruction, and reported only when a
    // flag asked for it: an unflagged run prints exactly what it printed before.
    feed.apply_to_svc();
    // The ratio is time, and time is the timer block's: 80 instructions per
    // tick in a default run, the feed's recorded value on `--feed`, and the
    // flag's when `--steps-per-tick` says otherwise.
    soc.cpu.bus.timer.set_steps_per_tick(feed.ticks_per_step);
    if let Some(p) = &feed_path {
        println!(
            "feed       : {p} (version {FEED_VERSION}, {} key events, workspace 0x{:016x})",
            feed.keys.len(),
            feed.workspace_fnv
        );
    }
    if let Some(p) = &feed_write {
        let text = feed.encode();
        if let Err(err) = fs::write(p, &text) {
            eprintln!("cannot write feed {p}: {err}");
            std::process::exit(2);
        }
        println!("feed-write : {p} ({} bytes)", text.len());
    }

    if let Some((addr, len)) = dump {
        dump_memory(&mut soc, addr, len);
        return;
    }

    if trace > 0 {
        println!("trace (first {trace} instructions):");
        for _ in 0..trace {
            let pc = soc.cpu.r[15];
            let thumb = soc.cpu.thumb();
            let mask = if thumb { !1u32 } else { !3u32 };
            let (word, wide) = fetch(&mut soc, pc & mask, thumb);
            let d = decode(pc, word, wide, thumb, &soc.cpu.r);
            let r = soc.cpu.r;
            println!(
                "  {}{} pc=0x{pc:08x} {:>10}  {:<28} r0=0x{:08x} r1=0x{:08x} sp=0x{:08x} lr=0x{:08x}",
                if thumb { "T" } else { "A" },
                if wide || !thumb { " " } else { "16" },
                fmt_word(word, thumb, wide),
                d.hint,
                r[0],
                r[1],
                r[13],
                r[14]
            );
            if soc.step().is_err() {
                println!("  stopped");
                break;
            }
        }
        println!();
        soc.cpu.instructions = 0;
    }

    let mut full: Vec<(u32, u32)> = Vec::new();
    let mut splat_fault: Option<Fault> = None;
    let report = if trace_all {
        let mut steps = 0u64;
        while steps < max_steps {
            let pc = soc.cpu.r[15];
            let thumb = soc.cpu.thumb();
            let mask = if thumb { !1u32 } else { !3u32 };
            let (word, _wide) = fetch(&mut soc, pc & mask, thumb);
            full.push((pc, word));
            match soc.step() {
                Ok(()) => {}
                Err(f) => {
                    splat_fault = Some(f);
                    break;
                }
            }
            steps += 1;
        }
        let mut rep = soc.run(0);
        if let Some(f) = &splat_fault {
            rep.snapshot = Some(soc.snapshot_for(f));
            rep.steps = soc.cpu.instructions;
            rep.pc = soc.cpu.r[15];
            rep.stop = StopReason::Fault(f.clone());
        }
        rep
    } else {
        soc.run(max_steps)
    };

    if trace_all {
        if let Ok(mut f) = std::fs::File::create("analysis-trace.txt") {
            use std::io::Write;
            for (pc, op) in &full {
                let _ = writeln!(f, "{pc:08x} {op:08x}");
            }
        }
        println!("trace written: {} instructions -> analysis-trace.txt", full.len());
    }

    println!("instructions: {}", report.steps);
    println!(
        "pc          : 0x{:08x} ({})",
        report.pc,
        if report.thumb { "thumb" } else { "arm" }
    );
    let hot = match report.svc_by_id.first() {
        Some((id, n)) => format!(
            "   busiest svc #0x{id:05x} x{n} ({} of all calls)",
            if report.svc_total > 0 {
                format!("{:.0}%", 100.0 * *n as f64 / report.svc_total as f64)
            } else {
                "0%".into()
            }
        ),
        None => String::new(),
    };
    println!(
        "svc         : {} retired ({} distinct){}, {} frames torn down by this driver",
        report.svc_total,
        report.svc_by_id.len(),
        hot,
        report.gate_returns
    );
    println!(
        "mmio        : {} reads, {} writes, {} distinct unmapped addresses",
        report.mmio_reads,
        report.mmio_writes,
        report.unmapped.len()
    );
    println!(
        "low regs    : {} reads, {} writes, {} slots touched{}",
        soc.cpu.bus.low_reads,
        soc.cpu.bus.low_writes,
        report.low_regs.len(),
        if zero_low { "   [--zero-low: reads forced to 0]" } else { "" }
    );
    match &report.stop {
        StopReason::Budget => println!("stop        : instruction budget reached"),
        StopReason::Fault(prime_core::Fault::Unimplemented { pc, opcode, thumb, note }) => {
            println!("stop        : unimplemented {note}");
            println!(
                "              pc=0x{pc:08x} opcode=0x{opcode:08x} {}",
                if *thumb { "thumb" } else { "arm" }
            );
        }
        StopReason::Fault(prime_core::Fault::LeftImage { pc, reason }) => {
            println!("stop        : left image at 0x{pc:08x} ({reason})");
        }
    }
    if let Some((mode, vector)) = report.last_exception {
        println!("exception   : mode 0x{mode:02x} -> 0x{vector:08x}");
    }

    let faulted = matches!(report.stop, StopReason::Fault(_));
    if (faulted || regs) && report.snapshot.is_some() {
        let snap = report.snapshot.clone().unwrap();
        println!();
        print_snapshot(
            &soc,
            &snap,
            if faulted {
                "=== FAULT SNAPSHOT ==============================================="
            } else {
                "=== REGISTER SNAPSHOT ============================================"
            },
            &report.stop,
        );
    }

    // Every run says where it ended, fault or not: a budget stop is a wall too.
    print_wall(&mut soc, &report);

    if faulted || regs {
        print_init_frame(&report);
        print_sp_watch(&soc, &report);
    }
    // The audit is the decoder's regression signal, so it reports on every run
    // (one line) and in full when someone is looking at a fault by hand.
    if audit {
        if let Some(audit) = audit_pass(
            &image,
            max_steps,
            lenient,
            gates,
            stack_guard,
            zero_low,
            entry_override,
            force_thumb,
        ) {
            print_audit(&audit);
        }
    }

    // ---- why -----------------------------------------------------------------
    if faulted && why {
        if let Some((why_soc, w)) =
            why_analysis(
                &image,
                max_steps,
                lenient,
                gates,
                entry_override,
                force_thumb,
                watch_reg,
                stack_guard,
                zero_low,
            )
        {
            println!("\n=== WHY ==========================================================");
            println!(
                "re-ran {} instructions deterministically; {} control transfers, {} BESTA gate returns",
                w.steps,
                w.transfers.len(),
                w.gate_returns
            );
            if w.fault.is_none() {
                println!("(no fault reproduced on the reasoning pass — budget ended first)");
            }
            for t in w.transfers.iter().rev().take(6).rev() {
                println!(
                    "  step {:>6} pc=0x{:08x} {:<10} {} {:<32} -> 0x{:08x}{}",
                    t.steps,
                    t.pc,
                    fmt_word(t.word, t.thumb, t.wide),
                    if t.thumb { "T" } else { "A" },
                    t.hint,
                    t.to,
                    if t.is_branch { "" } else { "   <-- NOT a branch encoding" }
                );
                // A transfer taken through memory came from a pointer slot:
                // name the slot and who filled it.
                if let Some((addr, size)) = t.mem {
                    let who = match why_soc.cpu.bus.last_writer(addr) {
                        Some((v, wpc, _)) => format!("written by pc=0x{wpc:08x} -> 0x{v:08x}"),
                        None => "never written (reset value)".to_string(),
                    };
                    println!("           ^ read {size} byte(s) from [0x{addr:08x}]: {who}");
                }
            }
            if let Some(last) = w.transfers.last() {
                if last.to == report.pc || report.pc == 0 {
                    println!("\n  the last transfer is the one that set pc=0x{:08x}:", last.to);
                    println!("    instruction : {}", last.hint);
                    if !last.is_branch {
                        println!("    ! the encoder above is a data/load instruction, so the core");
                        println!("      mis-decoded it as a control transfer.");
                    }
                    if let Some((addr, size)) = last.mem {
                        println!("    pointer read: [0x{addr:08x}] ({size} byte(s))");
                        match why_soc.cpu.bus.last_writer(addr) {
                            Some((v, pc, _)) => println!(
                                "    written by  : pc=0x{pc:08x} -> 0x{v:08x}   (that is the value the branch used)"
                            ),
                            None => println!(
                                "    written by  : nobody — the slot still holds its reset value 0"
                            ),
                        }
                    }
                    if let Some(src) = last.pc_src {
                        println!("    source      : r{src}");
                        match &w.defs[src] {
                            Some(d) => println!("    defined at  : {}", describe_def(&why_soc, d)),
                            None => println!(
                                "    defined at  : never written — r{src} is still the power-on value 0"
                            ),
                        }
                    }
                    if !last.candidates.is_empty() {
                        let names: Vec<String> = last
                            .candidates
                            .iter()
                            .map(|r| format!("r{r}=0x{:08x}", if let Some(d) = &w.defs[*r] { d.value } else { 0 }))
                            .collect();
                        println!("    candidates  : {}", names.join(" "));
                        for r in &last.candidates {
                            match &w.defs[*r] {
                                Some(d) => println!("      r{r} <- {}", describe_def(&why_soc, d)),
                                None => println!(
                                    "      r{r} <- never written (power-on 0)"
                                ),
                            }
                        }
                    }
                }
            }
            if !w.mode_bugs.is_empty() {
                println!("\n  instruction-set audit: branches that entered the wrong state");
                for m in &w.mode_bugs {
                    println!(
                        "    step {:>6} pc=0x{:08x} {:<10} {} {}",
                        m.steps,
                        m.pc,
                        fmt_word(m.word, m.thumb, m.wide),
                        if m.thumb { "T" } else { "A" },
                        m.hint
                    );
                    println!(
                        "      encoding requires {} state, the core stayed in {} state",
                        if m.expected_thumb { "thumb" } else { "arm" },
                        if m.actual_thumb { "thumb" } else { "arm" }
                    );
                }
            }
            if let Some(top) = &w.sp_max {
                println!(
                    "
  stack depth: boot sp=0x{:08x}, highest sp=0x{:08x}{}",
                    w.sp_boot,
                    top.value,
                    if top.value > w.sp_boot && in_ram(&why_soc, top.value) {
                        "  <-- above the boot stack top: the frame accounting is unbalanced"
                    } else if !in_ram(&why_soc, top.value) {
                        "  <-- outside DRAM: a pop/frame ran off the stack"
                    } else {
                        ""
                    }
                );
                println!("    {}", describe_def(&why_soc, top));
            }
            if let Some(bad) = &w.sp_first_bad {
                println!("\n  stack: sp first left the DRAM window here:");
                println!("    {}", describe_def(&why_soc, bad));
                println!("  writes to sp up to that point (oldest first):");
                for d in &w.sp_chain {
                    println!("    {}", describe_def(&why_soc, d));
                }
            }
            if !w.watch.is_empty() {
                println!("\n  watched register writes (last {}):", w.watch.len());
                for d in &w.watch {
                    println!("    {}", describe_def(&why_soc, d));
                }
            }
            if !w.svcs.is_empty() {
                println!("\n  service calls before the fault (first {}):", w.svcs.len());
                for s in &w.svcs {
                    println!(
                        "    step {:>6} svc #0x{:06x} at pc=0x{:08x} lr=0x{:08x} sp=0x{:08x}{}",
                        s.steps,
                        s.number,
                        s.pc,
                        s.lr,
                        s.sp,
                        match (s.gate, s.returned) {
                            (true, true) => "   [BESTA gate, returned to lr]",
                            (true, false) => "   [BESTA gate, DID NOT return to lr]",
                            _ => "",
                        }
                    );
                }
                let returned = w.svcs.iter().filter(|s| s.returned).count();
                if returned == w.svcs.len() {
                    println!(
                        "    {returned} of {} returned to the caller (pc <- the pushed lr): the BESTA gate ABI is modelled",
                        w.svcs.len()
                    );
                } else {
                    println!(
                        "    NOTE: only {returned} of {} returned to the caller — the rest fell through to pc+4,\n\
                         \x20         i.e. straight into the next gate (pre-fix behaviour).",
                        w.svcs.len()
                    );
                }
            }
        }
    }

    if lenient && !soc.cpu.skipped.is_empty() {
        println!("\nskipped {} undecoded Thumb-2 words (first 10):", soc.cpu.skipped.len());
        for (pc, op) in soc.cpu.skipped.iter().take(10) {
            let d = decode(*pc, *op, true, true, &soc.cpu.r);
            println!("  pc=0x{pc:08x} op=0x{op:08x}  {}", d.hint);
        }
    }

    if !report.gate_log.is_empty() {
        println!("\nBESTA gate returns (first {}):", report.gate_log.len().min(8));
        for (svc, ret, sp) in report.gate_log.iter().take(8) {
            println!("  svc at 0x{svc:08x}  returned to 0x{ret:08x}  (sp was 0x{sp:08x})");
        }
    }

    if !soc.cpu.svc_calls.is_empty() && report.gate_returns == 0 {
        println!("\nBESTA service calls ({}):", soc.cpu.svc_calls.len());
        for (pc, n) in soc.cpu.svc_calls.iter().take(12) {
            println!("  svc 0x{n:06x} from pc=0x{pc:08x}");
        }
    }

    let tail_n = tail.unwrap_or(if faulted { 16 } else { 0 });
    if tail_n > 0 {
        print_tail(&mut soc, tail_n);
    }

    if !report.low_regs.is_empty() {
        println!("\nlow-address register file ({} slots touched):", report.low_regs.len());
        for (addr, slot) in report.low_regs.iter().take(24) {
            println!(
                "  0x{addr:04x} = 0x{:08x}  reads={} writes={} last_writer_pc=0x{:08x} last_reader_pc=0x{:08x}{}",
                slot.value,
                slot.reads,
                slot.writes,
                slot.last_writer_pc,
                slot.last_reader_pc,
                if slot.written { "" } else { "  [never written]" }
            );
        }
        if !report.low_orphan_reads.is_empty() {
            let list: Vec<String> =
                report.low_orphan_reads.iter().map(|a| format!("0x{a:04x}")).collect();
            println!("  read before ever written (returned 0): {}", list.join(", "));
        }
    }

    if !report.device_writes.is_empty() {
        println!(
            "\ndevice writes ({} kept):",
            report.device_writes.len()
        );
        for (addr, size, pc, value) in report.device_writes.iter().take(16) {
            println!(
                "  0x{addr:08x}  {} = 0x{value:08x}  from pc 0x{pc:08x}",
                match size {
                    1 => "u8 ",
                    2 => "u16",
                    _ => "u32",
                }
            );
        }
    }
    if report.device_writes.is_empty() && report.mmio_writes > 0 {
        println!("\ndevice writes: none kept (all writes hit addresses already read)");
    }

    if !report.unmapped.is_empty() {        // Hundreds of consecutive words are the normal shape (register blocks,
        // framebuffer windows), so collapse to runs: an unmapped list you cannot
        // read is not instrumentation.
        let mut runs: Vec<(u32, u32)> = Vec::new();
        for &a in &report.unmapped {
            match runs.last_mut() {
                Some(last) if a == last.1.wrapping_add(4) => last.1 = a,
                _ => runs.push((a, a)),
            }
        }
        println!(
            "\nunmapped (MMIO, reads return 0): {} address(es) in {} run(s)",
            report.unmapped.len(),
            runs.len()
        );
        for (lo, hi) in runs.iter().take(40) {
            if lo == hi {
                println!("  0x{lo:08x}                (1 word)");
            } else {
                println!("  0x{lo:08x}..0x{hi:08x}  ({} words)", (hi - lo) / 4 + 1);
            }
        }
        if runs.len() > 40 {
            println!("  ... {} more run(s)", runs.len() - 40);
        }
    }

    if !report.first_mmio.is_empty() {
        // Writes first: "does the firmware touch the LCD yet?" is the question
        // the renderer asks, and a read-dominated list hides the answer.
        println!("\nfirst MMIO touches (writes first):");
        let writes = report.first_mmio.iter().filter(|t| t.write);
        let reads = report.first_mmio.iter().filter(|t| !t.write);
        for t in writes.take(16).chain(reads.take(16)) {
            println!(
                "  0x{:08x}  {} {}  from pc 0x{:08x}",
                t.addr,
                if t.write { "write" } else { "read " },
                match t.size {
                    1 => "u8 ",
                    2 => "u16",
                    _ => "u32",
                },
                t.pc
            );
        }
    }

    if !report.cp15.is_empty() {
        println!("\nCP15 writes (first {}):", report.cp15.len().min(16));
        for (op1, crn, crm, op2, value, pc) in report.cp15.iter().take(16) {
            println!("  p15,{op1},r*,c{crn},c{crm},{op2} <- 0x{value:08x}   pc 0x{pc:08x}");
        }
    }

    // ---- hle service census ------------------------------------------------
    // Off by default: the run report above stays byte-identical without the
    // flag, and this table is what the plan's parity gate argues from.
    if hle_report {
        println!("\n=== HLE SERVICE CENSUS ===========================================");
        print!("{}", prime_core::svc::census_report());
    }
}

// ---------------------------------------------------------------------------
// Feed replay: the CLI's half of the identity rules, as pure functions
// ---------------------------------------------------------------------------

/// Refuse a feed recorded against another image — the same rule, and the same
/// refusal path, as `Feed::decode_checked`'s workspace check.
///
/// `0` means "any image": a feed that does not pin one replays anywhere.
/// Anything else must be the [`image_fingerprint`] of the bytes this run boots,
/// because the recording is only meaningful against the firmware that produced
/// it (spec §8.8). A pure function so the rule is tested like the decoder's,
/// not through a boot.
fn check_feed_image(feed: &Feed, image_fnv: u64) -> Result<(), String> {
    if feed.image_fnv != 0 && feed.image_fnv != image_fnv {
        return Err(format!(
            "feed was recorded against image 0x{:016x}, but this run boots 0x{:016x}",
            feed.image_fnv, image_fnv
        ));
    }
    Ok(())
}

/// The step budget a `--feed` run gets, and the line to print when the record
/// and the flags disagree.
///
/// * `--steps` absent, record nonzero: **adopt** the recording — a replay must
///   replay the run, not the harness default (P1's review left this open).
/// * `--steps` given over a different nonzero record: honour the flag and say
///   so, because a replay at another budget is a different run and its report
///   must not be read as the recorded one.
/// * record `0` ("no budget recorded") or equal values: nothing to add.
fn feed_budget(
    steps_flag: Option<u64>,
    recorded: u64,
    harness_default: u64,
) -> (u64, Option<String>) {
    match (steps_flag, recorded) {
        (None, recorded) if recorded != 0 => (
            recorded,
            Some(format!("--feed adopts the recorded budget: {recorded} steps")),
        ),
        (Some(given), recorded) if recorded != 0 && given != recorded => (
            given,
            Some(format!(
                "warning: --steps {given} overrides the feed's recorded budget of {recorded} steps"
            )),
        ),
        _ => (steps_flag.unwrap_or(harness_default), None),
    }
}

/// Parse `--steps-per-tick N`: executed instructions per timer tick, at least 1.
///
/// Zero is refused rather than clamped: a zero ratio stops the clock while the
/// start bit still claims it runs (`timer::TimerBlock::set_steps_per_tick`
/// asserts exactly this), and a run that silently used another ratio than the
/// one recorded is the failure the feed exists to prevent.
fn parse_steps_per_tick(text: &str) -> Result<u32, String> {
    match text.trim().parse::<u32>() {
        Ok(n) if n >= 1 => Ok(n),
        Ok(_) => Err("--steps-per-tick must be at least 1 instruction per tick".to_string()),
        Err(_) => Err(format!("--steps-per-tick needs an integer, got {text:?}")),
    }
}

fn dump_memory(soc: &mut Soc, addr: u32, len: u32) {
    let mut a = addr;
    let end = addr.wrapping_add(len);
    println!("memory dump 0x{addr:08x}..0x{end:08x} (region per line):");
    while a < end {
        let mut bytes = Vec::new();
        let n = 16.min((end - a) as usize);
        for k in 0..n as u32 {
            let v = soc.cpu.bus.read8(a.wrapping_add(k));
            bytes.push(v as u8);
        }
        let region = if a < prime_core::bus::LOW_WINDOW {
            "low"
        } else if in_image(soc, a) {
            "image"
        } else if (a.wrapping_sub(soc.cpu.bus.base) as usize) < soc.cpu.bus.ram.len() {
            "ram"
        } else {
            "mmio"
        };
        let ascii: String = bytes
            .iter()
            .map(|b| if b.is_ascii_graphic() { *b as char } else { '.' })
            .collect();
        let hexs: Vec<String> = bytes.iter().map(|b| format!("{b:02x}")).collect();
        println!("  0x{a:08x}  {:<48} |{ascii}|  [{region}]", hexs.join(" "));
        a = a.wrapping_add(n as u32);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arm_test_ops_print_rn_not_rd() {
        let r = [0u32; 16];
        // 0xe3510000: cmp r1, #0 — Rn = r1 (bits 19-16); Rd = 0 is SBZ.
        // The unfixed formatter printed "cmp r0,#0x0" for this word.
        assert_eq!(decode_arm(0, 0xe351_0000, &r).hint, "cmp r1,#0x0");
        // Contrast: cmp r0, #0 really encodes Rn = r0 — same string the bug
        // printed for the word above, so this assertion alone cannot catch it.
        assert_eq!(decode_arm(0, 0xe350_0000, &r).hint, "cmp r0,#0x0");
    }

    #[test]
    fn thumb_format2_reads_register_from_bits_10_8() {
        let r = [0u32; 16];
        // 0x2b10: cmp r3, #0x10 — format 2 (001 op Rd imm8) encodes Rd in
        // bits 10:8. 0x2b10 & 7 == 0, so the unfixed formatter (which used
        // the immediate's low three bits) printed "cmp r0,#0x10".
        assert_eq!(decode_thumb16(0, 0x2b10, &r).hint, "cmp r3,#0x10");
    }

    // ---- Task 5: the feed's replay semantics, as pure functions ------------

    #[test]
    fn steps_per_tick_parses_and_refuses_zero() {
        assert_eq!(parse_steps_per_tick("80"), Ok(80));
        assert_eq!(parse_steps_per_tick("1"), Ok(1), "one instruction per tick is legal");
        assert!(parse_steps_per_tick("0").is_err(), "a zero ratio stops the clock");
        assert!(parse_steps_per_tick("eighty").is_err());
        assert!(parse_steps_per_tick("-5").is_err());
    }

    #[test]
    fn a_feed_recorded_against_another_image_is_refused() {
        let mut feed = Feed::default_for_boot();
        feed.image_fnv = 0xdead_beef;
        let err = check_feed_image(&feed, 0x1234_5678).unwrap_err();
        assert!(err.contains("image"), "the refusal names the image: {err}");
        assert!(check_feed_image(&feed, 0xdead_beef).is_ok(),
            "the recorded image replays");
        feed.image_fnv = 0;
        assert!(check_feed_image(&feed, 0x1234_5678).is_ok(),
            "0 is 'any image', so an unpinned feed still replays");
    }

    #[test]
    fn the_recorded_budget_is_adopted_unless_steps_overrides_it() {
        // No --steps: the recording is the run's input, and the harness says so.
        let (steps, note) = feed_budget(None, 500_000, 2_000_000);
        assert_eq!(steps, 500_000, "the recorded budget is adopted");
        assert!(note.unwrap().contains("adopts"), "and printed");
        // No --steps and no record (0 = "not recorded"): the harness default.
        assert_eq!(feed_budget(None, 0, 2_000_000), (2_000_000, None));
        // An explicit --steps over a recorded budget wins, but is called out:
        // a replay at another budget is a different run.
        let (steps, note) = feed_budget(Some(1000), 500_000, 2_000_000);
        assert_eq!(steps, 1000);
        assert!(note.unwrap().contains("overrides"));
        // Same budget, or an unrecorded one: nothing to say.
        assert_eq!(feed_budget(Some(500_000), 500_000, 2_000_000), (500_000, None));
        assert_eq!(feed_budget(Some(1000), 0, 2_000_000), (1000, None));
    }

    // ---- Task 3: the audit's callback-delivery boundary --------------------
    //
    // The instruction-set audit classified "state after the step" against "mode
    // the decoded instruction demanded". A timer callback is delivered at
    // `Soc::step`'s **entry** (`docs/evidence/2026-12-06-p2-time-delivery.md`,
    // "One instruction-set-audit caveat"): a delivery preempted a Thumb `blx`
    // at step 746,848, the ISR entered ARM state at `0x306073d0`, and the audit
    // read the ISR's own ~100 ARM instructions as a wrong-state window
    // (`arm-executing-thumb=101`). The delivery boundary is a legitimate
    // mode-state save/restore, so the walk must not classify it — while a
    // genuine wrong switch still opens the window.
    //
    // The tests below drive that boundary deterministically with the
    // `tests/callback.rs` machinery (arm the timer with reload 1 at 80
    // steps/tick: the cycle completes during step 160, so step 161's entry
    // delivers) and then hand the prepared machine to [`audit_walk`] with the
    // interrupted flow parked on a Thumb `blx`.

    /// Serialises the tests that seed the service layer: the timer handler and
    /// its irq mask are process-global (`prime_core::svc`), so two boots must
    /// not interleave.
    static AUDIT_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// `SDKLIB_InterruptInitialize` = 0x1001e (`refs/primeshim/tools/interruptmap.txt:31`).
    const INTERRUPT_INITIALIZE: u32 = 0x1001e;

    /// The firmware fixture every prime-core test boots; absent → skip-print.
    fn firmware_image() -> Option<Vec<u8>> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../firmware/armfir-2025-15270.elf");
        match fs::read(&path) {
            Ok(bytes) => Some(bytes),
            Err(err) => {
                eprintln!("skipping: cannot read {}: {err}", path.display());
                None
            }
        }
    }

    /// DRAM scratch, the prime-core tests' layout (`tests/support/mod.rs`):
    /// `base + 0x8000 + 0x40 * slot`. The slots sit inside the loaded image, so
    /// the audit's own `fetch` decodes what a test writes there.
    fn scratch(soc: &Soc, slot: u32) -> u32 {
        soc.cpu.bus.base + 0x8000 + 0x40 * slot
    }

    /// Read a guest word through the DRAM vec (the callback tests' `peek32`):
    /// reading back what the guest wrote must not create device traffic.
    fn peek32(soc: &Soc, addr: u32) -> u32 {
        let off = (addr - soc.cpu.bus.base) as usize;
        let b = &soc.cpu.bus.ram[off..off + 4];
        u32::from_le_bytes([b[0], b[1], b[2], b[3]])
    }

    /// Read a guest halfword through the DRAM vec (the `peek32` sibling), for
    /// the Thumb words a test writes.
    fn peek16(soc: &Soc, addr: u32) -> u32 {
        let off = (addr - soc.cpu.bus.base) as usize;
        let b = &soc.cpu.bus.ram[off..off + 2];
        u32::from(u16::from_le_bytes([b[0], b[1]]))
    }

    /// Call service `number` through `svc::dispatch` with `r0..r3` set (the
    /// prime-core tests' `call`: pc 0 is below the dispatcher's veneer guard, so
    /// the caller keeps control of the machine).
    fn call(soc: &mut Soc, number: u32, args: [u32; 4]) -> u32 {
        soc.cpu.r[0] = args[0];
        soc.cpu.r[1] = args[1];
        soc.cpu.r[2] = args[2];
        soc.cpu.r[3] = args[3];
        soc.cpu.r[13] = scratch(soc, 15);
        prime_core::svc::dispatch(&mut soc.cpu, 0, number)
    }

    /// Write the ARM handler stub `*marker = 1 ; return through lr`
    /// (`tests/callback.rs`'s `write_stub`, verbatim):
    ///
    /// ```text
    /// e59f0008  ldr r0,[pc,#8]
    /// e3a01001  mov r1,#1
    /// e5801000  str r1,[r0]
    /// e1a0f00e  mov pc,lr        ; -> TIMER_CALLBACK_RETURN
    /// <marker address>
    /// ```
    fn write_arm_stub(soc: &mut Soc, slot: u32, marker_slot: u32) -> u32 {
        let stub = scratch(soc, slot);
        let marker = scratch(soc, marker_slot);
        for (i, word) in [
            0xe59f_0008u32,
            0xe3a0_1001,
            0xe580_1000,
            0xe1a0_f00e,
            marker,
        ]
        .iter()
        .enumerate()
        {
            soc.cpu.bus.write32(stub + 4 * i as u32, *word);
        }
        stub
    }

    /// Write the Thumb stub `*r0 = 1 ; spin` — the interruption's own flow, so
    /// a written marker proves the preempted instruction resumed and ran:
    ///
    /// ```text
    /// 2201  movs r2,#1
    /// 6002  str  r2,[r0]
    /// e7fe  b    .
    /// ```
    fn write_thumb_marker_stub(soc: &mut Soc, slot: u32) -> u32 {
        let stub = scratch(soc, slot);
        for (i, hw) in [0x2201u32, 0x6002, 0xe7fe].iter().enumerate() {
            soc.cpu.bus.write16(stub + 2 * i as u32, *hw);
        }
        stub
    }

    /// Register the timer's irq without moving the boot: the direct call
    /// clobbers the guest registers (`sp` included), so the machine is saved
    /// around it (`tests/callback.rs`'s `register_handler`).
    fn register_timer_handler(soc: &mut Soc, handler: u32) {
        let saved_r = soc.cpu.r;
        let saved_cpsr = soc.cpu.cpsr;
        let ret = call(
            soc,
            INTERRUPT_INITIALIZE,
            [prime_core::timer::TIMER_IRQ, 0, handler, 0],
        );
        assert_eq!(ret, 1, "InterruptInitialize answers true (refs/primeshim/src/timer.c:175)");
        soc.cpu.r = saved_r;
        soc.cpu.cpsr = saved_cpsr;
    }

    /// Arm timer4 with `reload`, auto-reload on — the firmware's own two-TCON
    /// write sequence (`tests/callback.rs`'s `arm`).
    fn arm_timer(soc: &mut Soc, reload: u32) {
        use prime_core::timer::{
            BASE, TCON, TCON_AUTO_RELOAD, TCON_MANUAL_UPDATE, TCON_START, TCNTB4,
        };
        soc.cpu.bus.write32(BASE + TCNTB4, reload);
        soc.cpu.bus.write32(BASE + TCON, TCON_AUTO_RELOAD | TCON_MANUAL_UPDATE);
        soc.cpu.bus.write32(BASE + TCON, TCON_AUTO_RELOAD | TCON_START);
    }

    /// What the delivery test seeds and then reads back.
    struct Delivery {
        /// Address of the preempted `blx r4`.
        blx: u32,
        /// The handler's marker (written by the ARM ISR).
        isr_marker: u32,
        /// The interrupted flow's marker (written by the Thumb target the
        /// `blx` branches to, so it proves the preempted instruction resumed).
        flow_marker: u32,
    }

    /// Prepare a machine whose very next step is a callback delivery that
    /// preempts a mode-switching instruction.
    ///
    /// * the timer is armed with reload 1 at 80 steps/tick and runs 160 steps:
    ///   the cycle completes during step 160, so step 161's **entry** delivers
    ///   (the pinned boundary arithmetic of `tests/callback.rs`);
    /// * the irq is enabled and an ARM handler registered, so the delivery
    ///   really happens (and enters ARM state, as the firmware's even handler
    ///   does);
    /// * the interrupted flow is parked on a Thumb `blx r4` whose target is odd
    ///   — the encoding *demands* Thumb, which is exactly the P2 false positive
    ///   (`0x47a0` at pc `0x307fb356`).
    fn seed_delivery_on_a_thumb_blx(soc: &mut Soc) -> Delivery {
        soc.cpu.bus.timer.set_steps_per_tick(80);
        let blx = scratch(soc, 2);
        soc.cpu.bus.write16(blx, 0x47a0); // blx r4
        let target = write_thumb_marker_stub(soc, 4);
        let flow_marker = scratch(soc, 5);
        let isr_marker = scratch(soc, 6);
        let isr = write_arm_stub(soc, 3, 6);
        register_timer_handler(soc, isr);
        arm_timer(soc, 1);
        let report = soc.run(160);
        assert_eq!(report.steps, 160, "the armed timer does not move the boot");
        assert_eq!(report.callbacks, 0, "the delivering boundary is step 161");
        assert_eq!(soc.timer_pending, 1, "one completed cycle is due");
        // Park the interrupted flow on the blx, target odd -> Thumb.
        soc.cpu.r[0] = flow_marker;
        soc.cpu.r[4] = target | 1;
        soc.cpu.r[15] = blx;
        soc.cpu.cpsr |= 1 << 5;
        Delivery { blx, isr_marker, flow_marker }
    }

    #[test]
    fn a_delivery_preempting_a_mode_switch_opens_no_wrong_state_window() {
        let _guard = AUDIT_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        prime_core::svc::reset();
        let Some(image) = firmware_image() else { return };
        let mut soc = Soc::boot(&image).expect("the fixture boots");
        audit_prepare(&mut soc, false, true, true, false, None, false);
        let delivery = seed_delivery_on_a_thumb_blx(&mut soc);
        assert_eq!(soc.cpu.r[15], delivery.blx, "the flow is parked on the blx");
        assert_eq!(
            peek16(&soc, delivery.blx),
            0x47a0,
            "the parked instruction is a Thumb blx r4"
        );

        let report = audit_walk(&mut soc, 24);
        eprintln!(
            "audit: executed={} mismatches={} wrong_arm={} wrong_thumb={} sites={:?}",
            report.executed,
            report.mismatches,
            report.wrong_arm,
            report.wrong_thumb,
            report
                .sites
                .iter()
                .map(|s| (s.steps, s.pc, s.hint.clone()))
                .collect::<Vec<_>>()
        );

        // The delivery ran and returned: the handler wrote its marker, the
        // preempted blx resumed and ran *its* target, and no frame is left.
        assert_eq!(peek32(&soc, delivery.isr_marker), 1, "the ISR ran");
        assert_eq!(peek32(&soc, delivery.flow_marker), 1, "the preempted blx resumed");
        assert!(soc.callback_frames.is_empty(), "the delivery returned");
        assert_eq!(report.ran, 24, "the walk ran to its budget");

        // The contract: the boundary is a legitimate mode-state save/restore,
        // so it never becomes a wrong-state window.
        assert_eq!(
            report.mismatches, 0,
            "a delivery preempting a decode is not a bad mode switch (sites: {:?})",
            report.sites.iter().map(|s| (s.steps, s.pc)).collect::<Vec<_>>()
        );
        assert_eq!(
            report.wrong_arm + report.wrong_thumb,
            0,
            "the ISR's ARM instructions are not a wrong-state window"
        );
        assert_eq!(report.preemptions, 1, "the walk *saw* the delivery");
        assert!(
            report.exempt >= 4,
            "the handler's own instructions are counted as exempt, not wrong: {}",
            report.exempt
        );
        assert!(
            report.sites.is_empty(),
            "nothing was recorded as a wrong-state site: {:?}",
            report.sites.iter().map(|s| (s.steps, s.pc)).collect::<Vec<_>>()
        );
    }

    /// Two identically prepared machines, one run and one audited: the audit
    /// must see *every* delivery the run reports, or its exemption would be
    /// blind in the other direction (a delivery it misses would keep counting
    /// the handler's instructions as wrong state).
    #[test]
    fn the_walk_sees_every_delivery_the_run_reports() {
        let _guard = AUDIT_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let Some(image) = firmware_image() else { return };
        prime_core::svc::reset();
        let mut run_soc = Soc::boot(&image).expect("the fixture boots");
        audit_prepare(&mut run_soc, false, true, true, false, None, false);
        let run = run_soc.run(500_000);
        prime_core::svc::reset();
        let mut audit_soc = Soc::boot(&image).expect("the fixture boots");
        audit_prepare(&mut audit_soc, false, true, true, false, None, false);
        let audit = audit_walk(&mut audit_soc, 500_000);
        eprintln!(
            "run: steps={} callbacks={} | audit: executed={} preemptions={} exempt={}",
            run.steps, run.callbacks, audit.executed, audit.preemptions, audit.exempt
        );
        assert_eq!(audit.executed, run.steps, "same machine, same step count");
        assert_eq!(
            audit.preemptions, run.callbacks,
            "the walk counts the deliveries the machine performed"
        );
    }

    /// A synthetic audit site: a Thumb `blx r4` whose target is odd, i.e. the
    /// encoding demands Thumb — the P2 caveat's word (`0x47a0` at `0x307fb356`).
    fn blx_site(steps: u64) -> SiteRef<'static> {
        SiteRef {
            steps,
            pc: 0x307f_b356,
            word: 0x47a0,
            wide: false,
            thumb: true,
            hint: "blx r4 -> 0x30600075",
        }
    }

    #[test]
    fn a_genuine_mode_switch_mismatch_still_opens_the_window() {
        let mut walk = AuditWalk::default();
        // Ordinary code: the encoding demanded Thumb and the core stayed in ARM.
        walk.before_step(blx_site(10), StepKind::Flow);
        walk.after_step(blx_site(10), StepKind::Flow, Some(true), false, false);
        assert_eq!(walk.report.mismatches, 1, "the bad switch is recorded");
        assert_eq!(walk.wrong, Some(WrongClass::ArmExecutingThumb));
        assert_eq!(walk.report.sites.len(), 1);
        assert_eq!(walk.report.sites[0].expected_thumb, true);
        assert_eq!(walk.report.sites[0].actual_thumb, false);
        // ... and the instructions that follow it are counted in the window,
        // exactly as before the delivery boundary was taught.
        walk.before_step(blx_site(11), StepKind::Flow);
        assert_eq!(walk.report.wrong_arm, 1);
        assert_eq!(walk.report.first_wrong, Some((11, 0x307f_b356)));
        assert_eq!(walk.report.last_wrong, Some((11, 0x307f_b356)));
    }

    #[test]
    fn the_delivery_boundary_is_the_only_exemption() {
        let mut walk = AuditWalk::default();
        // The delivery step itself: the decoded instruction was preempted and
        // the handler's first instruction ran instead. Not a bad switch.
        walk.before_step(blx_site(10), StepKind::Delivery);
        walk.after_step(blx_site(10), StepKind::Delivery, Some(true), false, false);
        assert_eq!(walk.report.mismatches, 0);
        assert_eq!(walk.wrong, None);
        assert_eq!(walk.report.preemptions, 1);
        assert_eq!(walk.report.exempt, 1);
        // The handler's own instructions are exempt: they neither open a
        // window nor extend one.
        walk.before_step(blx_site(11), StepKind::Handler);
        walk.after_step(blx_site(11), StepKind::Handler, Some(true), false, false);
        assert_eq!(walk.report.mismatches, 0);
        assert_eq!(walk.report.wrong_arm, 0, "the handler's code is not wrong state");
        assert_eq!(walk.report.exempt, 2);
        // The return boundary resumes classification *on the preempted
        // instruction*: a genuine mismatch there is flagged again.
        walk.before_step(blx_site(12), StepKind::Resume);
        walk.after_step(blx_site(12), StepKind::Resume, Some(true), false, false);
        assert_eq!(walk.report.mismatches, 1, "classification resumes on the preempted instruction");
        assert_eq!(walk.wrong, Some(WrongClass::ArmExecutingThumb));
    }

    #[test]
    fn a_delivery_suspends_an_open_window_without_erasing_it() {
        // A window opened on ordinary code survives a delivery: the handler's
        // instructions are not counted, and the flow's instructions are again
        // as soon as the frame returns.
        let mut walk = AuditWalk::default();
        walk.before_step(blx_site(10), StepKind::Flow);
        walk.after_step(blx_site(10), StepKind::Flow, Some(true), false, false);
        assert_eq!(walk.wrong, Some(WrongClass::ArmExecutingThumb));
        walk.before_step(blx_site(11), StepKind::Delivery);
        walk.after_step(blx_site(11), StepKind::Delivery, Some(true), false, false);
        assert_eq!(walk.wrong, Some(WrongClass::ArmExecutingThumb), "the window stays open");
        walk.before_step(blx_site(12), StepKind::Handler);
        assert_eq!(walk.report.wrong_arm, 0, "the handler step is not counted");
        walk.before_step(blx_site(13), StepKind::Resume);
        assert_eq!(walk.report.wrong_arm, 1, "the resumed flow is counted again");
    }
}
