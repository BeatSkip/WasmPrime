//! Task 8: the machine's identity — clock, serial, drive state, working
//! directory — is the feed's, not the host's.
//!
//! Everything the guest can ask about "what machine am I" answers from the
//! settings a feed pushes (`Feed::apply_to_svc`), and the clock advances with
//! executed instructions, never with the host clock: the same feed gives the
//! same answers on every host, in the CLI and in wasm (spec §8.8).
//!
//! The drive-state half (disk room, `_wmkdir`) answers from the *attached*
//! workspace tree — the same measurement the feed records, so a feed and a
//! loaded tree cannot disagree for the committed workspace — and "no tree
//! attached" answers "nothing" rather than panicking, because a census boot
//! attaches none.

mod support;
use prime_core::feed::Feed;
use prime_core::svc;
use support::{boot, call, read_cstr, scratch, workspace, write_utf16, SERIAL};

const GET_SYS_TIME: u32 = 0x100a5;
const GET_MASTER_ID_INFO: u32 = 0x100c1;
const FS_GET_DISK_ROOM_STATE: u32 = 0x100eb;
const GET_CURRENT_PATH_A: u32 = 0x10119;
const WMKDIR: u32 = 0x10277;

fn boot_with_feed(feed: &Feed) -> prime_core::Soc {
    svc::reset();
    feed.apply_to_svc();
    boot().unwrap()
}

/// `GetSysTime` into a scratch struct: [year, month, dow, day, hour, min, sec, ms].
///
/// Two corrections to the plan's own helper, both pinning behaviour instead
/// of yesterday's bug:
///
/// * the struct is eight *consecutive* `u16` fields (`SystemTime`,
///   `refs/primeshim/src/system_shim.c:282`), so the read stride is 2 bytes —
///   reading at a 4-byte stride would pin the old write-stride bug;
/// * `support::call` clobbers the guest's registers (`sp` included), so the
///   machine state is saved around the call — the helper measures the clock,
///   it must not move the boot (the second `run` of the clock test continues
///   the same boot).
fn get_sys_time(soc: &mut prime_core::Soc) -> [u32; 8] {
    let saved_r = soc.cpu.r;
    let saved_cpsr = soc.cpu.cpsr;
    let buf = scratch(soc, 2);
    call(soc, GET_SYS_TIME, [buf, 0, 0, 0]);
    let mut out = [0u32; 8];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = soc.cpu.bus.read16(buf + 2 * i as u32) as u32;
    }
    soc.cpu.r = saved_r;
    soc.cpu.cpsr = saved_cpsr;
    out
}

#[test]
fn the_feed_fully_determines_the_clock_and_the_serial() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let feed = Feed::default_for_boot();
    let read = |feed: &Feed| {
        let mut soc = boot_with_feed(feed);
        soc.run(300_000);
        let serial_buf = scratch(&soc, 3);
        let serial = call(&mut soc, GET_MASTER_ID_INFO, [serial_buf, 0, 0, 0]);
        (get_sys_time(&mut soc), serial)
    };
    assert_eq!(read(&feed), read(&feed), "same feed, same answers");
}

#[test]
fn the_clock_moves_with_instructions_not_with_the_host() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut soc = boot_with_feed(&Feed::default_for_boot());
    soc.run(100_000);
    // firmware build date 2025-01-31, boot at noon, 1 ms per 1000 instructions.
    assert_eq!(get_sys_time(&mut soc), [2025, 1, 5, 31, 12, 0, 0, 100]);
    soc.run(900_000);
    assert_eq!(get_sys_time(&mut soc), [2025, 1, 5, 31, 12, 0, 1, 0], "exactly 1 s later, by instruction count");
}

/// The identity block the references define: a 172-byte packed struct with the
/// version string at +0x28, the serial as a string at +0x3a and `u16` 1s at
/// +0x6e/+0x70 (`refs/primeshim/src/system_shim.c:774`,
/// `refs/primeu2/PrimU/svc_devices.cpp:74`). The references hardcode a
/// fabricated serial; ours is the feed's.
#[test]
fn the_master_id_block_matches_the_reference_shape_and_the_feed_serial() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut soc = boot_with_feed(&Feed::default_for_boot());
    let buf = scratch(&soc, 4);
    let ret = call(&mut soc, GET_MASTER_ID_INFO, [buf, 0, 0, 0]);
    assert_eq!(ret, 0, "the reference returns 0 (refs/primeshim/src/system_shim.c:797)");
    assert_eq!(read_cstr(&soc, buf + 0x28, 16), "V0.050.640", "version, as the reference fills it");
    assert_eq!(read_cstr(&soc, buf + 0x3a, 16), "0", "the feed's serial, as its decimal string");
    assert_eq!(soc.cpu.bus.read16(buf + 0x6e), 1);
    assert_eq!(soc.cpu.bus.read16(buf + 0x70), 1);

    // A feed edit changes the identity a replay reproduces: serial 4242 → "4242".
    let mut feed = Feed::default_for_boot();
    feed.serial = 4242;
    let mut soc = boot_with_feed(&feed);
    let buf = scratch(&soc, 4);
    call(&mut soc, GET_MASTER_ID_INFO, [buf, 0, 0, 0]);
    assert_eq!(read_cstr(&soc, buf + 0x3a, 16), "4242");
}

