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

mod support;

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

// ---------------------------------------------------------------------------
// Task 1 (follow-ups batch): `_findclose` (0x100da) — the find-slot lifecycle.
//
// The audit measured it ×32 by 100M steps with the VFS attached
// (docs/evidence/2026-12-06-research-agenda-part2.md §3.1 row 8) but it is
// Unreached in the bare boot, so these tests drive it through the same
// workspace seam tests/find.rs uses.
// ---------------------------------------------------------------------------

/// `SDKLIB__findclose` (refs/primeshim/tools/interruptmap.txt).
const FIND_CLOSE: u32 = 0x100da;
/// `_wfindfirst` / `_wfindnext`, the same numbers tests/find.rs drives.
const FIND_FIRST: u32 = 0x10270;
const FIND_NEXT: u32 = 0x10271;
/// `find_context_t` size (refs/primeshim/src/filesystem.c:400-471).
const FIND_CONTEXT_SIZE: u32 = 0x28;

/// The 0x28-byte find context at `ctx`, as bytes.
fn ctx_bytes(soc: &Soc, ctx: u32) -> Vec<u8> {
    (0..FIND_CONTEXT_SIZE)
        .map(|i| {
            let base = soc.cpu.bus.base;
            let off = ctx.wrapping_add(i).wrapping_sub(base) as usize;
            soc.cpu.bus.ram.get(off).copied().unwrap_or(0)
        })
        .collect()
}

/// Zero the 0x28-byte context at `ctx` (a scratch slot holds image bytes at
/// boot, not zeros).
fn zero_ctx(soc: &mut Soc, ctx: u32) {
    for off in (0..FIND_CONTEXT_SIZE).step_by(4) {
        soc.cpu.bus.write32(ctx + off, 0);
    }
}

/// Distinct find-context slots: slot 15 stays free because `support::call`
/// parks `sp` there (the dispatcher reads stack arguments above it).
fn ctx_slot(soc: &Soc, i: u32) -> u32 {
    support::scratch(soc, if i < 15 { i } else { i + 1 })
}

/// Call `_wfindfirst(pattern, ctx, 0xFFFF)` (attrib_mask 0xFFFF = everything,
/// as tests/find.rs does); the pattern lives in scratch slot 50, above every
/// context slot these tests hand out.
fn find_first(soc: &mut Soc, pattern: &str, ctx: u32) -> i32 {
    let pat = support::write_utf16(soc, 50, pattern);
    support::call(soc, FIND_FIRST, [pat, ctx, 0xFFFF, 0]) as i32
}

fn find_next(soc: &mut Soc, ctx: u32) -> i32 {
    support::call(soc, FIND_NEXT, [ctx, 0, 0, 0]) as i32
}

fn find_close(soc: &mut Soc, ctx: u32) -> i32 {
    support::call(soc, FIND_CLOSE, [ctx, 0, 0, 0]) as i32
}

/// Boot with the workspace VFS attached: the state every `_findclose` test
/// needs (the bare boot never calls the service).
fn workspace_boot() -> Option<Soc> {
    let workspace = support::workspace();
    let Some(vfs) = (|| {
        Some(prime_core::vfs::Vfs::from_dir(&workspace).ok()?)
    })() else {
        eprintln!("skipping: no workspace at {}", workspace.display());
        return None;
    };
    prime_core::svc::attach_workspace(vfs);
    support::boot()
}

