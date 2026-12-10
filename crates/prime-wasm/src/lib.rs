//! Dependency-free WebAssembly ABI for the emulator core.
//!
//! No wasm-bindgen: the module is loadable with plain
//! `WebAssembly.instantiate`, which keeps the artifact small and the build
//! offline. Every export takes and returns only integers (plus one 64-bit
//! counter that surfaces in JS as a BigInt), so the page needs no glue code.
//!
//! # Boot flow
//!
//! 1. `prime_alloc(len)` -> pointer, copy the firmware bytes there through
//!    `memory`.
//! 2. `prime_load(ptr, len)` -> 0 on success. Accepts **both** firmware
//!    containers: the PrimeShim ELF (`armfir.elf`, segments at `0x30600000`)
//!    and the update image (`HPPrime_OS.img`, mapped at `0x80000000`). The
//!    `.img` is an unencrypted 86-record G2 (i.MX6ULL Cortex-A7) update
//!    archive whose Record 0 is a bare-metal G2 OS — a different hardware
//!    stack from the G1 Besta ELF this HLE targets, so it boots its loader
//!    only here (docs/evidence/2026-12-06-research-agenda-part2.md §1).
//!    `prime_image_kind()` says which one was loaded and
//!    `prime_ram_base()` returns the RAM base for that image.
//! 3. `prime_dealloc(ptr, len)` to give the staging buffer back.
//! 4. `prime_run(max_steps)` -> 0 budget reached, 1 fault, 2 no machine.
//!    `prime_run_fast` ends in the same state sooner, without the instruction
//!    tail; with `prime_jit_*` the host can also have hot code translated to
//!    wasm (`Translator` in `web/machine.js`, `prime_core::jit`).
//!
//! # Exports
//!
//! Machine state: `prime_pc`, `prime_thumb`, `prime_instructions`,
//! `prime_last_fault`, `prime_mmio_*`, `prime_first_mmio_addr`,
//! `prime_ram_ptr`, `prime_ram_len`, `prime_ram_base`, `prime_image_kind`,
//! `prime_image_base`, `prime_entry_pc`.
//!
//! Service census (`prime_hle_rows/number/state/count`): every SDKLIB number
//! the firmware called, its call count and its provenance state (0 Derived,
//! 1 Ported, 2 Invented, 3 Unimplemented, 4 Unreached). `prime_run` marks the
//! served copy stale and the first `prime_hle_*` query after the run rebuilds
//! it once from `prime_core::svc::census()`; before any run the served census
//! is the pre-boot one (empty) — the parity gate the plan counts, exposed to
//! the page the same way `prime_mmio_*` exposes the peripheral map.
//!
//! Timer & delivery (`prime_ticks/callbacks/callbacks_suppressed`,
//! `prime_unmapped_count`, `prime_blocks_*`): the deterministic timer's
//! accounting — ticks elapsed, callbacks delivered and suppressed at exact
//! step boundaries, the unmapped residue (the timer block itself is mapped
//! device traffic), and the blocked-wait report, one row each through the
//! `prime_blocks_*` accessors. The block rows are rebuilt after each
//! `prime_run` (the census beside them rebuilds lazily, on its first query);
//! the counters are live machine state. The
//! boot runs at `TimerBlock::new()`'s default ratio (80 steps per tick) —
//! no page knob (spec §8.4 keeps the page's "wall clock" panel host-side).
//!
//! Lenient mode (`prime_set_lenient`): mirrors the CLI `--lenient` switch. The
//! core skips a Thumb-2 word it cannot decode yet, records it, and keeps
//! going; `prime_skipped_count/pc/op` expose that log so the page can report
//! the wall honestly instead of pretending the firmware ran further.
//!
//! Framebuffer (`prime_fb_*`): RGB565 or RGBA8888 from an emulated address is
//! converted **in Rust** into a 320x240 RGBA buffer the host wraps in
//! `ImageData`. `prime_fb_version()` only increments when the blitted pixels
//! actually changed, so a 60 fps loop can skip the canvas upload on identical
//! frames. See `web/README.md` for the address-pointing recipe.
//!
//! Input (`prime_send_key`, `prime_send_touch`): events for the firmware's own
//! `GetEvent` queue. The queue is short; a 0 means "full, send it again later".
//!
//! Disks (`prime_disk_*`): the calculator's drives as one archive
//! (`Vfs::to_archive`). They stay attached across `prime_load`, like flash
//! across a reset.
//!
//! USB (`prime_usb_*`): the calculator's USB device port, in 64-byte HID
//! reports. The firmware speaks HP's connectivity protocol on it. A reset
//! (`prime_load`) leaves it unplugged.
//!
//! Key matrix (`prime_key_*`): an 8x8 bit matrix for the bring-up page, kept in
//! the host ABI layer. The firmware never reads a matrix, so nothing here
//! reaches it; use `prime_send_key` for that.
//!
//! Framebuffer search (`prime_scan_*`): snapshot per-64-byte-block checksums of
//! RAM, run the firmware, then rank RAM windows by how many bytes changed.
//! That is how the real LCD buffer gets located once the OS starts drawing.

use prime_core::soc::StopReason;
use prime_core::svc::{self, TouchPhase};
use prime_core::{Soc, Vfs};
use std::slice;

#[allow(static_mut_refs)]
static mut SOC: Option<Soc> = None;

/// Framebuffer formats accepted by [`prime_fb_blit`].
const FB_RGB565: u32 = 0;
const FB_RGBA8888: u32 = 1;
const FB_BGRA8888: u32 = 2;

const FB_MAX_W: usize = 320;
const FB_MAX_H: usize = 240;

/// Granularity of the RAM-change scan.
const SCAN_BLOCK: usize = 64;
const SCAN_MAX_CANDIDATES: usize = 32;

const KIND_NONE: u8 = 0;
const KIND_IMG: u8 = 1;
const KIND_ELF: u8 = 2;

#[derive(Clone, Copy)]
struct Candidate {
    addr: u32,
    changed: u32,
    permille: u32,
}

