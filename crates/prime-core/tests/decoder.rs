//! Decoder tests: assemble short instruction sequences into RAM, run them on a
//! real [`Cpu`] + [`Bus`], and assert the architectural effects.
//!
//! Covered here: the Thumb-2 branch group (`B.W` T3/T4, `BL`, `BLX`), the
//! 16-bit group that carries PUSH/POP, CBZ, SP arithmetic, extends and REV, the
//! Thumb-2 load/store family (imm12 and imm8-indexed), LDM/STM/TBB/TBH,
//! MOVW/MOVT, the modified-immediate forms, MRS/MSR/CPS and IT blocks.

use prime_core::bus::Bus;
use prime_core::cpu::{Cpu, Fault};

/// DRAM window base. Anything inside `BASE .. BASE + RAM_BYTES` is mapped.
const BASE: u32 = 0x8000_0000;
const RAM_BYTES: usize = 0x1_0000;

const FLAG_T: u32 = 1 << 5;
const FLAG_I: u32 = 1 << 7;
const FLAG_N: u32 = 1 << 31;
const FLAG_Z: u32 = 1 << 30;
const FLAG_C: u32 = 1 << 29;
const FLAG_V: u32 = 1 << 28;

// ---- rig ---------------------------------------------------------------------

/// A CPU whose RAM holds `code` at [`BASE`], entered at `BASE` in Thumb state.
fn thumb(halfwords: &[u16]) -> Cpu {
    let mut ram = vec![0u8; RAM_BYTES];
    for (i, hw) in halfwords.iter().enumerate() {
        let off = i * 2;
        ram[off..off + 2].copy_from_slice(&hw.to_le_bytes());
    }
    let bus = Bus::new(BASE, ram);
    let mut cpu = Cpu::new(bus, BASE, RAM_BYTES as u32);
    cpu.cpsr |= FLAG_T;
    cpu.r[15] = BASE;
    cpu.r[13] = BASE + 0x8000; // a stack that does not overlap the code
    cpu
}

/// Same, but `code` is a list of 32-bit Thumb-2 instruction words.
fn thumb32(words: &[u32]) -> Cpu {
    let halfwords: Vec<u16> = words
        .iter()
        .flat_map(|w| [(w >> 16) as u16, *w as u16])
        .collect();
    thumb(&halfwords)
}

/// A CPU for A32 (`arm` state) sequences.
fn arm(words: &[u32]) -> Cpu {
    let mut ram = vec![0u8; RAM_BYTES];
    for (i, w) in words.iter().enumerate() {
        let off = i * 4;
        ram[off..off + 4].copy_from_slice(&w.to_le_bytes());
    }
    let bus = Bus::new(BASE, ram);
    let mut cpu = Cpu::new(bus, BASE, RAM_BYTES as u32);
    cpu.cpsr &= !FLAG_T;
    cpu.r[15] = BASE;
    cpu.r[13] = BASE + 0x8000;
    cpu
}

fn poke(cpu: &mut Cpu, addr: u32, bytes: &[u8]) {
    let off = (addr - BASE) as usize;
    cpu.bus.ram[off..off + bytes.len()].copy_from_slice(bytes);
}

fn poke32(cpu: &mut Cpu, addr: u32, words: &[u32]) {
    for (i, w) in words.iter().enumerate() {
        poke(cpu, addr + 4 * i as u32, &w.to_le_bytes());
    }
}

fn peek32(cpu: &mut Cpu, addr: u32) -> u32 {
    cpu.bus.read32(addr)
}

/// Execute `n` instructions, requiring every one of them to decode.
fn run(cpu: &mut Cpu, n: usize) {
    for step in 0..n {
        if let Err(err) = cpu.step() {
            panic!("step {step} at pc=0x{:08x} failed: {err:?}", cpu.r[15]);
        }
    }
}

/// Execute at most `n` instructions, returning the fault that stopped it.
fn run_allow_fault(cpu: &mut Cpu, n: usize) -> Option<Fault> {
    for _ in 0..n {
        if let Err(err) = cpu.step() {
            return Some(err);
        }
    }
    None
}

// ---- encoders ----------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Branch {
    /// `B.W` (T4): conditional, condition in hw1[9:6].
    Cond(u32),
    /// `B.W` (T3): unconditional.
    Uncond,
    /// `BL` (T1): links, stays in Thumb.
    Link,
    /// `BLX` (T2): links, switches to A32.
    LinkExchange,
}

/// Encode a 25-bit Thumb branch immediate as `(hw1, hw2)` for the 11110 group.
///
/// Field layout (ARM ARM A5.3.4): `hw1 = 11110 S imm10H`,
/// `hw2 = <op> J1 <bit12> J2 imm11`, `I1 = !(J1 ^ S)`, `I2 = !(J2 ^ S)`,
/// `imm32 = SignExtend(S:I1:I2:imm10H:imm11:'0')`.
fn branch(off: i32, form: Branch) -> (u16, u16) {
    let imm = (off as u32) & 0x01ff_ffff;
    let s = (imm >> 24) & 1;
    let i1 = (imm >> 23) & 1;
    let i2 = (imm >> 22) & 1;
    let j1 = ((1 - i1) ^ s) & 1;
    let j2 = ((1 - i2) ^ s) & 1;
    let imm10 = ((imm >> 12) & 0x3ff) as u16;
    let imm11 = ((imm >> 1) & 0x7ff) as u16;

    let hw1 = match form {
        // B.W (T4) spends hw1[9:6] on the condition, leaving imm10[5:0].
        Branch::Cond(cond) => {
            0xf000 | ((s as u16) << 10) | ((cond as u16 & 0xf) << 6) | (imm10 & 0x3f)
        }
        _ => 0xf000 | ((s as u16) << 10) | imm10,
    };
    let op = match form {
        Branch::Cond(_) => 0x0000,      // hw2[15:14] = 10, hw2[12] = 0
        Branch::Uncond => 0x1000,       // hw2[15:14] = 10, hw2[12] = 1
        Branch::Link => 0x5000,         // hw2[15:14] = 11, hw2[12] = 1
        Branch::LinkExchange => 0x4000, // hw2[15:14] = 11, hw2[12] = 0
    };
    let hw2 = 0x8000 | op | ((j1 as u16) << 13) | ((j2 as u16) << 11) | imm11;
    (hw1, hw2)
}