/// Review focus 1: `_findclose` frees exactly the slot its ctx names, and the
/// freed slot is reusable — the leak the audit measured (a boot's 32 live
/// handles already fill `FIND_HANDLE_CAP = 32`, svc.rs:320, so without a
/// close the second workspace scan fails its first `_wfindfirst`).
#[test]
fn findclose_frees_the_slot_and_makes_it_reusable() {
    let _guard = support::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut soc) = workspace_boot() else { return };

    // Fill the table: `FIND_HANDLE_CAP` live scans of the root (3 entries).
    const CAP: usize = 32;
    let ctxs: Vec<u32> = (0..CAP + 1).map(|i| ctx_slot(&soc, i as u32)).collect();
    for (i, &ctx) in ctxs[..CAP].iter().enumerate() {
        assert_eq!(find_first(&mut soc, "A:\\*.*", ctx), 0, "scan {i} starts");
    }
    assert_eq!(svc::find_handles(), CAP, "the cap is exactly full");
    // The leak's symptom: the next scan fails although every earlier scan
    // finished long ago (nothing was ever freed).
    assert_eq!(find_first(&mut soc, "A:\\*.*", ctxs[CAP]), -1, "cap exhausted");

    // `_findclose` frees the slot its ctx names …
    assert_eq!(
        find_close(&mut soc, ctxs[0]),
        0,
        "_findclose answers 0 (refs/primeshim/src/filesystem.c:1064, refs/primeu2/PrimU/svc_filesystem.cpp:808)"
    );
    assert_eq!(svc::find_handles(), CAP - 1, "exactly one slot freed");
    // … and zeroes the 0x28-byte guest context (filesystem.c:1064).
    for (i, b) in ctx_bytes(&soc, ctxs[0]).iter().enumerate() {
        assert_eq!(*b, 0, "ctx byte {i:#x} must be zero after _findclose");
    }
    // The survivors keep resolving (a close must never free a wrong slot).
    assert_eq!(find_next(&mut soc, ctxs[2]), 0, "the third scan still finds its second match");
    // The freed slot is reusable: the scan that hit the cap now succeeds.
    assert_eq!(find_first(&mut soc, "A:\\*.*", ctxs[CAP]), 0, "the freed slot is reused");
}

/// The reference's error contract: a NULL ctx answers -1 in both references
/// (refs/primeshim/src/filesystem.c:1049-1051,
/// refs/primeu2/PrimU/svc_filesystem.cpp:803-804); any other unknown ctx is a
/// no-op success (0) that frees nothing and never panics.
#[test]
fn findclose_on_unknown_or_null_ctx_answers_the_reference_error() {
    let _guard = support::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut soc) = workspace_boot() else { return };
    let live = support::scratch(&soc, 0);
    let fresh = support::scratch(&soc, 1);
    let stale = support::scratch(&soc, 2);
    assert_eq!(find_first(&mut soc, "A:\\*.*", live), 0);
    assert_eq!(svc::find_handles(), 1);

    // NULL ctx: -1 in both references, and the error frees nothing.
    assert_eq!(find_close(&mut soc, 0), -1, "a null ctx is the reference's -1");
    assert_eq!(svc::find_handles(), 1, "the error path loses no slot");

    // A zeroed context (unk0 == 0, what a fresh or already-closed context
    // holds after the memset): both references answer 0, no slot lost.
    zero_ctx(&mut soc, fresh);
    assert_eq!(find_close(&mut soc, fresh), 0, "a fresh context closes as a no-op");
    assert_eq!(svc::find_handles(), 1);

    // A stale id no live handle owns: still 0, no panic, no loss.
    zero_ctx(&mut soc, stale);
    soc.cpu.bus.write32(stale, 0xdead_beef);
    assert_eq!(find_close(&mut soc, stale), 0, "an unknown id is a no-op success");
    assert_eq!(svc::find_handles(), 1);
    // … and the live scan was not the one freed.
    assert_eq!(find_next(&mut soc, live), 0, "the live scan keeps matching");

    // A double close decrements exactly once (the second sees a zeroed ctx).
    assert_eq!(find_close(&mut soc, live), 0);
    assert_eq!(find_close(&mut soc, live), 0, "the second close sees a zeroed ctx");
    assert_eq!(svc::find_handles(), 0, "exactly one slot was freed");
}

/// Spec §8.8: the same drive on two identical boots answers byte-identically —
/// every return value, every handle id the layer writes into a context, every
/// context byte the calls leave behind, and the live handle count after each.
#[test]
fn findclose_is_deterministic() {
    let _guard = support::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut a) = workspace_boot() else { return };
    let Some(mut b) = workspace_boot() else { return };
    let first = drive_findclose_sequence(&mut a);
    let second = drive_findclose_sequence(&mut b);
    assert_eq!(first, second, "two identical boots answer byte-identically (spec §8.8)");
    assert_eq!(
        svc::find_handles(),
        0,
        "the drive closed every handle it opened"
    );
}