/// Everything the ABI keeps on the host side of the core: no core type has to
/// change for the page to work, which keeps this crate free to evolve while
/// `prime-core` is edited elsewhere.
struct State {
    kind: u8,
    image_base: u32,
    entry: u32,
    fb: Vec<u8>,
    fb_w: u32,
    fb_h: u32,
    fb_addr: u32,
    fb_version: u32,
    fb_hash: u32,
    keys: [u8; 8],
    key_events: u32,
    scan: Vec<u32>,
    scan_changed_blocks: u32,
    scan_changed_bytes: u64,
    candidates: Vec<Candidate>,
    /// Service census rows served by the `prime_hle_*` exports. Rebuilt
    /// lazily: `prime_run` marks the served copy stale ([`State::hle_stale`])
    /// and the next `prime_hle_*` query rebuilds it once from
    /// `prime_core::svc::census()` (the `prime_mmio_*` pattern: build once,
    /// index by row). Before any run the rows are the pre-boot census —
    /// empty — exactly what [`prime_load`] leaves.
    hle: Vec<prime_core::svc::CensusRow>,
    /// Whether the next `prime_hle_*` read must rebuild [`State::hle`] first.
    /// Set by `prime_run` (the machine ran, so the served copy may be
    /// outdated), cleared by [`prime_load`] (until the new machine's first
    /// service call the core's per-boot accounting still describes the
    /// *previous* boot, so a rebuild there would serve the wrong census) and
    /// by the rebuild itself.
    hle_stale: bool,
    /// Blocked-wait rows served by the `prime_blocks_*` exports, rebuilt
    /// after each `prime_run` (the same build-once, index-by-row pattern;
    /// the census they sit beside rebuilds lazily — see [`State::hle`]).
    blocks: Vec<prime_core::svc::WaitStat>,
    /// The archive [`prime_disk_save`] made last.
    disk: Vec<u8>,
    /// The module [`prime_jit_build`] made last, and the table it needs.
    jit: Vec<u8>,
    jit_table_end: u32,
    /// One USB report on its way in or out; see [`prime_usb_ptr`].
    usb: prime_core::usb::Report,
}

impl State {
    const fn new() -> Self {
        Self {
            kind: KIND_NONE,
            image_base: 0,
            entry: 0,
            fb: Vec::new(),
            fb_w: 0,
            fb_h: 0,
            fb_addr: 0,
            fb_version: 0,
            fb_hash: 0,
            keys: [0u8; 8],
            key_events: 0,
            scan: Vec::new(),
            scan_changed_blocks: 0,
            scan_changed_bytes: 0,
            candidates: Vec::new(),
            hle: Vec::new(),
            hle_stale: false,
            blocks: Vec::new(),
            disk: Vec::new(),
            usb: [0; prime_core::usb::REPORT_BYTES],
            jit: Vec::new(),
            jit_table_end: 0,
        }
    }
}

#[allow(static_mut_refs)]
static mut STATE: Option<State> = None;

/// Borrow (or lazily create) the ABI-side state.
#[allow(static_mut_refs)]
fn state() -> &'static mut State {
    unsafe {
        if STATE.is_none() {
            STATE = Some(State::new());
        }
        match STATE.as_mut() {
            Some(st) => st,
            // Unreachable: initialised just above.
            None => std::process::abort(),
        }
    }
}

#[allow(static_mut_refs)]
fn machine() -> Option<&'static Soc> {
    unsafe { SOC.as_ref() }
}

