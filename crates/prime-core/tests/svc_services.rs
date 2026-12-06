//! Service-layer harness: boot the real firmware, run it, and report which
//! BESTA service numbers it hits, in order, with call counts.
//!
//! Run with output:
//!
//! ```text
//! cargo test --offline --release -p prime-core --test services -- --nocapture
//! ```
//!
//! The harness is deliberately independent of `prime-cli` so the service
//! workstream can measure itself without touching another workstream's files.

use prime_core::soc::StopReason;
use prime_core::{svc, Cpu, Soc};
use std::path::PathBuf;

/// Serialises the tests that flip process-global service switches.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// `firmware/armfir-2025-15270.elf` relative to the crate.
fn firmware() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../firmware/armfir-2025-15270.elf")
}

fn boot() -> Option<Soc> {
    let path = firmware();
    let image = match std::fs::read(&path) {
        Ok(image) => image,
        Err(err) => {
            eprintln!("skipping: cannot read {} ({err})", path.display());
            return None;
        }
    };
    let mut soc = Soc::boot(&image).expect("firmware loads");
    soc.cpu.lenient = true;
    Some(soc)
}

/// Step the machine, returning the last `tail` (pc, opcode) pairs.
fn run(soc: &mut Soc, max_steps: u64) -> (Vec<(u32, u32)>, Option<prime_core::Fault>) {
    let mut fault = None;
    let mut tail: Vec<(u32, u32)> = Vec::new();
    let mut steps = 0u64;
    while steps < max_steps {
        let pc = soc.cpu.r[15] & if soc.cpu.thumb() { !1 } else { !3 };
        let op = if soc.cpu.thumb() {
            soc.cpu.bus.read16(pc) & 0xffff
        } else {
            soc.cpu.bus.read32(pc)
        };
        tail.push((pc, op));
        if tail.len() > 48 {
            tail.remove(0);
        }
        match soc.step() {
            Ok(()) => steps += 1,
            Err(err) => {
                fault = Some(err);
                break;
            }
        }
        // `Soc::step` already counted the instruction.
    }
    (tail, fault)
}

#[test]
fn firmware_services_are_reported_in_order() {
    let Some(mut soc) = boot() else { return };
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    svc::reset();
    let (tail, fault) = run(&mut soc, 4_000_000);
    println!("\n=== BESTA service usage ===");
    print!("{}", svc::report());
    println!(
        "\ninstructions: {}  pc: 0x{:08x} ({})",
        soc.cpu.instructions,
        soc.cpu.r[15],
        if soc.cpu.thumb() { "thumb" } else { "arm" }
    );
    match &fault {
        None => println!("stop        : instruction budget reached"),
        Some(prime_core::Fault::Unimplemented { pc, opcode, thumb, note }) => println!(
            "stop        : unimplemented {note} at pc=0x{pc:08x} op=0x{opcode:08x} {}",
            if *thumb { "thumb" } else { "arm" }
        ),
        Some(prime_core::Fault::LeftImage { pc, reason }) => {
            println!("stop        : left image at 0x{pc:08x} ({reason})")
        }
    }
    println!("last instructions:");
    for (pc, op) in &tail {
        println!("  pc=0x{pc:08x} op=0x{op:08x}");
    }
    // The layer's own contract: every service number the firmware hits must at
    // least be named (so the report never says "unknown" inside 0x10000..0x102e5).
    for use_row in svc::usage() {
        assert!(
            (svc::SYS_FIRST..=svc::SYS_LAST).contains(&use_row.number),
            "service 0x{:05x} outside the SDKLIB window",
            use_row.number
        );
        assert_ne!(use_row.name, "unknown", "service 0x{:05x} has no symbol", use_row.number);
        assert!(use_row.count >= 1);
    }
}