fn branch_word(off: i32, form: Branch) -> u32 {
    let (hw1, hw2) = branch(off, form);
    ((hw1 as u32) << 16) | hw2 as u32
}

// ---- the 11110 branch group --------------------------------------------------

#[test]
fn b_w_t3_unconditional_forward() {
    let mut cpu = thumb32(&[branch_word(0x100, Branch::Uncond)]);
    run(&mut cpu, 1);
    assert_eq!(cpu.r[15], BASE + 4 + 0x100);
    assert!(cpu.thumb(), "B.W (T3) stays in Thumb state");
    assert_eq!(cpu.r[14], 0, "B.W does not write LR");
}

#[test]
fn b_w_t3_unconditional_backward() {
    let mut cpu = thumb32(&[branch_word(-0x40, Branch::Uncond)]);
    run(&mut cpu, 1);
    assert_eq!(cpu.r[15], BASE.wrapping_add(4).wrapping_sub(0x40));
    assert!(cpu.thumb());
}

#[test]
fn branch_forms_agree_on_the_immediate() {
    for off in [-0x2000_i32, -8, 0, 4, 0x40, 0x1fe, 0x2000, 0x0f_fffc] {
        let mut cpu = thumb32(&[branch_word(off, Branch::Uncond)]);
        run(&mut cpu, 1);
        let want = BASE.wrapping_add(4).wrapping_add(off as u32) & !1;
        assert_eq!(cpu.r[15], want, "B.W offset {off:#x}");
    }
}

#[test]
fn bl_l1_links_and_stays_in_thumb() {
    let mut cpu = thumb32(&[branch_word(0x80, Branch::Link)]);
    run(&mut cpu, 1);
    assert_eq!(cpu.r[15], BASE + 4 + 0x80);
    assert_eq!(cpu.r[14], (BASE + 4) | 1, "BL writes pc+4 with the Thumb bit");
    assert!(cpu.thumb());
}

#[test]
fn blx_t2_switches_to_arm_and_links() {
    let mut cpu = thumb32(&[branch_word(0x80, Branch::LinkExchange)]);
    run(&mut cpu, 1);
    assert_eq!(cpu.r[15], (BASE + 4 + 0x80) & !3);
    assert_eq!(cpu.r[14], (BASE + 4) | 1);
    assert!(!cpu.thumb(), "BLX (T2) enters A32 state");
}

#[test]
fn blx_t2_word_aligns_the_target() {
    // The mirror image of the A32 case: Thumb-2 `blx` enters A32 code, which
    // requires a word-aligned target, so the encoded offset's bit 1 is dropped
    // (hw2[0], the legacy H bit, is architecturally 0 there).
    let mut cpu = thumb32(&[branch_word(0x22, Branch::LinkExchange)]);
    run(&mut cpu, 1);
    assert_eq!(cpu.r[15] & 3, 0, "an A32 entry point is word aligned");

    // With hw2[0] set (UNDEFINED per ARM ARM) the target must still not drift.
    let (hw1, hw2) = branch(0x22, Branch::LinkExchange);
    let word = ((hw1 as u32) << 16) | (hw2 as u32) | 1;
    let mut cpu = thumb32(&[word]);
    run(&mut cpu, 1);
    assert_eq!(cpu.r[15] & 3, 0, "hw2[0] never moves an A32 target");
}

#[test]
fn blx_t2_can_call_an_arm_function() {
    // A two-instruction A32 function reached from Thumb and returning with bx lr.
    let mut cpu = thumb32(&[branch_word(0x10, Branch::LinkExchange)]);
    poke32(
        &mut cpu,
        BASE + 0x14,
        &[
            0xe3a0_0007, // mov r0, #7
            0xe12f_ff1e, // bx lr
        ],
    );
    run(&mut cpu, 3);
    assert_eq!(cpu.r[0], 7);
    assert!(cpu.thumb(), "BX LR restores Thumb state from LR bit 0");
    assert_eq!(cpu.r[15], BASE + 4, "returns after the BLX");
}

#[test]
fn b_w_t4_taken_when_z_set() {
    let mut cpu = thumb32(&[branch_word(0x40, Branch::Cond(0x0))]);
    cpu.cpsr |= FLAG_Z;
    run(&mut cpu, 1);
    assert_eq!(cpu.r[15], BASE + 4 + 0x40);
    assert!(cpu.thumb());
}

#[test]
fn b_w_t4_not_taken_when_z_clear() {
    let mut cpu = thumb32(&[branch_word(0x40, Branch::Cond(0x0))]);
    cpu.cpsr &= !FLAG_Z;
    run(&mut cpu, 1);
    assert_eq!(cpu.r[15], BASE + 4, "not taken: falls through the 32-bit word");
}

#[test]
fn b_w_t4_keeps_the_condition_in_hw1() {
    for cond in 1..0xe_u32 {
        let (hw1, _) = branch(0x20, Branch::Cond(cond));
        assert_eq!((hw1 >> 6) & 0xf, cond as u16, "condition lives in hw1[9:6]");
    }
}

/// The word that stopped the firmware run: `0xf1fd 0xefce` at `0x30601c52`.
///
/// It is `blx` (T2). Three sibling call sites in the same Thumb function push
/// the same A32 helper (`push {r4,lr}; mov r4,r0; bl …; pop {r4,pc}` at
/// `0x307ffbf0`) with `r0 = 0x34`; they differ only in the encoded offset,
/// compensating for their own pc, so all three resolve to one entry point.
#[test]
fn firmware_blx_sites_all_reach_the_same_arm_helper() {
    // (offset of the call site inside the function, encoded word)
    let sites = [
        (0x2c_u32, 0xf1fd_efe0_u32), // 0x30601c2c
        (0x3e, 0xf1fd_efd8),         // 0x30601c3e
        (0x52, 0xf1fd_efce),         // 0x30601c52
    ];
    let mut relative_targets = Vec::new();
    for (site, word) in sites {
        // Lay the word out so that it executes at BASE + site.
        let pad = (site / 2) as usize;
        let mut halfwords = vec![0xbf00u16; pad]; // NOP padding
        halfwords.push((word >> 16) as u16);
        halfwords.push(word as u16);
        let mut cpu = thumb(&halfwords);
        // Skip the NOPs, then execute the BLX at BASE + site.
        cpu.r[15] = BASE + site;
        run(&mut cpu, 1);
        assert!(!cpu.thumb(), "word {word:#010x} must enter A32 state");
        assert_eq!(cpu.r[14], (BASE + site + 4) | 1);
        assert_eq!(cpu.r[15] & 3, 0, "A32 entry point must be word aligned");
        relative_targets.push(cpu.r[15].wrapping_sub(BASE));
    }
    assert_eq!(
        relative_targets,
        vec![0x001f_dff0, 0x001f_dff0, 0x001f_dff0],
        "all three sites share one helper"
    );
}