/// FNV-1a over a byte slice: cheap change detector for a 150 KB framebuffer.
fn fnv1a(bytes: &[u8]) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for &byte in bytes {
        hash ^= byte as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

/// Little-endian `u32` at `addr`, following the same RAM mapping as the bus
/// (`base .. base + ram.len()`). Returns `None` when outside RAM.
fn ram_u32(soc: &Soc, addr: u32) -> Option<u32> {
    let base = soc.cpu.bus.base;
    let ram = &soc.cpu.bus.ram;
    let off = addr.checked_sub(base)? as usize;
    if off + 4 <= ram.len() {
        Some(u32::from_le_bytes([
            ram[off],
            ram[off + 1],
            ram[off + 2],
            ram[off + 3],
        ]))
    } else {
        None
    }
}

// ---------------------------------------------------------------- image staging

/// Allocate `len` zeroed bytes the host can write into through `memory`.
///
/// The allocation is a boxed slice, so it is always exactly `len` bytes and
/// [`prime_dealloc`] can hand the same length back.
#[no_mangle]
pub extern "C" fn prime_alloc(len: usize) -> *mut u8 {
    if len == 0 {
        return std::ptr::null_mut();
    }
    let mut boxed = vec![0u8; len].into_boxed_slice();
    let ptr = boxed.as_mut_ptr();
    std::mem::forget(boxed);
    ptr
}

/// Free a buffer obtained from [`prime_alloc`] with the same length.
#[no_mangle]
pub extern "C" fn prime_dealloc(ptr: *mut u8, len: usize) {
    if ptr.is_null() || len == 0 {
        return;
    }
    unsafe {
        let slice_ptr = std::ptr::slice_from_raw_parts_mut(ptr, len);
        drop(Box::from_raw(slice_ptr));
    }
}

/// Boot the machine from firmware bytes previously copied into `ptr`.
///
/// Accepts the PrimeShim ELF and the update image. Returns 0 on success, 1 on
/// a load error, 2 for an unusable buffer.
#[no_mangle]
pub extern "C" fn prime_load(ptr: *const u8, len: usize) -> i32 {
    if ptr.is_null() || len < 0x20 {
        return 2;
    }
    let image = unsafe { slice::from_raw_parts(ptr, len) };
    match Soc::boot(image) {
        Ok(mut soc) => {
            let kind = if is_elf(image) { KIND_ELF } else { KIND_IMG };
            let image_base = soc.image.load_base;
            let entry = soc.cpu.r[15];
            let st = state();
            st.kind = kind;
            st.image_base = image_base;
            st.entry = entry;
            // The old frame is meaningless against a fresh machine.
            st.fb_version = st.fb_version.wrapping_add(1);
            st.fb_hash = 0;
            st.fb_addr = 0;
            st.scan.clear();
            st.candidates.clear();
            st.scan_changed_blocks = 0;
            st.scan_changed_bytes = 0;
            st.hle.clear();
            // Not stale: the served census is the pre-boot empty one until
            // this machine's first `prime_run` — the core's per-boot service
            // accounting still describes the *previous* boot until the new
            // machine's first dispatch retires, so rebuilding now would serve
            // that boot's rows instead of none.
            st.hle_stale = false;
            st.blocks.clear();
            st.keys = [0u8; 8];
            // Boot at the core's default tick ratio; the calculator page picks
            // a faster one with `prime_set_steps_per_tick` before running.
            soc.cpu
                .bus
                .timer
                .set_steps_per_tick(prime_core::timer::DEFAULT_STEPS_PER_TICK);
            unsafe {
                SOC = Some(soc);
            }
            0
        }
        Err(_) => 1,
    }
}

fn is_elf(image: &[u8]) -> bool {
    image.len() > 4 && image[0] == 0x7f && &image[1..4] == b"ELF"
}

/// 0 = nothing loaded, 1 = update image (`HPPrime_OS.img`), 2 = ELF.
#[no_mangle]
pub extern "C" fn prime_image_kind() -> u32 {
    state().kind as u32
}

/// Load base of the image (RAM base for the same reason).
#[no_mangle]
pub extern "C" fn prime_image_base() -> u32 {
    state().image_base
}

/// Address execution started from, for the page's "entry" readout.
#[no_mangle]
pub extern "C" fn prime_entry_pc() -> u32 {
    state().entry
}

/// RAM base address for the loaded image (`0x8000_0000` for the update image,
/// the lowest ELF vaddr for `armfir.elf`).
#[no_mangle]
pub extern "C" fn prime_ram_base() -> u32 {
    match machine() {
        Some(soc) => soc.cpu.bus.base,
        None => state().image_base,
    }
}

// ---------------------------------------------------------------- disks

/// Copy of the `len` bytes staged at `ptr`, unpacked as a disk archive.
fn staged_disk(ptr: *const u8, len: usize) -> Option<Vfs> {
    if ptr.is_null() {
        return None;
    }
    Vfs::from_archive(unsafe { slice::from_raw_parts(ptr, len) })
}

/// Attach the disks in the archive at `ptr`. Returns 0, or 1 if it is malformed.
#[no_mangle]
pub extern "C" fn prime_disk_attach(ptr: *const u8, len: usize) -> u32 {
    match staged_disk(ptr, len) {
        Some(vfs) => {
            svc::attach_workspace(vfs);
            0
        }
        None => 1,
    }
}

/// Replace the drives contained in the archive at `ptr` and keep the others.
/// Returns 0, or 1 if it is malformed or no disk is attached.
#[no_mangle]
pub extern "C" fn prime_disk_restore(ptr: *const u8, len: usize) -> u32 {
    let restored = staged_disk(ptr, len).and_then(|saved| svc::with_workspace(|vfs| vfs.adopt(saved)));
    restored.is_none() as u32
}

/// Changes whenever the firmware changed a disk.
#[no_mangle]
pub extern "C" fn prime_disk_version() -> u64 {
    svc::with_workspace(|vfs| vfs.version()).unwrap_or(0)
}

/// Pack the user's drive (`C:`) and return the archive's length; the bytes are
/// at [`prime_disk_ptr`] until the next call.
#[no_mangle]
pub extern "C" fn prime_disk_save() -> usize {
    let st = state();
    st.disk = svc::with_workspace(|vfs| vfs.to_archive(Some('C'))).unwrap_or_default();
    st.disk.len()
}

#[no_mangle]
pub extern "C" fn prime_disk_ptr() -> *const u8 {
    state().disk.as_ptr()
}

// ---------------------------------------------------------------- time

/// Set how many instructions make one 80 µs timer tick, i.e. the speed of the
/// emulated CPU: `steps / 80` MIPS. Works at any time; the calculator's clock
/// continues from where it is. 0 = done, 1 = refused.
#[no_mangle]
#[allow(static_mut_refs)]
pub extern "C" fn prime_set_steps_per_tick(steps: u32) -> u32 {
    match unsafe { SOC.as_mut() } {
        Some(soc) if steps > 0 => {
            soc.set_speed(steps);
            0
        }
        _ => 1,
    }
}

/// The calculator's own time since boot, in ms.
#[no_mangle]
pub extern "C" fn prime_clock_ms() -> u64 {
    machine().map_or(0, |soc| svc::clock_ms(&soc.cpu))
}

/// How many of [`prime_instructions`] were skipped because every firmware
/// thread was waiting.
#[no_mangle]
pub extern "C" fn prime_idle_steps() -> u64 {
    machine().map_or(0, |soc| soc.sched.idle_steps)
}

// ---------------------------------------------------------------- input

/// Send a key press (`down` != 0) or release, by firmware keycode. Returns 1,
/// or 0 when the firmware's event queue is full.
#[no_mangle]
pub extern "C" fn prime_send_key(code: u32, down: u32) -> u32 {
    svc::queue_key_event(code as u16, down != 0) as u32
}

/// Send one finger's touch at LCD pixel `x`,`y`: `phase` 0 begin, 1 move,
/// 2 end. Returns 1, or 0 when the queue is full.
#[no_mangle]
pub extern "C" fn prime_send_touch(x: u32, y: u32, phase: u32) -> u32 {
    let phase = match phase {
        0 => TouchPhase::Begin,
        1 => TouchPhase::Move,
        _ => TouchPhase::End,
    };
    svc::queue_touch_events(&[(0, x as u16, y as u16, phase)]) as u32
}

// ---------------------------------------------------------------- USB

/// Plug the USB cable in (1) or out (0). Returns 1, or 0 when the firmware's
/// event queue is full or there is no machine.
#[no_mangle]
#[allow(static_mut_refs)]
pub extern "C" fn prime_usb_plug(plugged: u32) -> u32 {
    unsafe { SOC.as_mut() }.map_or(0, |soc| svc::plug_usb(&mut soc.cpu, plugged != 0) as u32)
}

/// 0 unplugged, 1 plugged in, 2 the firmware also listens.
#[no_mangle]
pub extern "C" fn prime_usb_state() -> u32 {
    machine().map_or(0, |soc| soc.cpu.usb.plugged() as u32 + soc.cpu.usb.ready() as u32)
}

/// Buffer for one report, shared by [`prime_usb_send`] and [`prime_usb_receive`].
#[no_mangle]
pub extern "C" fn prime_usb_ptr() -> *mut u8 {
    state().usb.as_mut_ptr()
}

/// Send the first `len` bytes of the buffer, at most 64, to the calculator.
/// Returns 1, or 0 when it is unplugged or its queue is full.
#[no_mangle]
#[allow(static_mut_refs)]
pub extern "C" fn prime_usb_send(len: usize) -> u32 {
    let Some(report) = state().usb.get(..len) else { return 0 };
    unsafe { SOC.as_mut() }.map_or(0, |soc| soc.usb_send(report) as u32)
}

/// Put the next report from the calculator in the buffer. Returns its length,
/// or 0 when there is none.
#[no_mangle]
#[allow(static_mut_refs)]
pub extern "C" fn prime_usb_receive() -> usize {
    match unsafe { SOC.as_mut() }.and_then(|soc| soc.cpu.usb.host_receive()) {
        Some(report) => {
            state().usb = report;
            report.len()
        }
        None => 0,
    }
}

// ---------------------------------------------------------------- execution

/// Run up to `max_steps` instructions. 0 = budget, 1 = fault, 2 = no machine.
#[no_mangle]
#[allow(static_mut_refs)]
pub extern "C" fn prime_run(max_steps: u32) -> i32 {
    let result = match unsafe { SOC.as_mut() } {
        Some(soc) => match soc.run(max_steps as u64).stop {
            StopReason::Budget => 0,
            StopReason::Fault(_) => 1,
        },
        None => 2,
    };
    // The machine just ran, so its service layer knows what the firmware
    // reached and what it waits on. The census the prime_hle_* exports serve
    // is only marked stale here — the first query that needs it rebuilds it
    // once, which is the ABI's identical data at a lazier time — while the
    // blocked-wait report the prime_blocks_* exports serve is rebuilt now,
    // beside it.
    if result != 2 {
        let st = state();
        st.hle_stale = true;
        st.blocks = prime_core::svc::wait_blocks();
    }
    result
}

/// [`prime_run`] without the diagnostics of the bring-up page (instruction tail,
/// stack log, blocked waits), several times faster. Same results and codes.
#[no_mangle]
#[allow(static_mut_refs)]
pub extern "C" fn prime_run_fast(max_steps: u32) -> i32 {
    match unsafe { SOC.as_mut() } {
        Some(soc) => {
            state().hle_stale = true;
            !soc.run_fast(max_steps as u64) as i32
        }
        None => 2,
    }
}

/// Hash of everything the firmware can observe, for comparing runs.
#[no_mangle]
pub extern "C" fn prime_fingerprint() -> u64 {
    machine().map_or(0, |soc| soc.fingerprint())
}

// ---------------------------------------------------------------- translation
//
// `prime_run_fast` gets faster when the host compiles the modules offered here:
//
//   prime_jit_enable(table.length)            once after `prime_load`
//   while ((len = prime_jit_build()) > 0)     now and then
//     table.grow(prime_jit_table_end() - table.length), if it is too short
//     instantiate the `len` bytes at prime_jit_ptr() with { e: { m: memory, t: table } }
//     prime_jit_install()
//
// `table` is the exported `__indirect_function_table`.

/// Start translating; `table` is the first table index the host sets aside.
#[no_mangle]
#[allow(static_mut_refs)]
pub extern "C" fn prime_jit_enable(table: u32) {
    if let Some(soc) = unsafe { SOC.as_mut() } {
        soc.enable_jit(table);
    }
}

/// Make the next module. Returns its length, or 0 when there is nothing to do or
/// the previous one is not installed yet.
#[no_mangle]
#[allow(static_mut_refs)]
pub extern "C" fn prime_jit_build() -> usize {
    let Some(soc) = (unsafe { SOC.as_mut() }) else { return 0 };
    let Some(mut jit) = soc.cpu.jit.take() else { return 0 };
    let module = jit.build(&soc.cpu);
    soc.cpu.jit = Some(jit);
    let Some(module) = module else { return 0 };
    let st = state();
    st.jit_table_end = module.first + module.count;
    st.jit = module.bytes;
    st.jit.len()
}

/// The module made by [`prime_jit_build`].
#[no_mangle]
pub extern "C" fn prime_jit_ptr() -> *const u8 {
    state().jit.as_ptr()
}

/// The table length that module needs.
#[no_mangle]
pub extern "C" fn prime_jit_table_end() -> u32 {
    state().jit_table_end
}

/// That module is instantiated; start using it.
#[no_mangle]
#[allow(static_mut_refs)]
pub extern "C" fn prime_jit_install() {
    if let Some(jit) = unsafe { SOC.as_mut() }.and_then(|soc| soc.cpu.jit.as_mut()) {
        jit.install();
    }
}

/// Number of regions translated since [`prime_jit_enable`].
#[no_mangle]
pub extern "C" fn prime_jit_regions() -> u32 {
    machine().and_then(|soc| soc.cpu.jit.as_ref()).map_or(0, |jit| jit.regions())
}

/// Mirror of the CLI `--lenient` flag: skip an undecoded Thumb-2 word instead
/// of stopping. Returns the previous value.
#[no_mangle]
#[allow(static_mut_refs)]
pub extern "C" fn prime_set_lenient(on: u32) -> u32 {
    match unsafe { SOC.as_mut() } {
        Some(soc) => {
            let previous = if soc.cpu.lenient { 1 } else { 0 };
            soc.cpu.lenient = on != 0;
            previous
        }
        None => 0,
    }
}

/// Number of words lenient mode skipped so far.
#[no_mangle]
pub extern "C" fn prime_skipped_count() -> u32 {
    match machine() {
        Some(soc) => soc.cpu.skipped.len() as u32,
        None => 0,
    }
}

/// PC of skipped word `i`.
#[no_mangle]
pub extern "C" fn prime_skipped_pc(i: u32) -> u32 {
    match machine() {
        Some(soc) => soc.cpu.skipped.get(i as usize).map(|s| s.0).unwrap_or(0),
        None => 0,
    }
}

/// Encoding of skipped word `i`.
#[no_mangle]
pub extern "C" fn prime_skipped_op(i: u32) -> u32 {
    match machine() {
        Some(soc) => soc.cpu.skipped.get(i as usize).map(|s| s.1).unwrap_or(0),
        None => 0,
    }
}

/// Register `i` (0..15). Lets the page show the linkage registers at a wall,
/// e.g. a `pop {.., pc}` that loaded 0: r14 then still holds the caller.
#[no_mangle]
pub extern "C" fn prime_reg(i: u32) -> u32 {
    match machine() {
        Some(soc) => soc.cpu.r.get(i as usize).copied().unwrap_or(0),
        None => 0,
    }
}

/// CPSR flags, mode and interrupt masks at the last step.
#[no_mangle]
pub extern "C" fn prime_cpsr() -> u32 {
    match machine() {
        Some(soc) => soc.cpu.cpsr,
        None => 0,
    }
}

/// Number of retained executed-instruction records (the core keeps 64).
#[no_mangle]
pub extern "C" fn prime_tail_len() -> u32 {
    match machine() {
        Some(soc) => soc.cpu.tail.len() as u32,
        None => 0,
    }
}

/// PC of retained executed-instruction record `i` (oldest first).
#[no_mangle]
pub extern "C" fn prime_tail_pc(i: u32) -> u32 {
    match machine() {
        Some(soc) => soc.cpu.tail.get(i as usize).map(|t| t.0).unwrap_or(0),
        None => 0,
    }
}

/// Opcode of retained executed-instruction record `i`: the full word for ARM,
/// the first halfword (zero-extended) for Thumb. Read `prime_peek32(pc)` to
/// recover a Thumb-32 word.
#[no_mangle]
pub extern "C" fn prime_tail_op(i: u32) -> u32 {
    match machine() {
        Some(soc) => soc.cpu.tail.get(i as usize).map(|t| t.1).unwrap_or(0),
        None => 0,
    }
}

/// Little-endian word at emulated `addr` (0 outside RAM). Does not touch MMIO.
#[no_mangle]
pub extern "C" fn prime_peek32(addr: u32) -> u32 {
    match machine() {
        Some(soc) => ram_u32(soc, addr).unwrap_or(0),
        None => 0,
    }
}

// ---------------------------------------------------------------- machine readouts

/// Number of distinct MMIO addresses recorded so far.
#[no_mangle]
pub extern "C" fn prime_mmio_count() -> u32 {
    match machine() {
        Some(soc) => soc.cpu.bus.first_touch.len() as u32,
        None => 0,
    }
}

/// Address of retained MMIO touch `i` (0 when out of range).
#[no_mangle]
pub extern "C" fn prime_mmio_addr(i: u32) -> u32 {
    match machine() {
        Some(soc) => soc
            .cpu
            .bus
            .first_touch
            .get(i as usize)
            .map(|t| t.addr)
            .unwrap_or(0),
        None => 0,
    }
}

/// 1 when touch `i` was a write, 2 when it was a read, 0 when out of range.
#[no_mangle]
pub extern "C" fn prime_mmio_kind(i: u32) -> u32 {
    match machine() {
        Some(soc) => match soc.cpu.bus.first_touch.get(i as usize) {
            Some(t) => {
                if t.write {
                    1
                } else {
                    2
                }
            }
            None => 0,
        },
        None => 0,
    }
}

/// PC that performed retained MMIO touch `i`.
#[no_mangle]
pub extern "C" fn prime_mmio_pc(i: u32) -> u32 {
    match machine() {
        Some(soc) => soc
            .cpu
            .bus
            .first_touch
            .get(i as usize)
            .map(|t| t.pc)
            .unwrap_or(0),
        None => 0,
    }
}

/// Fault code of the last step: 0 ok, 1 unimplemented, 2 left image, 3 no machine.
#[no_mangle]
pub extern "C" fn prime_last_fault() -> u32 {
    match machine() {
        Some(soc) => soc.last_fault,
        None => 3,
    }
}

#[no_mangle]
pub extern "C" fn prime_pc() -> u32 {
    match machine() {
        Some(soc) => soc.cpu.r[15],
        None => 0,
    }
}

#[no_mangle]
pub extern "C" fn prime_instructions() -> u64 {
    match machine() {
        Some(soc) => soc.cpu.instructions,
        None => 0,
    }
}

#[no_mangle]
pub extern "C" fn prime_thumb() -> u32 {
    match machine() {
        Some(soc) => soc.cpu.thumb() as u32,
        None => 0,
    }
}

#[no_mangle]
pub extern "C" fn prime_mmio_reads() -> u32 {
    match machine() {
        Some(soc) => soc.cpu.bus.mmio_reads as u32,
        None => 0,
    }
}

#[no_mangle]
pub extern "C" fn prime_mmio_writes() -> u32 {
    match machine() {
        Some(soc) => soc.cpu.bus.mmio_writes as u32,
        None => 0,
    }
}

/// Address of the first MMIO touch recorded, or 0 when none.
#[no_mangle]
pub extern "C" fn prime_first_mmio_addr() -> u32 {
    match machine() {
        Some(soc) => soc.cpu.bus.first_touch.first().map(|t| t.addr).unwrap_or(0),
        None => 0,
    }
}

// ---------------------------------------------------------------- timer & delivery

/// Timer ticks elapsed since boot: one per `steps_per_tick` executed
/// instructions, counted by the timer block itself (spec §8.4). The firmware
/// arms the timer at its own bring-up step, so the count is a deterministic
/// function of the executed instructions, never `instructions / ratio`.
#[no_mangle]
pub extern "C" fn prime_ticks() -> u64 {
    match machine() {
        Some(soc) => soc.cpu.bus.timer.ticks(),
        None => 0,
    }
}

/// Timer callbacks delivered at exact step boundaries, cumulative since boot
/// (the reference's ordinary-call contract,
/// `refs/primeshim/src/timer.c:53-56`).
#[no_mangle]
pub extern "C" fn prime_callbacks() -> u64 {
    match machine() {
        Some(soc) => soc.callback_delivered,
        None => 0,
    }
}

/// Timer callbacks suppressed by the firmware's mask state (the irq disabled
/// or a critical section held) and *reported*, never silently dropped — the
/// deliberate divergence from the reference the spec §8.4 pins.
#[no_mangle]
pub extern "C" fn prime_callbacks_suppressed() -> u64 {
    match machine() {
        Some(soc) => soc.callback_suppressed,
        None => 0,
    }
}

/// Distinct addresses still unmapped. The timer block
/// `0x5100_0000..0x5100_0044` is mapped device traffic, so it no longer
/// counts here — what remains is genuinely unmapped MMIO.
#[no_mangle]
pub extern "C" fn prime_unmapped_count() -> u32 {
    match machine() {
        Some(soc) => soc.cpu.bus.unmapped().len() as u32,
        None => 0,
    }
}

/// Blocked-wait kind code: 0 event, 1 semaphore, 2 anything else the service
/// layer might name (ABI-stable, the `hle_state_code` pattern).
fn block_kind_code(kind: &str) -> u32 {
    match kind {
        "event" => 0,
        "semaphore" => 1,
        _ => 2,
    }
}

/// Rows in the blocked-wait report (rebuilt after each `prime_run`, cleared
/// by `prime_load`): objects the firmware waited on whose timeout path fired
/// with no matching set/release — the serial core's honest report of a wait
/// it cannot satisfy (spec §8.4).
#[no_mangle]
pub extern "C" fn prime_blocks_count() -> u32 {
    state().blocks.len() as u32
}

/// Guest object of block row `i` (0 when out of range).
#[no_mangle]
pub extern "C" fn prime_blocks_object(i: u32) -> u32 {
    state().blocks.get(i as usize).map(|b| b.object).unwrap_or(0)
}

/// Kind of block row `i`: 0 event, 1 semaphore, 2 other, 3 when the row does
/// not exist (the `prime_hle_state` out-of-range precedent).
#[no_mangle]
pub extern "C" fn prime_blocks_kind(i: u32) -> u32 {
    state()
        .blocks
        .get(i as usize)
        .map(|b| block_kind_code(b.kind))
        .unwrap_or(3)
}

/// Executed-instruction count at block row `i`'s first wait (0 when out of
/// range).
#[no_mangle]
pub extern "C" fn prime_blocks_first_step(i: u32) -> u64 {
    state().blocks.get(i as usize).map(|b| b.first_step).unwrap_or(0)
}

/// Call-site pc of block row `i`'s first wait (0 when out of range).
#[no_mangle]
pub extern "C" fn prime_blocks_waiter_pc(i: u32) -> u32 {
    state().blocks.get(i as usize).map(|b| b.waiter_pc).unwrap_or(0)
}

/// Timeout-path waits recorded on block row `i` (0 when out of range).
#[no_mangle]
pub extern "C" fn prime_blocks_waits(i: u32) -> u64 {
    state().blocks.get(i as usize).map(|b| b.waits).unwrap_or(0)
}

// ---------------------------------------------------------------- service census

/// Census state code: 0 Derived, 1 Ported, 2 Invented, 3 Unimplemented,
/// 4 Unreached (the plan's `ServiceState`, ABI-stable).
fn hle_state_code(state: &prime_core::svc::ServiceState) -> u32 {
    use prime_core::svc::ServiceState;
    match state {
        ServiceState::Derived { .. } => 0,
        ServiceState::Ported { .. } => 1,
        ServiceState::Invented { .. } => 2,
        ServiceState::Unimplemented { .. } => 3,
        ServiceState::Unreached => 4,
    }
}

/// The served census rows, rebuilt first when a `prime_run` marked them
/// stale. Every `prime_hle_*` reader goes through here, so one query after a
/// run rebuilds once and the rest serve the cached rows.
#[allow(static_mut_refs)]
fn served_hle() -> &'static mut Vec<prime_core::svc::CensusRow> {
    let st = state();
    if st.hle_stale {
        st.hle = prime_core::svc::census();
        st.hle_stale = false;
    }
    &mut st.hle
}

