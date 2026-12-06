//! Battery of probes for the `blx` that reaches the dispatcher at 0x306019A2 —
//! the instruction the 35,654-instruction run dies on.
//!
//! The firmware's ARM code at 0x30bc0e28 executes
//!
//! ```text
//!   0x30bc0e18  e59f00cc   ldr  r0, [pc, #0xcc]
//!   0x30bc0e1c  e59f10cc   ldr  r1, [pc, #0xcc]
//!   0x30bc0e20  e3a03080   mov  r3, #0x80
//!   0x30bc0e24  e3a02010   mov  r2, #0x10
//!   0x30bc0e28  fbe902dc   blx  0x306019a2          <- H = 1
//! ```
//!
//! `BLX(imm)` computes `target = Align(PC,4) + SignExtend(imm24:'00', 32) + (H << 1)`.
//! With `H = 1` the target is **0x306019a2**, the prologue of a dispatcher:
//!
//! ```text
//!   0x306019a2  b5ff   push {r0-r7,lr}     ; 9 words: lr lands at [sp,#32]
//!   0x306019a4  b081   sub  sp, #4         ; lr at [sp,#36], args at [sp,#40]
//!   0x306019a6  001c   movs r4, r3
//!   0x306019a8  000e   movs r6, r1
//! ```
//!
//! Two bytes lower, 0x306019a0, is `e7dc` = `b 0x3060195c`, the back edge of the
//! *previous* function's loop. Entering there runs the dispatcher body with no
//! frame, so `ldr r2, [sp, #40]` at 0x30601968 reads a stack word the caller
//! never wrote (this call site passes only r0-r3) → `r2 = 0` → `blx r2` → pc = 0.
//!
//! Run with:
//! ```text
//! cargo test --offline --release -p prime-core --test svc_blx_probe -- --nocapture
//! cargo test --offline --release -p prime-core --test svc_blx_probe -- --ignored --nocapture
//! ```

use prime_core::{svc, Soc};
use std::path::PathBuf;

/// The ARM call site, its encoding, and the ARMv7 target (H = 1).
const BLX_PC: u32 = 0x30bc_0e28;
const BLX_WORD: u32 = 0xfbe9_02dc;
const DISPATCHER: u32 = 0x3060_19a2;
/// What the interpreter computes for the same instruction (H bit dropped).
const WRONG_TARGET: u32 = 0x3060_19a0;

fn firmware() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../firmware/armfir-2025-15270.elf")
}

fn boot() -> Option<Soc> {
    let path = firmware();
    let Ok(image) = std::fs::read(&path) else {
        eprintln!("skipping: cannot read {}", path.display());
        return None;
    };
    let mut soc = Soc::boot(&image).expect("firmware loads");
    soc.cpu.lenient = true;
    svc::reset();
    Some(soc)
}

/// Run to the `blx` at [`BLX_PC`] in ARM state.
fn run_to_call(soc: &mut Soc) {
    let mut steps = 0u64;
    while steps < 4_000_000 {
        if soc.cpu.r[15] == BLX_PC && !soc.cpu.thumb() {
            return;
        }
        if soc.step().is_err() {
            panic!("firmware faulted before reaching 0x{BLX_PC:08x}");
        }
        steps += 1;
    }
    panic!("never reached 0x{BLX_PC:08x}");
}