#[test]
fn firmware_blx_word_decodes_at_a_two_mod_four_pc() {
    // 0x30601c52 is congruent to 2 mod 4; the A32 target must still be aligned.
    let mut cpu = thumb(&[0x2034, 0xf1fd, 0xefce]); // movs r0, #0x34 ; blx …
    run(&mut cpu, 2);
    assert!(!cpu.thumb());
    assert_eq!(cpu.r[15] & 3, 0);
}

// ---- 16-bit: stack, SP arithmetic, branches ---------------------------------

#[test]
fn push_and_pop_16_bit_round_trip() {
    let mut cpu = thumb(&[
        0xb510, // push {r4, lr}
        0xbd10, // pop {r4, pc}
    ]);
    let sp = cpu.r[13];
    cpu.r[4] = 0xdead_beef;
    cpu.r[14] = BASE + 0x40;
    run(&mut cpu, 1);
    assert_eq!(cpu.r[13], sp - 8, "push {{r4,lr}} lowers SP by 8");
    let sp_pushed = cpu.r[13];
    assert_eq!(peek32(&mut cpu, sp_pushed), 0xdead_beef);
    assert_eq!(peek32(&mut cpu, sp_pushed + 4), BASE + 0x40);
    run(&mut cpu, 1);
    assert_eq!(cpu.r[13], sp, "pop restores SP");
    assert_eq!(cpu.r[4], 0xdead_beef);
    assert_eq!(cpu.r[15], BASE + 0x40, "pop {{.., pc}} branches to LR");
}

#[test]
fn push_multiple_preserves_register_order() {
    let mut cpu = thumb(&[0xb40f]); // push {r0, r1, r2, r3}
    let sp = cpu.r[13];
    for i in 0..4 {
        cpu.r[i] = 0xa0 + i as u32;
    }
    run(&mut cpu, 1);
    assert_eq!(cpu.r[13], sp - 16);
    let sp = cpu.r[13];
    for i in 0..4 {
        assert_eq!(peek32(&mut cpu, sp + 4 * i as u32), 0xa0 + i as u32);
    }
}

#[test]
fn add_rd_sp_plus_imm8() {
    let mut cpu = thumb(&[0xa804]); // add r0, sp, #16
    let sp = cpu.r[13];
    run(&mut cpu, 1);
    assert_eq!(cpu.r[0], sp + 16, "0xa8xx is ADD Rd, SP, #imm8*4");
}

#[test]
fn adr_is_pc_relative_not_sp_relative() {
    let mut cpu = thumb(&[0xa004]); // adr r0, #16
    let sp = cpu.r[13];
    run(&mut cpu, 1);
    assert_eq!(cpu.r[0], ((BASE + 4) & !3) + 16);
    assert_ne!(cpu.r[0], sp + 16, "ADR must not read SP");
}

#[test]
fn add_sub_sp_imm7() {
    let mut cpu = thumb(&[
        0xb002, // add sp, #8
        0xb082, // sub sp, #8
    ]);
    let sp = cpu.r[13];
    run(&mut cpu, 1);
    assert_eq!(cpu.r[13], sp + 8);
    run(&mut cpu, 1);
    assert_eq!(cpu.r[13], sp);
}

#[test]
fn cbz_branches_when_the_register_is_zero() {
    let mut cpu = thumb(&[
        0xb118, // cbz r0, +6
        0x2001, // movs r0, #1
    ]);
    cpu.r[0] = 0;
    run(&mut cpu, 1);
    assert_eq!(cpu.r[15], BASE + 4 + 6);
}

#[test]
fn cbz_falls_through_when_the_register_is_not_zero() {
    let mut cpu = thumb(&[0xb118, 0x2001]);
    cpu.r[0] = 5;
    run(&mut cpu, 1);
    assert_eq!(cpu.r[15], BASE + 2);
}

#[test]
fn cbnz_branches_when_the_register_is_not_zero() {
    let mut cpu = thumb(&[0xb918, 0x2001]); // cbnz r0, +6
    cpu.r[0] = 9;
    run(&mut cpu, 1);
    assert_eq!(cpu.r[15], BASE + 4 + 6);
}

#[test]
fn conditional_branch_16_bit() {
    let mut cpu = thumb(&[0xd001, 0x2001]); // beq +2
    cpu.cpsr |= FLAG_Z;
    run(&mut cpu, 1);
    assert_eq!(cpu.r[15], BASE + 4 + 2);
}

#[test]
fn unconditional_branch_16_bit() {
    let mut cpu = thumb(&[0xe7fe]); // b .
    run(&mut cpu, 1);
    assert_eq!(cpu.r[15], BASE, "b . loops onto itself");
}

// ---- 16-bit: data processing -------------------------------------------------

#[test]
fn uxtb_sxth_rev_family() {
    let mut cpu = thumb(&[
        0xb2c8, // uxtb r0, r1
        0xb208, // sxth r0, r1
        0xba08, // rev  r0, r1
        0xba48, // rev16 r0, r1
        0xbac8, // revsh r0, r1
    ]);
    cpu.r[1] = 0x8001_02ff;
    run(&mut cpu, 1);
    assert_eq!(cpu.r[0], 0x0000_00ff, "uxtb");
    run(&mut cpu, 1);
    assert_eq!(cpu.r[0], 0x0000_02ff, "sxth");
    run(&mut cpu, 1);
    assert_eq!(cpu.r[0], 0xff02_0180, "rev");
    run(&mut cpu, 1);
    assert_eq!(cpu.r[0], 0x0180_ff02, "rev16");
    run(&mut cpu, 1);
    assert_eq!(cpu.r[0], 0xffff_ff02, "revsh sign-extends");
}