/// Rows in the service census (rebuilt lazily on the first query after a
/// `prime_run`, cleared by `prime_load`): one per SDKLIB number the firmware
/// has called.
#[no_mangle]
pub extern "C" fn prime_hle_rows() -> u32 {
    served_hle().len() as u32
}

/// SDKLIB number of census row `i`, in first-hit order (0 when out of range).
#[no_mangle]
pub extern "C" fn prime_hle_number(i: u32) -> u32 {
    served_hle().get(i as usize).map(|r| r.number).unwrap_or(0)
}

/// State of census row `i`: 0 Derived, 1 Ported, 2 Invented, 3 Unimplemented,
/// 4 Unreached. An out-of-range row reads as Unreached (it does not exist).
#[no_mangle]
pub extern "C" fn prime_hle_state(i: u32) -> u32 {
    served_hle()
        .get(i as usize)
        .map(|r| hle_state_code(&r.state))
        .unwrap_or(4)
}

/// Times the firmware called the service of census row `i` (0 when out of
/// range).
#[no_mangle]
pub extern "C" fn prime_hle_count(i: u32) -> u32 {
    served_hle().get(i as usize).map(|r| r.count).unwrap_or(0)
}

/// Pointer to the emulated RAM, so the host can inspect memory directly.
#[no_mangle]
#[allow(static_mut_refs)]
pub extern "C" fn prime_ram_ptr() -> *mut u8 {
    match unsafe { SOC.as_mut() } {
        Some(soc) => soc.cpu.bus.ram.as_mut_ptr(),
        None => std::ptr::null_mut(),
    }
}

