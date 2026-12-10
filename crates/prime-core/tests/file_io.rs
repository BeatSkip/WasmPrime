// Task 7: real file bytes behind CreateFile / ReadFile / FileSize.
mod support;
use prime_core::svc;
use prime_core::vfs::Vfs;
use support::{boot, call, scratch, workspace, SERIAL};

/// `SDKLIB_CreateFile` (refs/primeu2/PrimU/interrupts.h:685; the live census
/// reaches it at 0x102a7). primeshim's prototype is
/// `uint32_t SDKLIB_CreateFile(const char *name)`
/// (refs/primeshim/src/system_shim.c:1016).
const CREATE_FILE: u32 = 0x102a7;
/// `SDKLIB__filesize` (loader file table).
const FILE_SIZE: u32 = 0x100cb;
/// `SDKLIB__ReadFile` (refs/primeshim/src/filesystem.c:1586).
const READ_FILE: u32 = 0x100f0;
/// `SDKLIB__CloseFile` (refs/primeshim/src/filesystem.c:1548).
const CLOSE_FILE: u32 = 0x100ef;

/// Size of the committed `workspace/A/WINDOW/SYSTEM/SDKLIB.DLL`, pinned with
/// `stat -c%s`: the size must come from the file, not from any built-in table.
const WORKSPACE_SDKLIB_LEN: u32 = 30208;

/// Write a NUL-terminated ASCII string into a scratch slot, return its guest
/// address (`CreateFile` takes a `const char *`, so no UTF-16 here).
fn write_cstr(soc: &mut prime_core::Soc, slot: u32, text: &str) -> u32 {
    let addr = scratch(soc, slot);
    for (i, b) in text.as_bytes().iter().enumerate() {
        soc.cpu.bus.write8(addr + i as u32, *b as u32);
    }
    soc.cpu.bus.write8(addr + text.len() as u32, 0);
    addr
}

/// `CreateFile(name, desired_access, share_mode, disposition)` — the Win32
/// shape primeu2 binds (refs/primeu2/PrimU/svc_devices.cpp:392). Our arm
/// reads the name; the rest is the caller's bookkeeping.
fn create_file(soc: &mut prime_core::Soc, path: &str) -> u32 {
    let name = write_cstr(soc, 1, path);
    call(soc, CREATE_FILE, [name, 0x8000_0000, 0, 3]) // GENERIC_READ, share 0, OPEN_EXISTING
}

/// `_filesize(handle)` → the file's size in bytes.
fn file_size(soc: &mut prime_core::Soc, handle: u32) -> u32 {
    call(soc, FILE_SIZE, [handle, 0, 0, 0])
}

/// `_ReadFile(handle, buf, 16)` → the bytes that actually arrived.
///
/// The buffer is read back straight from the DRAM window (as
/// `support::read_cstr` does): `Bus::read8` needs `&mut` for MMIO
/// bookkeeping, and a read-back of data the service just wrote must not
/// create device traffic.
fn read_first_16(soc: &mut prime_core::Soc, handle: u32) -> Vec<u8> {
    let buf = scratch(soc, 2);
    let n = call(soc, READ_FILE, [handle, buf, 16, 0]);
    let base = soc.cpu.bus.base;
    let ram = &soc.cpu.bus.ram;
    let off = buf.wrapping_sub(base) as usize;
    if off + n as usize > ram.len() {
        return Vec::new();
    }
    ram[off..off + n as usize].to_vec()
}

/// `_CloseFile(handle)` → 1 when the handle was open, else 0.
fn close_file(soc: &mut prime_core::Soc, handle: u32) -> u32 {
    call(soc, CLOSE_FILE, [handle, 0, 0, 0])
}

#[test]
fn opening_the_real_sdklib_dll_returns_its_bytes_and_size() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    svc::attach_workspace(Vfs::from_dir(&workspace()).unwrap());
    let mut soc = boot().unwrap();
    let handle = create_file(&mut soc, "A:\\WINDOW\\SYSTEM\\SDKLIB.DLL");
    assert_ne!(handle, 0, "the file exists in the workspace");
    let size = file_size(&mut soc, handle);
    assert_eq!(size, WORKSPACE_SDKLIB_LEN, "size comes from the file, not the built-in table");
    assert_eq!(read_first_16(&mut soc, handle).len(), 16);
    assert_eq!(close_file(&mut soc, handle), 1);
}