#[test]
fn add_sub_imm3_forms() {
    let mut cpu = thumb(&[
        0x1cc8, // add r0, r1, #3
        0x1ec8, // sub r0, r1, #3
    ]);
    cpu.r[1] = 10;
    run(&mut cpu, 1);
    assert_eq!(cpu.r[0], 13, "imm3 is an immediate, not a register");
    run(&mut cpu, 1);
    assert_eq!(cpu.r[0], 7);
    assert!(cpu.cpsr & FLAG_C != 0, "10 - 3 does not borrow");
}

#[test]
fn add_sub_register_forms_set_flags() {
    let mut cpu = thumb(&[
        0x1840, // add r0, r0, r1
        0x1a40, // sub r0, r0, r1
    ]);
    cpu.r[0] = 0x8000_0000;
    cpu.r[1] = 0x8000_0000;
    run(&mut cpu, 1);
    assert_eq!(cpu.r[0], 0);
    assert!(cpu.cpsr & FLAG_Z != 0 && cpu.cpsr & FLAG_C != 0 && cpu.cpsr & FLAG_V != 0);
    run(&mut cpu, 1);
    assert_eq!(cpu.r[0], 0x8000_0000);
}

#[test]
fn load_store_register_offset() {
    let mut cpu = thumb(&[
        0x5088, // str r0, [r1, r2]
        0x588b, // ldr r3, [r1, r2]
        0x5688, // ldrsb r0, [r1, r2]
    ]);
    let addr = BASE + 0x1000;
    cpu.r[1] = addr;
    cpu.r[2] = 4;
    cpu.r[0] = 0x1234_5678;
    run(&mut cpu, 1);
    assert_eq!(peek32(&mut cpu, addr + 4), 0x1234_5678);
    run(&mut cpu, 1);
    assert_eq!(cpu.r[3], 0x1234_5678);
    poke(&mut cpu, addr + 4, &[0x80, 0x00, 0x00, 0x00]);
    run(&mut cpu, 1);
    assert_eq!(cpu.r[0], 0xffff_ff80, "ldrsb sign-extends");
}

#[test]
fn ldr_literal_t1_reads_a_pc_relative_word() {
    let mut cpu = thumb(&[0x4801]); // ldr r0, [pc, #4]
    poke32(&mut cpu, BASE + 8, &[0xcafe_babe]);
    run(&mut cpu, 1);
    assert_eq!(cpu.r[0], 0xcafe_babe);
}

#[test]
fn ldr_str_imm5_word_and_byte() {
    let mut cpu = thumb(&[
        0x6048, // str r0, [r1, #4]
        0x684a, // ldr r2, [r1, #4]
        0x700b, // strb r3, [r1, #0]
        0x780b, // ldrb r3, [r1, #0]
        0x804b, // strh r3, [r1, #2]
        0x884b, // ldrh r3, [r1, #2]
    ]);
    let addr = BASE + 0x1000;
    cpu.r[1] = addr;
    cpu.r[0] = 0x1122_3344;
    cpu.r[3] = 0x0000_00aa;
    run(&mut cpu, 2);
    assert_eq!(peek32(&mut cpu, addr + 4), 0x1122_3344);
    assert_eq!(cpu.r[2], 0x1122_3344);
    run(&mut cpu, 2);
    assert_eq!(peek32(&mut cpu, addr) & 0xff, 0xaa);
    run(&mut cpu, 2);
    assert_eq!(peek32(&mut cpu, addr + 2) & 0xffff, 0x00aa);
}

#[test]
fn ldr_str_sp_relative() {
    let mut cpu = thumb(&[
        0x9001, // str r0, [sp, #4]
        0x9801, // ldr r0, [sp, #4]
    ]);
    let sp = cpu.r[13];
    cpu.r[0] = 0x5566_7788;
    run(&mut cpu, 2);
    assert_eq!(peek32(&mut cpu, sp + 4), 0x5566_7788);
    assert_eq!(cpu.r[0], 0x5566_7788);
}

#[test]
fn mov_cmp_add_sub_imm8() {
    let mut cpu = thumb(&[
        0x2001, // movs r0, #1
        0x2801, // cmp r0, #1
        0x3005, // adds r0, #5
        0x3801, // subs r0, #1
    ]);
    run(&mut cpu, 4);
    assert_eq!(cpu.r[0], 5);
    assert!(cpu.cpsr & FLAG_Z == 0);
}

#[test]
fn alu_register_ops() {
    let mut cpu = thumb(&[
        0x4008, // ands r0, r1
        0x4308, // orrs r0, r1
        0x4048, // eors r0, r1
        0x4348, // muls r0, r1
        0x43c8, // mvn  r0, r1
    ]);
    cpu.r[0] = 0xf0f0_f0f0;
    cpu.r[1] = 0x0000_ffff;
    run(&mut cpu, 1);
    assert_eq!(cpu.r[0], 0x0000_f0f0);
    run(&mut cpu, 1);
    assert_eq!(cpu.r[0], 0x0000_ffff);
}

// ---- 32-bit: data processing -------------------------------------------------

#[test]
fn movw_and_movt_build_a_constant() {
    let mut cpu = thumb32(&[
        0xf241_2334, // movw r3, #0x1234
        0xf2c5_6378, // movt r3, #0x5678
    ]);
    run(&mut cpu, 1);
    assert_eq!(cpu.r[3], 0x0000_1234);
    run(&mut cpu, 1);
    assert_eq!(cpu.r[3], 0x5678_1234);
}

#[test]
fn mov_w_immediate_is_not_a_negation() {
    let mut cpu = thumb32(&[
        0xf04f_32aa, // mov.w r2, #0xAAAAAAAA
    ]);
    run(&mut cpu, 1);
    assert_eq!(cpu.r[2], 0xaaaa_aaaa);
}

#[test]
fn mvn_w_immediate_negates() {
    let mut cpu = thumb32(&[
        0xf06f_32aa, // mvn.w r2, #0xAAAAAAAA
    ]);
    run(&mut cpu, 1);
    assert_eq!(cpu.r[2], 0x5555_5555);
}

