//! Shared helpers for this plan's integration tests (see the plan's
//! "Test support" section): the firmware fixture, DRAM scratch slots, and a
//! direct `svc::dispatch` call path that bypasses the BESTA gate return.
//!
//! Each test binary picks the subset it needs, so unused helpers here are
//! expected, not bit rot.

// A test binary that only boots never calls `call`/`write_utf16`/… — fine.
#![allow(dead_code)]

use std::path::PathBuf;

/// Serialises tests that touch the service layer: its accounting is
/// process-global, so two boots must not interleave their counters.
pub static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The firmware fixture every test boots. Present in this repository; when it
/// is not, [`boot`] skips the test with a `skipping:` line.
pub fn firmware_path() -> std::path::PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../firmware/armfir-2025-15270.elf")
}

/// Boot the fixture, or `None` (with a `skipping:` line on stderr) when it
/// cannot be read or parsed.
pub fn boot() -> Option<prime_core::Soc> {
    let path = firmware_path();
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) => {
            eprintln!("skipping: cannot read {}: {err}", path.display());
            return None;
        }
    };
    match prime_core::Soc::boot(&bytes) {
        Ok(soc) => Some(soc),
        Err(err) => {
            eprintln!("skipping: cannot boot {}: {err}", path.display());
            None
        }
    }
}

/// The committed Disk A/C tree (created by the plan's Task 4; until then the
/// path does not resolve and the VFS tests treat that as a skip).
pub fn workspace() -> std::path::PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../workspace")
}

/// DRAM scratch for a guest struct: `bus.base + 0x8000 + 0x40 * slot`.
pub fn scratch(soc: &prime_core::Soc, slot: u32) -> u32 {
    soc.cpu.bus.base + 0x8000 + 0x40 * slot
}

/// Call service `number` with `r0..r3` through `svc::dispatch`, return `r0`.
///
/// The `pc` passed to the dispatcher is 0 — below its `pc < 8` veneer guard,
/// so the gate-return path does not fire and the caller keeps control of the
/// machine. `sp` points at a scratch slot, so 5th-and-later arguments (which
/// the dispatcher reads above the frame) land in known DRAM.
pub fn call(soc: &mut prime_core::Soc, number: u32, args: [u32; 4]) -> u32 {
    soc.cpu.r[0] = args[0];
    soc.cpu.r[1] = args[1];
    soc.cpu.r[2] = args[2];
    soc.cpu.r[3] = args[3];
    soc.cpu.r[13] = scratch(soc, 15);
    prime_core::svc::dispatch(&mut soc.cpu, 0, number)
}

/// UTF-16LE encode `text` into a DRAM scratch slot, return its guest address.
///
/// The string is NUL-terminated (`u16 0`), because the reference's UTF-16
/// service arguments are C wide strings (`refs/primeshim/src/filesystem.c:1023`).
pub fn write_utf16(soc: &mut prime_core::Soc, slot: u32, text: &str) -> u32 {
    let addr = scratch(soc, slot);
    let mut off = 0u32;
    for unit in text.encode_utf16() {
        soc.cpu.bus.write16(addr + off, unit as u32);
        off += 2;
    }
    soc.cpu.bus.write16(addr + off, 0);
    addr
}

/// Read a NUL-terminated guest string, bounded by `max` bytes.
///
/// Reads the DRAM window directly (as the wasm crate's `prime_peek32` does):
/// `Bus::read8` needs `&mut` for its MMIO bookkeeping, and a test reading
/// back data it just wrote must not create device traffic.
pub fn read_cstr(soc: &prime_core::Soc, addr: u32, max: usize) -> String {
    if addr == 0 {
        return String::new();
    }
    let base = soc.cpu.bus.base;
    let ram = &soc.cpu.bus.ram;
    let mut out = String::new();
    for i in 0..max {
        let off = addr.wrapping_add(i as u32).wrapping_sub(base) as usize;
        if off >= ram.len() {
            break;
        }
        let b = ram[off];
        if b == 0 {
            break;
        }
        out.push(b as char);
    }
    out
}