/// Report (do not fail on) what the interpreter computes for this `blx`.
///
/// The H bit belongs to the decoder workstream; this probe exists so the number
/// stays visible in every test run and the evidence is reproducible.
#[test]
fn blx_reaches_the_dispatcher() {
    let Some(mut soc) = boot() else { return };
    run_to_call(&mut soc);
    assert_eq!(soc.cpu.bus.read32(BLX_PC), BLX_WORD, "call-site encoding");

    let imm = (BLX_WORD & 0x00ff_ffff) as i32;
    let off = ((imm << 2) as i32) << 6 >> 6;
    let h = ((BLX_WORD >> 24) & 1) << 1;
    let expected = (BLX_PC as i32 + 8 + off + h as i32) as u32;
    assert_eq!(expected, DISPATCHER);

    soc.step().expect("blx executes");
    println!(
        "blx 0x{BLX_PC:08x} (H={}) -> pc=0x{:08x} state={} | ARMv7 target 0x{expected:08x}",
        h >> 1,
        soc.cpu.r[15],
        if soc.cpu.thumb() { "thumb" } else { "arm" }
    );
    assert!(soc.cpu.thumb(), "BLX(imm) must switch to Thumb");
    if soc.cpu.r[15] != expected {
        println!(
            "  WALL: the H bit of BLX(imm) is dropped, so the dispatcher is entered at \
             0x{:08x} (its loop back edge) instead of its prologue",
            soc.cpu.r[15]
        );
    }
}

/// Strict version: fails until `BLX(imm)` adds `H << 1` to the target.
#[test]
#[ignore = "known decoder gap: BLX(imm) ignores the H bit (bit 24)"]
fn blx_h_bit_is_applied() {
    let Some(mut soc) = boot() else { return };
    run_to_call(&mut soc);
    soc.step().expect("blx executes");
    assert_eq!(soc.cpu.r[15], DISPATCHER, "BLX(imm) must add H << 1");
}

/// Counterfactual: replay the run and, at the call, resume where ARMv7 says to.
///
/// If applying the H bit turns the 35k-instruction run into something much
/// longer, the wall is the decoder and not the service boundary.
#[test]
fn shadow_run_from_the_correct_entry() {
    let Some(mut soc) = boot() else { return };
    run_to_call(&mut soc);
    soc.step().expect("blx executes");
    if soc.cpu.r[15] == WRONG_TARGET {
        // Re-enter the dispatcher at its prologue, exactly as a fixed decoder
        // would: only the pc changes, the registers the call set up stay.
        soc.cpu.r[15] = DISPATCHER;
    }
    let mut steps = 0u64;
    let mut fault = None;
    let mut tail: Vec<(u32, u32)> = Vec::new();
    while steps < 4_000_000 {
        let pc = soc.cpu.r[15] & if soc.cpu.thumb() { !1 } else { !3 };
        let op = if soc.cpu.thumb() {
            soc.cpu.bus.read16(pc) & 0xffff
        } else {
            soc.cpu.bus.read32(pc)
        };
        tail.push((pc, op));
        if tail.len() > 10 {
            tail.remove(0);
        }
        if pc == 0x3060_1972 {
            // The dispatcher is about to call its 5th argument. Show the frame,
            // the slot, and who last wrote it.
            let sp = soc.cpu.r[13];
            let slot_addr = sp.wrapping_add(40);
            let slot = soc.cpu.bus.read32(slot_addr);
            println!(
                "at blx r2 (0x30601972): lr=0x{:08x} sp=0x{sp:08x} [sp+40]=0x{slot:08x} (from 0x{slot_addr:08x})",
                soc.cpu.r[14]
            );
            match soc.cpu.bus.last_writer(slot_addr) {
                Some((v, wpc, size)) => {
                    println!("  last writer of the slot: pc=0x{wpc:08x} wrote 0x{v:08x} ({size} byte(s))")
                }
                None => println!("  last writer of the slot: none — reset value"),
            }
            print!("{}", svc::report());
        }
        match soc.step() {
            Ok(()) => steps += 1,
            Err(err) => {
                fault = Some(err);
                break;
            }
        }
    }
    println!(
        "shadow run from 0x{DISPATCHER:08x}: {} instructions total, pc=0x{:08x} ({}), wall {:?}",
        soc.cpu.instructions,
        soc.cpu.r[15],
        if soc.cpu.thumb() { "thumb" } else { "arm" },
        fault
    );
    for (pc, op) in &tail {
        println!("  pc=0x{pc:08x} op=0x{op:08x}");
    }
    print!("{}", svc::report());
}