#[test]
fn add_w_modified_immediate_rotates() {
    let mut cpu = thumb32(&[
        0xf103_22ff, // add.w r2, r3, #0xFF00FF00
    ]);
    cpu.r[3] = 1;
    run(&mut cpu, 1);
    assert_eq!(cpu.r[2], 0xFF00_FF01);
}

#[test]
fn addw_and_subw_leave_the_flags_alone() {
    let mut cpu = thumb32(&[
        0xf20b_0101, // addw r1, r11, #1
        0xf2ab_0201, // subw r2, r11, #1
    ]);
    cpu.r[11] = 5;
    cpu.cpsr |= FLAG_Z;
    run(&mut cpu, 2);
    assert_eq!(cpu.r[1], 6);
    assert_eq!(cpu.r[2], 4);
    assert!(cpu.cpsr & FLAG_Z != 0, "ADDW/SUBW never touch the flags");
}

#[test]
fn subs_w_modified_immediate_sets_flags() {
    let mut cpu = thumb32(&[
        0xf1b3_0201, // subs.w r2, r3, #1
    ]);
    cpu.r[3] = 1;
    run(&mut cpu, 1);
    assert_eq!(cpu.r[2], 0);
    assert!(cpu.cpsr & FLAG_Z != 0, "result is zero");
    assert!(cpu.cpsr & FLAG_C != 0, "no borrow, so C is set");
}

#[test]
fn sbc_w_uses_the_incoming_carry() {
    for (carry_in, expected) in [(true, 4u32), (false, 3u32)] {
        let mut cpu = thumb32(&[
            0xf171_0001, // sbc.w r0, r1, #1
        ]);
        cpu.r[1] = 5;
        if carry_in {
            cpu.cpsr |= FLAG_C;
        } else {
            cpu.cpsr &= !FLAG_C;
        }
        run(&mut cpu, 1);
        assert_eq!(cpu.r[0], expected, "sbc uses C as the borrow");
    }
}

#[test]
fn rsb_w_subtracts_the_other_way_round() {
    let mut cpu = thumb32(&[
        0xf1de_0028, // rsb.w r0, lr, #0x28
    ]);
    cpu.r[14] = 0x10;
    run(&mut cpu, 1);
    assert_eq!(cpu.r[0], 0x18, "rsb computes op2 - Rn");
}

#[test]
fn shifted_register_operand() {
    // add.w r0, r1, r2, lsl #4 : op = 01000, imm3:imm2 = 0100, type = 00
    let mut cpu = thumb32(&[
        0xeb01_1002, // add.w r0, r1, r2, lsl #4
    ]);
    cpu.r[1] = 1;
    cpu.r[2] = 3;
    run(&mut cpu, 1);
    assert_eq!(cpu.r[0], 1 + (3 << 4));
}

#[test]
fn data_processing_register_reports_itself_as_undecoded() {
    // Shift-by-register (hw2[15] = 1) has its own operand layout; it must be
    // reported rather than silently mis-executed as the shifted form.
    let word = 0xeb10_8002u32; // shift-by-register form (hw2[15] = 1)
    let mut cpu = thumb32(&[word]);
    match run_allow_fault(&mut cpu, 1) {
        Some(Fault::Unimplemented { opcode, .. }) => assert_eq!(opcode, word),
        other => panic!("expected an unimplemented fault, got {other:?}"),
    }
}

// ---- 32-bit: loads and stores ------------------------------------------------

#[test]
fn ldr_w_and_str_w_imm12() {
    let mut cpu = thumb32(&[
        0xf8c1_0004, // str.w r0, [r1, #4]
        0xf8d1_2004, // ldr.w r2, [r1, #4]
    ]);
    let addr = BASE + 0x1000;
    cpu.r[1] = addr;
    cpu.r[0] = 0xcafe_f00d;
    run(&mut cpu, 2);
    assert_eq!(peek32(&mut cpu, addr + 4), 0xcafe_f00d);
    assert_eq!(cpu.r[2], 0xcafe_f00d);
}

#[test]
fn ldr_w_imm8_pre_indexed_writeback() {
    let mut cpu = thumb32(&[
        0xf851_0f04, // ldr.w r0, [r1, #4]!
    ]);
    let addr = BASE + 0x1000;
    cpu.r[1] = addr;
    poke32(&mut cpu, addr + 4, &[0x1122_3344]);
    run(&mut cpu, 1);
    assert_eq!(cpu.r[0], 0x1122_3344);
    assert_eq!(cpu.r[1], addr + 4, "writeback updates the base");
}

#[test]
fn str_w_imm8_post_indexed() {
    let mut cpu = thumb32(&[
        0xf841_0b04, // str.w r0, [r1], #4
    ]);
    let addr = BASE + 0x1000;
    cpu.r[1] = addr;
    cpu.r[0] = 0x5566_7788;
    run(&mut cpu, 1);
    assert_eq!(peek32(&mut cpu, addr), 0x5566_7788);
    assert_eq!(cpu.r[1], addr + 4);
}

#[test]
fn ldr_w_imm8_negative_offset_without_writeback() {
    let mut cpu = thumb32(&[
        0xf851_0c04, // ldr.w r0, [r1, #-4]
    ]);
    let addr = BASE + 0x1000;
    cpu.r[1] = addr;
    poke32(&mut cpu, addr - 4, &[0x99aa_bbcc]);
    run(&mut cpu, 1);
    assert_eq!(cpu.r[0], 0x99aa_bbcc);
    assert_eq!(cpu.r[1], addr, "no writeback bit, base unchanged");
}

#[test]
fn ldrb_w_and_ldrsb_w_imm8() {
    let mut cpu = thumb32(&[
        0xf991_0001, // ldrsb.w r0, [r1, #1]
        0xf891_2001, // ldrb.w r2, [r1, #1]
    ]);
    let addr = BASE + 0x1000;
    cpu.r[1] = addr;
    poke(&mut cpu, addr, &[0x00, 0x80, 0x00, 0x00]);
    run(&mut cpu, 2);
    assert_eq!(cpu.r[0], 0xffff_ff80, "ldrsb sign-extends");
    assert_eq!(cpu.r[2], 0x80, "ldrb zero-extends");
}