#[no_mangle]
pub extern "C" fn prime_ram_len() -> usize {
    match machine() {
        Some(soc) => soc.cpu.bus.ram.len(),
        None => 0,
    }
}

// ---------------------------------------------------------------- framebuffer

/// Width of the converted RGBA buffer (0 before the first blit).
#[no_mangle]
pub extern "C" fn prime_fb_w() -> u32 {
    state().fb_w
}

/// Height of the converted RGBA buffer (0 before the first blit).
#[no_mangle]
pub extern "C" fn prime_fb_h() -> u32 {
    state().fb_h
}

/// Pointer to the RGBA8888 buffer produced by [`prime_fb_blit`].
#[no_mangle]
pub extern "C" fn prime_fb_ptr() -> *const u8 {
    state().fb.as_ptr()
}

#[no_mangle]
pub extern "C" fn prime_fb_len() -> usize {
    state().fb.len()
}

/// Increments only when a blit produced different pixels (or a new geometry),
/// so a 60 fps host can skip `putImageData` on unchanged frames.
#[no_mangle]
pub extern "C" fn prime_fb_version() -> u32 {
    state().fb_version
}

/// FNV-1a of the last source window, useful when logging a framebuffer probe.
#[no_mangle]
pub extern "C" fn prime_fb_hash() -> u32 {
    state().fb_hash
}

