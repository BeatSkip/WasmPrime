// crates/prime-core/tests/find.rs
mod support;
use prime_core::vfs::Vfs;
use support::{boot, call, scratch, workspace, SERIAL};

const FIND_FIRST: u32 = 0x10270;
const FIND_NEXT: u32 = 0x10271;

/// Write `pattern` as UTF-16 into scratch slot 1, call `_wfindfirst`, return its `r0`.
fn find_first(soc: &mut prime_core::Soc, pattern: &str, ctx: u32) -> i32 {
    let pat = support::write_utf16(soc, 1, pattern);
    call(soc, FIND_FIRST, [pat, ctx, 0xFFFF, 0]) as i32     // attrib_mask 0xFFFF = everything
}

fn find_next(soc: &mut prime_core::Soc, ctx: u32) -> i32 {
    call(soc, FIND_NEXT, [ctx, 0, 0, 0]) as i32
}

/// One guest word straight from the DRAM window: `Bus::read32` needs `&mut`
/// for its MMIO bookkeeping and `found_name` is pinned to `&Soc`, the same
/// trade `support::read_cstr` already makes (Batch A's ruling).
fn peek32(soc: &prime_core::Soc, addr: u32) -> u32 {
    let base = soc.cpu.bus.base;
    let off = addr.wrapping_sub(base) as usize;
    let ram = &soc.cpu.bus.ram;
    if off + 4 > ram.len() {
        return 0;
    }
    u32::from_le_bytes([ram[off], ram[off + 1], ram[off + 2], ram[off + 3]])
}

/// The 8.3 short name the service left in the context (`filename`, +0x04).
fn found_name(soc: &prime_core::Soc, ctx: u32) -> String {
    support::read_cstr(soc, peek32(soc, ctx + 0x04), 12)
}

fn enumerate(soc: &mut prime_core::Soc, pattern: &str, ctx: u32) -> Vec<String> {
    let mut out = Vec::new();
    if find_first(soc, pattern, ctx) == 0 {
        out.push(found_name(soc, ctx));
        while find_next(soc, ctx) == 0 {
            out.push(found_name(soc, ctx));
        }
    }
    out
}

#[test]
fn enumeration_returns_every_entry_once_then_stops() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    prime_core::svc::attach_workspace(Vfs::from_dir(&workspace()).unwrap());
    let mut soc = boot().unwrap();
    let ctx = scratch(&soc, 0);

    let names = enumerate(&mut soc, "A:\\WINDOW\\SYSTEM\\*.*", ctx);
    assert!(names.iter().any(|n| n.eq_ignore_ascii_case("SDKLIB.DLL")), "got {names:?}");
    let unique: std::collections::HashSet<_> = names.iter().collect();
    assert_eq!(names.len(), unique.len(), "no entry is reported twice: {names:?}");
    assert_eq!(enumerate(&mut soc, "A:\\WINDOW\\SYSTEM\\*.*", ctx), names, "a fresh scan repeats the order");
}

#[test]
fn a_pattern_that_matches_nothing_is_exhausted_immediately() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    prime_core::svc::attach_workspace(Vfs::from_dir(&workspace()).unwrap());
    let mut soc = boot().unwrap();
    let ctx = scratch(&soc, 0);
    assert_eq!(find_first(&mut soc, "C:\\DATA\\*.ZZZ", ctx), -1, "no match is -1, as in _afindnext");
    assert_eq!(find_next(&mut soc, ctx), -1, "and it stays exhausted");
}

#[test]
fn a_directory_that_does_not_exist_or_is_a_file_is_an_error_not_a_walk() {
    // Review focus 2: the answer must not come from the host filesystem.
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    prime_core::svc::attach_workspace(Vfs::from_dir(&workspace()).unwrap());
    let mut soc = boot().unwrap();
    let ctx = scratch(&soc, 0);
    assert_eq!(find_first(&mut soc, "A:\\NOPE\\*.*", ctx), -1, "missing directory");
    assert_eq!(find_first(&mut soc, "A:\\dummy.DAT\\*.*", ctx), -1, "a file is not a directory");
    assert_eq!(find_first(&mut soc, "A:\\*.*", ctx), 0, "the root does enumerate");
    assert!(find_next(&mut soc, ctx) >= -1, "and it ends rather than spinning");
}

#[test]
fn two_handles_on_one_directory_do_not_share_position() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    prime_core::svc::attach_workspace(Vfs::from_dir(&workspace()).unwrap());
    let mut soc = boot().unwrap();
    let (a, b) = (scratch(&soc, 0), scratch(&soc, 1));
    assert_eq!(find_first(&mut soc, "A:\\WINDOW\\SYSTEM\\*.*", a), 0);
    assert_eq!(find_first(&mut soc, "A:\\WINDOW\\SYSTEM\\*.*", b), 0);
    let first_of_a = found_name(&soc, a);
    find_next(&mut soc, a);                       // advance a
    assert_eq!(found_name(&soc, b), first_of_a, "b still stands where it started");
}