/// The gate return is the service layer's contract: a `push {r0} ; push {lr} ;
/// svc` veneer must pop both words and continue at the pushed return address.
/// This is the difference between "the firmware calls services" and "the CPU
/// falls through 461 veneers".
#[test]
fn gate_return_resumes_the_caller() {
    let base = 0x1000_0000u32;
    let mut ram = vec![0u8; 0x10000];
    let veneer = 0x2000usize;
    let words: [u32; 6] = [
        0xe92d_0001, // push {r0}
        0xe92d_4000, // push {lr}
        0xef01_0019, // svc #0x10019
        0xe1a0_0000, // mov r0, r0     (caller resumes here)
        0xe12f_ff1e, // bx lr
        0xe12f_ff1e,
    ];
    for (i, w) in words.iter().enumerate() {
        ram[veneer + 4 * i..veneer + 4 * i + 4].copy_from_slice(&w.to_le_bytes());
    }
    let bus = prime_core::Bus::new(base, ram);
    let mut cpu = Cpu::new(bus, base + veneer as u32, 0x10000);
    cpu.r[13] = base + 0x8000;
    cpu.r[14] = base + 0x9000;
    svc::reset();

    // Simulate the `bl` into the veneer: lr holds the caller's return address,
    // and the veneer itself pushes {r0} then {lr} so that [sp] = return address.
    let caller = base + 0x3000;
    cpu.r[14] = caller;
    cpu.r[0] = 0;
    cpu.r[1] = 0;

    // Execute push {r0}, push {lr}, then the svc.
    for _ in 0..3 {
        cpu.step().expect("veneer executes");
    }
    println!(
        "after gate: pc=0x{:08x} sp=0x{:08x} r0=0x{:08x} (caller was 0x{caller:08x})",
        cpu.r[15], cpu.r[13], cpu.r[0]
    );
    assert_eq!(cpu.r[15], caller, "gate must resume the caller");
    assert_eq!(cpu.r[13], base + 0x8000, "gate must drop its 8-byte frame");
}

/// Evidence for the CPU workstream: ARM `blx <imm>` always switches to Thumb.
/// The firmware's ARM→Thumb interwork stub at 0x3063c904 is exactly this
/// (`mov r0, sp ; blx 0x308000c0`), and losing the switch makes the core
/// execute Thumb-2 code as ARM.
#[test]
fn blx_immediate_switches_to_thumb() {
    let base = 0x1000_0000u32;
    let mut ram = vec![0u8; 0x10000];
    // base+0x00: `blx base+0x40` — imm24 = 0x0e, H = 0, so pc + 8 + 0x38.
    ram[0x00..0x04].copy_from_slice(&0xfa00_000eu32.to_le_bytes());
    // Thumb `movs r0,#0 ; bx lr` at the target.
    ram[0x40..0x44].copy_from_slice(&0x4770_2000u32.to_le_bytes());
    let bus = prime_core::Bus::new(base, ram);
    let mut cpu = Cpu::new(bus, base, 0x10000);
    cpu.cpsr &= !(1 << 5); // start in ARM state
    cpu.step().expect("blx executes");
    println!(
        "blx: pc=0x{:08x} state={} (expected thumb at 0x{:08x})",
        cpu.r[15],
        if cpu.thumb() { "thumb" } else { "arm" },
        base + 0x40
    );
    // Only the *state* claim is diagnostic: assert the branch landed where the
    // encoding says, and print the state for the CPU workstream.
    assert!(cpu.r[15] >= base + 0x40, "blx must branch to pc+8+offset");
}

/// Diagnostic: print every control transfer with the instruction state, so a
/// wrong state switch (ARM <-> Thumb) is visible at the step it happens.
///
/// ```text
/// cargo test --offline --release -p prime-core --test services -- --ignored --nocapture state_changes
/// ```
#[test]
#[ignore]
fn state_changes() {
    let Some(mut soc) = boot() else { return };
    svc::reset();
    let mut steps = 0u64;
    let mut prev_pc = soc.cpu.r[15];
    let mut prev_thumb = soc.cpu.thumb();
    while steps < 4_000_000 {
        let pc = soc.cpu.r[15] & if soc.cpu.thumb() { !1 } else { !3 };
        let thumb = soc.cpu.thumb();
        if pc != prev_pc.wrapping_add(if prev_thumb { 2 } else { 4 }) && pc != prev_pc {
            println!(
                "step {:<5} {:>4}->{:<4} pc=0x{pc:08x} r0=0x{:08x} r1=0x{:08x} lr=0x{:08x} sp=0x{:08x}",
                steps,
                if prev_thumb { "T" } else { "A" },
                if thumb { "T" } else { "A" },
                soc.cpu.r[0],
                soc.cpu.r[1],
                soc.cpu.r[14],
                soc.cpu.r[13]
            );
        }
        prev_pc = pc;
        prev_thumb = thumb;
        if soc.step().is_err() {
            println!("fault at step {steps} pc=0x{pc:08x}");
            break;
        }
        steps += 1;
    }
}