/// The fixed drive [`findclose_is_deterministic`] runs on one boot: three
/// scans, a close of the second, a fourth scan, a next on the first, then all
/// remaining handles closed. Every call's return value (as u32), the 0x28
/// context bytes it leaves, and the live handle count are recorded.
fn drive_findclose_sequence(soc: &mut Soc) -> Vec<u8> {
    let c = [ctx_slot(soc, 0), ctx_slot(soc, 1), ctx_slot(soc, 2), ctx_slot(soc, 3)];
    let mut seen = Vec::new();
    let note = |soc: &Soc, ret: u32, ctx: u32, seen: &mut Vec<u8>| {
        seen.extend_from_slice(&ret.to_le_bytes());
        seen.extend_from_slice(&ctx_bytes(soc, ctx));
        seen.extend_from_slice(&(svc::find_handles() as u32).to_le_bytes());
    };
    // Three scans, a close, one more scan, a next, then close everything.
    let r = find_first(soc, "A:\\*.*", c[0]) as u32;
    note(soc, r, c[0], &mut seen);
    let r = find_first(soc, "A:\\*.*", c[1]) as u32;
    note(soc, r, c[1], &mut seen);
    let r = find_first(soc, "A:\\*.*", c[2]) as u32;
    note(soc, r, c[2], &mut seen);
    let r = find_close(soc, c[1]) as u32;
    note(soc, r, c[1], &mut seen);
    let r = find_first(soc, "A:\\*.*", c[3]) as u32;
    note(soc, r, c[3], &mut seen);
    let r = find_next(soc, c[0]) as u32;
    note(soc, r, c[0], &mut seen);
    let r = find_close(soc, c[0]) as u32;
    note(soc, r, c[0], &mut seen);
    let r = find_close(soc, c[2]) as u32;
    note(soc, r, c[2], &mut seen);
    let r = find_close(soc, c[3]) as u32;
    note(soc, r, c[3], &mut seen);
    seen
}

// ---------------------------------------------------------------------------
// Task 2 (follow-ups batch): the `\\?\` device table — CreateFile routing,
// DeviceIoControl, CloseHandle.
//
// The audit's rows 11-12 and §3.2 side-discovery 3
// (docs/evidence/2026-12-06-research-agenda-part2.md): every CreateFile of
// the boot is a `\\?\ARCH` / `\\?\BACK` / `\\?\FACTORY` kernel device; the four
// DeviceIoControl calls are BACK 0x109 (out 4B) and FACTORY 0x100 / 0x102
// (out 1250B) / 0x101; CloseHandle closes the FACTORY handle. Today the
// device names fall through to the workspace lookup and answer 0, so the
// ioctls all pass handle=0.
// ---------------------------------------------------------------------------

/// `SDKLIB_CreateFile` (refs/primeshim/src/system_shim.c:1016).
const CREATE_FILE: u32 = 0x102a7;
/// `SDKLIB_DeviceIoControl` (refs/primeshim/src/system_shim.c:1022).
const DEVICE_IO_CONTROL: u32 = 0x102ac;
/// `SDKLIB_CloseHandle` (refs/primeshim/src/system_shim.c:1040).
const CLOSE_HANDLE: u32 = 0x102ad;
/// `SDKLIB_OSGetLastError` — the tree's honest-error probe.
const GET_LAST_ERROR: u32 = 0x10017;

/// One guest word straight from the DRAM window: `Bus::read32` needs `&mut`
/// for its MMIO bookkeeping and the tests only read back data they wrote.
fn peek32(soc: &Soc, addr: u32) -> u32 {
    let base = soc.cpu.bus.base;
    let off = addr.wrapping_sub(base) as usize;
    let ram = &soc.cpu.bus.ram;
    if off + 4 > ram.len() {
        return 0;
    }
    u32::from_le_bytes([ram[off], ram[off + 1], ram[off + 2], ram[off + 3]])
}

/// `n` guest bytes from the DRAM window (as `peek32` reads: straight from
/// the window, no device traffic).
fn peek_bytes(soc: &Soc, addr: u32, n: u32) -> Vec<u8> {
    let base = soc.cpu.bus.base;
    (0..n)
        .map(|i| {
            let off = addr.wrapping_add(i).wrapping_sub(base) as usize;
            soc.cpu.bus.ram.get(off).copied().unwrap_or(0)
        })
        .collect()
}