#[test]
fn a_missing_file_is_an_error_and_leaves_no_handle() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    svc::attach_workspace(Vfs::from_dir(&workspace()).unwrap());
    let mut soc = boot().unwrap();
    assert_eq!(create_file(&mut soc, "A:\\NOPE.DAT"), 0);
    assert_eq!(svc::open_file_count(), 0);
}

#[test]
fn stdio_streams_write_through_and_keep_their_own_cursor() {
    use support::write_utf16;
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    svc::attach_workspace(Vfs::from_dir(&workspace()).unwrap());
    let mut soc = boot().unwrap();
    let path = write_utf16(&mut soc, 4, "C:\\DATA\\T.bin");
    let open = |soc: &mut prime_core::Soc, mode: &str| {
        let mode = write_utf16(soc, 6, mode);
        call(soc, 0x1026f, [path, mode, 0, 0])
    };
    assert_eq!(open(&mut soc, "rb+"), 0, "not there yet");
    let w = open(&mut soc, "wb+");
    let r = open(&mut soc, "rb");
    assert!(w != 0 && r != 0 && w != r);
    let text = write_cstr(&mut soc, 7, "hello");
    assert_eq!(call(&mut soc, 0x100d7, [text, 1, 5, w]), 5); // fwrite
    assert_eq!(call(&mut soc, 0x100d7, [text, 1, 5, r]), 0, "opened for reading only");
    let buf = scratch(&soc, 8);
    assert_eq!(call(&mut soc, 0x100d4, [buf, 1, 64, r]), 5); // fread stops at EOF
    assert_eq!(support::read_cstr(&soc, buf, 5), "hello");
    assert_eq!(call(&mut soc, 0x100cf, [w, -2i32 as u32, 2, 0]), 0); // fseek from the end
    assert_eq!(call(&mut soc, 0x100d0, [w, 0, 0, 0]), 3); // ftell
    assert_eq!(call(&mut soc, 0x100ca, [w, 0, 0, 0]), 0); // fclose
    assert_eq!(call(&mut soc, 0x100ca, [w, 0, 0, 0]), u32::MAX, "already closed");
    assert_eq!(file_size(&mut soc, r), 5);
}

#[test]
fn a_sub_file_is_a_window_the_guest_can_move() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    svc::attach_workspace(Vfs::from_dir(&workspace()).unwrap());
    let mut soc = boot().unwrap();
    let dat = create_file(&mut soc, "A:\\dummy.DAT");
    let whole = Vfs::from_dir(&workspace()).unwrap().resolve("A:\\dummy.DAT").unwrap();
    let sub = call(&mut soc, 0x100f3, [dat, 0x400, 0x100, 0]);
    assert_eq!(call(&mut soc, 0x100f2, [sub, 0, 0, 0]), 0x100);
    assert_eq!(close_file(&mut soc, dat), 1, "the sub-file outlives its parent");
    // What the firmware does to skip the container's header (0x30615a0c).
    soc.cpu.bus.write32(sub + 8, 0x400 + 0x1c);
    soc.cpu.bus.write32(sub + 12, 0x100 - 0x1c);
    assert_eq!(read_first_16(&mut soc, sub), whole[0x41c..0x42c]);
    assert_eq!(call(&mut soc, 0x100f1, [sub, 0x100, 0, 0]), u32::MAX, "past the window");
    assert_eq!(call(&mut soc, 0x100f1, [sub, -4i32 as u32, 2, 0]), 0);
    assert_eq!(read_first_16(&mut soc, sub), whole[0x4fc..0x500]);
}

#[test]
fn profile_strings_round_trip_through_an_ini_file() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    svc::attach_workspace(Vfs::from_dir(&workspace()).unwrap());
    let mut soc = boot().unwrap();
    let file = write_cstr(&mut soc, 1, "C:\\SYSTEM\\MYSET.INI");
    let section = write_cstr(&mut soc, 2, "ENV");
    let key = write_cstr(&mut soc, 3, "PBITS");
    let out = scratch(&soc, 5);
    let sp = scratch(&soc, 15);
    let get = |soc: &mut prime_core::Soc| {
        soc.cpu.bus.write32(sp + 8, 32); // the gate pushed two words
        soc.cpu.bus.write32(sp + 12, file);
        let n = call(soc, 0x10111, [section, key, 0, out]) as usize;
        support::read_cstr(soc, out, n)
    };
    assert_eq!(get(&mut soc), "0", "the committed file says PBITS=0");
    let value = write_cstr(&mut soc, 4, "42");
    assert_eq!(call(&mut soc, 0x10112, [section, key, value, file]), 1);
    assert_eq!(get(&mut soc), "42");
}