#[test]
fn ldrh_w_and_strh_w_imm12() {
    let mut cpu = thumb32(&[
        0xf8a1_0002, // strh.w r0, [r1, #2]
        0xf8b1_2002, // ldrh.w r2, [r1, #2]
    ]);
    let addr = BASE + 0x1000;
    cpu.r[1] = addr;
    cpu.r[0] = 0x1234_abcd;
    run(&mut cpu, 2);
    assert_eq!(peek32(&mut cpu, addr + 2) & 0xffff, 0xabcd);
    assert_eq!(cpu.r[2], 0xabcd);
}

#[test]
fn ldr_w_literal_t2() {
    let mut cpu = thumb32(&[
        0xf8df_0004, // ldr.w r0, [pc, #4]
    ]);
    poke32(&mut cpu, BASE + 8, &[0x5a5a_a5a5]);
    run(&mut cpu, 1);
    assert_eq!(cpu.r[0], 0x5a5a_a5a5);
}

#[test]
fn ldm_stm_t2_writeback() {
    let mut cpu = thumb32(&[
        0xe8a1_00f0, // stmia.w r1!, {r4-r7}
        0xe891_00f0, // ldmia.w r1, {r4-r7}
    ]);
    let addr = BASE + 0x2000;
    cpu.r[1] = addr;
    for i in 4..8 {
        cpu.r[i] = 0xb00 + i as u32;
    }
    run(&mut cpu, 1);
    assert_eq!(cpu.r[1], addr + 16, "STM writes back the base");
    for i in 4..8 {
        assert_eq!(peek32(&mut cpu, addr + 4 * (i - 4) as u32), 0xb00 + i as u32);
    }
    for i in 4..8 {
        cpu.r[i] = 0;
    }
    cpu.r[1] = addr; // the STM left the base 16 bytes further on
    run(&mut cpu, 1);
    for i in 4..8 {
        assert_eq!(cpu.r[i], 0xb00 + i as u32);
    }
    assert_eq!(cpu.r[1], addr, "no writeback bit on the LDM");
}

#[test]
fn ldm_with_base_in_list_keeps_the_loaded_value() {
    let mut cpu = thumb32(&[
        0xe8b0_0003, // ldmia.w r0!, {r0, r1}
    ]);
    let addr = BASE + 0x2000;
    cpu.r[0] = addr;
    poke32(&mut cpu, addr, &[0x1111_1111, 0x2222_2222]);
    run(&mut cpu, 1);
    assert_eq!(cpu.r[0], 0x1111_1111, "the loaded value beats the writeback");
    assert_eq!(cpu.r[1], 0x2222_2222);
}

#[test]
fn tbb_branches_through_a_byte_table() {
    let mut cpu = thumb32(&[
        0xe8d1_f002, // tbb [r1, r2]
    ]);
    let table = BASE + 0x100;
    cpu.r[1] = table;
    cpu.r[2] = 1;
    poke(&mut cpu, table, &[0x02, 0x06]);
    run(&mut cpu, 1);
    assert_eq!(cpu.r[15], BASE + 4 + 2 * 6, "pc = pc + 2*byte");
}

#[test]
fn tbh_branches_through_a_halfword_table() {
    let mut cpu = thumb32(&[
        0xe8d1_f012, // tbh [r1, r2, lsl #1]
    ]);
    let table = BASE + 0x100;
    cpu.r[1] = table;
    cpu.r[2] = 1;
    poke(&mut cpu, table, &[0x00, 0x00, 0x08, 0x00]);
    run(&mut cpu, 1);
    assert_eq!(cpu.r[15], BASE + 4 + 2 * 8, "pc = pc + 2*halfword");
}

// ---- system registers --------------------------------------------------------

#[test]
fn mrs_reads_apsr_into_a_register() {
    let mut cpu = thumb32(&[
        0xf3ef_8000, // mrs r0, apsr
    ]);
    cpu.cpsr |= FLAG_N | FLAG_C;
    run(&mut cpu, 1);
    assert!(cpu.r[0] & (FLAG_N | FLAG_C) != 0);
    assert!(cpu.r[0] & FLAG_T != 0, "apsr read carries the EPSR.T bit");
}

#[test]
fn msr_writes_the_condition_flags_only() {
    let mut cpu = thumb32(&[
        0xf380_8800, // msr apsr_nzcvq, r0
    ]);
    cpu.r[0] = FLAG_Z | FLAG_V;
    let mode = cpu.cpsr & 0x1f;
    run(&mut cpu, 1);
    assert_eq!(cpu.cpsr & 0xf800_0000, FLAG_Z | FLAG_V);
    assert_eq!(cpu.cpsr & 0x1f, mode, "msr apsr never changes the mode");
}

#[test]
fn cpsid_and_cpsie_toggle_the_interrupt_mask() {
    let mut cpu = thumb32(&[
        0xf3af_8340, // cpsid i
        0xf3af_8240, // cpsie i
    ]);
    cpu.cpsr &= !FLAG_I;
    run(&mut cpu, 1);
    assert!(cpu.cpsr & FLAG_I != 0, "cpsid i sets the I mask");
    run(&mut cpu, 1);
    assert!(cpu.cpsr & FLAG_I == 0, "cpsie i clears the I mask");
}

#[test]
fn hints_are_no_ops_and_do_not_open_an_it_block() {
    let mut cpu = thumb(&[
        0xbf30, // wfi
        0x2001, // movs r0, #1
    ]);
    run(&mut cpu, 2);
    assert_eq!(cpu.r[0], 1, "wfi must not gate the following instruction");
}

// ---- IT blocks ---------------------------------------------------------------

#[test]
fn it_block_executes_when_the_condition_holds() {
    let mut cpu = thumb(&[
        0x2800, // cmp r0, #0
        0xbf08, // it eq
        0x2001, // movs r0, #1
        0x2202, // movs r2, #2
    ]);
    cpu.r[0] = 0;
    run(&mut cpu, 4);
    assert_eq!(cpu.r[0], 1, "the IT slot executed with Z set");
    assert_eq!(cpu.r[2], 2);
}