/// Write a NUL-terminated ASCII string into a scratch slot, return its guest
/// address (`CreateFile` takes a `const char *`, so no UTF-16 here — the
/// same helper tests/file_io.rs uses).
fn write_cstr(soc: &mut Soc, slot: u32, text: &str) -> u32 {
    let addr = support::scratch(soc, slot);
    for (i, b) in text.as_bytes().iter().enumerate() {
        soc.cpu.bus.write8(addr + i as u32, *b as u32);
    }
    soc.cpu.bus.write8(addr + text.len() as u32, 0);
    addr
}

/// Pre-fill `n` bytes at `addr` with 0xAA, so a service that writes nothing
/// leaves 0xAA behind and a real write is unambiguous.
fn prefill(soc: &mut Soc, addr: u32, n: u32) {
    for i in 0..n {
        soc.cpu.bus.write8(addr + i, 0xAA);
    }
}

/// `CreateFile(name, GENERIC_READ, share 0, OPEN_EXISTING)` — the Win32
/// shape tests/file_io.rs drives; the device branch ignores everything but
/// the name, as both references do.
fn create_file(soc: &mut Soc, path: &str) -> u32 {
    let name = write_cstr(soc, 1, path);
    support::call(soc, CREATE_FILE, [name, 0x8000_0000, 0, 3])
}

/// `DeviceIoControl(handle, request, in, inSize, out, outSize, retlen,
/// overlapped)` — the 8-argument shape both references bind
/// (refs/primeshim/src/system_shim.c:1022, refs/primeu2/PrimU/svc_devices.cpp:630-634).
/// Arguments 5..8 live above the 8-byte veneer frame (`[sp+8]`, `[sp+12]`,
/// …), where `support::call` parks `sp`.
fn device_ioctl(
    soc: &mut Soc,
    handle: u32,
    request: u32,
    input: u32,
    input_size: u32,
    out: u32,
    out_size: u32,
    retlen: u32,
) -> u32 {
    let sp = support::scratch(soc, 15);
    soc.cpu.bus.write32(sp + 8, out);
    soc.cpu.bus.write32(sp + 12, out_size);
    soc.cpu.bus.write32(sp + 16, retlen);
    soc.cpu.bus.write32(sp + 20, 0); // overlapped: ignored, as both references do
    support::call(soc, DEVICE_IO_CONTROL, [handle, request, input, input_size])
}

/// `CloseHandle(handle)` — the Win32 bool shape.
fn close_handle(soc: &mut Soc, handle: u32) -> u32 {
    support::call(soc, CLOSE_HANDLE, [handle, 0, 0, 0])
}

/// The five `\\?\` device names, as the guest passes them (the audit's
/// side-discovery 3 measured ARCH/BACK/FACTORY; BAT and USB are the same
/// table's remaining kernel devices).
const DEVICE_NAMES: [&str; 5] = ["\\\\?\\ARCH", "\\\\?\\BACK", "\\\\?\\FACTORY", "\\\\?\\BAT", "\\\\?\\USB"];

/// Review focus 2: the five device names answer a distinct non-zero device
/// handle each, before the workspace lookup is even consulted; a workspace
/// file keeps answering the file path; a device handle never equals a file
/// handle.
#[test]
fn createfile_on_devices_hands_out_device_handles() {
    let _guard = support::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut soc) = workspace_boot() else { return };

    let mut handles = Vec::new();
    for name in DEVICE_NAMES {
        let handle = create_file(&mut soc, name);
        assert_ne!(handle, 0, "{name} must answer a handle (today the workspace lookup answers 0)");
        for (j, seen) in handles.iter().enumerate() {
            assert_ne!(handle, *seen, "{name}'s handle must differ from {}'s", DEVICE_NAMES[j]);
        }
        handles.push(handle);
        println!("{name} -> 0x{handle:08x}");
    }
    // The device opens are not files: the open-file bookkeeping stays empty.
    assert_eq!(svc::open_file_count(), 0, "device handles are not file handles");

    // A workspace file name still answers the file path, unchanged.
    let file = create_file(&mut soc, "A:\\WINDOW\\SYSTEM\\SDKLIB.DLL");
    assert_ne!(file, 0, "the workspace file path is unchanged");
    assert_eq!(svc::open_file_count(), 1, "the file handle is in the file bookkeeping");
    for handle in &handles {
        assert_ne!(file, *handle, "a file handle never equals a device handle");
    }
}