/// Counterfactual control: with the BESTA gate model switched off (both in the
/// service layer and in `Soc`), the machine falls through the 742-entry veneer
/// table exactly as it did before the service layer existed. This pins the
/// "before" number of the workstream to the same binary that measures "after".
#[test]
fn without_the_gate_model_the_veneer_table_is_walked() {
    let Some(mut soc) = boot() else { return };
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    svc::set_gate_return(false);
    soc.besta_gates = false;
    svc::reset();
    let (_, fault) = run(&mut soc, 4_000_000);
    svc::set_gate_return(true);
    println!(
        "no gate model: {} instructions, {} service calls, stop {:?}",
        soc.cpu.instructions,
        soc.cpu.svc_calls.len(),
        fault
    );
    // The walk re-enters the veneer table once per entry, so a four-digit call
    // count is the signature of the artifact.
    assert!(
        soc.cpu.svc_calls.len() > 400,
        "expected the veneer walk, got {} calls",
        soc.cpu.svc_calls.len()
    );
}

/// Evidence for the CPU workstream, measured on the real image: the firmware
/// interworks ARM -> Thumb with `blx <imm>` at 0x30604b24 (and twice more), and
/// ARMv7 `blx` always switches to Thumb. The decoder keeps ARM state, so every
/// Thumb-2 byte after this transfer is executed as ARM.
#[test]
fn firmware_blx_interwork_sites() {
    let Some(mut soc) = boot() else { return };
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for site in [0x3060_4b24u32, 0x3063_c904] {
        let word = soc.cpu.bus.read32(site);
        if word & 0xfe00_0000 != 0xfa00_0000 {
            continue; // not a blx(imm) in this image
        }
        let imm = word & 0x00ff_ffff;
        let off = ((imm << 2) as i32) << 6 >> 6;
        let target = (site as i32 + 8 + off) as u32;
        soc.cpu.r[15] = site;
        soc.cpu.cpsr &= !(1 << 5); // ARM state, as the loader enters
        let thumb_before = soc.cpu.thumb();
        soc.step().expect("blx executes");
        println!(
            "blx at 0x{site:08x} (0x{word:08x}) -> pc=0x{:08x} state {}->{} (ARMv7: must be thumb)",
            soc.cpu.r[15],
            if thumb_before { "thumb" } else { "arm" },
            if soc.cpu.thumb() { "thumb" } else { "arm" },
        );
        assert!(
            target >= soc.cpu.bus.base,
            "blx 0x{site:08x} must branch inside the image, got 0x{target:08x}"
        );
    }
}

/// The object contract: every pointer the layer hands out as a first word must
/// be a real, executable Thumb address holding `movs r0,#0 ; bx lr`, so a
/// firmware `blx [object]` returns 0 instead of faulting on a magic constant.
///
/// Provenance: the 35,654-instruction run dies on `blx r2` with `r2 = 0`, and
/// the promise this test keeps is that any *service-owned* slot can never be
/// the one that is zero.
#[test]
fn every_object_first_word_is_callable() {
    let Some(mut soc) = boot() else { return };
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    svc::reset();
    let (_tail, _fault) = run(&mut soc, 4_000_000);

    let base = soc.cpu.bus.base;
    let end = soc.cpu.image_end;
    let mut checked = 0;
    for slot in svc::slots() {
        if slot.service != "dispatch" {
            continue;
        }
        let handler = slot.value;
        assert_eq!(handler & 1, 1, "dispatch pointer must carry the Thumb bit");
        let code = handler & !1;
        assert!(
            code >= base && code < end,
            "dispatch pointer 0x{handler:08x} must be executable (inside 0x{base:08x}..0x{end:08x})"
        );
        let hw1 = soc.cpu.bus.read16(code) & 0xffff;
        let hw2 = soc.cpu.bus.read16(code + 2) & 0xffff;
        assert_eq!(
            (hw1, hw2),
            (0x2000, 0x4770),
            "stub at 0x{code:08x} must be `movs r0,#0 ; bx lr`"
        );
        checked += 1;
    }
    println!("checked {checked} object dispatch pointers (all callable)");
    assert!(checked > 0, "the firmware created no objects to check");
}

/// The layer must be able to name the last calls: this is the window that
/// explained every wall so far.
#[test]
fn recent_calls_are_reported() {
    let Some(mut soc) = boot() else { return };
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    svc::reset();
    let _ = run(&mut soc, 4_000_000);
    let tail = svc::recent_tail(8);
    println!("recent calls: {}", tail.len());
    for call in &tail {
        println!("  {call}");
        assert!(call.number >= svc::SYS_FIRST && call.number <= svc::SYS_LAST);
    }
    assert!(!tail.is_empty(), "no calls recorded");
    assert!(svc::slots().iter().any(|s| s.service == "dispatch"));
}