#[test]
fn it_block_skips_when_the_condition_fails() {
    let mut cpu = thumb(&[
        0x2800, // cmp r0, #0
        0xbf08, // it eq
        0x2001, // movs r0, #1 (skipped)
        0x2202, // movs r2, #2
    ]);
    cpu.r[0] = 5;
    run(&mut cpu, 4);
    assert_eq!(cpu.r[0], 5, "the IT slot was skipped");
    assert_eq!(cpu.r[2], 2);
}

#[test]
fn it_block_covers_exactly_one_instruction() {
    let mut cpu = thumb(&[
        0x2800, // cmp r0, #0
        0xbf08, // it eq
        0x2001, // movs r0, #1
        0x2202, // movs r2, #2
    ]);
    cpu.r[0] = 0;
    cpu.r[2] = 0;
    run(&mut cpu, 4);
    assert_eq!(cpu.r[0], 1);
    assert_eq!(cpu.r[2], 2, "instructions after the IT block run unconditionally");
}

// ---- ARM state (needed by BLX) ----------------------------------------------

#[test]
fn arm_svc_reaches_the_service_layer() {
    // svc #0x101 from A32 state; the HLE layer must record the call site.
    let mut cpu = arm(&[0xef01_0101]);
    run(&mut cpu, 1);
    assert_eq!(cpu.svc_calls.len(), 1);
    assert_eq!(cpu.svc_calls[0].0, BASE);
    assert_eq!(cpu.svc_calls[0].1, 0x01_0101, "24-bit SVC immediate");
}

// ---- ARM state interworking --------------------------------------------------

/// A32 `blx <imm>` (`1111 101H imm24`) always enters Thumb state, even though
/// the target address is even. Routing it through "the low bit picks the state"
/// left the firmware executing Thumb code in A32 mode, which is how the boot
/// derailed into a data table at 0x30d57790.
#[test]
fn arm_blx_immediate_enters_thumb_for_an_even_target() {
    // target = pc + 8 + (imm24 << 2) = BASE + 0x48, which is even.
    let mut cpu = arm(&[0xfa00_0010]); // blx BASE+0x48
    assert!(!cpu.thumb(), "starts in A32 state");
    run(&mut cpu, 1);
    assert!(cpu.thumb(), "blx <imm> forces Thumb state");
    assert_eq!(cpu.r[15], BASE + 0x48);
    assert_eq!(
        cpu.r[14],
        BASE + 4,
        "LR keeps the even address of the A32 instruction after the BLX"
    );
}

#[test]
fn arm_blx_immediate_h_bit_selects_a_halfword_target() {
    // H (bit 24) is bit 1 of the target: the callee is Thumb, so a 2-mod-4 entry
    // point is legal and must NOT be rounded down. 0xfb00_0010 at BASE therefore
    // enters at BASE + 0x4a, not BASE + 0x48.
    let mut cpu = arm(&[0xfb00_0010]); // blx with H = 1
    run(&mut cpu, 1);
    assert!(cpu.thumb());
    assert_eq!(cpu.r[15], BASE + 0x4a, "H is bit 1 of the Thumb target");
    assert_eq!(cpu.r[14], BASE + 4, "LR stays the even A32 return address");
}

#[test]
fn arm_blx_immediate_h_bit_can_reach_a_real_thumb_prologue() {
    // Two bytes below the halfword-aligned entry lies unrelated code; landing on
    // bit 1 must execute the prologue that actually starts there.
    let mut cpu = arm(&[0xfb00_0010]); // blx BASE+0x4a
    poke(&mut cpu, BASE + 0x4a, &[0x07, 0x20, 0x70, 0x47]); // movs r0,#7 ; bx lr
    run(&mut cpu, 3);
    assert_eq!(cpu.r[0], 7, "the 2-mod-4 entry executed its own code");
    assert!(!cpu.thumb());
    assert_eq!(cpu.r[15], BASE + 4);
}

#[test]
fn arm_blx_immediate_can_enter_thumb_code() {
    // The callee is real Thumb code (`movs r0, #7 ; bx lr`), so returning must
    // restore A32 state from the even LR value.
    let mut cpu = arm(&[0xfa00_0010]); // blx BASE+0x48
    poke(&mut cpu, BASE + 0x48, &[0x07, 0x20, 0x70, 0x47]); // movs r0,#7 ; bx lr
    run(&mut cpu, 3);
    assert_eq!(cpu.r[0], 7);
    assert!(!cpu.thumb(), "bx to an even address returns to A32");
    assert_eq!(cpu.r[15], BASE + 4);
}

#[test]
fn plain_arm_branch_stays_in_arm_state() {
    let mut cpu = arm(&[0xea00_0010]); // b BASE+0x48
    run(&mut cpu, 1);
    assert!(!cpu.thumb(), "b never changes the instruction set state");
    assert_eq!(cpu.r[15], BASE + 0x48);
    assert_eq!(cpu.r[14], 0, "b does not link");
}

#[test]
fn arm_swp_atomically_exchanges_word_including_rd_equals_rm() {
    // Exact firmware encoding at 0x3072da34 (`swp r2, r1, [r0]` = 0xe100_2091)
    // plus Rd == Rm (`swp r1, r1, [r0]` = 0xe100_1091) where the loaded value
    // must win over the stored value.
    let mut cpu = arm(&[0xe100_2091, 0xe100_1091]);
    let slot = BASE + 0x100;
    cpu.bus.write32(slot, 0xdead_beef);
    cpu.r[0] = slot;
    cpu.r[1] = 1;
    run(&mut cpu, 1);
    assert_eq!(cpu.r[2], 0xdead_beef);
    assert_eq!(cpu.bus.read32(slot), 1);

    cpu.r[1] = 0xcafe_babe;
    run(&mut cpu, 1);
    assert_eq!(cpu.r[1], 1, "Rd == Rm receives the old memory value");
    assert_eq!(cpu.bus.read32(slot), 0xcafe_babe, "memory receives the incoming Rm");
}

#[test]
fn arm_swpb_exchanges_single_byte_without_disturbing_neighbors() {
    let mut cpu = arm(&[0xe140_2091]); // swpb r2, r1, [r0]
    let slot = BASE + 0x100;
    cpu.bus.write32(slot, 0x1122_3344);
    cpu.r[0] = slot + 1;
    cpu.r[1] = 0x0000_01aa;
    run(&mut cpu, 1);
    assert_eq!(cpu.r[2], 0x33, "SWPB zero-extends the replaced byte");
    assert_eq!(cpu.bus.read32(slot), 0x1122_aa44, "adjacent bytes stay untouched");
}