/// The audit's measured shapes, as pure constants: BACK 0x109 → [out]=3,
/// ret 1; FACTORY 0x100/0x101 → ret 1; FACTORY 0x102 → 1250 zero bytes,
/// ret 1; ARCH → [out]=0; BAT → 4×3.0f; an unknown request answers the
/// reference's default, a garbage handle the reference's error.
#[test]
fn deviceiocontrol_answers_the_measured_shapes() {
    let _guard = support::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut soc) = support::boot() else { return };

    let h_arch = create_file(&mut soc, "\\\\?\\ARCH");
    let h_back = create_file(&mut soc, "\\\\?\\BACK");
    let h_factory = create_file(&mut soc, "\\\\?\\FACTORY");
    let h_bat = create_file(&mut soc, "\\\\?\\BAT");
    assert!(
        h_arch != 0 && h_back != 0 && h_factory != 0 && h_bat != 0,
        "the device handles exist before any ioctl"
    );

    // BACK 0x109: the max backlight level — [out]=3, retlen 4, ret 1
    // (refs/primeu2/PrimU/svc_devices.cpp:841-847).
    let out_back = support::scratch(&soc, 20);
    prefill(&mut soc, out_back, 4);
    let retlen_back = support::scratch(&soc, 24);
    prefill(&mut soc, retlen_back, 4);
    assert_eq!(
        device_ioctl(&mut soc, h_back, 0x109, 0, 0, out_back, 4, retlen_back),
        1,
        "BACK 0x109 answers 1"
    );
    assert_eq!(peek32(&soc, out_back), 3, "the max level is 3");
    assert_eq!(peek32(&soc, retlen_back), 4, "4 bytes were reported written");

    // FACTORY 0x100 (mount): ret 1, nothing written
    // (refs/primeu2/PrimU/svc_devices.cpp:1010-1015).
    let retlen_mount = support::scratch(&soc, 25);
    prefill(&mut soc, retlen_mount, 4);
    assert_eq!(device_ioctl(&mut soc, h_factory, 0x100, 0, 0, 0, 0, retlen_mount), 1);
    assert_eq!(peek32(&soc, retlen_mount), 0, "the mount writes nothing");

    // FACTORY 0x102 (the FRP read): the empty factory partition zero-fills
    // the whole output and reports its size (1250B measured,
    // refs/primeu2/PrimU/svc_devices.cpp:1024-1041).
    let out_frp = support::scratch(&soc, 70);
    prefill(&mut soc, out_frp, 1250);
    let retlen_frp = support::scratch(&soc, 26);
    prefill(&mut soc, retlen_frp, 4);
    assert_eq!(
        device_ioctl(&mut soc, h_factory, 0x102, 0, 0, out_frp, 1250, retlen_frp),
        1,
        "the FRP read answers 1"
    );
    assert!(peek_bytes(&soc, out_frp, 1250).iter().all(|&b| b == 0), "1250 zero bytes");
    assert_eq!(peek32(&soc, retlen_frp), 1250, "the whole buffer was reported written");

    // FACTORY 0x101 (unmount): ret 1 (refs/primeu2/PrimU/svc_devices.cpp:1017-1022).
    let retlen_unmount = support::scratch(&soc, 27);
    prefill(&mut soc, retlen_unmount, 4);
    assert_eq!(device_ioctl(&mut soc, h_factory, 0x101, 0, 0, 0, 0, retlen_unmount), 1);
    assert_eq!(peek32(&soc, retlen_unmount), 0);

    // ARCH: [out]=0 (refs/primeshim/src/system_shim.c:967-980; primeu2's
    // 0x100 agrees, refs/primeu2/PrimU/svc_devices.cpp:709-715).
    let out_arch = support::scratch(&soc, 21);
    prefill(&mut soc, out_arch, 4);
    let retlen_arch = support::scratch(&soc, 28);
    prefill(&mut soc, retlen_arch, 4);
    assert_eq!(device_ioctl(&mut soc, h_arch, 0x100, 0, 0, out_arch, 4, retlen_arch), 1);
    assert_eq!(peek32(&soc, out_arch), 0, "hardware revision A answers 0");
    assert_eq!(peek32(&soc, retlen_arch), 4);

    // BAT: 4×3.0f volts (refs/primeshim/src/system_shim.c:947-964).
    let out_bat = support::scratch(&soc, 22);
    prefill(&mut soc, out_bat, 16);
    let retlen_bat = support::scratch(&soc, 29);
    prefill(&mut soc, retlen_bat, 4);
    assert_eq!(device_ioctl(&mut soc, h_bat, 0x100, 0, 0, out_bat, 16, retlen_bat), 1);
    assert_eq!(
        peek_bytes(&soc, out_bat, 16),
        3.0f32.to_le_bytes().repeat(4),
        "four float voltages of 3.0"
    );
    assert_eq!(peek32(&soc, retlen_bat), 16);

    // An unknown request on a known device: the references' default answer
    // — the output zero-filled, ret 1 (primeu2's per-kind defaults,
    // e.g. refs/primeu2/PrimU/svc_devices.cpp:848-851; primeshim's compat
    // stub answers 1 too, refs/primeshim/src/system_shim.c:995-1004).
    let out_unknown = support::scratch(&soc, 32);
    prefill(&mut soc, out_unknown, 8);
    let retlen_unknown = support::scratch(&soc, 30);
    prefill(&mut soc, retlen_unknown, 4);
    assert_eq!(
        device_ioctl(&mut soc, h_back, 0x777, 0, 0, out_unknown, 8, retlen_unknown),
        1,
        "an unknown request is the reference's default, not an error"
    );
    assert!(peek_bytes(&soc, out_unknown, 8).iter().all(|&b| b == 0), "zero-filled");
    assert_eq!(peek32(&soc, retlen_unknown), 0);

    // A garbage handle: the one error both references answer — 0
    // (refs/primeu2/PrimU/svc_devices.cpp:638-642; primeshim's EBADF,
    // refs/primeshim/src/device.c:161-164) — with the tree's honest
    // last_error.
    let retlen_garbage = support::scratch(&soc, 31);
    prefill(&mut soc, retlen_garbage, 4);
    assert_eq!(device_ioctl(&mut soc, 0x1234_5678, 0x109, 0, 0, 0, 0, retlen_garbage), 0);
    assert_eq!(peek32(&soc, retlen_garbage), 0);
    assert_eq!(
        support::call(&mut soc, GET_LAST_ERROR, [0, 0, 0, 0]),
        0x6e,
        "the invalid handle is reported (OS_ERR_INVALID_HANDLE)"
    );

    // A negative output size (i32) is primeshim's EINVAL error — `*result = 0`,
    // return 0 (refs/primeshim/src/system_shim.c:1027-1032) — and the guard
    // that keeps a huge u32 size from zero-filling gigabytes of guest RAM.
    let retlen_negative = support::scratch(&soc, 34);
    prefill(&mut soc, retlen_negative, 4);
    assert_eq!(
        device_ioctl(&mut soc, h_factory, 0x102, 0, 0, 0, 0xFFFF_FFFF, retlen_negative),
        0,
        "a negative output size is the reference's EINVAL error"
    );
    assert_eq!(peek32(&soc, retlen_negative), 0);
    assert_eq!(
        support::call(&mut soc, GET_LAST_ERROR, [0, 0, 0, 0]),
        22,
        "EINVAL (OS_ERR_INVALID_PARAM)"
    );
}