/// Emulated address of the last blit.
#[no_mangle]
pub extern "C" fn prime_fb_addr() -> u32 {
    state().fb_addr
}

/// Guest VA of the active pane's pixel buffer (`LCD_MAGIC.window1_bufferstart`),
/// or 0 when no LCD service has initialised a pane on the current machine yet.
#[no_mangle]
pub extern "C" fn prime_lcd_active_addr() -> u32 {
    machine()
        .and_then(|soc| prime_core::svc::active_lcd(&soc.cpu))
        .map(|lcd| lcd.buffer_va)
        .unwrap_or(0)
}

/// Guest VA of the active pane's 20-byte `LCD_MAGIC` header (0 when uninitialised).
#[no_mangle]
pub extern "C" fn prime_lcd_magic_addr() -> u32 {
    machine()
        .and_then(|soc| prime_core::svc::active_lcd(&soc.cpu))
        .map(|lcd| lcd.magic_va)
        .unwrap_or(0)
}

/// Active pane row stride in bytes (`LCD_MAGIC.bytes_per_line`, 1280 for the
/// real 320x240 32bpp pane; 0 when uninitialised).
#[no_mangle]
pub extern "C" fn prime_lcd_stride() -> u32 {
    machine()
        .and_then(|soc| prime_core::svc::active_lcd(&soc.cpu))
        .map(|lcd| lcd.stride as u32)
        .unwrap_or(0)
}