// ---- fault contract ---------------------------------------------------------

#[test]
fn undecoded_words_report_their_encoding() {
    // ORN with an unallocated opcode nibble stays undecoded on purpose.
    let word = 0xf1f0_0000u32 | 0x0000_0f00; // op = 0b1111 in the mod-imm group
    let mut cpu = thumb32(&[word]);
    match run_allow_fault(&mut cpu, 1) {
        Some(Fault::Unimplemented { pc, opcode, thumb, .. }) => {
            assert_eq!(pc, BASE);
            assert_eq!(opcode, word);
            assert!(thumb);
        }
        other => panic!("expected an unimplemented fault, got {other:?}"),
    }
}

#[test]
fn lenient_mode_records_undecoded_words_instead_of_stopping() {
    let word = 0xf1f0_0f00u32;
    let mut cpu = thumb32(&[word]);
    cpu.lenient = true;
    run(&mut cpu, 1);
    assert_eq!(cpu.skipped, vec![(BASE, word)]);
    assert_eq!(cpu.instructions, 1);
}

#[test]
fn lenient_mode_is_off_by_default() {
    let cpu = thumb(&[0xbf08]);
    assert!(!cpu.lenient);
    assert!(cpu.skipped.is_empty());
}



// ---- ARMv5TE: carry chains, misc space, PC operands ---------------------------

/// Run one A32 word with the given r0..r3 and carry; returns the CPU after it.
fn arm1(word: u32, regs: [u32; 4], carry: bool) -> Cpu {
    let mut cpu = arm(&[word]);
    cpu.r[..4].copy_from_slice(&regs);
    cpu.cpsr = if carry { cpu.cpsr | FLAG_C } else { cpu.cpsr & !FLAG_C };
    cpu.step().unwrap();
    cpu
}

fn nzcv(cpu: &Cpu) -> (bool, bool, bool, bool) {
    let f = |bit| cpu.cpsr & bit != 0;
    (f(FLAG_N), f(FLAG_Z), f(FLAG_C), f(FLAG_V))
}

#[test]
fn arm_carry_chain_flags_include_the_incoming_carry() {
    // sbcs r0, r1, #0 — the high half of a 64-bit `0 < 100000000` compare.
    let c = arm1(0xe2d1_0000, [9, 0, 0, 0], false);
    assert_eq!((c.r[0], nzcv(&c)), (u32::MAX, (true, false, false, false)));
    let c = arm1(0xe2d1_0000, [9, 0, 0, 0], true);
    assert_eq!((c.r[0], nzcv(&c)), (0, (false, true, true, false)));
    // adcs r0, r1, r2
    let c = arm1(0xe0b1_0002, [9, u32::MAX, 0, 0], false);
    assert_eq!((c.r[0], nzcv(&c)), (u32::MAX, (true, false, false, false)));
    let c = arm1(0xe0b1_0002, [9, u32::MAX, 0, 0], true);
    assert_eq!((c.r[0], nzcv(&c)), (0, (false, true, true, false)));
    // rscs r0, r1, #0
    let c = arm1(0xe2f1_0000, [9, 0, 0, 0], false);
    assert_eq!((c.r[0], nzcv(&c)), (u32::MAX, (true, false, false, false)));
}

#[test]
fn arm_clz_writes_its_result_and_leaves_the_flags() {
    for (value, zeros) in [(0, 32), (1, 31), (0x0001_0000, 15), (u32::MAX, 0)] {
        let c = arm1(0xe16f_0f11, [9, value, 0, 0], true); // clz r0, r1
        assert_eq!((c.r[0], nzcv(&c)), (zeros, (false, false, true, false)));
    }
}

#[test]
fn arm_halfword_multiplies() {
    let (a, b) = (0x0003_fffe, 0xfffb_0007); // halves: top 3 / -5, bottom -2 / 7
    let run = |word| arm1(word, [1000, a, b, 100], false).r[0] as i32;
    assert_eq!(run(0xe160_0281), -14); // smulbb r0, r1, r2
    assert_eq!(run(0xe160_02a1), 21); // smultb
    assert_eq!(run(0xe160_02c1), 10); // smulbt
    assert_eq!(run(0xe160_02e1), -15); // smultt
    assert_eq!(run(0xe100_3281), 86); // smlabb r0, r1, r2, r3
    assert_eq!(run(0xe120_02a1), ((a as i64 * 7) >> 16) as i32); // smulwb
    assert_eq!(run(0xe120_3281), ((a as i64 * 7) >> 16) as i32 + 100); // smlawb
    // smlalbb r0, r3, r1, r2 borrows through the 64-bit accumulator.
    let c = arm1(0xe143_0281, [1, a, b, 0], false);
    assert_eq!((c.r[0] as i32, c.r[3]), (-13, u32::MAX));
}

#[test]
fn arm_saturating_arithmetic() {
    let max = i32::MAX as u32;
    assert_eq!(arm1(0xe102_0051, [0, max, 1, 0], false).r[0], max); // qadd r0, r1, r2
    assert_eq!(arm1(0xe122_0051, [0, 5, 7, 0], false).r[0] as i32, -2); // qsub
    let c = arm1(0xe142_0051, [0, 0, max, 0], false); // qdadd saturates the doubling
    assert_eq!((c.r[0], c.cpsr >> 27 & 1), (max, 1));
}

#[test]
fn arm_pc_operands_read_eight_ahead() {
    assert_eq!(arm1(0xe1a0_000f, [0; 4], false).r[0], BASE + 8); // mov r0, pc
    let mut cpu = arm(&[0xe1df_00b0, 0, 0x0000_beef]); // ldrh r0, [pc]
    cpu.step().unwrap();
    assert_eq!(cpu.r[0], 0xbeef);
}

#[test]
fn arm_unknown_miscellaneous_encodings_fault_instead_of_running_as_compares() {
    let mut cpu = arm(&[0xe120_0070]); // bkpt
    assert!(matches!(cpu.step(), Err(Fault::Unimplemented { .. })));
}