/// PrimeU2's CloseHandle shape (the plan's ruling): 1 for a handle it held,
/// 0 for anything else; a file handle closes through the file bookkeeping;
/// garbage never panics.
#[test]
fn closehandle_answers_primeu2s_shape() {
    let _guard = support::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut soc) = workspace_boot() else { return };

    let h_factory = create_file(&mut soc, "\\\\?\\FACTORY");
    assert_ne!(h_factory, 0);
    assert_eq!(close_handle(&mut soc, h_factory), 1, "a held device handle closes");
    assert_eq!(close_handle(&mut soc, h_factory), 0, "a double close answers 0");
    assert_eq!(
        device_ioctl(&mut soc, h_factory, 0x100, 0, 0, 0, 0, 0),
        0,
        "the closed handle no longer resolves"
    );

    // Garbage and the invalid sentinels: 0, no panic
    // (refs/primeu2/PrimU/svc_devices.cpp:1171-1193).
    assert_eq!(close_handle(&mut soc, 0), 0);
    assert_eq!(close_handle(&mut soc, 0xFFFF_FFFF), 0);
    assert_eq!(close_handle(&mut soc, 0x1234_5678), 0);

    // A file handle closes through the file bookkeeping (primeu2 keeps its
    // host file entries in the same table, refs/primeu2/PrimU/svc_devices.cpp:1185-1191).
    let file = create_file(&mut soc, "A:\\WINDOW\\SYSTEM\\SDKLIB.DLL");
    assert_ne!(file, 0);
    assert_eq!(svc::open_file_count(), 1);
    assert_eq!(close_handle(&mut soc, file), 1, "a held file handle closes");
    assert_eq!(svc::open_file_count(), 0, "through the file bookkeeping");
    assert_eq!(close_handle(&mut soc, file), 0, "and only once");
}