/// Active pane width in pixels (`LCD_MAGIC.x_res`, 0 when uninitialised).
#[no_mangle]
pub extern "C" fn prime_lcd_w() -> u32 {
    machine()
        .and_then(|soc| prime_core::svc::active_lcd(&soc.cpu))
        .map(|lcd| lcd.width as u32)
        .unwrap_or(0)
}

/// Active pane height in pixels (`LCD_MAGIC.y_res`, 0 when uninitialised).
#[no_mangle]
pub extern "C" fn prime_lcd_h() -> u32 {
    machine()
        .and_then(|soc| prime_core::svc::active_lcd(&soc.cpu))
        .map(|lcd| lcd.height as u32)
        .unwrap_or(0)
}

/// Convert an emulated memory window into the ABI's RGBA buffer.
///
/// * `addr`   emulated start address (e.g. `0x8000_0000 + offset`)
/// * `format` 0 = RGB565 little-endian, 1 = RGBA8888, 2 = BGRA8888 (`0xFFRRGGBB` LE)
/// * `stride` bytes per row, 0 to mean tightly packed (`w * bpp`)
/// * `w`,`h`  up to 320x240
///
/// Returns 0 ok, 1 window outside RAM, 2 no machine, 3 unsupported
/// format/geometry. Conversion happens here, in Rust, so the host never runs a
/// per-pixel JS loop.
#[no_mangle]
pub extern "C" fn prime_fb_blit(addr: u32, format: u32, stride: u32, w: u32, h: u32) -> u32 {
    let Some(soc) = machine() else {
        return 2;
    };
    if w == 0 || h == 0 || w as usize > FB_MAX_W || h as usize > FB_MAX_H {
        return 3;
    }
    let bpp: usize = match format {
        FB_RGB565 => 2,
        FB_RGBA8888 | FB_BGRA8888 => 4,
        _ => return 3,
    };
    let min_stride = w as usize * bpp;
    let stride = if stride == 0 { min_stride } else { stride as usize };
    if stride < min_stride {
        return 3;
    }
    let need = stride * (h as usize - 1) + min_stride;
    let off = match addr.checked_sub(soc.cpu.bus.base) {
        Some(o) => o as usize,
        None => return 1,
    };
    let ram = &soc.cpu.bus.ram;
    if off > ram.len() || need > ram.len() - off {
        return 1;
    }
    let src = &ram[off..off + need];
    let hash = window_hash(src, format, stride as u32);
    let st = state();
    if st.fb_hash == hash && (st.fb_w, st.fb_h, st.fb_addr) == (w, h, addr) {
        return 0;
    }
    st.fb_version = st.fb_version.wrapping_add(1);
    (st.fb_w, st.fb_h, st.fb_addr, st.fb_hash) = (w, h, addr, hash);
    st.fb.clear();
    for line in src.chunks(stride) {
        let line = &line[..min_stride];
        match format {
            FB_RGB565 => st.fb.extend(line.chunks_exact(2).flat_map(|px| {
                let px = u16::from_le_bytes([px[0], px[1]]) as u32;
                let scale = |value: u32, max: u32| (value * 255 / max) as u8;
                [scale(px >> 11, 31), scale(px >> 5 & 0x3f, 63), scale(px & 0x1f, 31), 255]
            })),
            FB_BGRA8888 => {
                st.fb.extend(line.chunks_exact(4).flat_map(|px| [px[2], px[1], px[0], 255]))
            }
            _ => st.fb.extend(line.chunks_exact(4).flat_map(|px| [px[0], px[1], px[2], 255])),
        }
    }
    0
}

/// Change detector for a framebuffer window: FNV-1a over its 32-bit words, the
/// leftover bytes and how they are to be read.
fn window_hash(src: &[u8], format: u32, stride: u32) -> u32 {
    let words = src.chunks_exact(4);
    let rest = words.remainder().iter().map(|byte| *byte as u32);
    let words = words.map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    // The rotation lets high bits reach the low ones, which multiplying alone
    // does not.
    words.chain(rest).chain([format, stride]).fold(0x811c_9dc5u32, |hash, word| {
        (hash ^ word).wrapping_mul(0x0100_0193).rotate_left(13)
    })
}

// ---------------------------------------------------------------- key matrix

/// Press matrix cell `code` (0..63, `row = code >> 3`, `bit = code & 7`).
///
/// Returns 1 when the cell went from released to pressed, 0 otherwise.
/// **Captured, not delivered:** `prime-core` models no keypad controller yet,
/// so this only records host intent; the OS cannot read it.
#[no_mangle]
pub extern "C" fn prime_key_down(code: u32) -> u32 {
    if code > 63 {
        return 0;
    }
    let st = state();
    let mask = 1u8 << (code & 7);
    let slot = &mut st.keys[(code >> 3) as usize];
    let was = *slot & mask != 0;
    *slot |= mask;
    if was {
        0
    } else {
        st.key_events = st.key_events.wrapping_add(1);
        1
    }
}

/// Release matrix cell `code`. Returns 1 when it went from pressed to released.
#[no_mangle]
pub extern "C" fn prime_key_up(code: u32) -> u32 {
    if code > 63 {
        return 0;
    }
    let st = state();
    let mask = 1u8 << (code & 7);
    let slot = &mut st.keys[(code >> 3) as usize];
    let was = *slot & mask != 0;
    *slot &= !mask;
    if was {
        st.key_events = st.key_events.wrapping_add(1);
        1
    } else {
        0
    }
}

/// Release every cell.
#[no_mangle]
pub extern "C" fn prime_key_clear() {
    let st = state();
    st.keys = [0u8; 8];
}

/// Pointer to the 8 matrix bytes (row 0 first), for the page's readout.
#[no_mangle]
pub extern "C" fn prime_key_matrix_ptr() -> *const u8 {
    state().keys.as_ptr()
}