#[test]
fn the_current_path_answer_follows_the_settings() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // The default feed pins A:\ — the answer the service layer always gave.
    let mut soc = boot_with_feed(&Feed::default_for_boot());
    let ret = call(&mut soc, GET_CURRENT_PATH_A, [0, 0, 0, 0]);
    assert_eq!(read_cstr(&soc, ret, 8), "A:\\");
    // Settings pushed mid-boot are honoured too: the guest copy is cached per
    // content, so the arm cannot serve the stale A:\ string.
    svc::set_settings(svc::Settings { current_path: "C:\\", ..svc::Settings::default() });
    let ret = call(&mut soc, GET_CURRENT_PATH_A, [0, 0, 0, 0]);
    assert_eq!(read_cstr(&soc, ret, 8), "C:\\");
}

#[test]
fn the_disk_room_answer_is_the_attached_trees_measurement() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    // No workspace attached: the arm answers 0 and does not panic (a census
    // boot attaches nothing).
    svc::reset();
    let mut soc = boot().unwrap();
    let buf = scratch(&soc, 5);
    call(&mut soc, FS_GET_DISK_ROOM_STATE, [0, buf, 0, 0]);
    assert_eq!(soc.cpu.bus.read32(buf + 52), 0, "no tree attached: nothing to report");

    // The committed tree attached: the answer is the tree's own measurement —
    // the same bytes `feed::FREE_SPACE` records, so a feed and a loaded tree
    // cannot disagree.
    svc::reset();
    svc::attach_workspace(prime_core::vfs::Vfs::from_dir(&workspace()).unwrap());
    let mut soc = boot().unwrap();
    let buf = scratch(&soc, 5);
    call(&mut soc, FS_GET_DISK_ROOM_STATE, [0, buf, 0, 0]);
    assert_eq!(soc.cpu.bus.read32(buf + 52), prime_core::feed::FREE_SPACE[0]);

    // The drive is the working directory the settings pin.
    svc::set_settings(svc::Settings { current_path: "C:\\", ..svc::Settings::default() });
    call(&mut soc, FS_GET_DISK_ROOM_STATE, [0, buf, 0, 0]);
    assert_eq!(soc.cpu.bus.read32(buf + 52), prime_core::feed::FREE_SPACE[1]);
}

#[test]
fn a_wmkdir_creates_a_directory_in_the_attached_workspace() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    svc::reset();
    svc::attach_workspace(prime_core::vfs::Vfs::from_dir(&workspace()).unwrap());
    let mut soc = boot().unwrap();
    let path = write_utf16(&mut soc, 6, "A:\\NEWDIR");
    let ret = call(&mut soc, WMKDIR, [path, 0, 0, 0]);
    assert_eq!(ret, 0, "0 on success, as the reference answers (refs/primeshim/src/filesystem.c:1007)");
    assert!(svc::workspace_contains_dir("A:\\NEWDIR"), "the OS's own directory writes survive within the boot");

    // DOS is one level, and an existing name of either kind fails.
    let path = write_utf16(&mut soc, 6, "A:\\WINDOW");
    assert_eq!(call(&mut soc, WMKDIR, [path, 0, 0, 0]), 0xffff_ffff, "-1: the name already exists");
    let path = write_utf16(&mut soc, 6, "A:\\MISSING\\DEEPER");
    assert_eq!(call(&mut soc, WMKDIR, [path, 0, 0, 0]), 0xffff_ffff, "-1: the parent does not exist");

    // No workspace attached: failure, not a panic.
    svc::reset();
    let mut soc = boot().unwrap();
    let path = write_utf16(&mut soc, 6, "A:\\NOWHERE");
    assert_eq!(call(&mut soc, WMKDIR, [path, 0, 0, 0]), 0xffff_ffff);
}