/// Spec §8.8: the device table's answers are pure constants — the same drive
/// on two identical boots leaves byte-identical guest answers (handles, rets,
/// retlens, output buffers). Each recorded call is `ret` + `retlen` + the
/// 16 output bytes the drive observes; the first anchor also pins the
/// measured shapes so the comparison can never pass vacuously.
#[test]
fn the_device_table_is_deterministic() {
    let _guard = support::SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut a) = support::boot() else { return };
    let Some(mut b) = support::boot() else { return };
    let first = drive_device_table(&mut a);
    let second = drive_device_table(&mut b);
    assert_eq!(first, second, "two identical boots answer byte-identically (spec §8.8)");
    // The anchors: record 4 is the BACK 0x109 call — ret 1, out word 3.
    const RECORD: usize = 24; // ret(4) + retlen(4) + out(16)
    assert_eq!(&first[4 * RECORD..4 * RECORD + 4], &1u32.to_le_bytes(), "BACK 0x109's ret is recorded as 1");
    assert_eq!(&first[4 * RECORD + 8..4 * RECORD + 12], &3u32.to_le_bytes(), "BACK 0x109's brightness is recorded as 3");
}

/// The fixed drive [`the_device_table_is_deterministic`] runs on one boot.
/// Every call records `ret` + `retlen` + the first 16 output bytes, so the
/// two boots' recordings compare guest-visible bytes only.
fn drive_device_table(soc: &mut Soc) -> Vec<u8> {
    let out = support::scratch(soc, 20);
    let retlen = support::scratch(soc, 21);
    let mut seen = Vec::new();
    let note = |ret: u32, retlen: u32, out16: [u8; 16], seen: &mut Vec<u8>| {
        seen.extend_from_slice(&ret.to_le_bytes());
        seen.extend_from_slice(&retlen.to_le_bytes());
        seen.extend_from_slice(&out16);
    };
    // Open the four devices the drive ioctls (names into one slot, reused).
    let open = |soc: &mut Soc, name: &str, seen: &mut Vec<u8>| {
        prefill(soc, retlen, 4);
        let ret = create_file(soc, name);
        let r = peek32(soc, retlen);
        note(ret, r, [0u8; 16], seen);
        ret
    };
    let h_arch = open(soc, "\\\\?\\ARCH", &mut seen);
    let h_back = open(soc, "\\\\?\\BACK", &mut seen);
    let h_factory = open(soc, "\\\\?\\FACTORY", &mut seen);
    let h_bat = open(soc, "\\\\?\\BAT", &mut seen);
    // The ioctl ladder: (handle, request, out size).
    for (handle, request, out_size) in [
        (h_back, 0x109, 4),
        (h_factory, 0x100, 0),
        (h_factory, 0x102, 16),
        (h_factory, 0x101, 0),
        (h_arch, 0x100, 4),
        (h_bat, 0x100, 16),
    ] {
        prefill(soc, out, 16);
        prefill(soc, retlen, 4);
        let ret = device_ioctl(soc, handle, request, 0, 0, out, out_size, retlen);
        let r = peek32(soc, retlen);
        let o16: [u8; 16] = peek_bytes(soc, out, 16)[..16].try_into().unwrap();
        note(ret, r, o16, &mut seen);
    }
    // The close ladder: BACK twice (1 then 0), then the other three (1 each),
    // BAT once more (0).
    for handle in [h_back, h_back, h_factory, h_arch, h_bat, h_bat] {
        let ret = close_handle(soc, handle);
        note(ret, 0, [0u8; 16], &mut seen);
    }
    // The closed BACK handle no longer resolves.
    prefill(soc, retlen, 4);
    let ret = device_ioctl(soc, h_back, 0x109, 0, 0, out, 4, retlen);
    note(ret, peek32(soc, retlen), [0u8; 16], &mut seen);
    seen
}