/// Matrix row `r` (0..7) as a byte, bits = columns.
#[no_mangle]
pub extern "C" fn prime_key_matrix_row(r: u32) -> u32 {
    if r > 7 {
        return 0;
    }
    state().keys[r as usize] as u32
}

/// Number of cells currently held.
#[no_mangle]
pub extern "C" fn prime_keys_pressed() -> u32 {
    state().keys.iter().map(|b| b.count_ones()).sum()
}

/// Transitions recorded so far (press + release events).
#[no_mangle]
pub extern "C" fn prime_key_events() -> u32 {
    state().key_events
}

// ---------------------------------------------------------------- RAM scan

/// Snapshot per-block checksums of RAM. Returns the block count (0 = no
/// machine). Blocks are [`SCAN_BLOCK`] bytes, so 64 MB of RAM gives 1M blocks.
#[no_mangle]
pub extern "C" fn prime_scan_snapshot() -> u32 {
    let Some(soc) = machine() else {
        return 0;
    };
    let ram = &soc.cpu.bus.ram;
    let blocks = ram.len() / SCAN_BLOCK;
    let st = state();
    st.scan.clear();
    st.scan.reserve(blocks);
    for b in 0..blocks {
        let start = b * SCAN_BLOCK;
        st.scan.push(fnv1a(&ram[start..start + SCAN_BLOCK]));
    }
    st.scan_changed_blocks = 0;
    st.scan_changed_bytes = 0;
    st.candidates.clear();
    blocks as u32
}

/// Blocks captured by the last [`prime_scan_snapshot`].
#[no_mangle]
pub extern "C" fn prime_scan_blocks() -> u32 {
    state().scan.len() as u32
}

/// Bytes of RAM that differ from the snapshot (whole blocks, so a multiple of
/// [`SCAN_BLOCK`]). Computed on demand; 0 when no snapshot exists.
#[no_mangle]
pub extern "C" fn prime_scan_changed_bytes() -> u32 {
    let Some(soc) = machine() else {
        return 0;
    };
    let changed = scan_changed_blocks(soc);
    changed.saturating_mul(SCAN_BLOCK as u32)
}

fn scan_changed_blocks(soc: &Soc) -> u32 {
    let st = state();
    if st.scan.is_empty() {
        return 0;
    }
    let ram = &soc.cpu.bus.ram;
    let mut changed = 0u32;
    for (b, captured) in st.scan.iter().enumerate() {
        let start = b * SCAN_BLOCK;
        if start + SCAN_BLOCK <= ram.len() && fnv1a(&ram[start..start + SCAN_BLOCK]) != *captured
        {
            changed += 1;
        }
    }
    st.scan_changed_blocks = changed;
    st.scan_changed_bytes = changed as u64 * SCAN_BLOCK as u64;
    changed
}

/// Rank RAM windows by how much they changed since the snapshot.
///
/// * `window_bytes` size of the window to score, e.g. 320*240*2 = 153600 for an
///   RGB565 panel, 320*240*4 = 307200 for RGBA8888
/// * `step_bytes` window stride, rounded up to a multiple of [`SCAN_BLOCK`]
/// * `max` number of candidates to keep (capped at 32)
///
/// Returns the number of candidates stored, best (most changed bytes) first.
/// This is a *probe*: it ranks memory that moved, not pixels on the panel.
#[no_mangle]
pub extern "C" fn prime_scan_candidates(window_bytes: u32, step_bytes: u32, max: u32) -> u32 {
    let Some(soc) = machine() else {
        return 0;
    };
    let st = state();
    if st.scan.is_empty() {
        return 0;
    }
    let blocks = st.scan.len();
    let ram = &soc.cpu.bus.ram;

    // Prefix sums of changed blocks give O(1) scoring per window.
    let mut prefix = vec![0u32; blocks + 1];
    let mut changed = 0u32;
    for b in 0..blocks {
        let start = b * SCAN_BLOCK;
        if start + SCAN_BLOCK <= ram.len()
            && fnv1a(&ram[start..start + SCAN_BLOCK]) != st.scan[b]
        {
            changed += 1;
        }
        prefix[b + 1] = changed;
    }
    st.scan_changed_blocks = changed;
    st.scan_changed_bytes = changed as u64 * SCAN_BLOCK as u64;

    let window_blocks = (window_bytes as usize / SCAN_BLOCK).clamp(1, blocks);
    let step_blocks = (step_bytes as usize / SCAN_BLOCK).max(1);
    let cap = max.clamp(1, SCAN_MAX_CANDIDATES as u32) as usize;

    st.candidates.clear();
    let mut start = 0usize;
    while start + window_blocks <= blocks {
        let hits = prefix[start + window_blocks] - prefix[start];
        if hits > 0 {
            let candidate = Candidate {
                addr: soc
                    .cpu
                    .bus
                    .base
                    .wrapping_add((start * SCAN_BLOCK) as u32),
                changed: (hits as usize * SCAN_BLOCK) as u32,
                permille: (hits as u64 * 1000 / window_blocks as u64) as u32,
            };
            insert_candidate(&mut st.candidates, candidate, cap);
        }
        start += step_blocks;
    }
    st.candidates.len() as u32
}

fn insert_candidate(list: &mut Vec<Candidate>, candidate: Candidate, cap: usize) {
    let pos = list
        .iter()
        .position(|c| c.changed < candidate.changed)
        .unwrap_or(list.len());
    if pos >= cap {
        return;
    }
    list.insert(pos, candidate);
    list.truncate(cap);
}

/// Address of candidate `i`.
#[no_mangle]
pub extern "C" fn prime_scan_cand_addr(i: u32) -> u32 {
    state()
        .candidates
        .get(i as usize)
        .map(|c| c.addr)
        .unwrap_or(0)
}

/// Changed bytes inside candidate `i`'s window.
#[no_mangle]
pub extern "C" fn prime_scan_cand_changed(i: u32) -> u32 {
    state()
        .candidates
        .get(i as usize)
        .map(|c| c.changed)
        .unwrap_or(0)
}

/// Changed share of candidate `i`'s window, in permille (0..1000).
#[no_mangle]
pub extern "C" fn prime_scan_cand_permille(i: u32) -> u32 {
    state()
        .candidates
        .get(i as usize)
        .map(|c| c.permille)
        .unwrap_or(0)
}
