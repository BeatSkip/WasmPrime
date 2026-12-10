//! BESTA service layer — high-level emulation of the firmware's SVC boundary.
//!
//! `Cpu::svc` delegates here and stores our return value in `r0`. Ownership:
//! this file belongs to the services workstream; the CPU decoder workstream
//! must not edit it.
//!
//! # The call ABI (evidence: `refs/primeshim/src/runtime_patcher.c`,
//! `refs/primeu2/PrimU/SvcDispatcher.cpp`, and the veneer table itself)
//!
//! The firmware never issues a bare `svc` at a call site. Every SDKLIB entry
//! point is a 12-byte veneer in one contiguous table. For
//! `armfir.elf` (2025-15270) that table starts at `0x307fbcb4` and holds 742
//! entries, one per service `0x10000 ..= 0x102e5`, stride 12:
//!
//! ```text
//!   +0  e92d0001   push {r0}      ; spare word (arg-marshalling slot)
//!   +4  e92d4000   push {lr}      ; [sp] = return address
//!   +8  ef0100f8   svc  #0x100f8  ; the service number, ARM encoding
//! ```
//!
//! So at `svc` time `sp` is `caller_sp - 8`, `[sp]` is the return address,
//! `[sp+4]` is the saved `r0`, and stack arguments of the service live at
//! `[sp+8]`, `[sp+12]`, … — exactly what PrimeShim's trampoline models when it
//! executes `add sp, sp, #8` before tail-dispatching to the C handler
//! (`RUNTIME_SYSCALL_BESTA_FRAME`), and what PrimU does when it pops 8 bytes
//! and sets `PC = [sp]`.
//!
//! Therefore a service does **not** return to `svc+4`: it returns straight to
//! the caller ("exception return"). We detect the veneer by its two prologue
//! words so that a hypothetical inline `svc` still falls through to `svc+4`.
//! This is the only CPU state we touch, and we touch it through the public
//! `Cpu` fields the seam already hands us (no changes to `cpu.rs`). `Soc` models
//! the same convention behind its own `besta_gates` switch and explicitly gives
//! way when the dispatcher has already redirected `pc`, so the frame is popped
//! exactly once. Ownership can be handed back with [`set_gate_return`]; the
//! service layer keeps it because only a service knows whether it returns at
//! all.
//!
//! # Object model
//!
//! Descriptors are allocated from a bump arena carved out of DRAM below the
//! firmware stack, and handed to the guest as plain pointers (the handle *is*
//! the address, so repeat calls with the same handle always find the same
//! object). Kinds and magics follow the reversed structures in
//! `refs/primeu2/PrimU/svc_thread.cpp`:
//!
//! | object           | size | +0  dispatch | magic       | other fields                    |
//! |------------------|------|--------------|-------------|---------------------------------|
//! | `thread_t`       | 0x54 | stub\|1      | +0x04 0x100 | +0x0c exit, +0x10 last error, +0x18 start fn, +0x24 stack, +0x20 flags, +0x22 priority |
//! | `semaphore_t`    | 0x14 | stub\|1      | +0x04 0x200 | +0x08 count (u16)               |
//! | `event_t`        | 0x10 | stub\|1      | +0x0c 0x201 | +0x04 flag, +0x08 latch_on (u16) |
//! | `critical_section_t` | 0x14 | stub\|1  | +0x04 0x202 | +0x08 entered count, +0x0c owner |
//! | `msgque_t`       | 0x20 | stub\|1      | +0x0c 0x202 | +0x04 depth, +0x08 capacity      |
//!
//! **The first word is a real, executable address**, not a magic constant: it
//! points at a 16-byte cell of the stub page (see `State::stub`) holding
//! `movs r0,#0 ; bx lr`, so `blx [object]` returns 0 instead of jumping to
//! `0x201` and faulting. Each kind gets its own cell so a debugger can tell
//! them apart, and every slot the layer fills is journalled ([`slots`]) so
//! "who left this pointer zero?" is answerable. The reversed magic is preserved
//! in its own field because the firmware compares against it.

//! ## What the measurements said about zero callback slots
//!
//! The wall at 35,654 instructions is `blx r2` with `r2 = 0` inside the
//! dispatcher at 0x30601954. Two facts pin it down, both reproducible from
//! `crates/prime-core/tests/svc_blx_probe.rs`:
//!
//! * the `blx` that reaches that dispatcher (`0x30bc0e28`, `fbe902dc`) has
//!   `H = 1`, so its Thumb target is `0x306019a2` — the dispatcher's prologue —
//!   but the interpreter lands on `0x306019a0`, the previous function's loop
//!   back edge, so the prologue never runs and `[sp,#40]` is not the argument
//!   slot the body thinks it is;
//! * entering correctly (the "shadow run") moves the wall to 40,272
//!   instructions and the `[sp,#40]` slot then reads `0x345ff000` — the initial
//!   top of DRAM, i.e. the word *above* the outermost frame, which nothing has
//!   ever written: the firmware's `_start` expects an OS-provided initial stack
//!   frame that the HLE boot does not build.
//!
//! Both are outside this file (decoder and SoC boot respectively); the service
//! layer's part is to make every pointer it hands out real, which it now does.
//!
//! # The mask state and the blocked waits (spec §8.4)
//!
//! The reference's *only* delivery gate is `g_irq_enabled`
//! (`refs/primeshim/src/timer.c:28`), set by `InterruptInitialize`/`Enable`
//! and cleared by `InterruptDisable` (`timer.c:174,178-186`) — and its timer
//! worker fires the callback **inside critical sections**, because host
//! pthread mutexes do not mask it (`timer.c:53-56`; the research notes' §1.3
//! verdict). That is spec §8.4's flagged divergence, and this layer's
//! contract: the delivery site honours the firmware's mask state — the irq
//! disabled **or** a critical section held ([`critical_depth`]) — and the
//! suppression is *reported*, never silently dropped. The same honesty
//! covers waits: a serial core answers every wait at once (`WAIT_TIMEOUT`
//! when the object cannot satisfy it), so an unsatisfiable wait is
//! *reported as a block* ([`wait_blocks`]) instead of burning budget
//! invisibly.

//! # Service table implemented here (number → name → behaviour)
//!
//! Everything below is real; anything else returns 0, is counted, and is
//! reported through [`unimplemented`] so the next gap is always named.
//!
//! ```text
//! 0x10000 OSCreateThread      (fn,arg,stack,defer) → thread_t* (magic 0x100, flags/prio filled)
//! 0x10001 OSTerminateThread   (thr,code) → 0, records exit code at +0x0c
//! 0x10002 OSSetThreadPriority (thr,prio) → 1, stores prio at +0x22
//! 0x10003 OSGetThreadPriority (thr) → prio (+0x22), 0 if handle invalid
//! 0x10004 OSSuspendThread     (thr) → 1, sets suspended flag
//! 0x10005 OSResumeThread      (thr) → 1, clears suspended flag
//! 0x10006 OSWakeUpThread      (thr) → 1, no-op (nothing is ever blocked)
//! 0x10007 OSExitThread        () → 0; the calling thread cannot be unwound here
//! 0x10008 OSSleep             (ms) → ms, advances the virtual clock
//! 0x10009 OSCreateSemaphore   (init) → semaphore_t* (magic 0x200, count at +8)
//! 0x1000a OSWaitForSemaphore  (sem,timeout) → 0x83 resolved (count--), 0x82 if
//!                              the count is 0 (cannot block in a serial core)
//! 0x1000b OSReleaseSemaphore  (sem) → 1, count++ (saturating at 0x7fff)
//! 0x1000c OSCloseSemaphore    (sem) → 1, release slot
//! 0x1000d OSCreateEvent       (latch_on,flag) → event_t* (magic 0x201)
//! 0x1000e OSWaitForEvent      (ev,timeout) → 0x83 resolved + auto-reset unless
//!                              latch_on; 0x82 when clear; 0x84 bad handle
//! 0x1000f OSSetEvent          (ev) → 1, flag=1
//! 0x10010 OSResetEvent        (ev) → 1, flag=0
//! 0x10011 OSCloseEvent        (ev) → 1, release slot
//! 0x10012 OSInitCriticalSection (cs) → 0, magic 0x202 + zeroed counters
//! 0x10013/14/15 Enter/Leave/DeleteCriticalSection → 0, nesting counter only
//! 0x10016 OSSetLastError      (err) → 0
//! 0x10017 OSGetLastError      () → last error (0 = success)
//! 0x10018 OSCreateMsgQue      (depth) → msgque_t* (magic 0x202, real ring)
//! 0x10019 OSPostMsgQue        (q,msg) → 1 queued / 0 full
//! 0x1001a OSSendMsgQue        (q,msg) → same as post (never blocks)
//! 0x1001b OSPeekMsgQue        (q) → 1 if a message is waiting, else 0
//! 0x1001c OSGetMsgQue         (q,out) → 1 and *out = msg, 0 if empty
//! 0x1001d OSCloseMsgQue       (q) → 1
//! 0x1001e InterruptInitialize (irq,arg,fn) → 1, remembers fn per irq and
//!                              enables the timer's irq (timer.c:162-175)
//! 0x1001f InterruptEnable      (irq) → 1, opens the timer's delivery mask
//! 0x10020 InterruptDisable    (irq) → 1, closes it (timer.c:178-186)
//! 0x10021/22 Interrupt Done/SetMode → 1 (no-ops, timer.c:188-193)
//! 0x10023/24 Disable/EnableAutoSync → 0
//! 0x10025 getvect             (vec) → callable "return 0" stub | 1, stable per
//!                              vector (the firmware installs it as a default
//!                              handler and must not land in zeroed RAM)
//! 0x10026 setvect             (vec,handler) → 0
//! 0x10027 GetLCDContrast      () → remembered contrast (default 0x40)
//! 0x10028 SetLCDContrast      (value) → 0, remembered
//! 0x10029 LCDOn               () → 0, lcd_on = true
//! 0x1002a LCDOff              () → 0, lcd_on = false
//! 0x1002b CheckLCDOn          () → 1 while the panel is on, else 0
//! 0x1002e SetTimer1IntHandler (fn) → 0, remembered
//! 0x10030 GetTimer1IntHandler () → remembered fn (0 before any set)
//! 0x10037 lmalloc             (size) → zeroed arena block, 8-byte aligned
//! 0x10038 lcalloc             (n,size) → n*size zeroed bytes
//! 0x10039 lrealloc            (ptr,size) → resized block, old bytes preserved
//! 0x1003a _lfree              (ptr) → ptr; last block rolls the bump pointer back
//! 0x1003f GetEvent             (event*) → writes the 124-byte UI packet; key/touch
//!                              packets come from the deterministic input queue
//! 0x100a5 GetSysTime          (struct*) → struct*, 8 consecutive u16 fields
//!                              (2-byte stride), from the feed's rtc_epoch_secs
//!                              (see below)
//! 0x100a9 GetLanguageType     () → 1 (English), a plain setting
//! 0x100c1 GetMasterIDInfo     (info*) → 0; the 172-byte identity block: version
//!                              at +0x28, the feed's serial as a string at +0x3a,
//!                              u16 1s at +0x6e/+0x70
//! 0x100eb FSGetDiskRoomState  (unk0, info*) → 0; the free u32 at info+52 is
//!                              the attached workspace's measurement (0 with none)
//! 0x10119 GetCurrentPathA     () → `\\.\ARMFIR.ROM`, the running program
//! 0x10145 AllocBlock          (size) → same as lmalloc (name-only evidence:
//!                              the reversed prototype is unknown)
//! ```
//!
//! ## Boot-path services (found by measuring, then implemented)
//!
//! The order below is the order the 2025 firmware actually calls them during its
//! early boot; each one was added because a measurement showed it as the next
//! unimplemented number.
//!
//! ```text
//! 0x102a1 WriteComDebugMsg    (fmt,…) → 0; the format string is kept (max 8) so
//!                              an HLE boot log can be inspected
//! 0x10286 _LoadLibraryA       (name) → 0x5d11bd11 for "SDKLIB.DLL" (PrimeShim's
//!                              magic module handle), 0 for anything else
//! 0x10287 _GetModuleFileNameA (handle,buf,len) → 0 and writes
//!                              "A:\WINDOW\SYSTEM\SDKLIB.DLL" for the magic handle
//! 0x10293 _FindResourceW      (module,name,type) → 0: an HLE image carries no
//!                              resource section, so nothing is ever found
//! 0x10297 _FreeLibrary        (handle) → 1 for the magic handle, else 0
//! 0x102cb GetApplicationHeadInfoA (path,info) → 0 and zeroes the 0x84-byte
//!                              loader_applet_info_t (no applet ROM spec exists)
//! 0x1011a ProgramIsRunningA   (path) → 152-byte process descriptor with
//!                              +0x58 = 1 (running) and +0x70 = the dummy.DAT
//!                              stream; stable for the whole boot
//! 0x100c5 _afnsplit           (path,drive*,dir*,base*,suffix*) → FNSPLIT_* mask
//!                              (0x01 drive, 0x02 dir, 0x04 name, 0x08 suffix) and
//!                              writes the four DOS 8.3 parts into guest RAM
//! 0x100c6 _afnmerge           (path*,drive,dir,base,suffix) → mask, rebuilds
//!                              the path (adds the `:` a bare drive lacks)
//! 0x100ec _OpenFile           (path,mode) → address of a 32-byte guest descriptor,
//!                              0 (and last error 0x02) when there is no such file
//! 0x100ef _CloseFile          (handle) → 1, releases the handle
//! 0x100cb _filesize           (handle) → the open file's size (real bytes for
//!                              workspace files, 0 for built-in entries)
//! 0x100f0 _ReadFile           (handle,buf,n) → n bytes copied from the cursor,
//!                              which advances; 0 at EOF
//! 0x102a7 CreateFile          (name,…) → a handle onto the workspace VFS's
//!                              file (0 when the file or the workspace is
//!                              absent), or — when the name is one of the
//!                              five `\\?\` kernel devices (ARCH, BACK, BAT,
//!                              FACTORY, USB) — a device handle from the
//!                              0xDEEF0000 domain, minted before the
//!                              workspace lookup is ever consulted
//! 0x102ac DeviceIoControl      (handle, request, in, inSize, out, outSize,
//!                              retlen, overlapped) → the device table's
//!                              constant answer (BACK 0x109 → [out]=3 ret 1;
//!                              FACTORY 0x100/0x101 ret 1, 0x102 zero-fills
//!                              the output and reports its size; ARCH
//!                              [out]=0; BAT 4×3.0f); 0 only for a handle
//!                              the table does not hold
//! 0x102ad CloseHandle          (handle) → 1 for a handle this layer held
//!                              (device or file), 0 for anything else —
//!                              primeu2's shape; primeshim's device_close
//!                              answers the same 1/0, and the audit's
//!                              \"0 or -1\" note reads its errno
//! 0x100e3 _agetcurdir         (buf,len) → writes "A:\", returns the length
//! 0x10270 _wfindfirst         (UTF16 pattern, ctx*, attrib_mask) → 0 when the
//!                              first match was written into the context, -1
//!                              when the directory or pattern yields nothing.
//!                              The context's opaque word (+0x00) carries an
//!                              emulator-side index — never the host `DIR*`
//!                              the reference stores there.
//! 0x10271 _wfindnext          (ctx*) → 0 on the next match, -1 when the
//!                              enumeration is exhausted. Names are reported
//!                              through guest buffers the layer owns: a
//!                              generated 8.3 short name plus the full long
//!                              name in UTF-16, so what the guest reads back
//!                              is always a name `Vfs::resolve` accepts.
//! 0x100da _findclose          (ctx*) → 0, frees the scan slot the context's
//!                              opaque word names and zeroes the 0x28-byte
//!                              context; -1 for a NULL ctx, and an unknown id
//!                              is a no-op 0 (both references agree).
//! 0x10277 _wmkdir             (wide path) → 0 / -1: one level in the attached
//!                              workspace, so the OS's own directory writes
//!                              survive within a boot
//! ```
//!
//! ## The file table, honestly
//!
//! `prime-core` compiles for wasm, so the service layer cannot read host files
//! at *runtime*: the byte source is the workspace, loaded once by the driver
//! ([`attach_workspace`], `Vfs::from_dir` at attach time) and owned by the
//! service layer from then on. `_OpenFile` and `CreateFile` resolve the path
//! against it and keep the real bytes in an emulator-side [`OpenFile`]; with
//! no workspace attached, `_OpenFile` falls back to a tiny in-RAM table (the
//! drive root, `DUMMY.DAT`, `WINDOW`, `WINDOW\SYSTEM`, `SDKLIB.DLL`) whose
//! entries all have length 0, which is enough for the firmware's probes to
//! take its "opened it, it is empty" paths instead of dereferencing a NULL
//! handle — and keeps a no-workspace boot on exactly the paths it always
//! took. The find services answer their error contract (`-1`) instead.
//!
//! `GetSysTime` fills the 16-byte struct `{Year,Month,DayOfWeek,Day,Hour,
//! Minute,Second,Milliseconds}` — eight *consecutive* `u16` fields, 2-byte
//! stride, the shape both references define — from a deterministic virtual
//! clock: the feed's `rtc_epoch_secs` (the firmware build date 2025-01-31
//! 12:00:00 by default) plus one millisecond per 1000 executed instructions
//! plus accumulated `OSSleep` time. Deterministic output keeps traces
//! reproducible; nothing reads the host clock.
//!
//! # Reporting
//!
//! Every distinct number is counted with its first call site. [`usage`] returns
//! the list in first-hit order, [`report`] renders it, [`unimplemented`] lists
//! only the gaps. A driver prints it with:
//!
//! ```ignore
//! println!("{}", prime_core::svc::report());
//! ```

use crate::cpu::Cpu;
use crate::vfs::{Entry, Vfs};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};

// ---------------------------------------------------------------------------
// ABI / encoding constants
// ---------------------------------------------------------------------------

/// First SDKLIB service number (`SDKLIB_OSCreateThread`).
pub const SYS_FIRST: u32 = 0x1_0000;
/// Last SDKLIB service number in the 2025-15270 veneer table.
pub const SYS_LAST: u32 = 0x1_02e5;

/// `push {r0}` — first word of every SDKLIB veneer.
const VENEER_PUSH_R0: u32 = 0xe92d_0001;
/// `push {lr}` — second word of every SDKLIB veneer.
const VENEER_PUSH_LR: u32 = 0xe92d_4000;

/// Descriptor magics (refs/primeu2/PrimU/svc_thread.cpp).
const THREAD_MAGIC: u32 = 0x100;
const SEMAPHORE_MAGIC: u32 = 0x200;
const EVENT_MAGIC: u32 = 0x201;
const CRITSEC_MAGIC: u32 = 0x202;
const MSGQUE_MAGIC: u32 = 0x202;

/// `wait_result_t` (refs/primeshim/src/system_shim.c, primeu2 svc_thread.cpp).
const WAIT_TIMEOUT: u32 = 0x82;
const WAIT_RESOLVED: u32 = 0x83;
const WAIT_ERROR: u32 = 0x84;

/// Firmware last-error codes.
const OS_ERR_OK: u32 = 0;
const OS_ERR_NO_MEMORY: u32 = 0x66;
const OS_ERR_INVALID_HANDLE: u32 = 0x6e;

/// Descriptor sizes from the reversed structures.
const THREAD_SIZE: u32 = 0x54;
const SEMAPHORE_SIZE: u32 = 0x14;
const EVENT_SIZE: u32 = 0x10;
const CRITSEC_SIZE: u32 = 0x14;
const MSGQUE_SIZE: u32 = 0x20;
/// Magic module handle PrimeShim returns for its SDKLIB image.
const SDKLIB_MODULE: u32 = 0x5d11_bd11;
/// `loader_applet_info_t` size (refs/primeshim/src/filesystem.c).
const APPLET_INFO_SIZE: u32 = 0x84;
/// `PROGRAM_IS_RUNNINGA`'s process descriptor size (refs/primeshim/src/system_shim.c).
const PROCESS_DESC_SIZE: u32 = 152;
/// `_OpenFile` failure code we report (`OS_ERR_FILE_NOT_FOUND`).
const OS_ERR_FILE_NOT_FOUND: u32 = 0x02;
/// `EINVAL` (22), the errno primeshim's drivers set on a bad ioctl argument
/// (battery: refs/primeshim/src/system_shim.c:959-961; negative output size:
/// refs/primeshim/src/system_shim.c:1027-1032). The Besta OS error space for
/// it is unmeasured — Brief 2's caller evidence decides whether the guest
/// reads it as anything but "nonzero".
const OS_ERR_INVALID_PARAM: u32 = 22;

/// The `\\?\` device-handle domain base: primeu2 reserves `0xDEEF'0000` for
/// device handles (`HandleDomain::Device`, refs/primeu2/PrimU/Marshal.h:211-218)
/// and mints upward from `+1` (the counter initialised at
/// refs/primeu2/PrimU/svc_devices.cpp:159, handed out in `RegisterHandle`
/// :361-370).
/// This layer's file handles live far below (`0x1000 + index` for built-in
/// entries, `0x2000 + n` upward for workspace files) and its find handles are
/// ids inside guest contexts, never raw handle values, so the ranges cannot
/// meet — the reservation is primeu2's own.
const DEVICE_HANDLE_BASE: u32 = 0xDEEF_0000;
/// BACK `0x109`'s answer: the maximum backlight level
/// (refs/primeu2/PrimU/svc_devices.cpp:841-847, "max level from ROM
/// 0x3000D00C" at :843; the audit measured it as the boot's only BACK
/// ioctl).
const BACKLIGHT_MAX_LEVEL: u32 = 3;
/// BAT's answer: four float voltages of 3.0
/// (refs/primeshim/src/system_shim.c:947-964).
const BATTERY_VOLTS: f32 = 3.0;

/// `find_context_t` size in bytes (refs/primeshim/src/filesystem.c:400-471:
/// opaque words +0x00/+0x04, `filename_lfn` +0x08, `filename` +0x0c,
/// `filename2_alt` +0x10, `size` +0x14, mtime/btime/atime +0x18/+0x1c/+0x20,
/// `attrib_mask` +0x24, `attrib` +0x25).
const FIND_CONTEXT_SIZE: u32 = 0x28;
/// FAT attribute: the entry is a directory (refs/primeshim/src/filesystem.c:407).
const ATTR_DIR: u32 = 0x10;
/// Live `_wfindfirst` enumerations allowed. The reference keeps a host `DIR*`
/// per scan and closes it in `_findclose`; this layer's `_FIND_CLOSE` arm
/// does the same now, so a boot that closes what it opens stays small — but
/// the cap is still what bounds a boot that hammers `_wfindfirst` without
/// closing (its census run leans on these two services for 82% of its calls
/// at 2M steps).
const FIND_HANDLE_CAP: usize = 32;
/// Guest bytes reserved per find handle for the generated 8.3 short name.
const FIND_SFN_BYTES: u32 = 16;
/// Guest bytes reserved per find handle for the UTF-16 long name and its
/// `char*` mirror: `DOS_PATHNAME_MAX` leaves room for any single component
/// twice over, so the longest workspace name (26 characters) fits easily.
const FIND_LFN_BYTES: u32 = (DOS_PATHNAME_MAX * 2) as u32;
/// `MASTER_ID_INFO` block size: 172 bytes (`//length 172`,
/// refs/primeshim/src/system_shim.c:789; the same size is static-asserted in
/// refs/primeu2/PrimU/svc_devices.cpp:83).
const MASTER_ID_SIZE: u32 = 172;
/// Offset of the version string inside the identity block (`a3`,
/// refs/primeshim/src/system_shim.c:778).
const MASTER_ID_VERSION_AT: u32 = 0x28;
/// Offset of the serial string inside the identity block (`a5`,
/// refs/primeshim/src/system_shim.c:780).
const MASTER_ID_SERIAL_AT: u32 = 0x3a;
/// The version string the reference fills and marks "in use"
/// (refs/primeshim/src/system_shim.c:793).
const MASTER_ID_VERSION: &str = "V0.050.640";

/// `THREAD_PRIORITY_NORMAL` (primeu2 common.h).
const THREAD_PRIORITY_NORMAL: u32 = 8;
/// Flag bit in `thread_t::flags` meaning "created but not started".
const THREAD_FLAG_DEFERRED: u32 = 0x08;

/// Size of the rolling "most recent calls" window.
pub const RECENT_LEN: usize = 8;

/// Bump arena reserved for HLE objects, below the firmware stack.
/// Raised from 4 MiB to 16 MiB so virtual LCD panes (`~309 KB` each) and
/// interactive heap allocations have ample room inside the 64 MiB DRAM window.
const ARENA_BYTES: u32 = 16 * 1024 * 1024;
/// Stack headroom kept free above the arena (soc.rs puts sp at `ram_end - 0x1000`).
const STACK_RESERVE: u32 = 0x0004_0000;

/// P3 display geometry and `LCD_MAGIC` / `GuestLCD` layout constants
/// (`docs/evidence/2026-12-06-p3-lcd-research-notes.md` §1–§3).
pub const LCD_WIDTH: u16 = 320;
pub const LCD_HEIGHT: u16 = 240;
pub const LCD_BPP: u16 = 32;
pub const LCD_STRIDE: u16 = 1280;
pub const LCD_MAGIC_TAG: u16 = 0x5850;
pub const LCD_MAGIC_SIZE: u32 = 0x14;
pub const GUEST_LCD_HEADER_SIZE: u32 = 0x100;
const LCD_DEFAULT_BK_COLOR: u32 = 0x00ff_ffff;
const LCD_DEFAULT_FG_COLOR: u32 = 0x0000_0000;
const LCD_DEFAULT_TRANSPARENT_COLOR: u32 = 0x00ff_00ff;

/// Active pane geometry resolved from guest RAM (`LCD_MAGIC` at `magic_va`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActiveLcdInfo {
    /// Guest VA of the 4-byte `GetActiveLCD` pointer cell (`LCD_MAGIC**`).
    pub cell_va: u32,
    /// Guest VA of the active pane's 20-byte `LCD_MAGIC` header.
    pub magic_va: u32,
    /// Guest VA of the active pane's pixel buffer (`window1_bufferstart`).
    pub buffer_va: u32,
    pub width: u16,
    pub height: u16,
    pub pixel_bits: u16,
    pub stride: u16,
    pub brightness: u16,
}
/// Bytes of the executable window reserved for the "return 0" stub page.
const STUB_MARGIN: u32 = 0x100;
/// Bytes per stub cell (two words used, room for a Thumb tail).
const STUB_CELL: u32 = 16;
/// Stub cells: 0 = generic (`getvect`), 1..=5 = one per object kind.
const STUB_PAGE_SLOTS: usize = 6;
/// How many object-slot fills the journal keeps.
const SLOT_JOURNAL: usize = 32;

/// Token stored in `Cpu::svc_heap` identifying *this* boot of the service layer.
///
/// The seam gives us one spare `u32` on the CPU. We use it as a generation
/// stamp instead of an allocator cursor: the allocator state lives in [`State`]
/// and needs to be dropped when a new CPU starts (`Soc::boot`), which is what a
/// generation mismatch means. Reading 0x0005e4c1 in a register dump therefore
/// says "service layer initialised for this boot".
const GENERATION: u32 = 0x0005_e4c1;

// ---------------------------------------------------------------------------
// Public reporting surface
// ---------------------------------------------------------------------------

/// One row of the service-usage table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServiceUse {
    /// SDKLIB number as issued by the firmware (`0x10008` …).
    pub number: u32,
    /// Symbol from `refs/primeshim/tools/interruptmap.txt`.
    pub name: &'static str,
    /// How many times the firmware called it.
    pub count: u32,
    /// `pc` of the first call (the veneer, i.e. the `svc` instruction).
    pub first_pc: u32,
    /// False when we only counted the call and returned 0.
    pub implemented: bool,
}

impl std::fmt::Display for ServiceUse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "0x{:05x} {:<32} x{:<6} first@0x{:08x}{}",
            self.number,
            self.name,
            self.count,
            self.first_pc,
            if self.implemented { "" } else { "  <-- UNIMPLEMENTED" }
        )
    }
}

/// One entry of the rolling "most recent calls" window.
///
/// Kept because every wall this layer has hit so far was explained by the two
/// or three calls *immediately before* the fault, not by the aggregate table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecentCall {
    /// `pc` of the `svc` instruction (the veneer).
    pub pc: u32,
    pub number: u32,
    /// `r0..r3` as the caller supplied them.
    pub args: [u32; 4],
    /// What we returned in `r0`.
    pub ret: u32,
    /// First-hit services only: index in [`usage`] order, for cross-reference.
    pub ordinal: u32,
}

impl std::fmt::Display for RecentCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "svc 0x{:05x} {:<32} pc=0x{:08x} (0x{:08x},0x{:08x},0x{:08x},0x{:08x}) -> 0x{:08x}",
            self.number,
            name(self.number),
            self.pc,
            self.args[0],
            self.args[1],
            self.args[2],
            self.args[3],
            self.ret
        )
    }
}

/// One word we placed inside a guest struct, and which service did it.
///
/// The journal exists because the only way to answer "who left this slot zero?"
/// is to know who fills it: every object word with a pointer or a magic in it
/// is recorded here, addressable as `object + offset`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotFill {
    /// Guest address of the struct.
    pub object: u32,
    /// Byte offset inside the struct.
    pub offset: u32,
    pub value: u32,
    /// Which service/fill wrote it (`"dispatch"`, `"magic"`, `"getvect"`, …).
    pub service: &'static str,
}

impl std::fmt::Display for SlotFill {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "0x{:08x}+0x{:<3x} = 0x{:08x}  ({})",
            self.object, self.offset, self.value, self.service
        )
    }
}

/// One OS object's wait/set accounting row (spec §8.4's blocked waits).
///
/// A serial core answers every wait at once — `WAIT_TIMEOUT` when the
/// object cannot satisfy it — so an unsatisfiable wait cannot *block*; it
/// is **reported** here instead of burning budget invisibly. A row becomes
/// a block when the object was waited on (`waits > 0`) and nothing ever set
/// or released it (`sets == 0`); see [`wait_blocks`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaitStat {
    /// The guest object (event or semaphore descriptor address).
    pub object: u32,
    /// `"event"` or `"semaphore"`.
    pub kind: &'static str,
    /// Timeout-path waits on the object.
    pub waits: u64,
    /// Sets (`OS_SET_EVENT`) / releases (`OS_RELEASE_SEMAPHORE`) on it.
    pub sets: u64,
    /// Executed-instruction count at the first wait (`cpu.instructions`).
    pub first_step: u64,
    /// The dispatcher's call-site pc at the first wait — a real gate call's
    /// `svc` pc; 0 through the direct-call test ABI (below the veneer guard).
    pub waiter_pc: u32,
}

/// Every object slot the layer has filled, oldest first (bounded).
pub fn slots() -> Vec<SlotFill> {
    STATE.with(|cell| cell.borrow().slots.clone())
}

/// The last [`RECENT_LEN`] service calls, oldest first.
pub fn recent() -> Vec<RecentCall> {
    STATE.with(|cell| {
        let st = cell.borrow();
        let mut out: Vec<RecentCall> = st.recent.iter().copied().collect();
        out.sort_by_key(|c| c.ordinal);
        out
    })
}

/// The last `n` service calls, oldest first — the "what was the firmware doing
/// right before it died" window.
pub fn recent_tail(n: usize) -> Vec<RecentCall> {
    let mut all = recent();
    let cut = all.len().saturating_sub(n);
    all.split_off(cut)
}

/// Symbol name for a service number, or `"unknown"` outside the map.
pub fn name(number: u32) -> &'static str {
    let idx = number.wrapping_sub(SYS_FIRST) as usize;
    NAMES.get(idx).copied().unwrap_or("unknown")
}

/// Every distinct service the firmware has called, in first-hit order.
pub fn usage() -> Vec<ServiceUse> {
    STATE.with(|cell| cell.borrow().usage())
}

/// Only the services we have not implemented yet, in first-hit order.
pub fn unimplemented() -> Vec<ServiceUse> {
    usage().into_iter().filter(|u| !u.implemented).collect()
}

/// Human-readable "services used" table plus the next gap.
pub fn report() -> String {
    let all = usage();
    if all.is_empty() {
        return "BESTA services: none called yet".to_string();
    }
    let calls: u32 = all.iter().map(|u| u.count).sum();
    let mut out = format!(
        "BESTA services: {} distinct numbers, {} calls, in first-hit order:\n",
        all.len(),
        calls
    );
    for row in &all {
        out.push_str("  ");
        out.push_str(&row.to_string());
        out.push('\n');
    }
    out.push_str("last calls (oldest first):\n");
    for call in recent_tail(8) {
        out.push_str("  ");
        out.push_str(&call.to_string());
        out.push('\n');
    }
    if !slots().is_empty() {
        out.push_str("object slots filled (oldest first):
");
        for slot in slots().iter().rev().take(6).collect::<Vec<_>>().iter().rev() {
            out.push_str("  ");
            out.push_str(&slot.to_string());
            out.push('\n');
        }
    }
    match all.iter().find(|u| !u.implemented) {
        Some(first) => out.push_str(&format!(
            "next unimplemented: 0x{:05x} {} (first seen at 0x{:08x})\n",
            first.number, first.name, first.first_pc
        )),
        None => out.push_str("next unimplemented: none — every number hit so far is modelled\n"),
    }
    out
}

// ---------------------------------------------------------------------------
// Service state census
// ---------------------------------------------------------------------------

/// Provenance of one SDKLIB service, as the parity gate counts it.
///
/// The states follow the plan's service model. `Ported` is behaviour whose
/// observable effect matches a reference implementation (a bare `return 0`
/// stub counts: reproducing it is a port, never a derivation). `Invented` is
/// an emulator-side answer no reference defines — a serial core has no host
/// clock, scheduler or disk — with the reference that defines the *slot*
/// cited. `Derived` is reserved for behaviour read out of the firmware itself
/// (plan P7): nothing is `Derived` yet, and the gate prints that honestly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceState {
    /// Derived from evidence in the firmware image (plan P7, none yet).
    Derived { evidence: &'static str },
    /// Reproduced from a reference implementation (PrimeShim / PrimU2).
    Ported { reference: &'static str },
    /// Our answer; `reference` names the slot the reference leaves open.
    Invented { reference: &'static str },
    /// Counted by [`dispatch`] but not implemented in `invoke` yet.
    Unimplemented { reason: &'static str },
    /// The firmware has not called this number in this boot. [`usage`] only
    /// records called numbers, so [`census`] never emits this state; it
    /// exists so the model can name every number (the wasm ABI exposes it).
    Unreached,
}

impl std::fmt::Display for ServiceState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ServiceState::Derived { evidence } => write!(f, "Derived({evidence})"),
            ServiceState::Ported { reference } => write!(f, "Ported({reference})"),
            ServiceState::Invented { reference } => write!(f, "Invented({reference})"),
            ServiceState::Unimplemented { reason } => write!(f, "Unimplemented({reason})"),
            ServiceState::Unreached => write!(f, "Unreached"),
        }
    }
}

/// One row of the service census: a reached number, its provenance, and how
/// hard the firmware leaned on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CensusRow {
    /// SDKLIB number as issued by the firmware (`0x10008` …).
    pub number: u32,
    /// Symbol from `refs/primeshim/tools/interruptmap.txt`.
    pub name: &'static str,
    /// Where the behaviour comes from ([`state`]).
    pub state: ServiceState,
    /// Times the firmware called it in this boot.
    pub count: u32,
    /// `pc` of the first call (the veneer, i.e. the `svc` instruction).
    pub first_pc: u32,
}

impl std::fmt::Display for CensusRow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "0x{:05x} {:<32} x{:<6} first@0x{:08x}  {}",
            self.number, self.name, self.count, self.first_pc, self.state
        )
    }
}

/// The parity gate over a census: what the firmware reached, and how much of
/// that is modelled, ported, or invented.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GateStatus {
    /// Distinct services the firmware called.
    pub reached: usize,
    /// Reached but only counted — the wall list. The gate target is zero.
    pub unimplemented: usize,
    pub ported: usize,
    pub invented: usize,
    /// Reserved for plan P7 (evidence from the firmware image); zero today.
    pub derived: usize,
}

/// Every service the firmware has called in this boot, joined with its
/// [`ServiceState`], in first-hit order (the same order as [`usage`]).
pub fn census() -> Vec<CensusRow> {
    usage()
        .into_iter()
        .map(|u| CensusRow {
            number: u.number,
            name: u.name,
            state: state(u.number),
            count: u.count,
            first_pc: u.first_pc,
        })
        .collect()
}

/// Count a census into the parity gate.
fn gate_of(rows: &[CensusRow]) -> GateStatus {
    let mut g = GateStatus { reached: rows.len(), ..GateStatus::default() };
    for row in rows {
        match row.state {
            ServiceState::Derived { .. } => g.derived += 1,
            ServiceState::Ported { .. } => g.ported += 1,
            ServiceState::Invented { .. } => g.invented += 1,
            ServiceState::Unimplemented { .. } => g.unimplemented += 1,
            ServiceState::Unreached => {}
        }
    }
    g
}

/// The parity gate over the current boot: how many services the firmware
/// reached, how many are still unimplemented, and the Ported/Invented
/// distribution. The plan's gate is zero `unimplemented` among `reached`.
pub fn gate() -> GateStatus {
    gate_of(&census())
}

/// Human census table plus the parity gate line.
///
/// ```ignore
/// println!("{}", prime_core::svc::census_report());
/// ```
pub fn census_report() -> String {
    let rows = census();
    let g = gate_of(&rows);
    let mut out = format!("BESTA service census: {} reached, in first-hit order:\n", g.reached);
    for row in &rows {
        out.push_str("  ");
        out.push_str(&row.to_string());
        out.push('\n');
    }
    out.push_str(&format!(
        "parity gate: {} reached, {} unimplemented, {} ported, {} invented, {} derived\n",
        g.reached, g.unimplemented, g.ported, g.invented, g.derived
    ));
    out
}

/// Forget all service state (counters, objects, arena) and every identity the
/// caller pushed ([`set_settings`], [`attach_workspace`]). Call this when a
/// driver boots a second image in the same process without a fresh `Cpu`.
pub fn reset() {
    STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        st.clear();
        st.settings = Settings::default();
    });
    INPUT_QUEUE.with(|queue| queue.borrow_mut().clear());
    WORKSPACE.with(|cell| *cell.borrow_mut() = None);
}

// ---------------------------------------------------------------------------
// Machine identity (the feed's half of the service state)
// ---------------------------------------------------------------------------

/// The machine identity a feed drives: the clock's starting instant, the
/// master-ID serial, the working directory, and the timer ratio.
///
/// Everything here is *input*, pushed before the first instruction
/// (`Feed::apply_to_svc` → [`set_settings`]); the layer never invents it and
/// never reads the host for it. [`Default`] is the pinned set
/// `Feed::default_for_boot()` records, so an unflagged boot and a default-feed
/// boot answer identically.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    /// RTC epoch the guest's clock starts at (epoch seconds, UTC).
    pub rtc_epoch_secs: u32,
    /// Master-ID serial the guest reads back.
    pub serial: u32,
    /// The guest's working directory: the drive `FSGetDiskRoomState` reports.
    pub current_path: &'static str,
    /// Instructions per tick — the recorded timer ratio, the same number the
    /// CLI pushes into the timer block for the same run
    /// (`soc.cpu.bus.timer.set_steps_per_tick`), so the feed records one ratio
    /// rather than two.
    pub ticks_per_step: u32,
}

impl Default for Settings {
    /// The pinned constants `Feed::default_for_boot()` records: one definition
    /// (`feed.rs`) or the module that owns it (`timer.rs`), reused here, so the
    /// defaults and the feed cannot drift.
    fn default() -> Self {
        Settings {
            rtc_epoch_secs: crate::feed::RTC_EPOCH_SECS,
            serial: crate::feed::SERIAL,
            current_path: crate::feed::CURRENT_PATH,
            // 80 executed instructions per tick — the timer block's pinned
            // ratio and the value the feed records (Task 5).
            ticks_per_step: crate::timer::DEFAULT_STEPS_PER_TICK,
        }
    }
}

/// Set the machine identity the service layer answers with.
///
/// Cheap and idempotent. Survives the per-boot wipe [`State::sync`] performs —
/// it is an input to a boot, not output of one, and callers push it before
/// the first instruction. [`reset`] puts it back to [`Settings::default`].
pub fn set_settings(s: Settings) {
    STATE.with(|cell| cell.borrow_mut().settings = s);
}

/// Does the attached workspace contain directory `dos_path`? False when no
/// tree is attached — the same honest answer the arms give.
///
/// Answered through the public `Vfs` surface only (the parent's listing), so
/// this adds no new `Vfs` method.
pub fn workspace_contains_dir(dos_path: &str) -> bool {
    let Some((parent, name)) = dos_path.rsplit_once('\\') else {
        return false;
    };
    if name.is_empty() {
        return false;
    }
    WORKSPACE.with(|cell| {
        cell.borrow()
            .as_ref()
            .map_or(false, |vfs| {
                vfs.list(&format!("{parent}\\"), name)
                    .iter()
                    .any(|entry| entry.is_dir && entry.name_str().eq_ignore_ascii_case(name))
            })
    })
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

/// The reference UI event ABI has a 28-byte header and eight 12-byte entries.
pub const UI_EVENT_PACKET_BYTES: usize = 124;
const UI_EVENT_QUEUE_CAPACITY: usize = 8;
const UI_EVENT_KEY_BATCH: u32 = 0x0010_0010;
const UI_EVENT_TOUCH: u32 = 0x0000_000f;
const UI_EVENT_INDICATOR_TIMER: u32 = 0x0000_0020;
const UI_EVENT_KEY: u32 = 0x0000_0010;
const UI_EVENT_KEY_UP: u32 = 0x0010_0000;
const UI_EVENT_TOUCH_BEGIN: u32 = 1;
const UI_EVENT_TOUCH_MOVE: u32 = 2;
const UI_EVENT_TOUCH_END: u32 = 8;
const UI_EVENT_SYSTEM: u32 = 0x100;
const UI_EVENT_SYS_TIMER: u32 = 0x4000;
/// System event codes (`on_ready` and `on_plug_out`, refs/primeshim/src/usbdhid.c).
const USB_INSERTION: [u16; 2] = [45, 47];
const USB_EJECTION: [u16; 1] = [36];
/// Most bytes the firmware may send in one USB request.
const USB_MAX_SEND: u32 = 1 << 16;

/// Touch phase encoded in a GetEvent multipress entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchPhase {
    Begin,
    Move,
    End,
}

#[derive(Debug, Clone, Copy)]
struct UiEventPacket {
    bytes: [u8; UI_EVENT_PACKET_BYTES],
}

impl UiEventPacket {
    fn zeroed(event_type: u32) -> Self {
        let mut packet = Self { bytes: [0; UI_EVENT_PACKET_BYTES] };
        packet.put_u32(4, event_type);
        packet
    }

    fn put_u16(&mut self, offset: usize, value: u16) {
        self.bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn put_u32(&mut self, offset: usize, value: u32) {
        self.bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn key(code: u16, down: bool) -> Self {
        let mut packet = Self::zeroed(UI_EVENT_KEY_BATCH);
        packet.put_u16(24, 1); // available_multipress_events
        packet.put_u32(28, if down { UI_EVENT_KEY } else { UI_EVENT_KEY_UP });
        packet.put_u16(34, code); // first entry's key_code0 (+6)
        packet
    }

    fn touch(events: &[(u16, u16, u16, TouchPhase)]) -> Self {
        let mut packet = Self::zeroed(UI_EVENT_TOUCH);
        packet.put_u16(24, events.len() as u16);
        for (i, &(finger_id, x, y, phase)) in events.iter().enumerate() {
            let base = 28 + i * 12;
            packet.put_u32(base, match phase {
                TouchPhase::Begin => UI_EVENT_TOUCH_BEGIN,
                TouchPhase::Move => UI_EVENT_TOUCH_MOVE,
                TouchPhase::End => UI_EVENT_TOUCH_END,
            });
            packet.put_u16(base + 4, finger_id);
            packet.put_u16(base + 6, x);
            packet.put_u16(base + 8, y);
        }
        packet
    }
}

/// Enqueue one key press/release for the guest's `SDKLIB_GetEvent` pump.
///
/// `true` means accepted. As in PrimeShim's bounded queue, a full queue drops
/// the new event rather than evicting an older, already-recorded input.
pub fn queue_key_event(code: u16, down: bool) -> bool {
    enqueue_input_packet(UiEventPacket::key(code, down))
}

/// Enqueue one packet containing one to eight touch updates.
pub fn queue_touch_events(events: &[(u16, u16, u16, TouchPhase)]) -> bool {
    if events.is_empty() || events.len() > 8 {
        return false;
    }
    enqueue_input_packet(UiEventPacket::touch(events))
}

/// Connect or disconnect the USB cable and tell the firmware. `false` when its
/// event queue has no room: nothing happened, try again later.
pub fn plug_usb(cpu: &mut Cpu, plugged: bool) -> bool {
    if cpu.usb.plugged() == plugged {
        return true;
    }
    let codes: &[u16] = if plugged { &USB_INSERTION } else { &USB_EJECTION };
    if INPUT_QUEUE.with(|queue| queue.borrow().len()) + 2 * codes.len() > UI_EVENT_QUEUE_CAPACITY {
        return false;
    }
    cpu.usb.set_plugged(plugged);
    for &code in codes {
        let mut packet = UiEventPacket::zeroed(UI_EVENT_SYSTEM);
        packet.put_u16(8, code);
        enqueue_input_packet(packet);
        enqueue_input_packet(UiEventPacket::zeroed(UI_EVENT_SYS_TIMER));
    }
    true
}

fn enqueue_input_packet(packet: UiEventPacket) -> bool {
    INPUT_QUEUE.with(|queue| {
        let mut queue = queue.borrow_mut();
        if queue.len() >= UI_EVENT_QUEUE_CAPACITY {
            return false;
        }
        queue.push_back(packet);
        signal();
        true
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Thread,
    Semaphore,
    Event,
    CritSec,
    MsgQue,
}

/// An object living in guest RAM.
#[derive(Debug, Clone, Copy)]
struct Obj {
    addr: u32,
    kind: Kind,
    /// Free-form per-kind value (`thread_t` start function, message depth, …).
    aux: u32,
}

/// One message queue: the descriptor lives in guest RAM, the ring beside it.
struct Queue {
    addr: u32,
    msgs: Vec<u32>,
    capacity: u32,
}

/// One live directory enumeration, kept emulator side. The guest context
/// holds only this handle's index — never a host pointer, the ruling that
/// keeps `prime-core` wasm-clean and the guest RAM honest.
///
/// `entries` carries the **full** long name next to each [`Entry`]:
/// `Entry::name` truncates at 12 bytes, but the context must report the whole
/// name or the guest could never resolve the file it was told about (Batch
/// B's review minor 8 — the truncated field is never fed back to
/// `Vfs::resolve`).
struct FindHandle {
    /// The handle's identity: what the guest context's opaque word (+0x00)
    /// carries, what `_wfindnext` advances and `_findclose` closes by.
    /// Monotonic per boot, never a position — a close must not renumber the
    /// survivors, which is exactly why this layer does not keep the
    /// reference's host `DIR*` there but its own stable id, the shape of
    /// primeu2's `g_next_find_handle` (refs/primeu2/PrimU/svc_filesystem.cpp:510,
    /// allocated at :651).
    slot: u32,
    /// The matched entries with their full long names, in list order.
    entries: Vec<(String, Entry)>,
    /// Index of the next entry to report (`_wfindnext` advances by one).
    next: usize,
    /// The directory that was listed, DOS form. Kept per the plan's struct —
    /// the `_FIND_CLOSE` arm is live now and frees by the context's id
    /// without reading the path, so this stays state the layer carries for
    /// the same reason the reference's does (its internal find state holds
    /// the search path, refs/primeshim/src/filesystem.c:474-479) — still
    /// unread, hence the allow below.
    #[allow(dead_code)]
    dir: String,
    /// Guest buffer for the 8.3 short name of the current match. Allocated
    /// once per handle and rewritten per match: the reference frees and
    /// re-allocates its strings every call, but nothing observable depends
    /// on the address changing, and one buffer per handle keeps a long boot
    /// bounded.
    sfn_buf: u32,
    /// Guest buffer for the UTF-16 long name of the current match.
    lfn_buf: u32,
    /// Guest buffer for the long-name mirror (`filename2_alt`).
    alt_buf: u32,
    /// The caller's attribute mask, echoed into the context at +0x24 as
    /// primeu2 does (refs/primeu2/PrimU/svc_filesystem.cpp:715).
    attrib_mask: u32,
}

/// One open file, emulator side: the guest holds `handle`, the bytes live
/// here. `bytes` came either from the attached workspace ([`attach_workspace`])
/// or from the byte-less built-in table; `pos` is the read cursor
/// (`_ReadFile` copies from it and advances it,
/// refs/primeshim/src/filesystem.c:1586).
pub struct OpenFile {
    /// The handle: the address of the file's 32-byte descriptor in guest RAM.
    pub handle: u32,
    /// The whole file's contents, shared with every sub-file opened on it;
    /// empty for built-in table entries.
    pub bytes: std::rc::Rc<Vec<u8>>,
}

/// `loader_file_descriptor_t` (refs/primeshim/src/filesystem.c:1438). The
/// window and cursor live in guest memory because the firmware edits them: it
/// skips its resource container's header by moving base and size itself
/// (0x30615a0c).
mod descriptor {
    pub const SIZE: u32 = 0x20;
    pub const PARENT: u32 = 0x04;
    pub const BASE: u32 = 0x08;
    pub const LEN: u32 = 0x0c;
    pub const POS: u32 = 0x10;
    pub const IS_SUB_FILE: u32 = 0x14;
}

/// The five `\\?\` kernel devices the device table routes
/// (docs/evidence/2026-12-06-research-agenda-part2.md §3.2 side-discovery 3:
/// the boot's CreateFile calls are all `\\?\` device names — ARCH, BACK and
/// FACTORY measured; BAT and USB complete primeu2's boot-relevant set).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeviceKind {
    Arch,
    Back,
    Bat,
    Factory,
    Usb,
}

/// Classify a `\\?\` device name (`None` for a regular path). The shape is
/// primeu2's `ClassifyBuiltinDevice` (refs/primeu2/PrimU/svc_devices.cpp:198-242):
/// the `\\?\` prefix matches case-insensitively with `/` folded to `\`, the
/// name keeps no trailing `:` or `\`, and the comparison is ASCII-uppercase.
/// Only the five names this layer models classify; any other `\\?\` name
/// falls through to the regular path, as it always answered.
fn classify_device(name: &str) -> Option<DeviceKind> {
    let mut folded = String::with_capacity(name.len());
    for ch in name.chars() {
        folded.push(if ch == '/' { '\\' } else { ch.to_ascii_uppercase() });
    }
    let dev = folded.strip_prefix("\\\\?\\")?.trim_end_matches(|c| c == ':' || c == '\\');
    match dev {
        "ARCH" => Some(DeviceKind::Arch),
        "BACK" => Some(DeviceKind::Back),
        "BAT" => Some(DeviceKind::Bat),
        "FACTORY" => Some(DeviceKind::Factory),
        "USB" => Some(DeviceKind::Usb),
        _ => None,
    }
}

/// Zero-fill `out[0..out_size]` (primeu2's per-kind default answer, e.g. the
/// Back default refs/primeu2/PrimU/svc_devices.cpp:848-851).
fn device_zero_fill(cpu: &mut Cpu, out: u32, out_size: u32) {
    if out != 0 {
        for i in 0..out_size {
            cpu.bus.write8(out + i, 0);
        }
    }
}

/// The device answer table — `DeviceIoControl`'s whole behaviour. Every
/// answer is a pure constant: no host state, no wall clock (spec §8.8). The
/// shapes are the audit's measured ones (§3.1 rows 11-12: BACK 0x109 →
/// `[out]=3` ret 1; FACTORY 0x100/0x101 → ret 1, 0x102 → zero-fill the whole
/// output and report its size); ARCH and BAT follow the audit's PrimeShim
/// column ([out]=0 and 4×3.0f); every unmeasured request keeps the
/// references' own defaults. Returns `(ret, retlen)` in primeu2's Win32
/// semantics (bytes written, 0-initialised, :635-636); primeshim overloads
/// the same parameter with the driver status (refs/primeshim/src/device.c:176),
/// which Brief 2's caller evidence may resolve.
fn device_io_control(
    st: &mut State,
    cpu: &mut Cpu,
    kind: DeviceKind,
    request: u32,
    (input, input_size): (u32, u32),
    out: u32,
    out_size: u32,
) -> (u32, u32) {
    match kind {
        DeviceKind::Back => match request {
            // BACK 0x109: the maximum backlight level — [out]=3, retlen 4,
            // ret 1 (refs/primeu2/PrimU/svc_devices.cpp:841-847, the boot's
            // measured BACK call). The level/mode ladder around it keeps the
            // reference's zero-fill default: no boot call reads it, and a
            // tracked level would be invented state.
            0x109 => {
                if out != 0 && out_size >= 4 {
                    cpu.bus.write32(out, BACKLIGHT_MAX_LEVEL);
                    return (1, 4);
                }
                (1, 0)
            }
            _ => {
                device_zero_fill(cpu, out, out_size);
                (1, 0)
            }
        },
        DeviceKind::Factory => match request {
            // FACTORY 0x100 (mount): ret 1, nothing written
            // (refs/primeu2/PrimU/svc_devices.cpp:1010-1015).
            0x100 => (1, 0),
            // FACTORY 0x101 (unmount): ret 1 (svc_devices.cpp:1017-1022).
            0x101 => (1, 0),
            // FACTORY 0x102 (the FRP read): the factory partition is empty,
            // so the whole output is zero-filled and reported written
            // (svc_devices.cpp:1024-1041 — `g_frp_data` empty ⇒ `*retlen =
            // outSize`; the audit measured outSize = 1250).
            0x102 => {
                if out != 0 && out_size > 0 {
                    device_zero_fill(cpu, out, out_size);
                    return (1, out_size);
                }
                (1, 0)
            }
            _ => {
                device_zero_fill(cpu, out, out_size);
                (1, 0)
            }
        },
        DeviceKind::Arch => match request {
            // ARCH 0x100 (the arch info word) and 0x104/0x105 (the hardware
            // revision): [out]=0, retlen 4, ret 1
            // (refs/primeu2/PrimU/svc_devices.cpp:709-715,739-746; primeshim's
            // arch driver writes the same 0 for any request,
            // refs/primeshim/src/system_shim.c:967-980).
            0x100 | 0x104 | 0x105 => {
                if out != 0 && out_size >= 4 {
                    cpu.bus.write32(out, 0);
                    return (1, 4);
                }
                (1, 0)
            }
            _ => {
                device_zero_fill(cpu, out, out_size);
                (1, 0)
            }
        },
        DeviceKind::Bat => {
            // BAT: four float voltages of 3.0, any request
            // (refs/primeshim/src/system_shim.c:947-964, with its EINVAL guard
            // for a missing or too-small output). Primeu2 models a richer
            // 16-byte status struct for 0x100 (svc_devices.cpp:641-669); the
            // audit's table took primeshim's shape and no boot call measures
            // either.
            if out == 0 || out_size < 16 {
                st.last_error = OS_ERR_INVALID_PARAM;
                return (0, 0);
            }
            for i in 0..4 {
                cpu.bus.write32(out + 4 * i, BATTERY_VOLTS.to_bits());
            }
            (1, 16)
        }
        // USB: the requests of PrimeShim's driver for the real calculator
        // (refs/primeshim/src/usbdhid.c, `usbd_deviceio_handler`), except for
        // the result of a send: the firmware repeats it up to five times until
        // the answer is non-zero (0x309d04e8), so 1 is success, not 0.
        DeviceKind::Usb => match request {
            4 => {
                cpu.usb.enabled = true;
                (1, 0)
            }
            258 => {
                if input == 0 || input_size > USB_MAX_SEND {
                    return (0, 0);
                }
                let data: Vec<u8> = (input..).take(input_size as usize).map(|a| cpu.bus.read8(a) as u8).collect();
                (cpu.usb.guest_send(&data) as u32, 0)
            }
            259 => {
                if cpu.usb.buffer == 0 {
                    cpu.usb.buffer = st.alloc(cpu, crate::usb::REPORT_BYTES as u32).unwrap_or(0);
                }
                cpu.usb.register(input);
                (1, 0)
            }
            // 0 means configured by a host.
            263 => (!cpu.usb.plugged() as u32, 0),
            _ => (0, 0),
        },
    }
}

/// Resolved 32bpp surface inside guest DRAM for pixel/blit services.
#[derive(Debug, Clone, Copy)]
struct ResolvedSurface {
    magic_va: u32,
    pixels_va: u32,
    width: i32,
    height: i32,
    stride_bytes: u32,
}

#[derive(Debug, Clone)]
struct LcdState {
    /// Guest VA of the 4-byte `GetActiveLCD` pointer cell (`*cell = active_magic_va`).
    cell_va: u32,
    /// Guest VA of the real 320x240 pane's `GuestLCD` object (`magic` at `+0x100`).
    real_pane_va: u32,
    /// Current `GetRealLCD` / `SetRealLCD` handle.
    real_handle: u32,
    /// Current `SetToVirtualLCD` handle (0 when none).
    virtual_handle: u32,
    /// Current active LCD handle (`SetActiveLCD` / `SetToVirtualLCD` / `SetToRealLCD`).
    active_handle: u32,
    /// Optional `SetDCObject` override on the real LCD handle.
    real_dc_magic_override: u32,
    /// Allocated virtual / compatible LCD handles.
    virtual_lcds: Vec<u32>,
    bk_color: u32,
    fg_color: u32,
    transparent_color: u32,
    clip_left: i16,
    clip_top: i16,
    clip_right: i16,
    clip_bottom: i16,
    brightness_level: u16,
    support_double_lcd: i32,
}

impl Default for LcdState {
    fn default() -> Self {
        Self {
            cell_va: 0,
            real_pane_va: 0,
            real_handle: 0,
            virtual_handle: 0,
            active_handle: 0,
            real_dc_magic_override: 0,
            virtual_lcds: Vec::new(),
            bk_color: LCD_DEFAULT_BK_COLOR,
            fg_color: LCD_DEFAULT_FG_COLOR,
            transparent_color: LCD_DEFAULT_TRANSPARENT_COLOR,
            clip_left: 0,
            clip_top: 0,
            clip_right: (LCD_WIDTH - 1) as i16,
            clip_bottom: (LCD_HEIGHT - 1) as i16,
            brightness_level: 2,
            support_double_lcd: -1,
        }
    }
}

struct State {
    generation: u32,
    arena_start: u32,
    arena_end: u32,
    heap: crate::heap::Heap,
    objects: Vec<Obj>,
    queues: Vec<Queue>,
    lcd: LcdState,
    /// First-hit order and per-entry counters.
    order: Vec<u32>,
    counts: Vec<u32>,
    first_pc: Vec<u32>,
    implemented: Vec<bool>,
    /// irq → handler, vector → handler.
    irq_handlers: Vec<(u32, u32)>,
    vectors: Vec<(u32, u32)>,
    /// The timer irq's enable mask: `InterruptInitialize` and
    /// `InterruptEnable` set it, `InterruptDisable` clears it — the
    /// emulator-side twin of the reference's single `g_irq_enabled`
    /// (`refs/primeshim/src/timer.c:28,174,178-186`). Delivery consults it
    /// at every step boundary; a closed mask suppresses and *reports*
    /// (spec §8.4's divergence — the reference fires inside critical
    /// sections, `timer.c:53-56`).
    timer_enabled: bool,
    /// How many critical sections the firmware currently holds: the second
    /// half of the delivery mask. `OSEnterCriticalSection` +1,
    /// `OSLeaveCriticalSection` saturating-sub-1, mirroring the guest-visible
    /// entered count the arms maintain (the reference's reentrant host
    /// mutex counts the same way,
    /// `refs/primeu2/PrimU/svc_thread.cpp:519,539`). The reference does
    /// **not** mask its timer with this — it fires inside critical sections
    /// (`refs/primeshim/src/timer.c:53-56`) — which is exactly the
    /// divergence spec §8.4 pins: we honour the firmware's mask state and
    /// report the suppression.
    cs_depth: u32,
    /// Per-object wait/set accounting, first-hit order ([`wait_blocks`]
    /// filters it).
    wait_stats: Vec<WaitStat>,
    timer1_handler: u32,
    lcd_on: bool,
    contrast: u32,
    last_error: u32,
    /// Address of the dual-state "return 0" handler stub, 0 until built.
    stub: u32,
    /// Idempotent strings handed to the guest: (tag, addr).
    strings: Vec<(u32, u32)>,
    /// Virtual milliseconds accumulated by `OSSleep`.
    slept_ms: u64,
    /// Open files: the guest's handle, the path it was opened by, its bytes
    /// (empty for built-in table entries), and the read cursor.
    open_files: Vec<OpenFile>,
    /// Open `\\?\` kernel devices: (handle, kind). The boot opens three
    /// (ARCH, BACK, FACTORY — the audit's §3.2 side-discovery 3), so the
    /// table stays small; there is no cap to exhaust.
    device_handles: Vec<(u32, DeviceKind)>,
    /// Next device handle to mint: the device domain, `0xDEEF0001` upward
    /// ([`DEVICE_HANDLE_BASE`], primeu2's reservation and order).
    next_device_handle: u32,
    /// Live directory enumerations (`_wfindfirst`), bounded by
    /// [`FIND_HANDLE_CAP`].
    find_handles: Vec<FindHandle>,
    /// Next find-handle id to mint (`_findclose` closes by it). Starts at 1 —
    /// 0 is what a fresh context holds after `_wfindfirst`'s memset — the same
    /// base as primeu2's `g_next_find_handle`
    /// (refs/primeu2/PrimU/svc_filesystem.cpp:510).
    next_find_slot: u32,
    /// Format strings seen by `WriteComDebugMsg`, newest last (max 8).
    debug_log: Vec<String>,
    /// Stable 152-byte process descriptor from `ProgramIsRunningA`.
    process_desc: u32,
    /// Rolling window of the most recent calls, oldest first.
    recent: VecDeque<RecentCall>,
    /// Journal of pointer/word fills inside guest structs, oldest first.
    slots: Vec<SlotFill>,
    /// Monotonic call counter, used to order `recent`.
    call_seq: u32,
    /// Machine identity pushed before the boot (`set_settings`).
    settings: Settings,
    /// Next virtual millisecond at which an idle indicator event may be emitted.
    next_indicator_ms: u64,
    /// `SetEventType` mask; everything enabled at boot.
    event_mask: u32,
    /// Open `FILE*` streams.
    streams: Vec<Stream>,
    next_stream: u32,
}

impl State {
    fn new() -> Self {
        Self {
            generation: 0,
            arena_start: 0,
            arena_end: 0,
            heap: Default::default(),
            objects: Vec::new(),
            queues: Vec::new(),
            lcd: LcdState::default(),
            order: Vec::new(),
            counts: Vec::new(),
            first_pc: Vec::new(),
            implemented: Vec::new(),
            irq_handlers: Vec::new(),
            vectors: Vec::new(),
            timer_enabled: false,
            cs_depth: 0,
            wait_stats: Vec::new(),
            timer1_handler: 0,
            lcd_on: true,
            contrast: 0x40,
            last_error: 0,
            stub: 0,
            strings: Vec::new(),
            slept_ms: 0,
            open_files: Vec::new(),
            device_handles: Vec::new(),
            next_device_handle: DEVICE_HANDLE_BASE + 1,
            find_handles: Vec::new(),
            next_find_slot: 1,
            debug_log: Vec::new(),
            process_desc: 0,
            recent: VecDeque::new(),
            slots: Vec::new(),
            call_seq: 0,
            settings: Settings::default(),
            next_indicator_ms: 1000,
            event_mask: u32::MAX,
            streams: Vec::new(),
            next_stream: 0x0100_0000,
        }
    }

    fn clear(&mut self) {
        // The identity inputs — the settings here, the attached workspace in
        // its own thread-local this type never touches — are pushed *before*
        // a boot, so a new `Cpu` in the same process must not forget them
        // (`sync` runs this on the first dispatch, which is exactly when
        // `Feed::apply_to_svc` has already run). Everything else is per-boot
        // output and starts empty.
        let generation = self.generation;
        let settings = self.settings;
        *self = State::new();
        self.generation = generation;
        self.settings = settings;
    }

    fn take_indicator_if_due(&mut self, now_ms: u64) -> Option<UiEventPacket> {
        if now_ms >= self.next_indicator_ms {
            // One catch-up heartbeat, then schedule from this virtual instant;
            // a long sleep does not produce a burst of stale indicators.
            self.next_indicator_ms = now_ms.saturating_add(1000);
            return Some(UiEventPacket::zeroed(UI_EVENT_INDICATOR_TIMER));
        }
        None
    }

    fn usage(&self) -> Vec<ServiceUse> {
        self.order
            .iter()
            .enumerate()
            .map(|(i, &n)| ServiceUse {
                number: n,
                name: name(n),
                count: self.counts[i],
                first_pc: self.first_pc[i],
                implemented: self.implemented[i],
            })
            .collect()
    }

    /// Initialise (or re-initialise) the state for the CPU we are dispatching
    /// on. Cheap on the hot path: one comparison when the generation matches.
    fn sync(&mut self, cpu: &mut Cpu) {
        if self.generation == GENERATION && cpu.svc_heap == GENERATION {
            return;
        }
        self.clear();
        self.generation = GENERATION;
        // Stamp the CPU so the *next* boot (a fresh `Soc`, hence `svc_heap`
        // back to 0) is detectable as a new machine.
        cpu.svc_heap = GENERATION;
        let (start, end) = arena_bounds(cpu);
        self.arena_start = start;
        self.arena_end = end;
        self.heap = crate::heap::Heap::new(start, end);
    }

    // -- allocation ---------------------------------------------------------

    /// Allocate `size` zeroed bytes, 8-byte aligned. `None` when the
    /// arena is exhausted (reported as a NULL handle, the guest's own OOM path).
    fn alloc(&mut self, cpu: &mut Cpu, size: u32) -> Option<u32> {
        let (addr, size) = self.heap.alloc(size)?;
        let off = addr.wrapping_sub(cpu.bus.base) as usize;
        if let Some(bytes) = cpu.bus.ram.get_mut(off..off + size as usize) {
            bytes.fill(0);
        }
        Some(addr)
    }

    /// Allocate a descriptor with a non-zero magic word.
    /// Allocate a descriptor and give it a callable first word plus its magic.
    ///
    /// Object layout (each object is a real RAM struct, not a fake handle):
    ///
    /// | object      | +0x00                | magic slot | other fields |
    /// |-------------|----------------------|------------|--------------|
    /// | thread      | dispatch stub \| 1    | +0x04 0x100 | +0x0c exit, +0x10 err, +0x18 fn, +0x24 stack, +0x20 flags, +0x22 prio |
    /// | semaphore   | dispatch stub \| 1    | +0x04 0x200 | +0x08 count  |
    /// | event       | dispatch stub \| 1    | +0x0c 0x201 | +0x04 flag, +0x08 latch_on |
    /// | message q   | dispatch stub \| 1    | +0x0c 0x202 | +0x04 depth, +0x08 capacity |
    /// | critical s. | dispatch stub \| 1    | +0x04 0x202 | +0x08 depth, +0x0c owner |
    ///
    /// The magic keeps the value PrimeShim/PrimU reverse-engineered (it is what
    /// the firmware compares against) but no longer occupies the first word: a
    /// branch through `0x201` would fault, a branch through this stub returns 0.
    /// Every slot filled here is journalled by [`slots`].
    fn object(&mut self, cpu: &mut Cpu, kind: Kind, size: u32, magic: u32) -> Option<u32> {
        let addr = self.alloc(cpu, size)?;
        let dispatch = self.dispatch(cpu, kind);
        if dispatch == 0 {
            return None;
        }
        let magic_at = match kind {
            Kind::Thread | Kind::Semaphore => 0x04,
            Kind::Event | Kind::MsgQue => 0x0c,
            Kind::CritSec => 0x04,
        };
        cpu.bus.write32(addr, dispatch);
        cpu.bus.write32(addr + magic_at, magic);
        self.journal(addr, 0, dispatch, "dispatch");
        self.journal(addr, magic_at, magic, "magic");
        self.objects.push(Obj { addr, kind, aux: 0 });
        Some(addr)
    }

    /// Record one pointer/word we placed inside a guest struct.
    fn journal(&mut self, object: u32, offset: u32, value: u32, service: &'static str) {
        if self.slots.len() == SLOT_JOURNAL {
            self.slots.remove(0);
        }
        self.slots.push(SlotFill { object, offset, value, service });
    }

    /// Record one timeout-path wait on `object` (spec §8.4's blocked waits):
    /// the first hit fixes the row's kind, first step and waiter pc, every
    /// hit adds one wait.
    fn note_wait(&mut self, object: u32, kind: &'static str, pc: u32, step: u64) {
        match self.wait_stats.iter_mut().find(|w| w.object == object) {
            Some(row) => row.waits += 1,
            None => self.wait_stats.push(WaitStat {
                object,
                kind,
                waits: 1,
                sets: 0,
                first_step: step,
                waiter_pc: pc,
            }),
        }
    }

    /// Record one set/release on `object`. A set before any wait creates a
    /// sets-only row — never a block ([`wait_blocks`] requires `waits > 0`).
    fn note_set(&mut self, object: u32, kind: &'static str) {
        match self.wait_stats.iter_mut().find(|w| w.object == object) {
            Some(row) => row.sets += 1,
            None => self.wait_stats.push(WaitStat {
                object,
                kind,
                waits: 0,
                sets: 1,
                first_step: 0,
                waiter_pc: 0,
            }),
        }
    }

    /// Allocate a contiguous `GuestLCD + LCD_MAGIC + pixels + secondBuffer` pane
    /// in guest DRAM (`refs/primeu2/PrimU/svc_gdi.cpp:1999-2051` and
    /// `docs/evidence/2026-12-06-p3-lcd-research-notes.md` §1–§2).
    fn alloc_lcd_pane(&mut self, cpu: &mut Cpu, w: u16, h: u16, stride: u32, unk1_0: u32) -> Option<u32> {
        let min_stride = (((w as u32) * 32 + 31) / 32) * 4;
        let stride = stride.max(min_stride);
        let buf_size = stride.checked_mul(h as u32)?;
        let total_bytes = GUEST_LCD_HEADER_SIZE
            .checked_add(LCD_MAGIC_SIZE)?
            .checked_add(buf_size)?
            .checked_add(stride)?;
        let vp = self.alloc(cpu, total_bytes)?;
        let magic_va = vp + GUEST_LCD_HEADER_SIZE;
        let buf_va = magic_va + LCD_MAGIC_SIZE;

        // GuestLCD header (0x100 bytes; refs/primeu2/PrimU/svc_gdi.cpp:241-262)
        cpu.bus.write32(vp + 0x00, magic_va);
        cpu.bus.write32(vp + 0x04, buf_va + buf_size);
        cpu.bus.write32(vp + 0x08, buf_size);
        cpu.bus.write32(vp + 0x0c, self.lcd.bk_color);
        cpu.bus.write32(vp + 0x10, self.lcd.transparent_color);
        cpu.bus.write32(vp + 0x18, self.lcd.fg_color);
        cpu.bus.write16(vp + 0x6c, 0);
        cpu.bus.write16(vp + 0x6e, 0);
        cpu.bus.write16(vp + 0x70, (w.saturating_sub(1)) as u32);
        cpu.bus.write16(vp + 0x72, (h.saturating_sub(1)) as u32);
        cpu.bus.write16(vp + 0x84, w as u32);
        cpu.bus.write16(vp + 0x86, h as u32);

        // LCD_MAGIC (0x14 bytes; refs/primeshim/src/platform/lcd_pc.c:20-29,
        // refs/primeu2/PrimU/LCD.h:5-18)
        cpu.bus.write16(magic_va + 0x00, LCD_MAGIC_TAG as u32);
        cpu.bus.write16(magic_va + 0x02, w as u32);
        cpu.bus.write16(magic_va + 0x04, h as u32);
        cpu.bus.write16(magic_va + 0x06, LCD_BPP as u32);
        cpu.bus.write16(magic_va + 0x08, (stride.min(u16::MAX as u32)) as u32);
        cpu.bus.write16(magic_va + 0x0a, self.lcd.brightness_level as u32);
        cpu.bus.write32(magic_va + 0x0c, unk1_0);
        cpu.bus.write32(magic_va + 0x10, buf_va);

        self.journal(vp, 0x00, magic_va, "lcd.magic_ptr");
        self.journal(magic_va, 0x10, buf_va, "lcd.window1_bufferstart");
        Some(vp)
    }

    /// Lazily initialise the real 320x240 pane and the 4-byte `GetActiveLCD`
    /// pointer cell (`LCD_MAGIC**`) on first LCD service call.
    fn ensure_lcd(&mut self, cpu: &mut Cpu) -> bool {
        if self.lcd.cell_va != 0 && self.lcd.real_pane_va != 0 {
            return true;
        }
        let Some(real_pane) = self.alloc_lcd_pane(cpu, LCD_WIDTH, LCD_HEIGHT, LCD_STRIDE as u32, 8) else {
            return false;
        };
        let Some(cell) = self.alloc(cpu, 4) else {
            return false;
        };
        let real_magic = real_pane + GUEST_LCD_HEADER_SIZE;
        cpu.bus.write32(cell, real_magic);
        self.journal(cell, 0x00, real_magic, "GetActiveLCD.cell");
        self.lcd.real_pane_va = real_pane;
        self.lcd.cell_va = cell;
        self.lcd.real_handle = cell;
        self.lcd.active_handle = cell;
        true
    }

    fn is_real_lcd_handle(&self, vp: u32) -> bool {
        if vp == 0 || self.lcd.cell_va == 0 {
            return false;
        }
        let real_magic = self.lcd.real_pane_va + GUEST_LCD_HEADER_SIZE;
        vp == self.lcd.real_handle
            || vp == self.lcd.cell_va
            || vp == self.lcd.real_pane_va
            || vp == real_magic
    }

    /// Resolve a guest handle (`GetActiveLCD` cell, `LCD_MAGIC*`, or `GuestLCD*`)
    /// into its `LCD_MAGIC` header VA inside DRAM.
    fn resolve_lcd_magic(&self, cpu: &Cpu, vp: u32) -> Option<u32> {
        if vp == 0 {
            return None;
        }
        let base = cpu.bus.base;
        let ram = &cpu.bus.ram;
        let in_ram = |addr: u32, len: usize| -> bool {
            addr.checked_sub(base)
                .map(|off| (off as usize).checked_add(len).map_or(false, |end| end <= ram.len()))
                .unwrap_or(false)
        };
        let peek16 = |addr: u32| -> u16 {
            let off = (addr - base) as usize;
            u16::from_le_bytes([ram[off], ram[off + 1]])
        };
        let peek32 = |addr: u32| -> u32 {
            let off = (addr - base) as usize;
            u32::from_le_bytes([ram[off], ram[off + 1], ram[off + 2], ram[off + 3]])
        };

        let real_magic = self.lcd.real_pane_va.wrapping_add(GUEST_LCD_HEADER_SIZE);
        if self.is_real_lcd_handle(vp) {
            if self.lcd.real_dc_magic_override != 0 && vp != real_magic {
                if in_ram(self.lcd.real_dc_magic_override, LCD_MAGIC_SIZE as usize) {
                    return Some(self.lcd.real_dc_magic_override);
                }
            }
            if in_ram(real_magic, LCD_MAGIC_SIZE as usize) {
                return Some(real_magic);
            }
            return None;
        }

        if !in_ram(vp, LCD_MAGIC_SIZE as usize) {
            return None;
        }
        if peek16(vp) == LCD_MAGIC_TAG {
            return Some(vp);
        }
        let inner = peek32(vp);
        if inner != 0 && in_ram(inner, LCD_MAGIC_SIZE as usize) {
            return Some(inner);
        }
        None
    }

    /// Resolve a guest handle into a drawable 32bpp surface in DRAM.
    fn resolve_surface(&self, cpu: &Cpu, vp: u32) -> Option<ResolvedSurface> {
        let magic_va = self.resolve_lcd_magic(cpu, vp)?;
        let base = cpu.bus.base;
        let ram = &cpu.bus.ram;
        let off = (magic_va - base) as usize;
        let w = u16::from_le_bytes([ram[off + 2], ram[off + 3]]) as i32;
        let h = u16::from_le_bytes([ram[off + 4], ram[off + 5]]) as i32;
        if w <= 0 || h <= 0 {
            return None;
        }
        let bpp = {
            let raw = u16::from_le_bytes([ram[off + 6], ram[off + 7]]) as u32;
            if raw == 0 { 32 } else { raw }
        };
        let raw_stride = u16::from_le_bytes([ram[off + 8], ram[off + 9]]) as u32;
        let stride_bytes = if raw_stride != 0 {
            raw_stride
        } else {
            (((w as u32) * bpp + 31) / 32) * 4
        };
        let win1 = u32::from_le_bytes([ram[off + 16], ram[off + 17], ram[off + 18], ram[off + 19]]);
        let pixels_va = if win1 != 0 {
            win1
        } else {
            let pal = if bpp <= 8 { (1u32 << bpp) * 4 } else { 0 };
            magic_va.wrapping_add(LCD_MAGIC_SIZE).wrapping_add(pal)
        };
        let need = (stride_bytes as usize)
            .checked_mul((h - 1) as usize)?
            .checked_add(((w as u32 * bpp + 7) / 8) as usize)?;
        let px_off = pixels_va.checked_sub(base)? as usize;
        if px_off.checked_add(need)? > ram.len() {
            return None;
        }
        Some(ResolvedSurface {
            magic_va,
            pixels_va,
            width: w,
            height: h,
            stride_bytes,
        })
    }

    /// Synchronise `*cell_va` (`GetActiveLCD` pointer cell) with `active_handle`
    /// so guest code that re-reads `*GetActiveLCD()` observes pane switches.
    fn sync_active_lcd_cell(&self, cpu: &mut Cpu) {
        if self.lcd.cell_va == 0 {
            return;
        }
        let handle = if self.lcd.active_handle != 0 {
            self.lcd.active_handle
        } else {
            self.lcd.real_handle
        };
        if let Some(magic_va) = self.resolve_lcd_magic(cpu, handle) {
            cpu.bus.write32(self.lcd.cell_va, magic_va);
        }
    }

    fn active_surface(&mut self, cpu: &mut Cpu) -> Option<ResolvedSurface> {
        if !self.ensure_lcd(cpu) {
            return None;
        }
        let handle = if self.lcd.active_handle != 0 {
            self.lcd.active_handle
        } else {
            self.lcd.real_handle
        };
        self.resolve_surface(cpu, handle)
            .or_else(|| self.resolve_surface(cpu, self.lcd.real_handle))
    }

    fn reset_clip_to_magic(&mut self, cpu: &Cpu, magic_va: u32) {
        let off = (magic_va - cpu.bus.base) as usize;
        let ram = &cpu.bus.ram;
        let w = u16::from_le_bytes([ram[off + 2], ram[off + 3]]);
        let h = u16::from_le_bytes([ram[off + 4], ram[off + 5]]);
        if w > 0 && h > 0 {
            self.lcd.clip_left = 0;
            self.lcd.clip_top = 0;
            self.lcd.clip_right = (w - 1) as i16;
            self.lcd.clip_bottom = (h - 1) as i16;
        }
    }

    /// Snapshot the active LCD descriptor from guest DRAM without generating
    /// MMIO/bus read side effects.
    fn active_lcd_info(&self, cpu: &Cpu) -> Option<ActiveLcdInfo> {
        if self.lcd.cell_va == 0 {
            return None;
        }
        let base = cpu.bus.base;
        let ram = &cpu.bus.ram;
        let cell_off = self.lcd.cell_va.checked_sub(base)? as usize;
        if cell_off.checked_add(4)? > ram.len() {
            return None;
        }
        let magic_va = u32::from_le_bytes([
            ram[cell_off],
            ram[cell_off + 1],
            ram[cell_off + 2],
            ram[cell_off + 3],
        ]);
        let m_off = magic_va.checked_sub(base)? as usize;
        if m_off.checked_add(LCD_MAGIC_SIZE as usize)? > ram.len() {
            return None;
        }
        let tag = u16::from_le_bytes([ram[m_off], ram[m_off + 1]]);
        if tag != LCD_MAGIC_TAG {
            return None;
        }
        let width = u16::from_le_bytes([ram[m_off + 2], ram[m_off + 3]]);
        let height = u16::from_le_bytes([ram[m_off + 4], ram[m_off + 5]]);
        let pixel_bits = u16::from_le_bytes([ram[m_off + 6], ram[m_off + 7]]);
        let stride = u16::from_le_bytes([ram[m_off + 8], ram[m_off + 9]]);
        let brightness = u16::from_le_bytes([ram[m_off + 10], ram[m_off + 11]]);
        let buffer_va = u32::from_le_bytes([
            ram[m_off + 16],
            ram[m_off + 17],
            ram[m_off + 18],
            ram[m_off + 19],
        ]);
        Some(ActiveLcdInfo {
            cell_va: self.lcd.cell_va,
            magic_va,
            buffer_va,
            width,
            height,
            pixel_bits,
            stride,
            brightness,
        })
    }

    fn find(&self, addr: u32, kind: Kind) -> Option<usize> {
        self.objects.iter().position(|o| o.addr == addr && o.kind == kind)
    }

    fn is_object(&self, addr: u32, kind: Kind) -> bool {
        self.find(addr, kind).is_some()
    }

    /// Stable string in guest RAM (idempotent per `tag`).
    fn cstr(&mut self, cpu: &mut Cpu, tag: u32, text: &str) -> u32 {
        if let Some((_, addr)) = self.strings.iter().find(|(t, _)| *t == tag) {
            return *addr;
        }
        let size = (text.len() as u32 + 8) & !7;
        let addr = match self.alloc(cpu, size) {
            Some(a) => a,
            None => return 0,
        };
        for (i, b) in text.as_bytes().iter().enumerate() {
            cpu.bus.write8(addr + i as u32, *b as u32);
        }
        cpu.bus.write8(addr + text.len() as u32, 0);
        self.strings.push((tag, addr));
        addr
    }

    /// Look up (or lazily open) a file: the attached workspace first, then the
    /// byte-less built-in table.
    ///
    /// The reference opens the real file (`_OpenFile`,
    /// refs/primeshim/src/filesystem.c:1450) and sizes it from the stream; with
    /// a workspace attached we do exactly that, with the VFS as the byte
    /// source. Without one, the built-in table keeps the old behaviour (the
    /// entry exists, its length is 0) so the no-workspace boot takes the same
    /// paths it always did.
    fn open_file(&mut self, cpu: &mut Cpu, name: &str) -> u32 {
        // What the shim's runtime supplies, minus the bytes: the firmware needs
        // these to exist so that "file not found" paths are not taken before
        // they have to be.
        const BUILTIN: [&str; 5] = [
            "A:\\",
            "A:\\DUMMY.DAT",
            "A:\\WINDOW",
            "A:\\WINDOW\\SYSTEM",
            "A:\\WINDOW\\SYSTEM\\SDKLIB.DLL",
        ];
        let bytes = match with_vfs(None, |vfs| vfs.resolve(name)) {
            Some(bytes) => bytes,
            None if BUILTIN.contains(&normalise_path(name).as_str()) => Vec::new(),
            None => return 0,
        };
        let len = bytes.len() as u32;
        self.open_window(cpu, bytes.into(), 0, 0, len)
    }

    /// Mint a descriptor for `len` bytes at `base`; 0 when the heap is full.
    fn open_window(
        &mut self,
        cpu: &mut Cpu,
        bytes: std::rc::Rc<Vec<u8>>,
        parent: u32,
        base: u32,
        len: u32,
    ) -> u32 {
        let Some(handle) = self.alloc(cpu, descriptor::SIZE) else {
            return 0;
        };
        cpu.bus.write32(handle + descriptor::PARENT, parent);
        cpu.bus.write32(handle + descriptor::BASE, base);
        cpu.bus.write32(handle + descriptor::LEN, len);
        cpu.bus.write16(handle + descriptor::IS_SUB_FILE, (parent != 0) as u32);
        self.open_files.push(OpenFile { handle, bytes });
        handle
    }

    /// Close a file handle; `false` when it is not one of ours.
    fn close_file(&mut self, handle: u32) -> bool {
        let Some(pos) = self.open_files.iter().position(|f| f.handle == handle) else {
            return false;
        };
        self.open_files.remove(pos);
        self.heap.free(handle);
        true
    }

    fn file_bytes(&self, handle: u32) -> Option<std::rc::Rc<Vec<u8>>> {
        self.open_files.iter().find(|f| f.handle == handle).map(|f| f.bytes.clone())
    }

    /// The open file's size: the real byte count for workspace files, 0 for
    /// built-in entries (`_filesize`, refs/primeshim/src/filesystem.c:1173).
    fn file_size(&self, cpu: &mut Cpu, handle: u32) -> u32 {
        match self.file_bytes(handle) {
            Some(_) => cpu.bus.read32(handle + descriptor::LEN),
            None => 0,
        }
    }

    /// The handler stub the firmware may install as a default vector and call.
    ///
    /// Two words that behave as "return 0" in *both* instruction sets:
    /// ARM reads `47702000` (`andmi r2, r0, r0`, a no-op unless the MI flag is
    /// set) then `e12fff1e` (`bx lr`); Thumb reads `2000` (`movs r0, #0`) then
    /// `4770` (`bx lr`). We prefer an address inside the executable window
    /// (just past the loaded payload) and fall back to the arena.
    /// Where the "return 0" stubs live: `STUB_PAGE_SLOTS` 16-byte cells, one
    /// per callback kind (plus one generic cell for `getvect`).
    ///
    /// Preferred location is the slack between the loaded payload and the end of
    /// the executable window, because the interpreter only executes addresses
    /// inside that window; the arena is the fallback. Each cell is two words
    /// that behave as "return 0" in *both* instruction sets:
    ///
    /// ```text
    ///   word 0  0x47702000   ARM: andmi r2,r0,r0 (no-op)  |  Thumb: movs r0,#0 ; bx lr
    ///   word 1  0xe12fff1e   ARM: bx lr
    /// ```
    ///
    /// The address handed to the guest has bit 0 set so `blx` enters Thumb.
    fn stub(&mut self, cpu: &mut Cpu, slot: usize) -> u32 {
        if self.stub == 0 {
            let base = cpu.bus.base;
            let window = cpu.image_end.saturating_sub(STUB_MARGIN) & !0xf;
            let ram_end = base.wrapping_add(cpu.bus.ram.len() as u32);
            let span = (STUB_PAGE_SLOTS as u32) * STUB_CELL;
            // Only use the window when the bytes are untouched RAM: the loader
            // leaves the tail of the executable window zero, while a loaded
            // payload or live BSS would show data here.
            // Walk down from the top of the window looking for `span` untouched
            // (all-zero) bytes: a stub has to be *executable*, so it must live
            // inside the window the interpreter allows, and it must not clobber
            // loaded data or live BSS. 256 probes (4 KiB) is plenty for the
            // images seen so far; the arena is the fallback.
            let mut page = 0u32;
            let mut addr = window;
            let mut probes = 0;
            while addr >= base && addr + span <= ram_end && addr + span > addr && probes < 256 {
                if (0..span).step_by(4).all(|off| cpu.bus.read32(addr + off) == 0) {
                    page = addr;
                    break;
                }
                addr = addr.saturating_sub(16);
                probes += 1;
            }
            let page = if page != 0 {
                page
            } else {
                // No slack past the payload: keep the stub page in the arena
                // (callable only once execution is allowed outside the window).
                match self.alloc(cpu, span) {
                    Some(a) => a,
                    None => return 0,
                }
            };
            for slot in 0..STUB_PAGE_SLOTS as u32 {
                let cell = page + slot * STUB_CELL;
                cpu.bus.write32(cell, 0x4770_2000);
                cpu.bus.write32(cell + 4, 0xe12f_ff1e);
                cpu.bus.write32(cell + 8, 0x0000_4770);
                cpu.bus.write32(cell + 12, 0x0000_2000);
            }
            self.stub = page;
        }
        (self.stub + (slot as u32 % STUB_PAGE_SLOTS as u32) * STUB_CELL) | 1
    }

    /// Dispatch pointer stored in an object's first word: a real, executable
    /// address for that kind, so a `blx [object]` lands in Thumb code that
    /// returns 0 instead of jumping to a magic constant like 0x201.
    fn dispatch(&mut self, cpu: &mut Cpu, kind: Kind) -> u32 {
        let slot = match kind {
            Kind::Thread => 1,
            Kind::Semaphore => 2,
            Kind::Event => 3,
            Kind::CritSec => 4,
            Kind::MsgQue => 5,
        };
        self.stub(cpu, slot)
    }

    // -- call accounting ----------------------------------------------------

    fn record(&mut self, call: RecentCall) {
        if self.recent.len() == RECENT_LEN {
            self.recent.pop_front();
        }
        self.call_seq = self.call_seq.wrapping_add(1);
        self.recent.push_back(RecentCall { ordinal: self.call_seq, ..call });
    }

    fn note_call(&mut self, pc: u32, number: u32, implemented: bool) {
        if let Some(i) = self.order.iter().position(|n| *n == number) {
            self.counts[i] = self.counts[i].saturating_add(1);
            // A number may gain an implementation while a run is in flight
            // (hot-reload of behaviour during development); keep the latest.
            self.implemented[i] = implemented;
            return;
        }
        self.order.push(number);
        self.counts.push(1);
        self.first_pc.push(pc);
        self.implemented.push(implemented);
    }
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::new());
}

thread_local! {
    /// Host/feed input is staged independently of the lazy per-CPU service-state
    /// reset, so events queued before the first guest SVC are not lost.
    static INPUT_QUEUE: RefCell<VecDeque<UiEventPacket>> = RefCell::new(VecDeque::new());
}

thread_local! {
    /// Counts everything that could satisfy a blocked wait; a parked guest
    /// thread retries its service when this moved since it parked.
    static SIGNALS: Cell<u64> = const { Cell::new(0) };
}

fn signal() {
    SIGNALS.with(|c| c.set(c.get().wrapping_add(1)));
}

pub(crate) fn signals() -> u64 {
    SIGNALS.with(Cell::get)
}

/// Milliseconds of virtual time since boot. Executed instructions are the only
/// clock, scaled so it agrees with the timer block: one tick is 80 µs
/// (`refs/primeshim/src/timer.c:17`), whatever number of steps that takes.
pub fn clock_ms(cpu: &Cpu) -> u64 {
    clock_us(cpu) / 1000
}

/// The same clock in µs.
pub(crate) fn clock_us(cpu: &Cpu) -> u64 {
    let (since, us) = cpu.clock_anchor;
    us + (cpu.instructions - since) * 80 / cpu.bus.timer.steps_per_tick() as u64
}

/// The instruction count at which [`clock_ms`] reaches `ms`.
pub(crate) fn steps_at_ms(cpu: &Cpu, ms: u64) -> u64 {
    let (since, us) = cpu.clock_anchor;
    let wait = ms.saturating_mul(1000).saturating_sub(us);
    since.saturating_add(wait.saturating_mul(cpu.bus.timer.steps_per_tick() as u64).div_ceil(80))
}

/// Swap in the resuming guest thread's `OSGetLastError` value, which the
/// reference keeps per thread (refs/primeu2/PrimU/svc_thread.cpp:277-293).
pub(crate) fn replace_last_error(value: u32) -> u32 {
    STATE.with(|cell| std::mem::replace(&mut cell.borrow_mut().last_error, value))
}

/// A `short` timeout in ms; -1 waits forever.
fn wait_timeout(raw: u32) -> u64 {
    match raw & 0xffff {
        0xffff => crate::sched::FOREVER,
        ms => ms as u64,
    }
}

fn take_queued_input() -> Option<UiEventPacket> {
    INPUT_QUEUE.with(|queue| queue.borrow_mut().pop_front())
}

thread_local! {
    /// The workspace the filesystem services serve: loaded once by the driver
    /// ([`Vfs::from_dir`]) and owned by the service layer from
    /// [`attach_workspace`] on. `None` means no disks are attached and every
    /// filesystem service answers its error contract — never the host.
    static WORKSPACE: RefCell<Option<Vfs>> = RefCell::new(None);
}

/// Attach (or replace) the workspace the filesystem services serve.
///
/// The walk into the host tree happens once, here, at attach time; from this
/// point on the service arms only ever read the loaded value. A boot does not
/// clear it (it is the machine's disks, not per-boot accounting), so a driver
/// attaches once and boots.
pub fn attach_workspace(vfs: Vfs) {
    WORKSPACE.with(|cell| *cell.borrow_mut() = Some(vfs));
}

/// Look at (or change) the attached workspace; `None` when there is none.
pub fn with_workspace<R>(f: impl FnOnce(&mut Vfs) -> R) -> Option<R> {
    WORKSPACE.with(|cell| cell.borrow_mut().as_mut().map(f))
}

/// The HLE object arena `[start, end)` for this CPU's memory map.
///
/// A pure function of the map: the scheduler places guest stacks below `start`
/// while the machine is still being built, and must not touch the per-boot
/// service state (which initialises lazily, on the first dispatch) to learn it.
pub(crate) fn arena_bounds(cpu: &Cpu) -> (u32, u32) {
    let base = cpu.bus.base;
    let ram_end = base.wrapping_add(cpu.bus.ram.len() as u32);
    // Keep the arena below the firmware stack and above the image, so an
    // object pointer can never alias code or the guest's own stack.
    let mut end = ram_end.saturating_sub(STACK_RESERVE);
    let start = end.saturating_sub(ARENA_BYTES).max(cpu.image_end.max(base));
    if end <= start {
        end = start.saturating_add(ARENA_BYTES);
    }
    (start, end)
}

/// Live directory enumerations (`_wfindfirst` handles), for tests and reports.
pub fn find_handles() -> usize {
    STATE.with(|cell| cell.borrow().find_handles.len())
}

/// Files currently open through the service layer, for tests and reports.
pub fn open_file_count() -> usize {
    STATE.with(|cell| cell.borrow().open_files.len())
}

/// The handler registered for the timer's irq (`InterruptInitialize`'s `fn`),
/// the delivery site's ordinary-call target.
///
/// `None` while nothing (or a NULL `fn`) is registered: the reference guards
/// delivery with `g_callback_fun != NULL` (`refs/primeshim/src/timer.c:53-56`),
/// and that guard lives here. Like the rest of this layer's accessors, the
/// value reflects the last dispatch's state — a boot that never dispatched
/// has registered nothing.
pub fn timer_handler() -> Option<u32> {
    STATE.with(|cell| {
        cell.borrow()
            .irq_handlers
            .iter()
            .find(|(irq, _)| *irq == crate::timer::TIMER_IRQ)
            .and_then(|&(_, handler)| (handler != 0).then_some(handler))
    })
}

/// Whether the timer's irq may deliver its callback: `InterruptInitialize`
/// and `InterruptEnable` set the mask, `InterruptDisable` clears it
/// (`refs/primeshim/src/timer.c:174,178-186`).
pub fn timer_enabled() -> bool {
    STATE.with(|cell| cell.borrow().timer_enabled)
}

/// How many critical sections the firmware currently holds — the delivery
/// mask's second half (spec §8.4): a tick inside a held section is
/// suppressed and reported, where the reference fires its callback
/// regardless (`refs/primeshim/src/timer.c:53-56`; its host pthread mutexes
/// do not mask the timer, notes §1.3).
pub fn critical_depth() -> u32 {
    STATE.with(|cell| cell.borrow().cs_depth)
}

/// The blocked waits of the current boot, first-hit order: objects the
/// firmware waited on (timeout path) that nothing ever set or released —
/// the serial core's honest report of a wait it cannot satisfy (spec §8.4).
pub fn wait_blocks() -> Vec<WaitStat> {
    STATE.with(|cell| {
        cell.borrow()
            .wait_stats
            .iter()
            .filter(|w| w.waits > 0 && w.sets == 0)
            .copied()
            .collect()
    })
}

/// Active LCD pane geometry read from the guest's `GetActiveLCD` cell and
/// `LCD_MAGIC` header (`None` until the firmware or a test initialises an LCD
/// service on `cpu`).
pub fn active_lcd(cpu: &Cpu) -> Option<ActiveLcdInfo> {
    STATE.with(|cell| {
        let st = cell.borrow();
        if st.generation != GENERATION || cpu.svc_heap != GENERATION {
            return None;
        }
        st.active_lcd_info(cpu)
    })
}

// ---------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------

/// Whether the service layer owns the BESTA gate return.
///
/// `true` (default) means [`dispatch`] tears down the `push {r0} ; push {lr}`
/// frame and continues at the pushed return address. A driver that models the
/// same convention itself (`Soc::besta_gates`) can hand ownership back:
///
/// ```ignore
/// prime_core::svc::set_gate_return(false);
/// ```
///
/// The service layer should normally keep it, because only a service knows
/// whether it returns at all (`OSExitThread`, `SysPowerOff`, a future blocking
/// wait). `Soc::gate_return` already defers to a dispatcher that redirected
/// `pc`, so the two models never double-pop the frame.
static GATE_RETURN: AtomicBool = AtomicBool::new(true);

/// Hand the BESTA gate return to (or take it back from) the driver.
pub fn set_gate_return(on: bool) {
    GATE_RETURN.store(on, Ordering::Relaxed);
}

/// Dispatch one service call. Returns the value for `r0`.
///
/// The CPU sets `r0` from our return value; on the way out we may also perform
/// the veneer's exception return (pop 2 words, `pc = [sp]`), which is what the
/// firmware's call ABI requires.
pub fn dispatch(cpu: &mut Cpu, pc: u32, number: u32) -> u32 {
    if cpu.svc_calls.len() < 4096 {
        cpu.svc_calls.push((pc, number));
    }
    STATE.with(|cell| {
        let mut st = cell.borrow_mut();
        st.sync(cpu);
        let args = [cpu.r[0], cpu.r[1], cpu.r[2], cpu.r[3]];
        let (value, implemented) = invoke(&mut st, cpu, pc, number);
        if cpu.wait.parked {
            // The call blocks: it has not happened yet, so it is neither
            // counted nor returned from. The scheduler re-executes the `svc`.
            return args[0];
        }
        st.note_call(pc, number, implemented);
        st.record(RecentCall { pc, number, args, ret: value, ordinal: 0 });
        if GATE_RETURN.load(Ordering::Relaxed) && veneer_returns_to_caller(cpu, pc) {
            let sp = cpu.r[13];
            let ret = cpu.bus.read32(sp);
            cpu.r[13] = sp.wrapping_add(8);
            cpu.set_pc_and_state(ret);
        }
        value
    })
}

/// True when the `svc` at `pc` sits in a `push {r0} ; push {lr} ; svc` veneer,
/// in which case the service must return to `[sp]` instead of `pc + 4`.
fn veneer_returns_to_caller(cpu: &mut Cpu, pc: u32) -> bool {
    if pc < 8 {
        return false;
    }
    let sp = cpu.r[13];
    if sp < cpu.bus.base || sp.wrapping_add(8) > cpu.bus.base.wrapping_add(cpu.bus.ram.len() as u32) {
        return false;
    }
    cpu.bus.read32(pc - 4) == VENEER_PUSH_LR && cpu.bus.read32(pc - 8) == VENEER_PUSH_R0
}

impl Cpu {
    /// Set `pc` from an exception-return address, honouring the interworking
    /// bit. The interpreter derives the instruction set from CPSR.T.
    fn set_pc_and_state(&mut self, target: u32) {
        const T_BIT: u32 = 1 << 5;
        if target & 1 != 0 {
            self.cpsr |= T_BIT;
            self.r[15] = target & !1;
        } else {
            self.cpsr &= !T_BIT;
            self.r[15] = target & !1;
        }
    }
}

/// Service arguments: `r0..r3`, then the caller's stack above the 8-byte
/// veneer frame (`[sp+8]`, `[sp+12]`, …).
fn arg(cpu: &mut Cpu, sp: u32, index: u32) -> u32 {
    match index {
        0..=3 => cpu.r[index as usize],
        n => cpu.bus.read32(sp.wrapping_add(8 + 4 * (n - 4))),
    }
}

// ---------------------------------------------------------------------------
// The service implementations
// ---------------------------------------------------------------------------


/// Service numbers, named after `refs/primeshim/tools/interruptmap.txt`.
mod s {
    pub const OS_CREATE_THREAD: u32 = 0x10000;
    pub const OS_TERMINATE_THREAD: u32 = 0x10001;
    pub const OS_SET_THREAD_PRIORITY: u32 = 0x10002;
    pub const OS_GET_THREAD_PRIORITY: u32 = 0x10003;
    pub const OS_SUSPEND_THREAD: u32 = 0x10004;
    pub const OS_RESUME_THREAD: u32 = 0x10005;
    pub const OS_WAKEUP_THREAD: u32 = 0x10006;
    pub const OS_EXIT_THREAD: u32 = 0x10007;
    pub const OS_SLEEP: u32 = 0x10008;
    pub const OS_CREATE_SEMAPHORE: u32 = 0x10009;
    pub const OS_WAIT_SEMAPHORE: u32 = 0x1000a;
    pub const OS_RELEASE_SEMAPHORE: u32 = 0x1000b;
    pub const OS_CLOSE_SEMAPHORE: u32 = 0x1000c;
    pub const OS_CREATE_EVENT: u32 = 0x1000d;
    pub const OS_WAIT_EVENT: u32 = 0x1000e;
    pub const OS_SET_EVENT: u32 = 0x1000f;
    pub const OS_RESET_EVENT: u32 = 0x10010;
    pub const OS_CLOSE_EVENT: u32 = 0x10011;
    pub const OS_INIT_CRITICAL: u32 = 0x10012;
    pub const OS_ENTER_CRITICAL: u32 = 0x10013;
    pub const OS_LEAVE_CRITICAL: u32 = 0x10014;
    pub const OS_DELETE_CRITICAL: u32 = 0x10015;
    pub const OS_SET_LAST_ERROR: u32 = 0x10016;
    pub const OS_GET_LAST_ERROR: u32 = 0x10017;
    pub const OS_CREATE_MSGQUE: u32 = 0x10018;
    pub const OS_POST_MSGQUE: u32 = 0x10019;
    pub const OS_SEND_MSGQUE: u32 = 0x1001a;
    pub const OS_PEEK_MSGQUE: u32 = 0x1001b;
    pub const OS_GET_MSGQUE: u32 = 0x1001c;
    pub const OS_CLOSE_MSGQUE: u32 = 0x1001d;
    pub const INTERRUPT_INITIALIZE: u32 = 0x1001e;
    pub const INTERRUPT_ENABLE: u32 = 0x1001f;
    pub const INTERRUPT_DISABLE: u32 = 0x10020;
    pub const INTERRUPT_DONE: u32 = 0x10021;
    pub const INTERRUPT_SET_MODE: u32 = 0x10022;
    pub const DISABLE_AUTOSYNC: u32 = 0x10023;
    pub const ENABLE_AUTOSYNC: u32 = 0x10024;
    pub const GETVECT: u32 = 0x10025;
    pub const SETVECT: u32 = 0x10026;
    pub const GET_LCD_CONTRAST: u32 = 0x10027;
    pub const SET_LCD_CONTRAST: u32 = 0x10028;
    pub const LCD_ON: u32 = 0x10029;
    pub const LCD_OFF: u32 = 0x1002a;
    pub const CHECK_LCD_ON: u32 = 0x1002b;
    pub const SET_TIMER1_HANDLER: u32 = 0x1002e;
    pub const GET_TIMER1_HANDLER: u32 = 0x10030;
    pub const LMALLOC: u32 = 0x10037;
    pub const LCALLOC: u32 = 0x10038;
    pub const LREALLOC: u32 = 0x10039;
    pub const LFREE: u32 = 0x1003a;
    pub const SET_AUTO_POWER_OFF: u32 = 0x1002f;
    pub const SYS_POWER_OFF: u32 = 0x10032;
    pub const BATTERY_LOW_CHECK: u32 = 0x10036;
    pub const SET_SYSTEM_VARIABLE: u32 = 0x1004c;
    pub const FCLOSE: u32 = 0x100ca;
    pub const FFLUSHALL: u32 = 0x100cd;
    pub const FSEEK: u32 = 0x100cf;
    pub const FTELL: u32 = 0x100d0;
    pub const FREAD: u32 = 0x100d4;
    pub const FWRITE: u32 = 0x100d7;
    pub const GET_PROFILE_STRING: u32 = 0x10111;
    pub const WRITE_PROFILE_STRING: u32 = 0x10112;
    pub const WFOPEN: u32 = 0x1026f;
    pub const WREMOVE: u32 = 0x10274;
    pub const WRENAME: u32 = 0x10275;
    pub const WRMDIR: u32 = 0x10278;
    pub const WCHDIR: u32 = 0x10279;
    pub const GET_EVENT: u32 = 0x1003f;
    pub const SET_EVENT_TYPE: u32 = 0x10041;
    pub const GET_EVENT_TYPE: u32 = 0x10042;
    // P3 display & GDI pane services (interruptmap.txt:103-152, 710)
    pub const SET_TRANSPARENT_COLOR: u32 = 0x10065;
    pub const GET_TRANSPARENT_COLOR: u32 = 0x10066;
    pub const RGB_SET_BK_COLOR: u32 = 0x10067;
    pub const RGB_SET_COLOR: u32 = 0x10068;
    pub const RGB_GET_BK_COLOR: u32 = 0x10069;
    pub const RGB_GET_COLOR: u32 = 0x1006a;
    pub const GET_PIXEL: u32 = 0x1006f;
    pub const SET_PIXEL: u32 = 0x10070;
    pub const SET_DRAW_AREA: u32 = 0x10073;
    pub const GET_DRAW_AREA: u32 = 0x10074;
    pub const FILL_RECT: u32 = 0x10077;
    pub const CLEAR_SCREEN: u32 = 0x1007e;
    pub const CLEAR_SET_AREA: u32 = 0x1007f;
    pub const GET_REAL_LCD: u32 = 0x10084;
    pub const SET_TO_REAL_LCD: u32 = 0x10085;
    pub const SET_TO_VIRTUAL_LCD: u32 = 0x10086;
    pub const CREATE_VIRTUAL_LCD: u32 = 0x10087;
    pub const DELETE_VIRTUAL_LCD: u32 = 0x10088;
    pub const BIT_BLT: u32 = 0x10089;
    pub const FILLRECT_RAW: u32 = 0x1008a;
    pub const SET_ACTIVE_LCD: u32 = 0x1008b;
    pub const SET_REAL_LCD: u32 = 0x1008c;
    pub const GET_ACTIVE_LCD: u32 = 0x1008d;
    pub const CREATE_COMPATIBLE_LCD: u32 = 0x1008e;
    pub const DELETE_LCD: u32 = 0x10090;
    pub const SELECT_LCD_OBJECT: u32 = 0x10091;
    pub const DELETE_LCD_OBJECT: u32 = 0x10092;
    pub const SET_DC_OBJECT: u32 = 0x10093;
    pub const GET_WINDOW_SIZE: u32 = 0x10094;
    pub const GET_MAX_SCR_X: u32 = 0x10190;
    pub const GET_MAX_SCR_Y: u32 = 0x10191;
    pub const SET_CURRENT_VIDEO_DEVICE: u32 = 0x102c4;
    pub const SET_SUPPORT_DOUBLE_LCD: u32 = 0x102c5;
    pub const GET_SYS_TIME: u32 = 0x100a5;
    pub const GET_LANGUAGE_TYPE: u32 = 0x100a9;
    pub const GET_MASTER_ID_INFO: u32 = 0x100c1;
    pub const GET_CURRENT_PATH_A: u32 = 0x10119;
    pub const ALLOC_BLOCK: u32 = 0x10145;
    // boot-path services discovered by measurement (see the module docs)
    pub const PROGRAM_IS_RUNNING_A: u32 = 0x1011a;
    pub const AFN_SPLIT: u32 = 0x100c5;
    pub const AFN_MERGE: u32 = 0x100c6;
    pub const AGETCURDIR: u32 = 0x100e3;
    pub const FS_GET_DISK_ROOM_STATE: u32 = 0x100eb;
    pub const OPEN_FILE: u32 = 0x100ec;
    pub const CLOSE_FILE: u32 = 0x100ef;
    pub const READ_FILE: u32 = 0x100f0;
    pub const FSEEK_FILE: u32 = 0x100f1;
    pub const FILE_SIZE: u32 = 0x100f2;
    pub const OPEN_SUB_FILE: u32 = 0x100f3;
    pub const FILESIZE: u32 = 0x100cb;
    pub const GET_MODULE_FILE_NAME_A: u32 = 0x10287;
    pub const LOAD_LIBRARY_A: u32 = 0x10286;
    pub const GET_APPLICATION_HEAD_INFO_A: u32 = 0x102cb;
    pub const WRITE_COM_DEBUG_MSG: u32 = 0x102a1;
    pub const FIND_RESOURCE_W: u32 = 0x10293;
    pub const FREE_LIBRARY: u32 = 0x10297;
    // directory enumeration over the attached workspace VFS
    pub const FIND_FIRST: u32 = 0x10270;
    pub const FIND_NEXT: u32 = 0x10271;
    pub const FIND_CLOSE: u32 = 0x100da;
    // stream I/O over the attached workspace VFS
    pub const CREATE_FILE: u32 = 0x102a7;
    pub const DEVICE_IO_CONTROL: u32 = 0x102ac;
    pub const CLOSE_HANDLE: u32 = 0x102ad;
    pub const WMKDIR: u32 = 0x10277;
}

// ---- guest memory helpers ------------------------------------------------

/// Copy bytes only into the mapped RAM window, never into the MMIO/low-register
/// regions. Returns false for NULL, overflowing, or out-of-range pointers.
fn write_guest_bytes(cpu: &mut Cpu, addr: u32, bytes: &[u8]) -> bool {
    let Some(end) = addr.checked_add(bytes.len() as u32) else {
        return false;
    };
    let ram_end = cpu.bus.base.wrapping_add(cpu.bus.ram.len() as u32);
    if addr < cpu.bus.base || end > ram_end {
        return false;
    }
    let offset = (addr - cpu.bus.base) as usize;
    cpu.bus.ram[offset..offset + bytes.len()].copy_from_slice(bytes);
    true
}

// ---- files ---------------------------------------------------------------

/// Run `f` on the attached workspace, or answer `absent` when there is none.
fn with_vfs<R>(absent: R, f: impl FnOnce(&mut Vfs) -> R) -> R {
    WORKSPACE.with(|cell| match cell.borrow_mut().as_mut() {
        Some(vfs) => f(vfs),
        None => absent,
    })
}

/// A `FILE*`: a cursor over a workspace file. The bytes stay in the [`Vfs`], so
/// every stream on a path sees the same contents.
struct Stream {
    handle: u32,
    path: String,
    pos: usize,
    readable: bool,
    writable: bool,
    append: bool,
}

impl Stream {
    /// C `fopen` semantics for `r`/`w`/`a` with optional `+`.
    fn open(path: &str, mode: &str, handle: u32) -> Option<Self> {
        let plus = mode.contains('+');
        let kind = mode.chars().next()?;
        let opened = with_vfs(false, |vfs| match kind {
            'r' => vfs.file(path).is_some(),
            'w' => vfs.create(path),
            'a' => vfs.file(path).is_some() || vfs.create(path),
            _ => false,
        });
        opened.then(|| Self {
            handle,
            path: path.to_string(),
            pos: 0,
            readable: kind == 'r' || plus,
            writable: kind != 'r' || plus,
            append: kind == 'a',
        })
    }

    fn read(&mut self, out: &mut [u8]) -> usize {
        if !self.readable {
            return 0;
        }
        let n = with_vfs(0, |vfs| {
            let rest = vfs.file(&self.path).and_then(|b| b.get(self.pos..)).unwrap_or_default();
            let n = out.len().min(rest.len());
            out[..n].copy_from_slice(&rest[..n]);
            n
        });
        self.pos += n;
        n
    }

    /// Writing past the end zero-fills the gap, like a sparse seek in C.
    fn write(&mut self, data: &[u8]) -> usize {
        if !self.writable {
            return 0;
        }
        let end = with_vfs(None, |vfs| {
            let bytes = vfs.file_mut(&self.path)?;
            let pos = if self.append { bytes.len() } else { self.pos };
            let end = pos.checked_add(data.len())?;
            if bytes.len() < end {
                bytes.resize(end, 0);
            }
            bytes[pos..end].copy_from_slice(data);
            Some(end)
        });
        match end {
            Some(end) => {
                self.pos = end;
                data.len()
            }
            None => 0,
        }
    }

    /// `whence`: 0 from the start, 1 from here, 2 from the end.
    fn seek(&mut self, offset: i32, whence: u32) -> Option<()> {
        let from = match whence & 0xffff {
            0 => 0,
            1 => self.pos,
            2 => with_vfs(None, |vfs| vfs.file(&self.path).map(Vec::len))?,
            _ => return None,
        };
        self.pos = from.checked_add_signed(offset as isize)?;
        Some(())
    }
}

/// The `[section]` a line opens, if it is a section header.
fn ini_section(line: &str) -> Option<&str> {
    Some(line.trim().strip_prefix('[')?.split(']').next()?.trim())
}

/// `key=value`, trimmed; `None` for comments and anything else.
fn ini_entry(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    if line.starts_with([';', '#']) {
        return None;
    }
    line.split_once('=').map(|(k, v)| (k.trim(), v.trim()))
}

fn ini_get(text: &str, section: &str, key: &str) -> Option<String> {
    text.lines()
        .skip_while(|l| ini_section(l) != Some(section))
        .skip(1)
        .take_while(|l| ini_section(l).is_none())
        .filter_map(ini_entry)
        .find(|(k, _)| *k == key)
        .map(|(_, v)| v.to_string())
}

/// `text` with `key` set in `section` (added if missing), or removed.
fn ini_set(text: &str, section: &str, key: &str, value: Option<&str>) -> String {
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let start = match lines.iter().position(|l| ini_section(l) == Some(section)) {
        Some(at) => at + 1,
        None => {
            lines.push(format!("[{section}]"));
            lines.len()
        }
    };
    let end = lines[start..].iter().position(|l| ini_section(l).is_some()).map_or(lines.len(), |n| start + n);
    let at = (start..end).find(|&i| ini_entry(&lines[i]).is_some_and(|(k, _)| k == key));
    match (at, value) {
        (Some(i), Some(v)) => lines[i] = format!("{key}={v}"),
        (Some(i), None) => drop(lines.remove(i)),
        (None, Some(v)) => lines.insert(end, format!("{key}={v}")),
        (None, None) => {}
    }
    lines.iter().map(|l| format!("{l}\r\n")).collect()
}

// ---- guest strings ------------------------------------------------------

/// Read a NUL-terminated guest string, bounded by `max` bytes.
fn read_cstr(cpu: &mut Cpu, addr: u32, max: usize) -> String {
    if addr == 0 {
        return String::new();
    }
    let mut out = String::new();
    for i in 0..max {
        let b = cpu.bus.read8(addr + i as u32) & 0xff;
        if b == 0 {
            break;
        }
        out.push(b as u8 as char);
    }
    out
}

/// Write a NUL-terminated guest string, never past `cap` bytes (including the
/// terminator). Returns the number of characters stored.
fn write_cstr(cpu: &mut Cpu, addr: u32, text: &str, cap: usize) -> usize {
    if addr == 0 || cap == 0 {
        return 0;
    }
    let bytes = text.as_bytes();
    let n = bytes.len().min(cap - 1);
    for (i, b) in bytes[..n].iter().enumerate() {
        cpu.bus.write8(addr + i as u32, *b as u32);
    }
    cpu.bus.write8(addr + n as u32, 0);
    n
}

/// DOS path normalisation: upper case, `/` → `\`, no trailing separator except
/// for a bare drive root (`A:\`).
fn normalise_path(path: &str) -> String {
    let mut out = String::new();
    let mut last_sep = false;
    for ch in path.chars() {
        let ch = if ch == '/' { '\\' } else { ch };
        if ch == '\\' {
            if last_sep {
                continue;
            }
            last_sep = true;
        } else {
            last_sep = false;
        }
        out.push(ch.to_ascii_uppercase());
    }
    if out.len() > 3 && out.ends_with('\\') {
        out.pop();
    }
    out
}

// ---- UTF-16 paths and the virtual clock -----------------------------

/// Read a NUL-terminated UTF-16LE guest string (a DOS wide path), bounded by
/// `max_units` code units. The `_w*` services take wide strings
/// (refs/primeshim/src/filesystem.c:1007, `_wfindfirst`'s pattern at :1023);
/// lossy decoding is deterministic — the alternative (an error on unpaired
/// surrogates) is a panic vector the guest should not hold.
fn read_utf16(cpu: &mut Cpu, addr: u32, max_units: usize) -> String {
    if addr == 0 {
        return String::new();
    }
    let mut units = Vec::new();
    for i in 0..max_units {
        let unit = (cpu.bus.read16(addr + 2 * i as u32) & 0xffff) as u16;
        if unit == 0 {
            break;
        }
        units.push(unit);
    }
    String::from_utf16_lossy(&units)
}

/// The 8 `SystemTime` fields for `epoch_ms` milliseconds since 1970-01-01 UTC.
///
/// Pure integer arithmetic — Howard Hinnant's `civil_from_days` — because the
/// crate allows no calendar crate and no host clock: the same feed must give
/// the same answers on every host. Day of week follows `tm_wday`
/// (`localtime`'s convention, Sunday = 0), which is what both references fill
/// (refs/primeshim/src/system_shim.c:291, refs/primeu2/PrimU/svc_system.cpp:326).
fn system_time_fields(epoch_ms: u64) -> [u16; 8] {
    let days = (epoch_ms / 86_400_000) as i64;
    let secs_of_day = epoch_ms % 86_400_000 / 1000;
    // civil_from_days: days since 1970-01-01 → (year, month 1..=12, day 1..=31).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);                                  // [0, 146_096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);                // [0, 365]
    let mp = (5 * doy + 2) / 153;                                     // [0, 11]
    let day = doy - (153 * mp + 2) / 5 + 1;                           // [1, 31]
    let month = if mp < 10 { mp + 3 } else { mp - 9 };                // [1, 12]
    let year = year + i64::from(month <= 2);
    // 1970-01-01 was a Thursday; `tm_wday` numbers Sunday 0.
    let dow = (days + 4).rem_euclid(7);
    [
        year as u16,
        month as u16,
        dow as u16,
        day as u16,
        (secs_of_day / 3600) as u16,
        (secs_of_day / 60 % 60) as u16,
        (secs_of_day % 60) as u16,
        (epoch_ms % 1000) as u16,
    ]
}

// ---- DOS 8.3 name split / merge (refs/primeshim/src/filesystem.c) -------

const FNSPLIT_DRIVE: u32 = 0x01;
const FNSPLIT_DIR: u32 = 0x02;
const FNSPLIT_FILENAME: u32 = 0x04;
const FNSPLIT_SUFFIX: u32 = 0x08;
const DOS_PATHNAME_MAX: usize = 260;
const DOS_DIRNAME_MAX: usize = 256;
const DOS_BASENAME_MAX: usize = 9;
const DOS_SUFFIX_MAX: usize = 4;

/// Split `path` into drive / directory / basename / suffix, writing whichever
/// of the four guest buffers are non-NULL. Returns the `FNSPLIT_*` mask of the
/// parts that were found — the firmware uses it to decide what it got.
fn afn_split(
    cpu: &mut Cpu,
    path: &str,
    drive: u32,
    dirname: u32,
    basename: u32,
    suffix: u32,
) -> u32 {
    let mut result = 0u32;
    let mut rest = path;
    if rest.len() >= 2 && rest.as_bytes()[1] == b':' {
        if drive != 0 {
            write_cstr(cpu, drive, &rest[..2], 3);
        }
        result |= FNSPLIT_DRIVE;
        rest = &rest[2..];
    }
    let last_slash = rest.rfind(['\\', '/']);
    let last_dot = rest.rfind('.');
    let stem_end = match last_dot {
        Some(dot) if last_slash.map_or(true, |slash| dot > slash) => Some(dot),
        _ => None,
    };
    let stem_start = last_slash.map_or(0, |slash| slash + 1);
    if basename != 0 {
        let end = stem_end.unwrap_or(rest.len());
        if end > stem_start {
            write_cstr(cpu, basename, &rest[stem_start..end], DOS_BASENAME_MAX);
            result |= FNSPLIT_FILENAME;
        } else {
            write_cstr(cpu, basename, "", DOS_BASENAME_MAX);
        }
    }
    if let Some(dot) = stem_end {
        if suffix != 0 {
            write_cstr(cpu, suffix, &rest[dot..], DOS_SUFFIX_MAX);
        }
        result |= FNSPLIT_SUFFIX;
    } else if suffix != 0 {
        write_cstr(cpu, suffix, "", DOS_SUFFIX_MAX);
    }
    if let Some(slash) = last_slash {
        if dirname != 0 {
            write_cstr(cpu, dirname, &rest[..=slash], DOS_DIRNAME_MAX);
        }
        result |= FNSPLIT_DIR;
    } else if dirname != 0 {
        write_cstr(cpu, dirname, "", DOS_DIRNAME_MAX);
    }
    result
}

/// Rebuild a DOS path from its parts; a drive without `:` gains one.
fn afn_merge(cpu: &mut Cpu, path: u32, drive: &str, dirname: &str, basename: &str, suffix: &str) -> u32 {
    if path == 0 {
        return 0;
    }
    let mut out = String::new();
    let mut result = 0u32;
    if !drive.is_empty() {
        out.push_str(drive);
        if !out.ends_with(':') {
            out.push(':');
        }
        result |= FNSPLIT_DRIVE;
    }
    if !dirname.is_empty() {
        out.push_str(dirname);
        result |= FNSPLIT_DIR;
    }
    if !basename.is_empty() {
        out.push_str(basename);
        result |= FNSPLIT_FILENAME;
    }
    if !suffix.is_empty() {
        out.push_str(suffix);
        result |= FNSPLIT_SUFFIX;
    }
    write_cstr(cpu, path, &out, DOS_PATHNAME_MAX);
    result
}

/// Generate the 8.3 short name for a long name, as the reference does for the
/// find context's `filename` field: upper-case ASCII alphanumerics only, 8/3
/// caps, `~1` when the base was cut (`generate_8_3_name`,
/// refs/primeshim/src/filesystem.c:744).
///
/// One divergence, ruled by the plan's own find test: primeshim formats through
/// `sprintf("%-8s.%-3s")` and trims only the *trailing* spaces
/// (refs/primeshim/src/filesystem.c:777-783), which leaves the interior
/// padding in place (`SDKLIB  .DLL`); the test pins the compact form
/// (`SDKLIB.DLL`), which is what primeu2's `create_sfn` produces
/// (refs/primeu2/PrimU/svc_filesystem.cpp:498). We generate compact names
/// and keep the tilde rule.
fn generate_8_3_name(lfn: &str) -> String {
    let bytes = lfn.as_bytes();
    // Split at the last dot, unless it is the leading character.
    let (base, ext) = match bytes.iter().rposition(|b| *b == b'.') {
        Some(dot) if dot > 0 => (&bytes[..dot], &bytes[dot + 1..]),
        _ => (bytes, &bytes[..0]),
    };
    let mut sfn_base = [0u8; 9];
    let mut j = 0usize;
    for &b in base {
        if j == 8 {
            break;
        }
        let c = b.to_ascii_uppercase();
        if c.is_ascii_alphanumeric() {
            sfn_base[j] = c;
            j += 1;
        }
    }
    if base.len() > 8 {
        // The reference overwrites positions 6 and 7 whatever they hold; when
        // fewer alphanumerics survived, the C string ends first and the tilde
        // is invisible. The NUL-aware view below reproduces exactly that.
        sfn_base[6] = b'~';
        sfn_base[7] = b'1';
    }
    let mut sfn_ext = [0u8; 4];
    let mut j = 0usize;
    for &b in ext {
        if j == 3 {
            break;
        }
        let c = b.to_ascii_uppercase();
        if c.is_ascii_alphanumeric() {
            sfn_ext[j] = c;
            j += 1;
        }
    }
    let cstr = |field: &[u8]| {
        String::from_utf8_lossy(&field[..field.iter().position(|b| *b == 0).unwrap_or(field.len())])
            .into_owned()
    };
    let base_str = cstr(&sfn_base);
    let ext_str = cstr(&sfn_ext);
    if ext_str.is_empty() {
        base_str
    } else {
        format!("{base_str}.{ext_str}")
    }
}

/// Populate the guest find context for `handle`'s next entry, exactly as
/// `_afindnext` does (refs/primeshim/src/filesystem.c:955-980), and without
/// ever writing a host pointer into guest RAM:
///
/// ```text
///   +0x00  u32   the emulator-side index (unk0: primeshim's DIR* slot)
///   +0x04  u32   the 8.3 short name buffer (unk4: primeshim parks a
///                0xdeadbeef sentinel here; we park the same pointer as
///                `filename`, which is what the plan's tests read)
///   +0x08  u32   filename_lfn : UTF-16 long name
///   +0x0c  u32   filename     : generated 8.3 short name
///   +0x10  u32   filename2_alt: the long name (the reference's mirror)
///   +0x14  u32   size
///   +0x18/+0x1c/+0x20  mtime/btime/atime: 0 — the reference reads the host
///          clock here, and prime-core has none, so the findfirst memset's
///          zeroes stand (deterministic, and honest about having no clock)
///   +0x24  u8    attrib_mask (the caller's mask, as primeu2 echoes it)
///   +0x25  u8    attrib: ATTR_DIR for directories, else 0 (all workspace
///          files are writable, so the reference's ATTR_READONLY never fires)
/// ```
fn fill_find_match(cpu: &mut Cpu, ctx: u32, h: &mut FindHandle) {
    let (long, entry) = &h.entries[h.next];
    let sfn = generate_8_3_name(long);
    // 8.3 short name: written once, pointed at from both slots that name it.
    write_cstr(cpu, h.sfn_buf, &sfn, FIND_SFN_BYTES as usize);
    // UTF-16 long name (filename_lfn), NUL-terminated.
    let mut off = 0u32;
    for unit in long.encode_utf16().take((FIND_LFN_BYTES as usize / 2).saturating_sub(1)) {
        cpu.bus.write16(h.lfn_buf + off, unit as u32);
        off += 2;
    }
    cpu.bus.write16(h.lfn_buf + off, 0);
    // Long-name mirror (filename2_alt): the ASCII form, as in primeshim.
    write_cstr(cpu, h.alt_buf, long, FIND_LFN_BYTES as usize);
    cpu.bus.write32(ctx + 0x04, h.sfn_buf);
    cpu.bus.write32(ctx + 0x08, h.lfn_buf);
    cpu.bus.write32(ctx + 0x0c, h.sfn_buf);
    cpu.bus.write32(ctx + 0x10, h.alt_buf);
    cpu.bus.write32(ctx + 0x14, entry.size);
    cpu.bus.write32(ctx + 0x18, 0); // mtime
    cpu.bus.write32(ctx + 0x1c, 0); // btime
    cpu.bus.write32(ctx + 0x20, 0); // atime
    cpu.bus.write8(ctx + 0x24, h.attrib_mask & 0xff);
    cpu.bus.write8(ctx + 0x25, if entry.is_dir { ATTR_DIR } else { 0 });
}

/// Fill an inclusive rectangle `[x0..=x1, y0..=y1]` on `surf` clipped to `lcd`'s
/// active clip rect and surface bounds (`refs/primeu2/PrimU/svc_gdi.cpp:524-540`).
fn lcd_fill_rect(cpu: &mut Cpu, lcd: &LcdState, surf: ResolvedSurface, x0: i32, y0: i32, x1: i32, y1: i32, color: u32) {
    let (x0, x1) = if x0 <= x1 { (x0, x1) } else { (x1, x0) };
    let (y0, y1) = if y0 <= y1 { (y0, y1) } else { (y1, y0) };
    let x0 = x0.max(lcd.clip_left as i32).max(0);
    let y0 = y0.max(lcd.clip_top as i32).max(0);
    let x1 = x1.min(lcd.clip_right as i32).min(surf.width - 1);
    let y1 = y1.min(lcd.clip_bottom as i32).min(surf.height - 1);
    if x0 > x1 || y0 > y1 {
        return;
    }
    let px = (0xff00_0000u32 | (color & 0x00ff_ffff)).to_le_bytes();
    let base = cpu.bus.base;
    let ram = &mut cpu.bus.ram;
    for y in y0..=y1 {
        let row_va = surf.pixels_va + (y as u32) * surf.stride_bytes;
        let row_off = (row_va - base) as usize;
        for x in x0..=x1 {
            let off = row_off + (x as usize) * 4;
            ram[off..off + 4].copy_from_slice(&px);
        }
    }
}

/// Read one source pixel in `0xAARRGGBB` format from an `LCD_MAGIC` surface
/// (`refs/primeu2/PrimU/svc_gdi.cpp:594-656`).
fn lcd_read_source_argb(ram: &[u8], base: u32, magic_va: u32, pixels_va: u32, stride_bytes: u32, sx: i32, sy: i32) -> u32 {
    let m_off = (magic_va - base) as usize;
    let bpp = {
        let raw = u16::from_le_bytes([ram[m_off + 6], ram[m_off + 7]]) as u32;
        if raw == 0 { 32 } else { raw }
    };
    let row_off = (pixels_va - base) as usize + (sy as usize) * (stride_bytes as usize);
    match bpp {
        32 => {
            let i = row_off + (sx as usize) * 4;
            u32::from_le_bytes([ram[i], ram[i + 1], ram[i + 2], ram[i + 3]])
        }
        24 => {
            let i = row_off + (sx as usize) * 3;
            0xff00_0000 | (ram[i] as u32) | ((ram[i + 1] as u32) << 8) | ((ram[i + 2] as u32) << 16)
        }
        16 => {
            let i = row_off + (sx as usize) * 2;
            let v = u16::from_le_bytes([ram[i], ram[i + 1]]) as u32;
            let r = ((v >> 11) & 0x1f) * 255 / 31;
            let g = ((v >> 5) & 0x3f) * 255 / 63;
            let b = (v & 0x1f) * 255 / 31;
            0xff00_0000 | (r << 16) | (g << 8) | b
        }
        8 => {
            let idx = ram[row_off + sx as usize] as usize;
            let unk1_0 = u32::from_le_bytes([ram[m_off + 12], ram[m_off + 13], ram[m_off + 14], ram[m_off + 15]]);
            if let Some(p_off) = unk1_0.checked_sub(base).map(|o| o as usize + idx * 4) {
                if p_off + 4 <= ram.len() {
                    return 0xff00_0000 | (u32::from_le_bytes([ram[p_off], ram[p_off + 1], ram[p_off + 2], ram[p_off + 3]]) & 0x00ff_ffff);
                }
            }
            0xff00_0000 | ((idx as u32) * 0x010101)
        }
        _ => 0xff00_0000,
    }
}

/// Blit a rectangle between two resolved surfaces (`_BitBlt`, `SetToRealLCD`,
/// `SetToVirtualLCD`; `refs/primeu2/PrimU/svc_gdi.cpp:660-807`).
fn lcd_blit_surface(
    cpu: &mut Cpu,
    transparent_color: u32,
    dst: ResolvedSurface,
    mut dx: i32,
    mut dy: i32,
    mut w: i32,
    mut h: i32,
    src: ResolvedSurface,
    mut sx: i32,
    mut sy: i32,
    rop: i32,
) {
    if w <= 0 || h <= 0 {
        return;
    }
    if dx < 0 {
        w += dx;
        sx -= dx;
        dx = 0;
    }
    if dy < 0 {
        h += dy;
        sy -= dy;
        dy = 0;
    }
    if sx < 0 {
        w += sx;
        dx -= sx;
        sx = 0;
    }
    if sy < 0 {
        h += sy;
        dy -= sy;
        sy = 0;
    }
    if dx + w > dst.width {
        w = dst.width - dx;
    }
    if dy + h > dst.height {
        h = dst.height - dy;
    }
    if sx + w > src.width {
        w = src.width - sx;
    }
    if sy + h > src.height {
        h = src.height - sy;
    }
    if w <= 0 || h <= 0 {
        return;
    }

    let base = cpu.bus.base;
    let ram = &mut cpu.bus.ram;
    let dst_bpp = {
        let m_off = (dst.magic_va - base) as usize;
        let raw = u16::from_le_bytes([ram[m_off + 6], ram[m_off + 7]]) as u32;
        if raw == 0 { 32 } else { raw }
    };
    if dst_bpp != 32 {
        return;
    }

    let const_alpha = if rop == 15 {
        ((lcd_read_source_argb(ram, base, src.magic_va, src.pixels_va, src.stride_bytes, sx, sy) >> 24) & 0xff) as i32
    } else {
        0xff
    };
    let same_buf = dst.pixels_va == src.pixels_va && rop == 0;
    let y_iter: Vec<i32> = if same_buf && dy > sy {
        (0..h).rev().collect()
    } else {
        (0..h).collect()
    };
    let x_iter: Vec<i32> = if same_buf && dy == sy && dx > sx {
        (0..w).rev().collect()
    } else {
        (0..w).collect()
    };
    let transp = transparent_color & 0x00ff_ffff;

    for row in y_iter {
        let ty = dy + row;
        let dst_row_off = (dst.pixels_va - base) as usize + (ty as usize) * (dst.stride_bytes as usize);
        for &col in &x_iter {
            let tx = dx + col;
            let spx = lcd_read_source_argb(ram, base, src.magic_va, src.pixels_va, src.stride_bytes, sx + col, sy + row);
            let alpha = ((spx >> 24) & 0xff) as i32;
            let srgb = spx & 0x00ff_ffff;
            let d_off = dst_row_off + (tx as usize) * 4;
            let drgb = u32::from_le_bytes([ram[d_off], ram[d_off + 1], ram[d_off + 2], ram[d_off + 3]]) & 0x00ff_ffff;

            let out = match rop {
                0 => srgb,
                1 => {
                    if srgb == transp {
                        continue;
                    }
                    srgb
                }
                2 => drgb & srgb,
                3 => drgb | srgb,
                4 => drgb ^ srgb,
                14 => {
                    if alpha == 0xff {
                        if srgb == transp {
                            continue;
                        }
                        srgb
                    } else {
                        blend_rgb(drgb, srgb, alpha)
                    }
                }
                15 => blend_rgb(drgb, srgb, const_alpha),
                16 => blend_rgb(drgb, srgb, alpha),
                _ => srgb,
            };
            ram[d_off..d_off + 4].copy_from_slice(&(0xff00_0000 | out).to_le_bytes());
        }
    }
}

#[inline]
fn blend_rgb(drgb: u32, srgb: u32, alpha: i32) -> u32 {
    let sr = ((srgb >> 16) & 0xff) as i32;
    let sg = ((srgb >> 8) & 0xff) as i32;
    let sb = (srgb & 0xff) as i32;
    let dr = ((drgb >> 16) & 0xff) as i32;
    let dg = ((drgb >> 8) & 0xff) as i32;
    let db = (drgb & 0xff) as i32;
    let rr = (dr + (((sr - dr) * alpha) >> 8)) as u32 & 0xff;
    let rg = (dg + (((sg - dg) * alpha) >> 8)) as u32 & 0xff;
    let rb = (db + (((sb - db) * alpha) >> 8)) as u32 & 0xff;
    (rr << 16) | (rg << 8) | rb
}

/// Run one service. Returns `(value_for_r0, implemented)`.
fn invoke(st: &mut State, cpu: &mut Cpu, pc: u32, number: u32) -> (u32, bool) {
    let sp = cpu.r[13];
    let a0 = arg(cpu, sp, 0);
    let a1 = arg(cpu, sp, 1);
    let a2 = arg(cpu, sp, 2);
    let a3 = arg(cpu, sp, 3);

    match number {
        // ---- threads ------------------------------------------------------
        s::OS_CREATE_THREAD => {
            if a0 == 0 {
                st.last_error = OS_ERR_INVALID_HANDLE;
                return (0, true);
            }
            let addr = match st.object(cpu, Kind::Thread, THREAD_SIZE, THREAD_MAGIC) {
                Some(addr) => addr,
                None => {
                    st.last_error = OS_ERR_NO_MEMORY;
                    return (0, true);
                }
            };
            cpu.bus.write32(addr + 0x0c, 0); // exit code
            cpu.bus.write32(addr + 0x10, OS_ERR_OK); // last error
            cpu.bus.write32(addr + 0x18, a0); // entry point
            cpu.bus.write32(addr + 0x1c, a1); // user argument
            cpu.bus.write32(addr + 0x24, a2); // requested stack size
            let flags = if a3 != 0 { THREAD_FLAG_DEFERRED } else { 0 };
            cpu.bus.write16(addr + 0x20, flags);
            cpu.bus.write16(addr + 0x22, THREAD_PRIORITY_NORMAL);
            if let Some(i) = st.find(addr, Kind::Thread) {
                st.objects[i].aux = a0;
            }
            st.last_error = OS_ERR_OK;
            (addr, true)
        }
        s::OS_TERMINATE_THREAD => {
            if st.is_object(a0, Kind::Thread) {
                cpu.bus.write32(a0 + 0x0c, a1); // exit code
                st.last_error = OS_ERR_OK;
            } else {
                st.last_error = OS_ERR_INVALID_HANDLE;
            }
            (0, true)
        }
        s::OS_SET_THREAD_PRIORITY => {
            if st.is_object(a0, Kind::Thread) {
                cpu.bus.write16(a0 + 0x22, a1 & 0xffff);
                (1, true)
            } else {
                st.last_error = OS_ERR_INVALID_HANDLE;
                (0, true)
            }
        }
        s::OS_GET_THREAD_PRIORITY => {
            if st.is_object(a0, Kind::Thread) {
                (cpu.bus.read16(a0 + 0x22) & 0xffff, true)
            } else {
                st.last_error = OS_ERR_INVALID_HANDLE;
                (0, true)
            }
        }
        s::OS_SUSPEND_THREAD => {
            if st.is_object(a0, Kind::Thread) {
                let flags = cpu.bus.read16(a0 + 0x20) | 0x08;
                cpu.bus.write16(a0 + 0x20, flags & 0xffff);
                (1, true)
            } else {
                st.last_error = OS_ERR_INVALID_HANDLE;
                (0, true)
            }
        }
        s::OS_RESUME_THREAD => {
            if st.is_object(a0, Kind::Thread) {
                let flags = cpu.bus.read16(a0 + 0x20) & !0x08;
                cpu.bus.write16(a0 + 0x20, flags & 0xffff);
                (1, true)
            } else {
                st.last_error = OS_ERR_INVALID_HANDLE;
                (0, true)
            }
        }
        s::OS_WAKEUP_THREAD => {
            // `Scheduler::on_service` ends the target's sleep.
            st.last_error = OS_ERR_OK;
            (1, true)
        }
        s::OS_EXIT_THREAD => {
            // `Scheduler::on_service` retires the calling thread.
            st.last_error = OS_ERR_OK;
            (0, true)
        }
        s::OS_SLEEP => {
            if cpu.wait.park(clock_ms(cpu), a0 as u64) || cpu.wait.thread != 0 {
                return (a0, true);
            }
            // No scheduler behind the call: advance the virtual clock instead.
            st.slept_ms = st.slept_ms.saturating_add(a0 as u64);
            (a0, true)
        }

        // ---- semaphores ---------------------------------------------------
        s::OS_CREATE_SEMAPHORE => {
            let addr = match st.object(cpu, Kind::Semaphore, SEMAPHORE_SIZE, SEMAPHORE_MAGIC) {
                Some(addr) => addr,
                None => return (0, true),
            };
            cpu.bus.write16(addr + 0x08, a0 & 0x7fff);
            st.last_error = OS_ERR_OK;
            (addr, true)
        }
        s::OS_WAIT_SEMAPHORE => {
            if !st.is_object(a0, Kind::Semaphore) {
                st.last_error = OS_ERR_INVALID_HANDLE;
                return (WAIT_ERROR, true);
            }
            let count = cpu.bus.read16(a0 + 0x08) & 0xffff;
            if count == 0 {
                // The unsatisfied wait is *reported* (spec §8.4): one row per
                // object, one wait per call. Then it blocks, or times out.
                if cpu.wait.first_attempt() {
                    st.note_wait(a0, "semaphore", pc, cpu.instructions);
                }
                cpu.wait.park(clock_ms(cpu), wait_timeout(a1));
                (WAIT_TIMEOUT, true)
            } else {
                cpu.bus.write16(a0 + 0x08, count - 1);
                (WAIT_RESOLVED, true)
            }
        }
        s::OS_RELEASE_SEMAPHORE => {
            if !st.is_object(a0, Kind::Semaphore) {
                st.last_error = OS_ERR_INVALID_HANDLE;
                return (0, true);
            }
            let count = cpu.bus.read16(a0 + 0x08) & 0xffff;
            cpu.bus.write16(a0 + 0x08, (count + 1).min(0x7fff));
            st.note_set(a0, "semaphore");
            signal();
            (1, true)
        }
        s::OS_CLOSE_SEMAPHORE => {
            if st.is_object(a0, Kind::Semaphore) {
                cpu.bus.write32(a0, 0);
                st.objects.retain(|o| !(o.addr == a0 && o.kind == Kind::Semaphore));
            }
            (1, true)
        }

        // ---- events -------------------------------------------------------
        s::OS_CREATE_EVENT => {
            let addr = match st.object(cpu, Kind::Event, EVENT_SIZE, EVENT_MAGIC) {
                Some(addr) => addr,
                None => return (0, true),
            };
            cpu.bus.write32(addr + 0x04, if a1 != 0 { 1 } else { 0 });
            cpu.bus.write16(addr + 0x08, if a0 != 0 { 1 } else { 0 });
            (addr, true)
        }
        s::OS_WAIT_EVENT => {
            if !st.is_object(a0, Kind::Event) {
                st.last_error = OS_ERR_INVALID_HANDLE;
                return (WAIT_ERROR, true);
            }
            let flag = cpu.bus.read32(a0 + 0x04);
            if flag == 0 {
                // The wait is *reported* (spec §8.4): one row per object, one
                // wait per call — `OS_SET_EVENT` closes it. Then it blocks, or
                // times out.
                if cpu.wait.first_attempt() {
                    st.note_wait(a0, "event", pc, cpu.instructions);
                }
                cpu.wait.park(clock_ms(cpu), wait_timeout(a1));
                return (WAIT_TIMEOUT, true);
            }
            let latch = cpu.bus.read16(a0 + 0x08);
            if latch == 0 {
                cpu.bus.write32(a0 + 0x04, 0); // auto-reset
            }
            (WAIT_RESOLVED, true)
        }
        s::OS_SET_EVENT => {
            if !st.is_object(a0, Kind::Event) {
                st.last_error = OS_ERR_INVALID_HANDLE;
                return (0, true);
            }
            cpu.bus.write32(a0 + 0x04, 1);
            st.note_set(a0, "event");
            signal();
            (1, true)
        }
        s::OS_RESET_EVENT => {
            if !st.is_object(a0, Kind::Event) {
                st.last_error = OS_ERR_INVALID_HANDLE;
                return (0, true);
            }
            cpu.bus.write32(a0 + 0x04, 0);
            (1, true)
        }
        s::OS_CLOSE_EVENT => {
            if st.is_object(a0, Kind::Event) {
                cpu.bus.write32(a0, 0);
                st.objects.retain(|o| !(o.addr == a0 && o.kind == Kind::Event));
            }
            (1, true)
        }

        // ---- critical sections --------------------------------------------
        s::OS_INIT_CRITICAL => {
            let ram_end = cpu.bus.base.wrapping_add(cpu.bus.ram.len() as u32);
            if a0 == 0 || a0 < cpu.bus.base || a0.wrapping_add(CRITSEC_SIZE) > ram_end {
                st.last_error = OS_ERR_INVALID_HANDLE;
                return (0, true);
            }
            let dispatch = st.dispatch(cpu, Kind::CritSec);
            cpu.bus.write32(a0, dispatch); // callable: returns 0
            cpu.bus.write32(a0 + 0x04, CRITSEC_MAGIC);
            cpu.bus.write32(a0 + 0x08, 0); // entered count
            cpu.bus.write32(a0 + 0x0c, 0); // owner
            st.journal(a0, 0, dispatch, "dispatch");
            st.journal(a0, 0x04, CRITSEC_MAGIC, "magic");
            st.objects.push(Obj { addr: a0, kind: Kind::CritSec, aux: 0 });
            (0, true)
        }
        s::OS_ENTER_CRITICAL | s::OS_LEAVE_CRITICAL | s::OS_DELETE_CRITICAL => {
            if number != s::OS_DELETE_CRITICAL && st.is_object(a0, Kind::CritSec) {
                let depth = cpu.bus.read32(a0 + 0x08);
                let me = cpu.wait.thread;
                if number == s::OS_ENTER_CRITICAL {
                    // Recursive for its owner, blocking for everyone else
                    // (refs/primeshim/src/system_shim.c:202-226).
                    let owner = cpu.bus.read32(a0 + 0x0c);
                    if depth > 0 && owner != me && cpu.wait.park(0, crate::sched::FOREVER) {
                        return (0, true);
                    }
                    // The emulator-side depth mirrors the guest's entered
                    // count (the delivery mask's second half, spec §8.4).
                    st.cs_depth = st.cs_depth.wrapping_add(1);
                    cpu.bus.write32(a0 + 0x08, depth.wrapping_add(1));
                    cpu.bus.write32(a0 + 0x0c, me);
                } else {
                    st.cs_depth = st.cs_depth.saturating_sub(1);
                    cpu.bus.write32(a0 + 0x08, depth.saturating_sub(1));
                    if depth <= 1 {
                        cpu.bus.write32(a0 + 0x0c, 0);
                        signal();
                    }
                }
            }
            (0, true)
        }

        // ---- error state --------------------------------------------------
        s::OS_SET_LAST_ERROR => {
            st.last_error = a0;
            (0, true)
        }
        s::OS_GET_LAST_ERROR => (st.last_error, true),

        // ---- message queues ----------------------------------------------
        s::OS_CREATE_MSGQUE => {
            let addr = match st.object(cpu, Kind::MsgQue, MSGQUE_SIZE, MSGQUE_MAGIC) {
                Some(addr) => addr,
                None => return (0, true),
            };
            let capacity = if a0 == 0 { 8 } else { a0.min(64) };
            cpu.bus.write32(addr + 0x04, 0);
            cpu.bus.write32(addr + 0x08, capacity);
            st.queues.push(Queue { addr, msgs: Vec::new(), capacity });
            (addr, true)
        }
        s::OS_POST_MSGQUE | s::OS_SEND_MSGQUE => {
            match st.queues.iter_mut().find(|q| q.addr == a0) {
                Some(q) => {
                    if q.msgs.len() as u32 >= q.capacity {
                        return (0, true);
                    }
                    q.msgs.push(a1);
                    let depth = q.msgs.len() as u32;
                    cpu.bus.write32(a0 + 0x04, depth);
                    (1, true)
                }
                None => {
                    st.last_error = OS_ERR_INVALID_HANDLE;
                    (0, true)
                }
            }
        }
        s::OS_PEEK_MSGQUE => match st.queues.iter().find(|q| q.addr == a0) {
            Some(q) => (if q.msgs.is_empty() { 0 } else { 1 }, true),
            None => {
                st.last_error = OS_ERR_INVALID_HANDLE;
                (0, true)
            }
        },
        s::OS_GET_MSGQUE => {
            let popped = match st.queues.iter_mut().find(|q| q.addr == a0) {
                Some(q) => {
                    let v = if q.msgs.is_empty() { None } else { Some(q.msgs.remove(0)) };
                    let depth = q.msgs.len() as u32;
                    cpu.bus.write32(a0 + 0x04, depth);
                    v
                }
                None => {
                    st.last_error = OS_ERR_INVALID_HANDLE;
                    return (0, true);
                }
            };
            match popped {
                Some(v) => {
                    if a1 != 0 {
                        cpu.bus.write32(a1, v);
                    }
                    (1, true)
                }
                None => (0, true),
            }
        }
        s::OS_CLOSE_MSGQUE => {
            st.queues.retain(|q| q.addr != a0);
            if st.is_object(a0, Kind::MsgQue) {
                cpu.bus.write32(a0, 0);
                st.objects.retain(|o| !(o.addr == a0 && o.kind == Kind::MsgQue));
            }
            (1, true)
        }

        // ---- interrupts ---------------------------------------------------
        s::INTERRUPT_INITIALIZE => {
            // InterruptInitialize(irq, arg, handler): remember the handler so
            // GetVector-style chaining sees a real value, and — for the
            // timer's irq — open the delivery mask. PrimeShim's
            // SDKLIB_InterruptInitialize stores the callback and sets
            // `g_irq_enabled = true` ("Usually Init implies Enable, but we
            // strictly follow API", refs/primeshim/src/timer.c:162-175);
            // the reference cannot distinguish irqs (it has exactly one),
            // so this arm moves the mask only when the call is about
            // `TIMER_IRQ` — the faithful reading for the irq it models.
            let handler = a2;
            match st.irq_handlers.iter_mut().find(|(irq, _)| *irq == a0) {
                Some(entry) => entry.1 = handler,
                None => st.irq_handlers.push((a0, handler)),
            }
            if a0 == crate::timer::TIMER_IRQ {
                st.timer_enabled = true;
            }
            (1, true)
        }
        s::INTERRUPT_ENABLE => {
            // SDKLIB_InterruptEnable sets `g_irq_enabled = true`
            // (refs/primeshim/src/timer.c:178-181); gated to the timer's irq
            // for the same reason as above.
            if a0 == crate::timer::TIMER_IRQ {
                st.timer_enabled = true;
            }
            (1, true)
        }
        s::INTERRUPT_DISABLE => {
            // SDKLIB_InterruptDisable clears `g_irq_enabled = false`
            // (refs/primeshim/src/timer.c:183-186).
            if a0 == crate::timer::TIMER_IRQ {
                st.timer_enabled = false;
            }
            (1, true)
        }
        // InterruptDone is a no-op in the reference ("In this simulation, we
        // do nothing", refs/primeshim/src/timer.c:188-193); SetMode is weak
        // `return 0` there (syscall_stubs.c:40).
        s::INTERRUPT_DONE | s::INTERRUPT_SET_MODE => {
            (1, true)
        }
        s::DISABLE_AUTOSYNC | s::ENABLE_AUTOSYNC => (0, true),

        // ---- vectors ------------------------------------------------------
        s::GETVECT => {
            if let Some((_, handler)) = st.vectors.iter().find(|(v, _)| *v == a0) {
                return (*handler, true);
            }
            let handler = st.stub(cpu, 0);
            if handler == 0 {
                return (0, true);
            }
            // Thumb bit already set: the firmware installs this as a default
            // handler and branches to it with bx/blx, so it returns 0 safely.
            st.vectors.push((a0, handler));
            st.journal(0, a0, handler, "getvect");
            (handler, true)
        }
        s::SETVECT => {
            match st.vectors.iter_mut().find(|(v, _)| *v == a0) {
                Some(entry) => entry.1 = a1,
                None => st.vectors.push((a0, a1)),
            }
            (0, true)
        }

        // ---- LCD ----------------------------------------------------------
        s::GET_LCD_CONTRAST => (st.contrast, true),
        s::SET_LCD_CONTRAST => {
            st.contrast = a0;
            (0, true)
        }
        s::LCD_ON => {
            st.lcd_on = true;
            (0, true)
        }
        s::LCD_OFF => {
            st.lcd_on = false;
            (0, true)
        }
        s::CHECK_LCD_ON => (if st.lcd_on { 1 } else { 0 }, true),

        // ---- P3 LCD panes & GDI pixel path --------------------------------
        s::GET_ACTIVE_LCD => {
            if !st.ensure_lcd(cpu) {
                return (0, true);
            }
            st.lcd_on = true;
            (st.lcd.cell_va, true)
        }
        s::GET_REAL_LCD => {
            if !st.ensure_lcd(cpu) {
                return (0, true);
            }
            (st.lcd.real_handle, true)
        }
        s::SET_REAL_LCD => {
            if !st.ensure_lcd(cpu) {
                return (0, true);
            }
            let prev = st.lcd.real_handle;
            if a0 != 0 {
                st.lcd.real_handle = a0;
            }
            (prev, true)
        }
        s::SET_ACTIVE_LCD => {
            if !st.ensure_lcd(cpu) {
                return (0, true);
            }
            let prev = st.lcd.active_handle;
            if a0 != 0 {
                st.lcd.active_handle = a0;
                if let Some(magic_va) = st.resolve_lcd_magic(cpu, a0) {
                    st.reset_clip_to_magic(cpu, magic_va);
                }
                st.sync_active_lcd_cell(cpu);
            }
            (prev, true)
        }
        s::CREATE_VIRTUAL_LCD => {
            if !st.ensure_lcd(cpu) {
                return (0, true);
            }
            let w = if (a0 as i32) <= 0 { LCD_WIDTH } else { (a0 as i32).min(u16::MAX as i32) as u16 };
            let h = if (a1 as i32) <= 0 { LCD_HEIGHT } else { (a1 as i32).min(u16::MAX as i32) as u16 };
            let stride = if (a2 as i32) < 0 { 0 } else { a2 };
            let Some(vp) = st.alloc_lcd_pane(cpu, w, h, stride, 0) else {
                st.last_error = OS_ERR_NO_MEMORY;
                return (0, true);
            };
            st.lcd.virtual_lcds.push(vp);
            (vp, true)
        }
        s::DELETE_VIRTUAL_LCD => {
            if a0 == 0 || !st.ensure_lcd(cpu) || st.is_real_lcd_handle(a0) {
                return (0, true);
            }
            if st.lcd.active_handle == a0 {
                st.lcd.active_handle = st.lcd.real_handle;
                st.lcd.clip_left = 0;
                st.lcd.clip_top = 0;
                st.lcd.clip_right = (LCD_WIDTH - 1) as i16;
                st.lcd.clip_bottom = (LCD_HEIGHT - 1) as i16;
                st.sync_active_lcd_cell(cpu);
            }
            if st.lcd.virtual_handle == a0 {
                st.lcd.virtual_handle = 0;
            }
            st.lcd.virtual_lcds.retain(|&v| v != a0);
            (0, true)
        }
        s::SET_TO_REAL_LCD => {
            if !st.ensure_lcd(cpu) {
                return (0, true);
            }
            st.lcd.active_handle = st.lcd.real_handle;
            st.lcd.clip_left = 0;
            st.lcd.clip_top = 0;
            st.lcd.clip_right = (LCD_WIDTH - 1) as i16;
            st.lcd.clip_bottom = (LCD_HEIGHT - 1) as i16;
            if a0 != 0 && st.lcd.virtual_handle != 0 {
                if let (Some(src), Some(dst)) = (
                    st.resolve_surface(cpu, st.lcd.virtual_handle),
                    st.resolve_surface(cpu, st.lcd.real_handle),
                ) {
                    let cw = src.width.min(dst.width);
                    let ch = src.height.min(dst.height);
                    lcd_blit_surface(cpu, st.lcd.transparent_color, dst, 0, 0, cw, ch, src, 0, 0, 0);
                }
            }
            st.sync_active_lcd_cell(cpu);
            (0, true)
        }
        s::SET_TO_VIRTUAL_LCD => {
            if !st.ensure_lcd(cpu) {
                return (0, true);
            }
            let prev = st.lcd.virtual_handle;
            if a0 != 0 {
                st.lcd.virtual_handle = a0;
                st.lcd.active_handle = a0;
                if let Some(dst) = st.resolve_surface(cpu, a0) {
                    st.reset_clip_to_magic(cpu, dst.magic_va);
                    if a1 != 0 {
                        if let Some(src) = st.resolve_surface(cpu, st.lcd.real_handle) {
                            let cw = src.width.min(dst.width);
                            let ch = src.height.min(dst.height);
                            lcd_blit_surface(cpu, st.lcd.transparent_color, dst, 0, 0, cw, ch, src, 0, 0, 0);
                        }
                    }
                }
                st.sync_active_lcd_cell(cpu);
            }
            (prev, true)
        }
        s::CREATE_COMPATIBLE_LCD => {
            if !st.ensure_lcd(cpu) {
                return (0, true);
            }
            let Some(vp) = st.alloc(cpu, GUEST_LCD_HEADER_SIZE) else {
                st.last_error = OS_ERR_NO_MEMORY;
                return (0, true);
            };
            let base = cpu.bus.base;
            let in_ram = a0
                .checked_sub(base)
                .map(|o| (o as usize).saturating_add(GUEST_LCD_HEADER_SIZE as usize) <= cpu.bus.ram.len())
                .unwrap_or(false);
            if a0 != 0 && !st.is_real_lcd_handle(a0) && in_ram {
                for off in (0..GUEST_LCD_HEADER_SIZE).step_by(4) {
                    let w = cpu.bus.read32(a0 + off);
                    cpu.bus.write32(vp + off, w);
                }
            } else {
                cpu.bus.write32(vp + 0x0c, st.lcd.bk_color);
                cpu.bus.write32(vp + 0x10, st.lcd.transparent_color);
                cpu.bus.write32(vp + 0x18, st.lcd.fg_color);
                cpu.bus.write16(vp + 0x6c, 0);
                cpu.bus.write16(vp + 0x6e, 0);
                cpu.bus.write16(vp + 0x70, (LCD_WIDTH - 1) as u32);
                cpu.bus.write16(vp + 0x72, (LCD_HEIGHT - 1) as u32);
                cpu.bus.write16(vp + 0x84, LCD_WIDTH as u32);
                cpu.bus.write16(vp + 0x86, LCD_HEIGHT as u32);
            }
            cpu.bus.write32(vp + 0x00, 0);
            cpu.bus.write32(vp + 0x04, 0);
            cpu.bus.write32(vp + 0x08, 0);
            cpu.bus.write32(vp + 0x80, 0);
            st.lcd.virtual_lcds.push(vp);
            (vp, true)
        }
        s::DELETE_LCD => {
            if a0 == 0 || !st.ensure_lcd(cpu) || st.is_real_lcd_handle(a0) {
                return (0, true);
            }
            if st.lcd.active_handle == a0 {
                st.lcd.active_handle = st.lcd.real_handle;
                st.lcd.clip_left = 0;
                st.lcd.clip_top = 0;
                st.lcd.clip_right = (LCD_WIDTH - 1) as i16;
                st.lcd.clip_bottom = (LCD_HEIGHT - 1) as i16;
                st.sync_active_lcd_cell(cpu);
            }
            if st.lcd.virtual_handle == a0 {
                st.lcd.virtual_handle = 0;
            }
            st.lcd.virtual_lcds.retain(|&v| v != a0);
            (1, true)
        }
        s::SELECT_LCD_OBJECT => {
            if a1 == 0 {
                return (0, true);
            }
            invoke(st, cpu, pc, s::SET_DC_OBJECT)
        }
        s::DELETE_LCD_OBJECT => (0, true),
        s::SET_DC_OBJECT => {
            if a0 == 0 || !st.ensure_lcd(cpu) {
                return (0, true);
            }
            let real_magic = st.lcd.real_pane_va + GUEST_LCD_HEADER_SIZE;
            if st.is_real_lcd_handle(a0) {
                let prev = if st.lcd.real_dc_magic_override != 0 {
                    st.lcd.real_dc_magic_override
                } else {
                    real_magic
                };
                st.lcd.real_dc_magic_override = if a1 == real_magic { 0 } else { a1 };
                if st.is_real_lcd_handle(st.lcd.active_handle) {
                    if let Some(m_va) = st.resolve_lcd_magic(cpu, st.lcd.real_handle) {
                        st.reset_clip_to_magic(cpu, m_va);
                    }
                    st.sync_active_lcd_cell(cpu);
                }
                return (prev, true);
            }
            let base = cpu.bus.base;
            let in_ram = a0
                .checked_sub(base)
                .map(|o| (o as usize).saturating_add(GUEST_LCD_HEADER_SIZE as usize) <= cpu.bus.ram.len())
                .unwrap_or(false);
            if !in_ram {
                return (0, true);
            }
            let prev = cpu.bus.read32(a0 + 0x00);
            cpu.bus.write32(a0 + 0x00, a1);
            if let Some(surf) = st.resolve_surface(cpu, a1) {
                let buf_size = surf.stride_bytes * (surf.height as u32);
                cpu.bus.write32(a0 + 0x08, buf_size);
                cpu.bus.write32(a0 + 0x04, surf.pixels_va.wrapping_add(buf_size));
                cpu.bus.write16(a0 + 0x84, surf.width as u32);
                cpu.bus.write16(a0 + 0x86, surf.height as u32);
                cpu.bus.write16(a0 + 0x6c, 0);
                cpu.bus.write16(a0 + 0x6e, 0);
                cpu.bus.write16(a0 + 0x70, (surf.width - 1) as u32);
                cpu.bus.write16(a0 + 0x72, (surf.height - 1) as u32);
                if st.lcd.active_handle == a0 {
                    st.reset_clip_to_magic(cpu, surf.magic_va);
                    st.sync_active_lcd_cell(cpu);
                }
            }
            (prev, true)
        }
        s::GET_WINDOW_SIZE => {
            let x0 = (a0 as i16) as i32;
            let y0 = (a1 as i16) as i32;
            let x1 = (a2 as i16) as i32;
            let y1 = (a3 as i16) as i32;
            let w = (x1 - x0).abs() as u32 + 1;
            let h = (y1 - y0).abs() as u32 + 1;
            (w * h * 4 + LCD_MAGIC_SIZE, true)
        }
        s::SET_CURRENT_VIDEO_DEVICE => {
            let dev = a0 as i32;
            (if dev == 0 || dev == -1 { 0 } else { u32::MAX }, true)
        }
        s::SET_SUPPORT_DOUBLE_LCD => {
            let flag = a0 as i32;
            st.lcd.support_double_lcd = flag;
            (if flag == -1 { 0 } else { u32::MAX }, true)
        }
        s::GET_MAX_SCR_X => ((LCD_WIDTH - 1) as u32, true),
        s::GET_MAX_SCR_Y => ((LCD_HEIGHT - 1) as u32, true),
        s::SET_TRANSPARENT_COLOR => {
            let prev = st.lcd.transparent_color;
            st.lcd.transparent_color = a0;
            (prev, true)
        }
        s::GET_TRANSPARENT_COLOR => (st.lcd.transparent_color, true),
        s::RGB_SET_BK_COLOR => {
            let prev = st.lcd.bk_color;
            st.lcd.bk_color = a0;
            (prev, true)
        }
        s::RGB_SET_COLOR => {
            let prev = st.lcd.fg_color;
            st.lcd.fg_color = a0;
            (prev, true)
        }
        s::RGB_GET_BK_COLOR => (st.lcd.bk_color, true),
        s::RGB_GET_COLOR => (st.lcd.fg_color, true),
        s::SET_DRAW_AREA => {
            let left = a0 as i32;
            let top = a1 as i32;
            let mut right = a2 as i32;
            let mut bottom = a3 as i32;
            if left < 0 || top < 0 {
                return (0, true);
            }
            let (max_w, max_h) = match st.active_surface(cpu) {
                Some(surf) => (surf.width - 1, surf.height - 1),
                None => ((LCD_WIDTH - 1) as i32, (LCD_HEIGHT - 1) as i32),
            };
            if right > max_w {
                right = max_w;
            }
            if bottom > max_h {
                bottom = max_h;
            }
            if right >= left && bottom >= top {
                st.lcd.clip_left = left as i16;
                st.lcd.clip_top = top as i16;
                st.lcd.clip_right = right as i16;
                st.lcd.clip_bottom = bottom as i16;
            }
            (0, true)
        }
        s::GET_DRAW_AREA => {
            if a0 != 0 {
                cpu.bus.write16(a0, (st.lcd.clip_left as u16) as u32);
            }
            if a1 != 0 {
                cpu.bus.write16(a1, (st.lcd.clip_top as u16) as u32);
            }
            if a2 != 0 {
                cpu.bus.write16(a2, (st.lcd.clip_right as u16) as u32);
            }
            if a3 != 0 {
                cpu.bus.write16(a3, (st.lcd.clip_bottom as u16) as u32);
            }
            (0, true)
        }
        s::GET_PIXEL => {
            let x = (a0 as i16) as i32;
            let y = (a1 as i16) as i32;
            let Some(surf) = st.active_surface(cpu) else {
                return (0, true);
            };
            if x < 0 || x >= surf.width || y < 0 || y >= surf.height {
                return (0, true);
            }
            let off = (surf.pixels_va - cpu.bus.base) as usize
                + (y as usize) * (surf.stride_bytes as usize)
                + (x as usize) * 4;
            let ram = &cpu.bus.ram;
            let px = u32::from_le_bytes([ram[off], ram[off + 1], ram[off + 2], ram[off + 3]]);
            (px & 0x00ff_ffff, true)
        }
        s::SET_PIXEL => {
            let x = (a0 as i16) as i32;
            let y = (a1 as i16) as i32;
            let out = 0xff00_0000 | (a2 & 0x00ff_ffff);
            if let Some(surf) = st.active_surface(cpu) {
                if x >= (st.lcd.clip_left as i32)
                    && x <= (st.lcd.clip_right as i32)
                    && y >= (st.lcd.clip_top as i32)
                    && y <= (st.lcd.clip_bottom as i32)
                    && x >= 0
                    && x < surf.width
                    && y >= 0
                    && y < surf.height
                {
                    let off = (surf.pixels_va - cpu.bus.base) as usize
                        + (y as usize) * (surf.stride_bytes as usize)
                        + (x as usize) * 4;
                    cpu.bus.ram[off..off + 4].copy_from_slice(&out.to_le_bytes());
                }
            }
            (out, true)
        }
        s::CLEAR_SCREEN => {
            if let Some(surf) = st.active_surface(cpu) {
                let color = if (a0 as i32) == 0 { st.lcd.bk_color } else { st.lcd.fg_color };
                let lcd_copy = st.lcd.clone();
                lcd_fill_rect(
                    cpu,
                    &lcd_copy,
                    surf,
                    lcd_copy.clip_left as i32,
                    lcd_copy.clip_top as i32,
                    lcd_copy.clip_right as i32,
                    lcd_copy.clip_bottom as i32,
                    color,
                );
            }
            (0, true)
        }
        s::CLEAR_SET_AREA => {
            let use_fg = arg(cpu, sp, 4) as i32;
            if let Some(surf) = st.active_surface(cpu) {
                let color = if use_fg == 0 { st.lcd.bk_color } else { st.lcd.fg_color };
                let lcd_copy = st.lcd.clone();
                lcd_fill_rect(
                    cpu,
                    &lcd_copy,
                    surf,
                    (a0 as i16) as i32,
                    (a1 as i16) as i32,
                    (a2 as i16) as i32,
                    (a3 as i16) as i32,
                    color,
                );
            }
            (0, true)
        }
        s::FILL_RECT => {
            let color = arg(cpu, sp, 4);
            if let Some(surf) = st.active_surface(cpu) {
                let lcd_copy = st.lcd.clone();
                lcd_fill_rect(
                    cpu,
                    &lcd_copy,
                    surf,
                    (a0 as i16) as i32,
                    (a1 as i16) as i32,
                    (a2 as i16) as i32,
                    (a3 as i16) as i32,
                    color,
                );
            }
            (0, true)
        }
        s::FILLRECT_RAW => {
            let y1 = (arg(cpu, sp, 4) as i16) as i32;
            let color = arg(cpu, sp, 5);
            let target_surf = if a0 != 0 {
                st.ensure_lcd(cpu);
                st.resolve_surface(cpu, a0)
            } else {
                st.active_surface(cpu)
            };
            if let Some(surf) = target_surf {
                let lcd_copy = st.lcd.clone();
                lcd_fill_rect(
                    cpu,
                    &lcd_copy,
                    surf,
                    (a1 as i16) as i32,
                    (a2 as i16) as i32,
                    (a3 as i16) as i32,
                    y1,
                    color,
                );
            }
            (0, true)
        }
        s::BIT_BLT => {
            if !st.ensure_lcd(cpu) {
                return (0, true);
            }
            let dx = (a1 as i16) as i32;
            let dy = (a2 as i16) as i32;
            let w = (a3 as i16) as i32;
            let h = (arg(cpu, sp, 4) as i16) as i32;
            let src_vp = arg(cpu, sp, 5);
            let sx = (arg(cpu, sp, 6) as i16) as i32;
            let sy = (arg(cpu, sp, 7) as i16) as i32;
            let rop = arg(cpu, sp, 8) as i32;
            if let (Some(dst), Some(src)) = (
                st.resolve_surface(cpu, a0),
                st.resolve_surface(cpu, src_vp),
            ) {
                lcd_blit_surface(cpu, st.lcd.transparent_color, dst, dx, dy, w, h, src, sx, sy, rop);
            }
            (0, true)
        }

        // ---- timers -------------------------------------------------------
        s::SET_TIMER1_HANDLER => {
            st.timer1_handler = a0;
            (0, true)
        }
        s::GET_TIMER1_HANDLER => (st.timer1_handler, true),

        // ---- heap ---------------------------------------------------------
        s::LMALLOC | s::ALLOC_BLOCK | s::LCALLOC => {
            let size = match number {
                s::LCALLOC => a0.saturating_mul(a1.max(1)),
                _ => a0,
            };
            match st.alloc(cpu, size) {
                Some(addr) => {
                    st.last_error = OS_ERR_OK;
                    (addr, true)
                }
                None => {
                    st.last_error = OS_ERR_NO_MEMORY;
                    (0, true)
                }
            }
        }
        s::LREALLOC => {
            // realloc(NULL, n) behaves like malloc(n); a shrink keeps its place.
            let old_size = st.heap.size(a0).unwrap_or(0);
            if a0 != 0 && a1 <= old_size {
                return (a0, true);
            }
            let Some(new_addr) = st.alloc(cpu, a1) else {
                st.last_error = OS_ERR_NO_MEMORY;
                return (0, true);
            };
            for off in (0..old_size).step_by(4) {
                let v = cpu.bus.read32(a0 + off);
                cpu.bus.write32(new_addr + off, v);
            }
            st.heap.free(a0);
            st.last_error = OS_ERR_OK;
            (new_addr, true)
        }
        s::LFREE => {
            st.heap.free(a0);
            // `_lfree` returns the pointer it was given (primeu2 does the same).
            (a0, true)
        }
        s::GET_EVENT => {
            let clock = clock_ms(cpu);
            let packet = match take_queued_input()
                .or_else(|| st.take_indicator_if_due(st.slept_ms + clock))
            {
                Some(packet) => packet,
                // Idle: block until input arrives or the next 1 Hz heartbeat is
                // due. A caller that cannot block gets an INVALID packet.
                None => {
                    let next = st.next_indicator_ms.saturating_sub(st.slept_ms + clock);
                    if cpu.wait.park(clock, next) {
                        return (0, true);
                    }
                    UiEventPacket::zeroed(0)
                }
            };
            write_guest_bytes(cpu, a0, &packet.bytes);
            (0, true)
        }
        s::SET_EVENT_TYPE => (std::mem::replace(&mut st.event_mask, a0), true),
        s::GET_EVENT_TYPE => (st.event_mask, true),

        // ---- time ---------------------------------------------------------
        s::GET_SYS_TIME => {
            if a0 == 0 {
                return (0, true);
            }
            // Deterministic virtual clock, driven by the feed's identity: the
            // pinned start instant plus one millisecond per 1000 executed
            // instructions plus everything spent in OSSleep. Never the host
            // clock — the same feed gives the same answers on every host.
            let epoch_ms = st.settings.rtc_epoch_secs as u64 * 1000
                + st.slept_ms
                + clock_ms(cpu);
            let fields = system_time_fields(epoch_ms);
            // `SystemTime` is eight consecutive u16 fields
            // (refs/primeshim/src/system_shim.c:282): a 2-byte stride. Writing
            // them at a 4-byte stride used to hand the firmware a garbage
            // month (0x345f) and a 12,328-word walk of unmapped MMIO.
            for (i, v) in fields.iter().enumerate() {
                cpu.bus.write16(a0 + 2 * i as u32, *v as u32);
            }
            (a0, true)
        }
        s::GET_LANGUAGE_TYPE => (1, true), // English

        // ---- machine identity: what GetMasterIDInfo answers ---------------
        s::GET_MASTER_ID_INFO => {
            // The 172-byte packed block both references define: zeroed, then
            // the version string at +0x28, the serial as a string at +0x3a,
            // and u16 1s at +0x6e/+0x70; the call returns 0
            // (refs/primeshim/src/system_shim.c:792 — same offsets in
            // refs/primeu2/PrimU/svc_devices.cpp:74, which returns the pointer
            // instead; we follow PrimeShim, the shim that hosted the firmware).
            // The references hardcode a fabricated serial; ours is the feed's,
            // so a feed edit changes the identity a replay reproduces.
            if a0 == 0 {
                return (0, true);
            }
            for off in (0..MASTER_ID_SIZE).step_by(4) {
                cpu.bus.write32(a0 + off, 0);
            }
            write_cstr(cpu, a0 + MASTER_ID_VERSION_AT, MASTER_ID_VERSION, 16);
            write_cstr(cpu, a0 + MASTER_ID_SERIAL_AT, &st.settings.serial.to_string(), 16);
            cpu.bus.write16(a0 + 0x6e, 1);
            cpu.bus.write16(a0 + 0x70, 1);
            (0, true)
        }

        // ---- filesystem-adjacent path queries -----------------------------
        s::GET_CURRENT_PATH_A => {
            // The path of the running *program*, not a directory: the firmware
            // opens its resource container (fonts, strings, bitmaps) only when
            // this starts with `\\.\` (0x3061530c).
            let addr = st.cstr(cpu, 0x119, "\\\\.\\ARMFIR.ROM");
            (addr, true)
        }

        // ---- drive state: the attached workspace ---------------------------
        s::FS_GET_DISK_ROOM_STATE => {
            // FSGetDiskRoomState(unk0, info): the free-space u32 lands at
            // info+52 and the call returns 0 (refs/primeshim/src/system_shim.c:862;
            // refs/primeu2/PrimU/svc_system.cpp:1987 writes 0xffff_ffff there).
            // The references report host state — statvfs free bytes, or the
            // "unknown" marker — neither reproducible, so the answer is the
            // attached workspace's own measurement, and 0 when no tree is
            // attached: a census boot attaches nothing and must not panic.
            if a1 != 0 {
                let drive = st
                    .settings
                    .current_path
                    .as_bytes()
                    .first()
                    .copied()
                    .unwrap_or(b'A');
                let free =
                    WORKSPACE.with(|cell| cell.borrow().as_ref().map_or(0, |vfs| vfs.free_space(drive)));
                cpu.bus.write32(a1 + 52, free);
            }
            (0, true)
        }
        s::WMKDIR => {
            // _wmkdir(wide path): create one directory level in the attached
            // workspace, so the OS's own directory writes survive within the
            // boot. The references map the VM name onto the host and mkdir
            // there (refs/primeshim/src/filesystem.c:1007 → :825, which also
            // creates parents; refs/primeu2/PrimU/svc_filesystem.cpp:144); we
            // create in the in-RAM tree — DOS one level, as `Vfs::mkdir`
            // defines — and answer PrimeShim's 0 on success, -1 on failure.
            // No tree attached: failure, not a panic.
            let path = read_utf16(cpu, a0, DOS_PATHNAME_MAX);
            let created = WORKSPACE.with(|cell| {
                let mut ws = cell.borrow_mut();
                ws.as_mut().map_or(false, |vfs| vfs.mkdir(&path))
            });
            (if created { 0 } else { u32::MAX }, true)
        }

        // ---- boot-path services, found by measurement ----------------------
        s::WRITE_COM_DEBUG_MSG => {
            // The shim'ed firmware's debug printf: no console in the HLE, but
            // keeping the format string makes the boot log inspectable.
            let msg = read_cstr(cpu, a0, 128);
            if !msg.is_empty() {
                if st.debug_log.len() == 8 {
                    st.debug_log.remove(0);
                }
                st.debug_log.push(msg);
            }
            (0, true)
        }
        s::LOAD_LIBRARY_A => {
            let path = read_cstr(cpu, a0, DOS_PATHNAME_MAX);
            // PrimeShim hands out a magic module handle for its own SDKLIB
            // image and 0 for everything else (system_shim.c).
            if normalise_path(&path) == "SDKLIB.DLL" {
                (SDKLIB_MODULE, true)
            } else {
                (0, true)
            }
        }
        s::GET_MODULE_FILE_NAME_A => {
            if a0 == SDKLIB_MODULE {
                write_cstr(cpu, a1, "A:\\WINDOW\\SYSTEM\\SDKLIB.DLL", a2 as usize);
            } else if a1 != 0 && a2 != 0 {
                write_cstr(cpu, a1, "", a2 as usize);
            }
            (0, true)
        }
        s::FIND_RESOURCE_W => {
            // `_FindResourceW(module, name, type)` looks up a resource inside a
            // loaded PE. Our image table carries no bytes, so nothing is found
            // and the caller must fall back — the same answer PrimeShim gives
            // (its stub returns 0).
            (0, true)
        }
        s::FREE_LIBRARY => {
            // Unloading the magic SDKLIB handle always succeeds; the table is
            // owned by the service layer and stays valid for the whole boot.
            if a0 == SDKLIB_MODULE || a0 == 0 {
                st.last_error = OS_ERR_OK;
                (1, true)
            } else {
                st.last_error = OS_ERR_INVALID_HANDLE;
                (0, true)
            }
        }
        s::GET_APPLICATION_HEAD_INFO_A => {
            // loader_applet_info_t (0x84 bytes, rom_magic at +0). There is no
            // applet ROM spec to describe, so report "empty" rather than stale
            // RAM, and let the caller's error path run.
            if a1 != 0 {
                for off in (0..APPLET_INFO_SIZE).step_by(4) {
                    cpu.bus.write32(a1 + off, 0);
                }
            }
            (0, true)
        }
        s::PROGRAM_IS_RUNNING_A => {
            // A 152-byte process descriptor: +0x58 = "is running", +0x70 = the
            // stream of the running program's data file (system_shim.c).
            let path = read_cstr(cpu, a0, DOS_PATHNAME_MAX);
            if path.is_empty() {
                return (0, true);
            }
            if st.process_desc == 0 {
                match st.alloc(cpu, PROCESS_DESC_SIZE) {
                    Some(addr) => st.process_desc = addr,
                    None => return (0, true),
                }
                cpu.bus.write32(st.process_desc + 0x58, 1);
                let datfile = st.open_file(cpu, "A:\\DUMMY.DAT");
                cpu.bus.write32(st.process_desc + 0x70, datfile);
            }
            (st.process_desc, true)
        }
        s::AFN_SPLIT => {
            let path = read_cstr(cpu, a0, DOS_PATHNAME_MAX + 1);
            let drive = arg(cpu, sp, 1);
            let dirname = arg(cpu, sp, 2);
            let basename = arg(cpu, sp, 3);
            let suffix = arg(cpu, sp, 4);
            (afn_split(cpu, &path, drive, dirname, basename, suffix), true)
        }
        s::AFN_MERGE => {
            let drive = read_cstr(cpu, a1, 8);
            let dirname = read_cstr(cpu, a2, DOS_DIRNAME_MAX);
            let basename = read_cstr(cpu, a3, DOS_BASENAME_MAX);
            let suffix_ptr = arg(cpu, sp, 4);
            let suffix = read_cstr(cpu, suffix_ptr, DOS_SUFFIX_MAX);
            (afn_merge(cpu, a0, &drive, &dirname, &basename, &suffix), true)
        }
        s::AGETCURDIR => {
            let n = write_cstr(cpu, a0, "A:\\", a1 as usize);
            (n as u32, true)
        }
        s::OPEN_FILE => {
            let path = read_cstr(cpu, a0, DOS_PATHNAME_MAX + 1);
            let handle = st.open_file(cpu, &path);
            if handle == 0 {
                st.last_error = OS_ERR_FILE_NOT_FOUND;
            }
            (handle, true)
        }
        s::CLOSE_FILE => {
            // _CloseFile (refs/primeshim/src/filesystem.c:1548) fcloses and
            // answers 0; this layer answers 1 for a handle it held (the
            // divergence the state table records) and 0 for anyone else's.
            (st.close_file(a0) as u32, true)
        }
        s::FILESIZE => match st.streams.iter().find(|f| f.handle == a0) {
            Some(f) => (with_vfs(0, |vfs| vfs.file(&f.path).map_or(0, |b| b.len() as u32)), true),
            None => (st.file_size(cpu, a0), true),
        },

        // ---- the resource container: files within `A:\dummy.DAT` ------------
        s::FILE_SIZE => (st.file_size(cpu, a0), true),
        s::FSEEK_FILE => {
            if st.file_bytes(a0).is_none() {
                return (u32::MAX, true);
            }
            let len = cpu.bus.read32(a0 + descriptor::LEN);
            let from = match a2 {
                0 => 0,
                1 => cpu.bus.read32(a0 + descriptor::POS),
                2 => len,
                _ => return (u32::MAX, true),
            };
            match from.checked_add_signed(a1 as i32) {
                Some(pos) if pos <= len => {
                    cpu.bus.write32(a0 + descriptor::POS, pos);
                    (0, true)
                }
                _ => (u32::MAX, true),
            }
        }
        s::OPEN_SUB_FILE => {
            // (parent, offset, size): a handle on that slice of the parent. It
            // outlives the parent, which the firmware closes straight away.
            let Some(bytes) = st.file_bytes(a0) else {
                return (0, true);
            };
            if a1.saturating_add(a2) > cpu.bus.read32(a0 + descriptor::LEN) {
                return (0, true);
            }
            let base = cpu.bus.read32(a0 + descriptor::BASE).wrapping_add(a1);
            (st.open_window(cpu, bytes, a0, base, a2), true)
        }

        // ---- stdio streams ------------------------------------------------
        s::WFOPEN => {
            let path = read_utf16(cpu, a0, DOS_PATHNAME_MAX);
            let mode = read_utf16(cpu, a1, 8);
            match Stream::open(&path, &mode, st.next_stream) {
                Some(stream) => {
                    st.next_stream += 1;
                    let handle = stream.handle;
                    st.streams.push(stream);
                    st.last_error = OS_ERR_OK;
                    (handle, true)
                }
                None => {
                    st.last_error = OS_ERR_FILE_NOT_FOUND;
                    (0, true)
                }
            }
        }
        // fread/fwrite(ptr, size, count, stream) → whole items transferred.
        s::FREAD | s::FWRITE => {
            let Some(f) = st.streams.iter_mut().find(|f| f.handle == a3) else {
                return (0, true);
            };
            let off = a0.wrapping_sub(cpu.bus.base) as usize;
            let len = (a1 as usize).saturating_mul(a2 as usize);
            let Some(guest) = cpu.bus.ram.get_mut(off..off.saturating_add(len)) else {
                return (0, true);
            };
            let done = if number == s::FREAD { f.read(guest) } else { f.write(guest) };
            (done.checked_div(a1 as usize).unwrap_or(0) as u32, true)
        }
        s::FSEEK => {
            let moved = st.streams.iter_mut().find(|f| f.handle == a0).and_then(|f| f.seek(a1 as i32, a2));
            (if moved.is_some() { 0 } else { u32::MAX }, true)
        }
        s::FTELL => {
            (st.streams.iter().find(|f| f.handle == a0).map_or(u32::MAX, |f| f.pos as u32), true)
        }
        s::FCLOSE => {
            let held = st.streams.len();
            st.streams.retain(|f| f.handle != a0);
            (if st.streams.len() < held { 0 } else { u32::MAX }, true)
        }
        // Writes reach the VFS at once; there is nothing to flush.
        s::FFLUSHALL => (0, true),
        s::WREMOVE => {
            let path = read_utf16(cpu, a0, DOS_PATHNAME_MAX);
            (with_vfs(false, |vfs| vfs.remove(&path)) as u32, true)
        }
        s::WRENAME => {
            let from = read_utf16(cpu, a0, DOS_PATHNAME_MAX);
            let to = read_utf16(cpu, a1, DOS_PATHNAME_MAX);
            (if with_vfs(false, |vfs| vfs.rename(&from, &to)) { 0 } else { u32::MAX }, true)
        }
        s::WRMDIR => {
            let path = read_utf16(cpu, a0, DOS_PATHNAME_MAX);
            (if with_vfs(false, |vfs| vfs.rmdir(&path)) { 0 } else { u32::MAX }, true)
        }
        // The firmware only ever uses absolute paths, so there is no current
        // directory to track; the answer is whether the target exists.
        s::WCHDIR => {
            let path = read_utf16(cpu, a0, DOS_PATHNAME_MAX);
            (if with_vfs(false, |vfs| vfs.is_dir(&path)) { 0 } else { u32::MAX }, true)
        }
        s::GET_PROFILE_STRING => {
            // (section, key, default, out, size, file) → characters copied.
            let section = read_cstr(cpu, a0, 64);
            let key = read_cstr(cpu, a1, 64);
            let size = arg(cpu, sp, 4) as usize;
            let file = arg(cpu, sp, 5);
            let file = read_cstr(cpu, file, DOS_PATHNAME_MAX);
            let value = with_vfs(None, |vfs| {
                ini_get(&String::from_utf8_lossy(vfs.file(&file)?), &section, &key)
            });
            let mut value = match value {
                Some(value) => value,
                None => read_cstr(cpu, a2, 1024),
            };
            value.truncate(size.saturating_sub(1));
            if a3 == 0 || size == 0 {
                return (0, true);
            }
            write_cstr(cpu, a3, &value, size);
            (value.len() as u32, true)
        }
        s::WRITE_PROFILE_STRING => {
            // (section, key, value, file); a NULL value deletes the key.
            let section = read_cstr(cpu, a0, 64);
            let key = read_cstr(cpu, a1, 64);
            let value = (a2 != 0).then(|| read_cstr(cpu, a2, 1024));
            let file = read_cstr(cpu, a3, DOS_PATHNAME_MAX);
            let written = !section.is_empty()
                && !key.is_empty()
                && with_vfs(false, |vfs| {
                    let old = vfs.file(&file).map(|b| String::from_utf8_lossy(b).into_owned());
                    let new = ini_set(&old.unwrap_or_default(), &section, &key, value.as_deref());
                    if !vfs.create(&file) {
                        return false;
                    }
                    vfs.file_mut(&file).map(|b| *b = new.into_bytes()).is_some()
                });
            (written as u32, true)
        }

        // ---- power --------------------------------------------------------
        // The machine is off until the user touches it: the caller sleeps until
        // input is queued, which its resumed event thread then reads.
        s::SYS_POWER_OFF => {
            if INPUT_QUEUE.with(|q| q.borrow().is_empty()) {
                cpu.wait.park(0, crate::sched::FOREVER);
            }
            (0, true)
        }
        s::SET_AUTO_POWER_OFF | s::SET_SYSTEM_VARIABLE | s::BATTERY_LOW_CHECK => (0, true),
        s::READ_FILE => {
            // _ReadFile(stream, ptr, size) — refs/primeshim/src/filesystem.c:1586:
            // copy from the current position, advance it, answer the bytes
            // read (0 at EOF). Workspace-backed files carry real bytes;
            // built-in table entries are empty, so they still answer EOF at
            // once — the answer this arm always gave.
            if a1 == 0 {
                return (0, true); // the reference refuses a NULL buffer
            }
            let Some(bytes) = st.file_bytes(a0) else {
                return (0, true);
            };
            let pos = cpu.bus.read32(a0 + descriptor::POS);
            let want = a2.min(cpu.bus.read32(a0 + descriptor::LEN).saturating_sub(pos));
            let start = cpu.bus.read32(a0 + descriptor::BASE).wrapping_add(pos) as usize;
            // The window is guest-writable, so it may point past the file.
            let rest = bytes.get(start..).unwrap_or_default();
            let n = rest.len().min(want as usize);
            for (addr, byte) in (a1..).zip(&rest[..n]) {
                cpu.bus.write8(addr, *byte as u32);
            }
            cpu.bus.write32(a0 + descriptor::POS, pos + n as u32);
            (n as u32, true)
        }
        s::CREATE_FILE => {
            // SDKLIB_CreateFile(name) — refs/primeshim/src/system_shim.c:1016:
            // open the named stream and hand back a handle. The reference
            // opens a device; we open the attached workspace's file, which is
            // primeu2's regular-file CreateFile path
            // (refs/primeu2/PrimU/svc_devices.cpp:392). An absent file — or
            // no workspace at all — answers 0, this layer's invalid-handle
            // convention (primeu2 answers INVALID_HANDLE_VALUE there), and
            // also what this number answered before it was implemented, so a
            // no-workspace boot is unchanged.
            let path = read_cstr(cpu, a0, DOS_PATHNAME_MAX);
            if path.is_empty() {
                st.last_error = OS_ERR_FILE_NOT_FOUND;
                return (0, true);
            }
            // The `\\?\` kernel devices resolve before the workspace lookup:
            // the boot's CreateFile calls are all device names (the audit's
            // §3.2 side-discovery 3), and the device handle — primeu2's
            // domain, fresh per open, access ignored
            // (refs/primeu2/PrimU/svc_devices.cpp:394-411) — is what makes
            // the later DeviceIoControl and CloseHandle calls resolvable.
            if let Some(kind) = classify_device(&path) {
                let handle = st.next_device_handle;
                st.next_device_handle = st.next_device_handle.wrapping_add(1);
                st.device_handles.push((handle, kind));
                st.last_error = OS_ERR_OK;
                return (handle, true);
            }
            let Some(bytes) = with_vfs(None, |vfs| vfs.resolve(&path)) else {
                st.last_error = OS_ERR_FILE_NOT_FOUND;
                return (0, true);
            };
            let len = bytes.len() as u32;
            st.last_error = OS_ERR_OK;
            (st.open_window(cpu, bytes.into(), 0, 0, len), true)
        }
        s::DEVICE_IO_CONTROL => {
            // SDKLIB_DeviceIoControl(handle, request, input, input_size,
            // output, output_size, result, overlapped) — the 8-argument
            // shape both references bind (refs/primeshim/src/system_shim.c:1022-1038,
            // refs/primeu2/PrimU/svc_devices.cpp:630-634). The handle resolves to
            // its device kind and the answer table does the rest; an
            // unresolvable handle is the one error both references answer
            // with 0 (primeu2's "Invalid handle" at :638-642, primeshim's
            // EBADF at device.c:161-164), reported through `st.last_error`.
            let out = arg(cpu, sp, 4);
            let out_size = arg(cpu, sp, 5);
            let retlen = arg(cpu, sp, 6);
            // A negative output size (an i32 in the reference's signature) is
            // primeshim's EINVAL error — `*result = 0`, return 0
            // (refs/primeshim/src/system_shim.c:1027-1032) — and the guard
            // this layer needs anyway: read as u32 it is gigabytes, and the
            // zero-fill would eat them.
            if (out_size as i32) < 0 {
                st.last_error = OS_ERR_INVALID_PARAM;
                if retlen != 0 {
                    cpu.bus.write32(retlen, 0);
                }
                return (0, true);
            }
            let kind = match st.device_handles.iter().find(|(h, _)| *h == a0) {
                Some(&(_, kind)) => kind,
                None => {
                    st.last_error = OS_ERR_INVALID_HANDLE;
                    if retlen != 0 {
                        cpu.bus.write32(retlen, 0);
                    }
                    return (0, true);
                }
            };
            let (value, written) =
                device_io_control(st, cpu, kind, a1, (a2, a3), out, out_size);
            if retlen != 0 {
                cpu.bus.write32(retlen, written);
            }
            (value, true)
        }
        s::CLOSE_HANDLE => {
            // SDKLIB_CloseHandle(handle) — the references disagree and
            // primeu2's shape is the implemented one (the plan's ruling): 1
            // for a handle it held, 0 for anything else
            // (refs/primeu2/PrimU/svc_devices.cpp:1171-1193, which also
            // treats 0 and INVALID_HANDLE_VALUE as invalid before the
            // lookup). PrimeShim routes to device_close
            // (refs/primeshim/src/system_shim.c:1040-1043), whose
            // device.c:182-207 answers the same 1/0 by slot membership —
            // the audit's row 12 note ("0 or -1") reads the errno, not the
            // return. Brief 2's caller disassembly may flip this.
            if a0 == 0 || a0 == u32::MAX {
                return (0, true);
            }
            if let Some(pos) = st.device_handles.iter().position(|(h, _)| *h == a0) {
                st.device_handles.remove(pos);
                return (1, true);
            }
            // File handles close through the existing open-file bookkeeping
            // (primeu2 keeps its file entries in the same table,
            // refs/primeu2/PrimU/svc_devices.cpp:1185-1191); this layer's
            // `_CloseFile` arm keeps the same 1/0 answers.
            (st.close_file(a0) as u32, true)
        }

        // ---- directory enumeration over the attached workspace -----------
        s::FIND_FIRST => {
            // _wfindfirst(const UTF16 *fnmatch, find_context_t *ctx,
            //             int attrib_mask) — refs/primeshim/src/filesystem.c:1023:
            // the pattern is UTF-16, the context is 0x28 bytes, and the answer
            // is the _afindnext contract (0 on a match, -1 when there is
            // none, refs/primeshim/src/filesystem.c:983).
            if a1 == 0 {
                return (u32::MAX, true);
            }
            // Read the pattern before touching the context: a caller may pass
            // buffers that alias (the plan's own find test does), and inputs
            // are consumed before outputs are initialised. The reference
            // memsets first (filesystem.c:863), which is only safe because its
            // pattern and context never alias.
            let pattern = read_utf16(cpu, a0, DOS_PATHNAME_MAX);
            // The memset leaves a zeroed context on every failure path, so a
            // failed find's next findnext is exhausted (index 0 = no handle).
            for off in (0..FIND_CONTEXT_SIZE).step_by(4) {
                cpu.bus.write32(a1 + off, 0);
            }
            // Split the last component off as the pattern
            // (refs/primeshim/src/filesystem.c:869-881). A bare pattern is
            // looked up in the current directory, which this layer always
            // answers as A:\ (AGETCURDIR's pinned answer).
            let (dir, pat) = match pattern.rfind(['\\', '/']) {
                Some(i) => (pattern[..=i].to_string(), pattern[i + 1..].to_string()),
                None => ("A:\\".to_string(), pattern),
            };
            // No workspace attached: the error contract, never the host
            // (the census boots hit this arm with no workspace attached).
            let entries = WORKSPACE.with(|cell| {
                cell.borrow()
                    .as_ref()
                    .map(|vfs| vfs.list_named(&dir, &pat))
                    .unwrap_or_default()
            });
            // A missing directory, a file where a directory was asked for, or
            // a pattern that matches nothing: no handle is created, and the
            // caller sees the reference's "no more files" (-1).
            if entries.is_empty() {
                return (u32::MAX, true);
            }
            if st.find_handles.len() >= FIND_HANDLE_CAP {
                return (u32::MAX, true);
            }
            // One guest scratch block per handle, carved into the three name
            // buffers; it is rewritten (never re-grown) on every match.
            let block = match st.alloc(cpu, FIND_SFN_BYTES + 2 * FIND_LFN_BYTES) {
                Some(addr) => addr,
                None => return (u32::MAX, true),
            };
            // The handle's id: monotonic per boot, so `_findclose` can free a
            // slot without renumbering the survivors (primeu2's
            // `g_next_find_handle`, refs/primeu2/PrimU/svc_filesystem.cpp:510,651).
            let slot = st.next_find_slot;
            st.next_find_slot = st.next_find_slot.wrapping_add(1);
            st.find_handles.push(FindHandle {
                slot,
                entries,
                next: 0,
                dir,
                sfn_buf: block,
                lfn_buf: block + FIND_SFN_BYTES,
                alt_buf: block + FIND_SFN_BYTES + FIND_LFN_BYTES,
                attrib_mask: a2,
            });
            // The opaque field (unk0, where the reference keeps its DIR*)
            // holds the handle's id: 1-based, because 0 is what a fresh
            // context holds after the memset above.
            cpu.bus.write32(a1 + 0x00, slot);
            let handle = st.find_handles.last_mut().expect("just pushed");
            fill_find_match(cpu, a1, handle);
            handle.next = 1;
            (0, true)
        }
        s::FIND_NEXT => {
            // _wfindnext(find_context_t *ctx) — refs/primeshim/src/filesystem.c:1031:
            // interchangeable with _afindnext, advancing by the emulator-side
            // index and answering 0 on a match, -1 when exhausted
            // (refs/primeshim/src/filesystem.c:983).
            if a0 == 0 {
                return (u32::MAX, true);
            }
            let id = cpu.bus.read32(a0 + 0x00);
            let handle = match st.find_handles.iter().position(|h| h.slot == id) {
                // `position` only answers inside the vec, so the index is in
                // range by construction.
                Some(pos) => &mut st.find_handles[pos],
                None => return (u32::MAX, true),
            };
            if handle.next >= handle.entries.len() {
                return (u32::MAX, true);
            }
            fill_find_match(cpu, a0, handle);
            handle.next += 1;
            (0, true)
        }
        s::FIND_CLOSE => {
            // _findclose(find_context_t *ctx) — refs/primeshim/src/filesystem.c:1047:
            // a NULL ctx is the one error (-1, :1049-1051); anything else
            // frees the slot the context's opaque word names, zeroes the
            // 0x28-byte context (:1064) and answers 0 (:1065). PrimeU2 agrees
            // on both answers (refs/primeu2/PrimU/svc_filesystem.cpp:803-808) and
            // closes by the same opaque word (:745-766); it zeroes only the
            // context's pointer words (:761-764) where primeshim zeroes all
            // 0x28 bytes — the full zero is the superset kept here, and an
            // unknown id (0, stale, or another boot's) is the same no-op
            // success in both, freeing nothing.
            if a0 == 0 {
                return (u32::MAX, true);
            }
            let id = cpu.bus.read32(a0 + 0x00);
            if let Some(pos) = st.find_handles.iter().position(|h| h.slot == id) {
                st.find_handles.remove(pos);
            }
            for off in (0..FIND_CONTEXT_SIZE).step_by(4) {
                cpu.bus.write32(a0 + off, 0);
            }
            (0, true)
        }

        _ => (0, false),
    }
}

// ---------------------------------------------------------------------------
// Service state table (the census's provenance)
// ---------------------------------------------------------------------------

/// Provenance of service `number`: one arm per number `invoke` implements,
/// each citing the reference that defines the behaviour — or, for
/// [`ServiceState::Invented`], the reference that defines the slot our answer
/// fills. Every other number (including ones the firmware reaches, like
/// `__wfopen` `0x1026f` — 74 calls, first at `0x307fd9e8` on this fixture —
/// and the rest of the gate's wall list) falls to `Unimplemented`, which is
/// exactly the wall list the parity gate counts. `refs/primeshim` and
/// `refs/primeu2` are read-only evidence; a difference between our behaviour
/// and theirs is recorded here, never patched away in the clone.
pub fn state(number: u32) -> ServiceState {
    use ServiceState::*;
    match number {
        // ---- threads: thread_t descriptors (refs/primeu2/PrimU/svc_thread.cpp)
        s::OS_CREATE_THREAD => Ported { reference: "refs/primeu2/PrimU/svc_thread.cpp:75 (thread_t descriptor, magic 0x100)" },
        s::OS_TERMINATE_THREAD => Ported { reference: "refs/primeu2/PrimU/svc_thread.cpp:133 (exit code at +0x0c)" },
        s::OS_SET_THREAD_PRIORITY => Ported { reference: "refs/primeu2/PrimU/svc_thread.cpp:185 (slot at +0x22, true/false)" },
        s::OS_GET_THREAD_PRIORITY => Ported { reference: "refs/primeu2/PrimU/svc_thread.cpp:171" },
        s::OS_SUSPEND_THREAD => Ported { reference: "refs/primeu2/PrimU/svc_thread.cpp:205 (flags at +0x20, true/false)" },
        s::OS_RESUME_THREAD => Ported { reference: "refs/primeu2/PrimU/svc_thread.cpp:225" },
        s::OS_WAKEUP_THREAD => Ported { reference: "refs/primeu2/PrimU/svc_thread.cpp:245 (ends the thread's sleep early)" },
        s::OS_EXIT_THREAD => Ported { reference: "refs/primeu2/PrimU/svc_thread.cpp:155 (the scheduler retires the calling thread)" },
        s::OS_SLEEP => Ported { reference: "refs/primeshim/src/system_shim.c:272 (blocks the calling guest thread in virtual time)" },

        // ---- semaphores
        s::OS_CREATE_SEMAPHORE => Ported { reference: "refs/primeu2/PrimU/svc_thread.cpp:305 (descriptor, magic 0x200, counter at +0x08)" },
        s::OS_WAIT_SEMAPHORE => Ported { reference: "refs/primeu2/PrimU/svc_thread.cpp:328 (blocks up to the timeout; wait_result_t)" },
        s::OS_RELEASE_SEMAPHORE => Ported { reference: "refs/primeu2/PrimU/svc_thread.cpp:343" },
        s::OS_CLOSE_SEMAPHORE => Ported { reference: "refs/primeu2/PrimU/svc_thread.cpp:358" },

        // ---- events
        s::OS_CREATE_EVENT => Ported { reference: "refs/primeu2/PrimU/svc_thread.cpp:382 (descriptor, magic 0x201, flag +0x04, latch +0x08)" },
        s::OS_WAIT_EVENT => Ported { reference: "refs/primeshim/src/system_shim.c:555-624 (blocks up to the timeout, auto-reset unless latched; wait_result_t)" },
        s::OS_SET_EVENT => Ported { reference: "refs/primeu2/PrimU/svc_thread.cpp:433" },
        s::OS_RESET_EVENT => Ported { reference: "refs/primeu2/PrimU/svc_thread.cpp:452" },
        s::OS_CLOSE_EVENT => Ported { reference: "refs/primeu2/PrimU/svc_thread.cpp:471" },

        // ---- critical sections
        s::OS_INIT_CRITICAL => Ported { reference: "refs/primeu2/PrimU/svc_thread.cpp:493 (magic 0x202, count at +0x08)" },
        s::OS_ENTER_CRITICAL => Ported { reference: "refs/primeshim/src/system_shim.c:202-226 (recursive for the owner, blocks other threads)" },
        s::OS_LEAVE_CRITICAL => Ported { reference: "refs/primeu2/PrimU/svc_thread.cpp:539" },
        s::OS_DELETE_CRITICAL => Ported { reference: "refs/primeu2/PrimU/svc_thread.cpp:559 (no host object to free; the arena has no free list)" },

        // ---- error state
        s::OS_SET_LAST_ERROR => Ported { reference: "refs/primeu2/PrimU/svc_thread.cpp:279" },
        s::OS_GET_LAST_ERROR => Ported { reference: "refs/primeu2/PrimU/svc_thread.cpp:289" },

        // ---- message queues: emulator-side rings of single words
        s::OS_CREATE_MSGQUE => Invented { reference: "refs/primeu2/PrimU/svc_thread.cpp:622 (the reference keeps a host queue; no host pointer may enter guest RAM)" },
        s::OS_POST_MSGQUE => Invented { reference: "refs/primeu2/PrimU/svc_thread.cpp:648" },
        s::OS_SEND_MSGQUE => Invented { reference: "refs/primeu2/PrimU/svc_thread.cpp:669" },
        s::OS_PEEK_MSGQUE => Invented { reference: "refs/primeu2/PrimU/svc_thread.cpp:689" },
        s::OS_GET_MSGQUE => Invented { reference: "refs/primeu2/PrimU/svc_thread.cpp:709" },
        s::OS_CLOSE_MSGQUE => Invented { reference: "refs/primeu2/PrimU/svc_thread.cpp:729" },

        // ---- files, profiles, power
        s::SET_AUTO_POWER_OFF => Ported { reference: "refs/primeshim/src/syscall_stubs.c (weak return 0)" },
        s::SYS_POWER_OFF => Ported { reference: "refs/primeshim/src/system_shim.c:821 (suspends until woken; input is the only wake source here)" },
        s::BATTERY_LOW_CHECK => Ported { reference: "refs/primeshim/src/syscall_stubs.c (weak return 0: battery fine)" },
        s::SET_SYSTEM_VARIABLE => Ported { reference: "refs/primeshim/src/syscall_stubs.c:82 (weak return 0)" },
        s::FCLOSE => Ported { reference: "refs/primeshim/src/filesystem.c:1168" },
        s::FFLUSHALL => Ported { reference: "refs/primeshim/src/syscall_stubs.c (return 0; writes are immediate)" },
        s::FSEEK => Ported { reference: "refs/primeshim/src/filesystem.c:1138" },
        s::FTELL => Ported { reference: "refs/primeshim/src/filesystem.c:1158" },
        s::FREAD => Ported { reference: "refs/primeshim/src/filesystem.c:1122" },
        s::FWRITE => Ported { reference: "refs/primeshim/src/filesystem.c:1130" },
        s::GET_PROFILE_STRING => Ported { reference: "refs/primeshim/src/filesystem.c:166" },
        s::WRITE_PROFILE_STRING => Ported { reference: "refs/primeshim/src/filesystem.c:240" },
        s::WFOPEN => Ported { reference: "refs/primeshim/src/filesystem.c:1102" },
        s::WREMOVE => Ported { reference: "refs/primeshim/src/filesystem.c:1036 (true on success)" },
        s::WRENAME => Derived { evidence: "firmware/armfir-2025-15270.elf@0x30698dc0 (the caller maps 0 to success)" },
        s::WRMDIR => Ported { reference: "refs/primeshim/src/filesystem.c:1015" },
        s::WCHDIR => Ported { reference: "refs/primeshim/src/filesystem.c:999" },

        // ---- input events
        s::GET_EVENT => Ported { reference: "refs/primeshim/src/system_shim.c:697-771 (124-byte ui_event_prime_s; blocks until input or the 1 Hz INDICATOR_TIMER heartbeat, in virtual time)" },
        s::SET_EVENT_TYPE => Ported { reference: "refs/primeu2/PrimU/svc_system.cpp:638 (exchange the mask, return the old one)" },
        s::GET_EVENT_TYPE => Ported { reference: "refs/primeu2/PrimU/svc_system.cpp:642" },

        // ---- interrupts
        s::INTERRUPT_INITIALIZE => Ported { reference: "refs/primeshim/src/timer.c:162-175 (stores the callback fn and sets g_irq_enabled = true; we gate the mask to TIMER_IRQ — the reference has exactly one irq)" },
        s::INTERRUPT_ENABLE => Ported { reference: "refs/primeshim/src/timer.c:178-181 (sets g_irq_enabled = true, gated to TIMER_IRQ)" },
        s::INTERRUPT_DISABLE => Ported { reference: "refs/primeshim/src/timer.c:183-186 (clears g_irq_enabled, gated to TIMER_IRQ)" },
        s::INTERRUPT_DONE => Ported { reference: "refs/primeshim/src/timer.c:188-193 (\"In this simulation, we do nothing\")" },
        s::INTERRUPT_SET_MODE => Invented { reference: "refs/primeshim/src/syscall_stubs.c:40 (weak return 0; we answer 1 = success)" },
        s::DISABLE_AUTOSYNC => Ported { reference: "refs/primeshim/src/syscall_stubs.c:41 (weak return 0)" },
        s::ENABLE_AUTOSYNC => Ported { reference: "refs/primeshim/src/syscall_stubs.c:42 (weak return 0)" },

        // ---- vectors
        s::GETVECT => Invented { reference: "refs/primeshim/src/syscall_stubs.c:43 (weak return 0; we hand back a callable return-0 stub so a branch-through stays safe)" },
        s::SETVECT => Ported { reference: "refs/primeshim/src/syscall_stubs.c:44 (weak return 0; we also remember the handler)" },

        // ---- LCD
        s::GET_LCD_CONTRAST => Invented { reference: "refs/primeshim/src/syscall_stubs.c:45 (weak return 0; we answer the remembered contrast)" },
        s::SET_LCD_CONTRAST => Ported { reference: "refs/primeshim/src/syscall_stubs.c:46 (weak return 0; we also remember it)" },
        s::LCD_ON => Ported { reference: "refs/primeshim/src/syscall_stubs.c:47 (weak return 0; we also remember the state)" },
        s::LCD_OFF => Ported { reference: "refs/primeshim/src/syscall_stubs.c:48 (weak return 0; we also remember the state)" },
        s::CHECK_LCD_ON => Invented { reference: "refs/primeshim/src/syscall_stubs.c:49 (weak return 0; we answer the remembered on/off state)" },

        // ---- P3 LCD panes & GDI pixel path (docs/evidence/2026-12-06-p3-lcd-research-notes.md)
        s::GET_ACTIVE_LCD => Derived { evidence: "firmware/armfir-2025-15270.elf@0x306056b0-0x306056e8 (sha256 33d4c0f9f94180b03c1327e8c5668e7fe0dd14cce8a2daa859db7e9f426335f5: dereferences *r0 then reads window1_bufferstart at +0x10, x_res at +0x02, y_res at +0x04; matches refs/primeshim/src/platform/lcd_pc.c:196-202 and refs/primeu2/PrimU/LCD.cpp:187-197)" },
        s::GET_REAL_LCD => Ported { reference: "refs/primeu2/PrimU/svc_gdi.cpp:1965-1969" },
        s::SET_REAL_LCD => Ported { reference: "refs/primeu2/PrimU/svc_gdi.cpp:1971-1978" },
        s::SET_ACTIVE_LCD => Ported { reference: "refs/primeu2/PrimU/svc_gdi.cpp:1980-1997" },
        s::CREATE_VIRTUAL_LCD => Ported { reference: "refs/primeu2/PrimU/svc_gdi.cpp:1999-2051 (single contiguous GuestLCD + LCD_MAGIC + stride*h + stride block)" },
        s::DELETE_VIRTUAL_LCD => Ported { reference: "refs/primeu2/PrimU/svc_gdi.cpp:2053-2073" },
        s::SET_TO_REAL_LCD => Ported { reference: "refs/primeu2/PrimU/svc_gdi.cpp:2075-2097" },
        s::SET_TO_VIRTUAL_LCD => Ported { reference: "refs/primeu2/PrimU/svc_gdi.cpp:2099-2128" },
        s::CREATE_COMPATIBLE_LCD => Ported { reference: "refs/primeu2/PrimU/svc_gdi.cpp:2130-2160" },
        s::DELETE_LCD => Ported { reference: "refs/primeu2/PrimU/svc_gdi.cpp:2162-2182" },
        s::SELECT_LCD_OBJECT => Ported { reference: "refs/primeu2/PrimU/svc_gdi.cpp:2252-2256" },
        s::DELETE_LCD_OBJECT => Ported { reference: "refs/primeu2/PrimU/svc_gdi.cpp:2258-2260" },
        s::SET_DC_OBJECT => Ported { reference: "refs/primeu2/PrimU/svc_gdi.cpp:2184-2250" },
        s::GET_WINDOW_SIZE => Ported { reference: "refs/primeu2/PrimU/svc_gdi.cpp:2300-2308" },
        s::SET_CURRENT_VIDEO_DEVICE => Ported { reference: "refs/primeu2/PrimU/svc_gdi.cpp:2262-2269" },
        s::SET_SUPPORT_DOUBLE_LCD => Ported { reference: "refs/primeu2/PrimU/svc_gdi.cpp:2271-2276" },
        s::GET_MAX_SCR_X => Ported { reference: "refs/primeu2/PrimU/svc_gdi.cpp:2310" },
        s::GET_MAX_SCR_Y => Ported { reference: "refs/primeu2/PrimU/svc_gdi.cpp:2312" },
        s::SET_TRANSPARENT_COLOR => Ported { reference: "refs/primeu2/PrimU/svc_gdi.cpp:1365-1370" },
        s::GET_TRANSPARENT_COLOR => Ported { reference: "refs/primeu2/PrimU/svc_gdi.cpp:1372-1375" },
        s::RGB_SET_BK_COLOR => Ported { reference: "refs/primeu2/PrimU/svc_gdi.cpp:1341-1346" },
        s::RGB_SET_COLOR => Ported { reference: "refs/primeu2/PrimU/svc_gdi.cpp:1348-1353" },
        s::RGB_GET_BK_COLOR => Ported { reference: "refs/primeu2/PrimU/svc_gdi.cpp:1355-1358" },
        s::RGB_GET_COLOR => Ported { reference: "refs/primeu2/PrimU/svc_gdi.cpp:1360-1363" },
        s::SET_DRAW_AREA => Ported { reference: "refs/primeu2/PrimU/svc_gdi.cpp:1418-1440" },
        s::GET_DRAW_AREA => Ported { reference: "refs/primeu2/PrimU/svc_gdi.cpp:1442-1453" },
        s::GET_PIXEL => Ported { reference: "refs/primeu2/PrimU/svc_gdi.cpp:1459-1467" },
        s::SET_PIXEL => Ported { reference: "refs/primeu2/PrimU/svc_gdi.cpp:1469-1477" },
        s::CLEAR_SCREEN => Ported { reference: "refs/primeu2/PrimU/svc_gdi.cpp:1715-1722 (and refs/primeshim/src/platform/lcd_pc.c:191-194)" },
        s::CLEAR_SET_AREA => Ported { reference: "refs/primeu2/PrimU/svc_gdi.cpp:1724-1734" },
        s::FILL_RECT => Ported { reference: "refs/primeu2/PrimU/svc_gdi.cpp:1503-1511" },
        s::FILLRECT_RAW => Ported { reference: "refs/primeu2/PrimU/svc_gdi.cpp:1513-1536" },
        s::BIT_BLT => Ported { reference: "refs/primeu2/PrimU/svc_gdi.cpp:2278-2298" },

        // ---- timers
        s::SET_TIMER1_HANDLER => Ported { reference: "refs/primeshim/src/syscall_stubs.c:52 (weak return 0; we also remember the handler)" },
        s::GET_TIMER1_HANDLER => Invented { reference: "refs/primeshim/src/syscall_stubs.c:54 (weak return 0; we round-trip SetTimer1IntHandler)" },

        // ---- heap: guest-RAM bump arena (no host pointer may enter guest RAM)
        s::LMALLOC => Ported { reference: "refs/primeshim/src/system_shim.c:162 (malloc; here a guest-RAM bump arena)" },
        s::LCALLOC => Ported { reference: "refs/primeshim/src/system_shim.c:160 (calloc; the arena hands out zeroed blocks)" },
        s::LREALLOC => Ported { reference: "refs/primeshim/src/system_shim.c:163 (realloc; grow copies into a fresh block, shrink keeps the address)" },
        s::LFREE => Ported { reference: "refs/primeshim/src/system_shim.c:161 (free; returns the pointer, as primeu2 does)" },
        s::ALLOC_BLOCK => Invented { reference: "refs/primeshim/src/syscall_stubs.c:331 (weak return 0; treated as lmalloc so the caller gets a block)" },

        // ---- time & identity: the clock is virtual, the identity is the feed's
        s::GET_SYS_TIME => Invented { reference: "refs/primeshim/src/system_shim.c:291 (the 16-byte struct at the reference's 2-byte stride, refs/primeshim/src/system_shim.c:282; the clock is virtual — the feed's rtc_epoch_secs + 1 ms per 1000 instructions — and never the host clock)" },
        s::GET_LANGUAGE_TYPE => Invented { reference: "refs/primeshim/src/syscall_stubs.c:175 (weak return 0; we answer 1 = English)" },
        s::GET_MASTER_ID_INFO => Invented { reference: "refs/primeshim/src/system_shim.c:792 (the 172-byte shape — version +0x28, serial string +0x3a, u16 1s at +0x6e/+0x70, return 0; the same offsets in refs/primeu2/PrimU/svc_devices.cpp:74 — but both references hardcode a fabricated serial, so ours is the feed's, written as its decimal string)" },

        // ---- path queries
        s::GET_CURRENT_PATH_A => Ported { reference: "refs/primeshim/src/system_shim.c:30" },

        // ---- drive state: the attached workspace's measurement
        s::FS_GET_DISK_ROOM_STATE => Invented { reference: "refs/primeshim/src/system_shim.c:862 (the u32 lands at info+52 and the call returns 0; the reference reports the host's statvfs free bytes and primeu2 answers 0xffff_ffff — refs/primeu2/PrimU/svc_system.cpp:1987 — neither is reproducible, so the answer is the attached tree's measured free space, 0 with no tree)" },
        s::WMKDIR => Invented { reference: "refs/primeshim/src/filesystem.c:1007 (the reference mkdirs the mapped host path, parents included; we create one level in the attached workspace VFS, answering 0/-1 as the reference does)" },

        // ---- boot-path services, found by measurement
        s::WRITE_COM_DEBUG_MSG => Ported { reference: "refs/primeshim/src/system_shim.c:63 (log the format string, return 0)" },
        s::LOAD_LIBRARY_A => Ported { reference: "refs/primeshim/src/system_shim.c:54 (magic handle 0x5d11bd11 for sdklib.dll, 0 otherwise)" },
        s::GET_MODULE_FILE_NAME_A => Ported { reference: "refs/primeshim/src/system_shim.c:58 (A:\\WINDOW\\SYSTEM\\SDKLIB.DLL for the magic handle)" },
        s::FIND_RESOURCE_W => Ported { reference: "refs/primeshim/src/syscall_stubs.c:665 (weak return 0)" },
        s::FREE_LIBRARY => Invented { reference: "refs/primeshim/src/syscall_stubs.c:669 (weak return 0; we answer success for the magic SDKLIB handle)" },
        s::GET_APPLICATION_HEAD_INFO_A => Invented { reference: "refs/primeshim/src/syscall_stubs.c:721 (return 0 matches the weak stub; zeroing the 0x84-byte loader_applet_info_t, refs/primeshim/src/filesystem.c, is ours — the reference leaves the buffer untouched)" },
        s::PROGRAM_IS_RUNNING_A => Invented { reference: "refs/primeshim/src/system_shim.c:34 (152-byte descriptor, +0x58 running, +0x70 data file; the reference gates on \\\\.\\ARMFIR.ROM, we answer for any non-empty path)" },

        // ---- DOS path helpers and the built-in file table
        s::AFN_SPLIT => Ported { reference: "refs/primeshim/src/filesystem.c:1219 (FNSPLIT_* mask of the parts found)" },
        s::AFN_MERGE => Ported { reference: "refs/primeshim/src/filesystem.c:1291" },
        s::AGETCURDIR => Invented { reference: "refs/primeshim/src/syscall_stubs.c:233 (weak return 0; we write A:\\ and return its length)" },
        s::FIND_FIRST => Ported { reference: "refs/primeshim/src/filesystem.c:1023 (_wfindfirst: UTF-16 pattern, attrib_mask) and :400-471 (find_context_t; the opaque field +0x00 holds an emulator-side handle id, never the reference's host DIR* — a stable 1-based id as primeu2's g_next_find_handle mints, refs/primeu2/PrimU/svc_filesystem.cpp:510,651, so _findclose can free a slot without renumbering the survivors)" },
        s::FIND_NEXT => Ported { reference: "refs/primeshim/src/filesystem.c:1031 (_wfindnext delegates to _afindnext) and :983 (return 0 on a match, -1 when the directory is exhausted); the context is filled as :955-980 describes — the 8.3 short name generated by :744, the long name in filename_lfn, ATTR_DIR at +0x25; the handle resolves by its id, as primeu2's map lookup does (refs/primeu2/PrimU/svc_filesystem.cpp:673-675)" },
        s::FIND_CLOSE => Ported { reference: "refs/primeshim/src/filesystem.c:1047-1064 (frees the slot the context's opaque word names, memsets the 0x28-byte context, returns 0; -1 only for a NULL ctx) and refs/primeu2/PrimU/svc_filesystem.cpp:803-808 with :745-766 (closes by the same word, zeroes the context's pointer words, returns 0; -1 for a NULL ctx; an unknown id is a no-op 0 in both)" },
        s::OPEN_FILE => Ported { reference: "refs/primeshim/src/filesystem.c:1450 (_OpenFile opens the real file and sizes it; the attached workspace VFS is the byte source, and the byte-less built-in table serves only when no workspace is attached)" },
        s::CLOSE_FILE => Invented { reference: "refs/primeshim/src/filesystem.c:1548 (the reference fcloses and returns 0; we drop the handle and answer 1)" },
        s::FSEEK_FILE => Ported { reference: "refs/primeshim/src/filesystem.c:1561" },
        s::FILE_SIZE => Ported { reference: "refs/primeshim/src/filesystem.c:1502" },
        s::OPEN_SUB_FILE => Ported { reference: "refs/primeshim/src/filesystem.c:1512" },
        s::READ_FILE => Ported { reference: "refs/primeshim/src/filesystem.c:1586 (_ReadFile copies from the stream and answers the bytes read, 0 at EOF; workspace-backed files carry real bytes, built-in entries still answer EOF)" },
        s::FILESIZE => Ported { reference: "refs/primeshim/src/filesystem.c:1173 (_filesize answers the open file's size; workspace-backed entries carry the file's real length, built-in entries 0)" },
        s::CREATE_FILE => Ported { reference: "refs/primeshim/src/system_shim.c:1016 (SDKLIB_CreateFile(name) opens the named stream and hands back a handle; the \\\\?\\ kernel devices — ARCH/BACK/BAT/FACTORY/USB, classified as primeu2 does (refs/primeu2/PrimU/svc_devices.cpp:198-242) — answer a device handle minted from primeu2's 0xDEEF0000 domain (RegisterHandle :361-370, the counter initialised at :159) before the workspace lookup) and the regular path opens the workspace VFS's file as primeu2's CreateFile does (svc_devices.cpp:392) — answering 0 where it answers INVALID_HANDLE_VALUE, this layer's invalid-handle convention" },
        s::DEVICE_IO_CONTROL => Ported { reference: "refs/primeu2/PrimU/svc_devices.cpp:630-1169 (BACK 0x109 → [out]=3 retlen 4 ret 1 at :841-847; FACTORY 0x100/0x101 → ret 1 at :1010-1015,:1017-1022, 0x102 → zero-fill + retlen=outSize at :1024-1041; ARCH 0x100/0x104/0x105 → [out]=0 retlen 4 ret 1 at :709-715,739-746; per-kind zero-fill defaults; invalid handle → 0 at :638-642) and refs/primeshim/src/system_shim.c:1022-1038 with device.c:139-177 (ARCH [out]=0, BAT 4×3.0f at system_shim.c:947-964 with its EINVAL guard, BACK/FACTORY compat → 1 at :995-1004, EBADF → 0 for an invalid handle) — all answers pure constants per spec §8.8; USB 4/258/259/263 as refs/primeshim/src/usbdhid.c usbd_deviceio_handler, with 1 for a successful send as the firmware expects" },
        s::CLOSE_HANDLE => Ported { reference: "refs/primeu2/PrimU/svc_devices.cpp:1171-1193 (1 for a handle it held, 0 for anything else; 0 and INVALID_HANDLE_VALUE invalid before the lookup) — the implemented shape; refs/primeshim/src/system_shim.c:1040-1043 routes to device_close (device.c:182-207), which answers the same 1/0 by slot membership, so the audit's row-12 note (\"0 or -1\") reads the errno, not the return; the disagreement is recorded for Brief 2's caller-disassembly resolution" },

        _ => Unimplemented { reason: "no implementation yet" },
    }
}

// ---------------------------------------------------------------------------
// Generated symbol table (refs/primeshim/tools/interruptmap.txt)
// ---------------------------------------------------------------------------

/// `NAMES[n - SYS_FIRST]` is the firmware symbol for service `n`.
static NAMES: [&str; 742] = [
    // 0x10000
    "SDKLIB_OSCreateThread", "SDKLIB_OSTerminateThread", "SDKLIB_OSSetThreadPriority",
    // 0x10003
    "SDKLIB_OSGetThreadPriority", "SDKLIB_OSSuspendThread", "SDKLIB_OSResumeThread",
    // 0x10006
    "SDKLIB_OSWakeUpThread", "SDKLIB_OSExitThread", "SDKLIB_OSSleep",
    // 0x10009
    "SDKLIB_OSCreateSemaphore", "SDKLIB_OSWaitForSemaphore", "SDKLIB_OSReleaseSemaphore",
    // 0x1000c
    "SDKLIB_OSCloseSemaphore", "SDKLIB_OSCreateEvent", "SDKLIB_OSWaitForEvent",
    // 0x1000f
    "SDKLIB_OSSetEvent", "SDKLIB_OSResetEvent", "SDKLIB_OSCloseEvent",
    // 0x10012
    "SDKLIB_OSInitCriticalSection", "SDKLIB_OSEnterCriticalSection", "SDKLIB_OSLeaveCriticalSection",
    // 0x10015
    "SDKLIB_OSDeleteCriticalSection", "SDKLIB_OSSetLastError", "SDKLIB_OSGetLastError",
    // 0x10018
    "SDKLIB_OSCreateMsgQue", "SDKLIB_OSPostMsgQue", "SDKLIB_OSSendMsgQue",
    // 0x1001b
    "SDKLIB_OSPeekMsgQue", "SDKLIB_OSGetMsgQue", "SDKLIB_OSCloseMsgQue",
    // 0x1001e
    "SDKLIB_InterruptInitialize", "SDKLIB_InterruptEnable", "SDKLIB_InterruptDisable",
    // 0x10021
    "SDKLIB_InterruptDone", "SDKLIB_InterruptSetMode", "SDKLIB_DisableAutoSync",
    // 0x10024
    "SDKLIB_EnableAutoSync", "SDKLIB_getvect", "SDKLIB_setvect",
    // 0x10027
    "SDKLIB_GetLCDContrast", "SDKLIB_SetLCDContrast", "SDKLIB_LCDOn",
    // 0x1002a
    "SDKLIB_LCDOff", "SDKLIB_CheckLCDOn", "SDKLIB_Buzzer",
    // 0x1002d
    "SDKLIB_KeyBeep", "SDKLIB_SetTimer1IntHandler", "SDKLIB_SetAutoPowerOff",
    // 0x10030
    "SDKLIB_GetTimer1IntHandler", "SDKLIB_RemapMemory", "SDKLIB_SysPowerOff",
    // 0x10033
    "SDKLIB_SetSysKeyState", "SDKLIB_GetSysKeyState", "SDKLIB_GetBatteryType",
    // 0x10036
    "SDKLIB_BatteryLowCheck", "SDKLIB_lmalloc", "SDKLIB_lcalloc",
    // 0x10039
    "SDKLIB_lrealloc", "SDKLIB__lfree", "SDKLIB_GetPenEvent",
    // 0x1003c
    "SDKLIB_CheckPenEvent", "SDKLIB_ClearPenEvent", "SDKLIB_PutSystemEvent",
    // 0x1003f
    "SDKLIB_GetEvent", "SDKLIB_GetPendEvent", "SDKLIB_SetEventType",
    // 0x10042
    "SDKLIB_GetEventType", "SDKLIB_PutEvent", "SDKLIB_PutEventExt",
    // 0x10045
    "SDKLIB_GetLastEvent", "SDKLIB_TestPendEvent", "SDKLIB_ClearPendEvent",
    // 0x10048
    "SDKLIB_ClearPenState", "SDKLIB_ClearEvent", "SDKLIB_ClearAllEvents",
    // 0x1004b
    "SDKLIB_TestKeyEvent", "SDKLIB_SetSystemVariable", "SDKLIB_GetCharWidth",
    // 0x1004e
    "SDKLIB_GetFontHeight", "SDKLIB_GetFontType", "SDKLIB_GetStringLength",
    // 0x10051
    "SDKLIB_SetFontType", "SDKLIB_WriteAlignString", "SDKLIB_WriteChar",
    // 0x10054
    "SDKLIB_WriteString", "SDKLIB_WriteStringInWindow", "SDKLIB_WriteStringInWindowEx",
    // 0x10057
    "SDKLIB_Printf", "SDKLIB_PrintfXY", "SDKLIB_ShowGraphic",
    // 0x1005a
    "SDKLIB_SizeofGraphic", "SDKLIB_InitGraphic", "SDKLIB_CreateIcon",
    // 0x1005d
    "SDKLIB_SetCursorSize", "SDKLIB_GetCursorSize", "SDKLIB_SetCursorPosition",
    // 0x10060
    "SDKLIB_GetCursorPosition", "SDKLIB_SetCursorType", "SDKLIB_GetCursorType",
    // 0x10063
    "SDKLIB_CursorLock", "SDKLIB_CursorUnlock", "SDKLIB_SetTransparentColor",
    // 0x10066
    "SDKLIB_GetTransparentColor", "SDKLIB_rgbSetBkColor", "SDKLIB_rgbSetColor",
    // 0x10069
    "SDKLIB_rgbGetBkColor", "SDKLIB_rgbGetColor", "SDKLIB_SetPenStyle",
    // 0x1006c
    "SDKLIB_GetPenStyle", "SDKLIB_GetPenSize", "SDKLIB_SetPenSize",
    // 0x1006f
    "SDKLIB_GetPixel", "SDKLIB_SetPixel", "SDKLIB_GetImage",
    // 0x10072
    "SDKLIB_PutImage", "SDKLIB_SetDrawArea", "SDKLIB_GetDrawArea",
    // 0x10075
    "SDKLIB_DrawLine", "SDKLIB_DrawRect", "SDKLIB_FillRect",
    // 0x10078
    "SDKLIB_DrawRoundRect", "SDKLIB_DrawCircle", "SDKLIB_FillCircle",
    // 0x1007b
    "SDKLIB_DrawEllipse", "SDKLIB_FillEllipse", "SDKLIB_InverseSetArea",
    // 0x1007e
    "SDKLIB_ClearScreen", "SDKLIB_ClearSetArea", "SDKLIB_ScrollDown",
    // 0x10081
    "SDKLIB_ScrollLeft", "SDKLIB_ScrollRight", "SDKLIB_ScrollUp",
    // 0x10084
    "SDKLIB_GetRealLCD", "SDKLIB_SetToRealLCD", "SDKLIB_SetToVirtualLCD",
    // 0x10087
    "SDKLIB_CreateVirtualLCD", "SDKLIB_DeleteVirtualLCD", "SDKLIB__BitBlt",
    // 0x1008a
    "SDKLIB___fillrect", "SDKLIB_SetActiveLCD", "SDKLIB_SetRealLCD",
    // 0x1008d
    "SDKLIB_GetActiveLCD", "SDKLIB_CreateCompatibleLCD", "SDKLIB_CreateCompatibleImage",
    // 0x10090
    "SDKLIB_DeleteLCD", "SDKLIB_SelectLCDObject", "SDKLIB_DeleteLCDObject",
    // 0x10093
    "SDKLIB_SetDCObject", "SDKLIB_GetWindowSize", "SDKLIB_GetImageSize",
    // 0x10096
    "SDKLIB_GetImageSizeExt", "SDKLIB_ImageData", "SDKLIB_SizeofImage",
    // 0x10099
    "SDKLIB_FreeImage", "SDKLIB_Delay", "SDKLIB_PenDelay",
    // 0x1009c
    "SDKLIB_GetPenSilenceArea", "SDKLIB_SetPenSilenceArea", "SDKLIB_WarningBeep",
    // 0x1009f
    "SDKLIB_LockSystem", "SDKLIB_UnlockSystem", "SDKLIB_CopyToClipBoard",
    // 0x100a2
    "SDKLIB_CopyFromClipBoard", "SDKLIB_ClearClipBoard", "SDKLIB_GetClipBoardTextLength",
    // 0x100a5
    "SDKLIB_GetSysTime", "SDKLIB_SetSysTime", "SDKLIB_PopupWaitingMsg",
    // 0x100a8
    "SDKLIB_CloseWaitingMsg", "SDKLIB_GetLanguageType", "SDKLIB_SetLanguageType",
    // 0x100ab
    "SDKLIB_SetChineseFont", "SDKLIB_GetChineseFont", "SDKLIB_SetShiftState",
    // 0x100ae
    "SDKLIB_SetCapsState", "SDKLIB_GetShiftState", "SDKLIB_GetCapsState",
    // 0x100b1
    "SDKLIB_Tradional2Simple", "SDKLIB_Simple2Tradional", "SDKLIB_SetEPTSLastChar",
    // 0x100b4
    "SDKLIB_PlayAllVoice", "SDKLIB_StopAllVoice", "SDKLIB_PauseAllVoice",
    // 0x100b7
    "SDKLIB_ContinueAllVoice", "SDKLIB_GetAllVoiceState", "SDKLIB_RecordVoiceEx",
    // 0x100ba
    "SDKLIB_PlaybackVoiceEx", "SDKLIB_SetAudioHandler", "SDKLIB_ConvCharToUnicode",
    // 0x100bd
    "SDKLIB_ConvStrToUnicode", "SDKLIB_CompSecretkey", "SDKLIB_ClearSecretkey",
    // 0x100c0
    "SDKLIB_SetUserFontHandle", "SDKLIB_GetMasterIDInfo", "SDKLIB_ReadFollowMe",
    // 0x100c3
    "SDKLIB_GetPrivateState", "SDKLIB_SetPrivateState", "SDKLIB__afnsplit",
    // 0x100c6
    "SDKLIB__afnmerge", "SDKLIB__afcreate", "SDKLIB__afcreateSz",
    // 0x100c9
    "SDKLIB__afopen", "SDKLIB__fclose", "SDKLIB__filesize",
    // 0x100cc
    "SDKLIB___fflush", "SDKLIB__fflushall", "SDKLIB__rewind",
    // 0x100cf
    "SDKLIB___fseek", "SDKLIB__ftell", "SDKLIB__feof",
    // 0x100d2
    "SDKLIB__fgetc", "SDKLIB__fgets", "SDKLIB__fread",
    // 0x100d5
    "SDKLIB__fputc", "SDKLIB__fputs", "SDKLIB__fwrite",
    // 0x100d8
    "SDKLIB__afindfirst", "SDKLIB__afindnext", "SDKLIB__findclose",
    // 0x100db
    "SDKLIB__afgetattr", "SDKLIB__afsetattr", "SDKLIB__aremove",
    // 0x100de
    "SDKLIB__arename", "SDKLIB__afcopy", "SDKLIB__amkdir",
    // 0x100e1
    "SDKLIB__armdir", "SDKLIB__achdir", "SDKLIB__agetcurdir",
    // 0x100e4
    "SDKLIB__isformateddisk", "SDKLIB__getfattype", "SDKLIB__setdisk",
    // 0x100e7
    "SDKLIB__getdisk", "SDKLIB__getdiskchar", "SDKLIB__setdiskchar",
    // 0x100ea
    "SDKLIB__getdisknum", "SDKLIB_FSGetDiskRoomState", "SDKLIB__OpenFile",
    // 0x100ed
    "SDKLIB__OpenFileEx", "SDKLIB__OpenFileW", "SDKLIB__CloseFile",
    // 0x100f0
    "SDKLIB__ReadFile", "SDKLIB__FseekFile", "SDKLIB__FileSize",
    // 0x100f3
    "SDKLIB__OpenSubFile", "SDKLIB__TellFile", "SDKLIB_DBSave",
    // 0x100f6
    "SDKLIB_DBSaveAll", "SDKLIB_DBOpenUserFile", "SDKLIB_DBCreate",
    // 0x100f9
    "SDKLIB_DBCreateSZ", "SDKLIB_DBOpen", "SDKLIB_DBClose",
    // 0x100fc
    "SDKLIB_DBRemove", "SDKLIB_DBEmpty", "SDKLIB_DBOptimize",
    // 0x100ff
    "SDKLIB_DBRepair", "SDKLIB_DBGetNewRecordPID", "SDKLIB_DBGetNewRecordID",
    // 0x10102
    "SDKLIB_DBCreateNewRecord", "SDKLIB_DBInsertRecord", "SDKLIB_DBModifyRecord",
    // 0x10105
    "SDKLIB_DBRemoveRecord", "SDKLIB_DBReadRecord", "SDKLIB_DBGetRecordTime",
    // 0x10108
    "SDKLIB_DBGetRecordDate", "SDKLIB_DBGetRecordPid", "SDKLIB_DBGetCurRecordCount",
    // 0x1010b
    "SDKLIB_DBOverLoadSortFunc", "SDKLIB_DBGetRecPidState", "SDKLIB_DBGetDBState",
    // 0x1010e
    "SDKLIB__GetSystemDirectory", "SDKLIB__GetTempPath", "SDKLIB__GetPrivateProfileInt",
    // 0x10111
    "SDKLIB__GetPrivateProfileString", "SDKLIB__WritePrivateProfileString", "SDKLIB_GetTadCityNo",
    // 0x10114
    "SDKLIB_RunApplicationA", "SDKLIB_GetApplicationNameA", "SDKLIB_LoadProgramA",
    // 0x10117
    "SDKLIB_FreeProgram", "SDKLIB_ExecuteProgram", "SDKLIB_GetCurrentPathA",
    // 0x1011a
    "SDKLIB_ProgramIsRunningA", "SDKLIB_FindApplications", "SDKLIB_FreeFindApplications",
    // 0x1011d
    "SDKLIB_GetApplicationInfo", "SDKLIB_CreateAppView", "SDKLIB_TextPicker",
    // 0x10120
    "SDKLIB_GetMonDays", "SDKLIB_GetWeekDay", "SDKLIB_ConvSolarToLunar",
    // 0x10123
    "SDKLIB_ConvLunarToSolar", "SDKLIB_GetLeapMonth", "SDKLIB_CreateEdit",
    // 0x10126
    "SDKLIB_EDInitEdit", "SDKLIB_EDDraw", "SDKLIB_EDDrawText",
    // 0x10129
    "SDKLIB_EDHandleEvent", "SDKLIB_InsertTextField", "SDKLIB_ReplaceEditBuffer",
    // 0x1012c
    "SDKLIB_SetEditCmdFunc", "SDKLIB_GetEditCmdFunc", "SDKLIB_SetEditFunctionMenuState",
    // 0x1012f
    "SDKLIB_DatePicker", "SDKLIB_CreateBoolDateField", "SDKLIB_CreateBoolMenuField",
    // 0x10132
    "SDKLIB_CreateBoolField", "SDKLIB_CreateBoolTextField", "SDKLIB_CreateTimeField",
    // 0x10135
    "SDKLIB_CreateDateField", "SDKLIB_CreateDoubleTimeField", "SDKLIB_CreateNumericField",
    // 0x10138
    "SDKLIB_PDATEFIELD_draw", "SDKLIB_PDATEFIELD_handleEvent", "SDKLIB_PDATEFIELD_setState",
    // 0x1013b
    "SDKLIB_PNUMERICFIELD_handleEvent", "SDKLIB_PBOOLFIELD_draw", "SDKLIB_MessageBox",
    // 0x1013e
    "SDKLIB_CreateMessageBox", "SDKLIB_NumericPicker", "SDKLIB_SetNumPkValidHandle",
    // 0x10141
    "SDKLIB_CreateDetailView", "SDKLIB_PDETAILVIEW_draw", "SDKLIB_NumericToStr",
    // 0x10144
    "SDKLIB_StrToNumeric", "SDKLIB_AllocBlock", "SDKLIB_FreeBlock",
    // 0x10147
    "SDKLIB_RelatedKeyButton", "SDKLIB_RelatedKeyButtonEx", "SDKLIB_UnRelatedKeyButton",
    // 0x1014a
    "SDKLIB_CreateButton", "SDKLIB_ChangeButton", "SDKLIB_InsertButton",
    // 0x1014d
    "SDKLIB_CreateStatic", "SDKLIB_PBUTTON_draw", "SDKLIB_InsertImageClip",
    // 0x10150
    "SDKLIB_CreatePageArrow", "SDKLIB_InsertPgUpDn", "SDKLIB_CreateHorPageArrow",
    // 0x10153
    "SDKLIB_CreateControlMenu", "SDKLIB_CreateMenuField", "SDKLIB_CreateNumberSet",
    // 0x10156
    "SDKLIB_CreateStackedList", "SDKLIB_CreateSlider", "SDKLIB_CreateProgress",
    // 0x10159
    "SDKLIB_CreateRadioButton", "SDKLIB_PPROGRESSetPos", "SDKLIB_PPROGRESSetRange",
    // 0x1015c
    "SDKLIB_PSLIDER_SetPos", "SDKLIB_PSLIDER_SetRange", "SDKLIB_PSLIDER_handleEvent",
    // 0x1015f
    "SDKLIB_IsRadioButtonCheck", "SDKLIB_CheckDeskRadioButton", "SDKLIB_PNUMBERSET_handleEvent",
    // 0x10162
    "SDKLIB_PMENUFIELD_draw", "SDKLIB_PMENUFIELD_handleEvent", "SDKLIB_PCONTROLMENU_draw",
    // 0x10165
    "SDKLIB_PCONTROLMENU_handleEvent", "SDKLIB_PVIEW_draw", "SDKLIB_PVIEW_EraseBackGround",
    // 0x10168
    "SDKLIB_PVIEW_handleEvent", "SDKLIB_PVIEW_setState", "SDKLIB_PGROUP_draw",
    // 0x1016b
    "SDKLIB_PGROUP_handleEvent", "SDKLIB_PGROUP_insert", "SDKLIB_PGROUP_redraw",
    // 0x1016e
    "SDKLIB_PGROUP_setCurrent", "SDKLIB_PGROUP_setState", "SDKLIB_PGROUP_execute",
    // 0x10171
    "SDKLIB_PGROUP_preView", "SDKLIB_CreateDeskBox", "SDKLIB_PDESKBOX_draw",
    // 0x10174
    "SDKLIB_PDESKBOX_drawTitle", "SDKLIB_PDESKBOX_handleEvent", "SDKLIB_PDESKBOX_redraw",
    // 0x10177
    "SDKLIB_Destroy", "SDKLIB_DeskBox_construct", "SDKLIB_DrawDeskBoxBound",
    // 0x1017a
    "SDKLIB_ChangeCommandMenu", "SDKLIB_SetDeskBoxReturn", "SDKLIB_ExecView",
    // 0x1017d
    "SDKLIB_SetExitWordVal", "SDKLIB_GetExitWordVal", "SDKLIB_SetCurModeWord",
    // 0x10180
    "SDKLIB_GetCurModeWord", "SDKLIB_InsertTitleBarButton", "SDKLIB_Delete",
    // 0x10183
    "SDKLIB_DisableCommand", "SDKLIB_EnableCommand", "SDKLIB_InverseSetAreaArc",
    // 0x10186
    "SDKLIB_InverseSetAreaColor", "SDKLIB_InverseSetAreaArcColor", "SDKLIB_SendMessage",
    // 0x10189
    "SDKLIB_SendMessageExt", "SDKLIB_GetPreView", "SDKLIB_SetFocuseItem",
    // 0x1018c
    "SDKLIB_SetTabOrder", "SDKLIB_GetDeskEntry", "SDKLIB_GetDeskItem",
    // 0x1018f
    "SDKLIB_QueryByCommand", "SDKLIB_GetMaxScrX", "SDKLIB_GetMaxScrY",
    // 0x10192
    "SDKLIB_GetDeskClientRect", "SDKLIB_InvalidateRect", "SDKLIB_InsertSplitViewFrame",
    // 0x10195
    "SDKLIB_CreateSplitView", "SDKLIB_InsertSplitView", "SDKLIB_PSPLITVIEW_draw",
    // 0x10198
    "SDKLIB_PSPLITVIEW_handleEvent", "SDKLIB_PSPLITVIEW_setState", "SDKLIB_InsertMultiPage",
    // 0x1019b
    "SDKLIB_PPAGE_draw", "SDKLIB_PPAGE_handleEvent", "SDKLIB_PMPAGE_insertPage",
    // 0x1019e
    "SDKLIB_PMPAGE_handleEvent", "SDKLIB_ConverNumToStr", "SDKLIB_ConverTimeToStr",
    // 0x101a1
    "SDKLIB_DateToString", "SDKLIB_TimeToString", "SDKLIB_ZfxGetWeekDay",
    // 0x101a4
    "SDKLIB_WriteNumber", "SDKLIB_ConverDateToStr", "SDKLIB_PopUpList",
    // 0x101a7
    "SDKLIB_PressAtRange", "SDKLIB_PressAtButton", "SDKLIB_PressAtButtonInv",
    // 0x101aa
    "SDKLIB_PressAtButtonIconAddr", "SDKLIB_PressAtButtonIcon", "SDKLIB_IsSystemItemID",
    // 0x101ad
    "SDKLIB_WaitingMessageBox", "SDKLIB_CreateCalendar", "SDKLIB_PCALENDAR_draw",
    // 0x101b0
    "SDKLIB_PCALENDAR_handleEvent", "SDKLIB_CreateScrollBar", "SDKLIB_InsertScrollBar",
    // 0x101b3
    "SDKLIB_InsertScrollBarPosition", "SDKLIB_PSCROLLBAR_draw", "SDKLIB_PSCROLLBAR_redraw",
    // 0x101b6
    "SDKLIB_PSCROLLBAR_handleEvent", "SDKLIB_ChangeScrollBarValue", "SDKLIB_ChangeScrollBarStep",
    // 0x101b9
    "SDKLIB_SetScrollBarValue", "SDKLIB_SetScrollBarStep", "SDKLIB_CreateLister",
    // 0x101bc
    "SDKLIB_PLISTER_draw", "SDKLIB_PLISTER_handleEvent", "SDKLIB_PLISTER_writeItem",
    // 0x101bf
    "SDKLIB_PLISTER_penDownAct", "SDKLIB_PLISTER_changeFocuseAct", "SDKLIB_ChangeListRowHeight",
    // 0x101c2
    "SDKLIB_ChangeListItemSum", "SDKLIB_CreateLongLister", "SDKLIB_PLONGLISTER_draw",
    // 0x101c5
    "SDKLIB_PLONGLISTER_handleEvent", "SDKLIB_PLONGLISTER_changeFocuseAct", "SDKLIB_PLONGLISTER_writeItem",
    // 0x101c8
    "SDKLIB_PLONGLISTER_penDownAct", "SDKLIB_ChangeLongListItemSum", "SDKLIB_ChangeLongListRowHeight",
    // 0x101cb
    "SDKLIB_SetSysColorConfig", "SDKLIB_GetSysColorConfig", "SDKLIB_GetSysColor",
    // 0x101ce
    "SDKLIB_SetSysColor", "SDKLIB_SetDefaultSysIconCfg", "SDKLIB_DrawGradientRect",
    // 0x101d1
    "SDKLIB_TimePicker", "SDKLIB__GetOpenFileName", "SDKLIB__GetSaveFileName",
    // 0x101d4
    "SDKLIB__GetNextFileName", "SDKLIB_InsertFileFilter", "SDKLIB_PFILEFILTER_draw",
    // 0x101d7
    "SDKLIB_PFILEFILTER_handleEvent", "SDKLIB_PFILEFILTER_chgColumnText", "SDKLIB_PFILEFILTER_setPathInfo",
    // 0x101da
    "SDKLIB_PFILEFILTER_getFillMode", "SDKLIB_PFILEFILTER_setFillMode", "SDKLIB_PFILEFILTER_getItemName",
    // 0x101dd
    "SDKLIB_PFILEFILTER_writeColumn0", "SDKLIB_GetFileExecuteFunction", "SDKLIB__EditFileName",
    // 0x101e0
    "SDKLIB_IME_GetHandActiveState", "SDKLIB_IME_GetCtrlSize", "SDKLIB_IME_ActiveCtrl",
    // 0x101e3
    "SDKLIB_IME_IsActiveInputer", "SDKLIB_IME_SetDefault", "SDKLIB_IME_GetLXResult",
    // 0x101e6
    "SDKLIB_IME_SetHandFilter", "SDKLIB_IME_GetHandFilter", "SDKLIB_IME_IsFuncKey",
    // 0x101e9
    "SDKLIB_IME_SearchKeyMap", "SDKLIB_IME_IsSelectKey", "SDKLIB_IME_SaveUserInfo",
    // 0x101ec
    "SDKLIB_IME_ReadUserInfo", "SDKLIB_IME_IsEmptyFont", "SDKLIB_IME_SetHandWrtConfig",
    // 0x101ef
    "SDKLIB_IME_SetHandWrtStudyFlag", "SDKLIB_IME_SetRecognizeFlag", "SDKLIB_IME_GetCtrl",
    // 0x101f2
    "SDKLIB_IME_GetCtrlState", "SDKLIB_IME_GetViewInfo", "SDKLIB_SCcorrection",
    // 0x101f5
    "SDKLIB_SCwildcard", "SDKLIB_SCverify", "SDKLIB_InitialSpelling",
    // 0x101f8
    "SDKLIB_SCopenDatabase", "SDKLIB_SCcloseDatabase", "SDKLIB_SCGetMaxWordLen",
    // 0x101fb
    "SDKLIB_GetTotalItem", "SDKLIB_GetMaxBlockSize", "SDKLIB_GetKeyWord",
    // 0x101fe
    "SDKLIB_GetAllContent", "SDKLIB_GetSaveAddress", "SDKLIB_GetAlpExit",
    // 0x10201
    "SDKLIB_SetAlpExit", "SDKLIB_SetDictFont", "SDKLIB_GetDictFont",
    // 0x10204
    "SDKLIB_UniversalCrossSearch", "SDKLIB_UniversalDictList", "SDKLIB_UniversalDictListForAll",
    // 0x10207
    "SDKLIB_UniversalCardList", "SDKLIB_SearchEveryWay", "SDKLIB_GetAddDictPosInList",
    // 0x1020a
    "SDKLIB_GetCurrentCardDictNum", "SDKLIB_SearchCurrentCardDictInfo", "SDKLIB_ReleaseCardDictInfo",
    // 0x1020d
    "SDKLIB_PRICHVIEW_SetBufferAttrib", "SDKLIB_PRICHVIEW_SpeechForRich", "SDKLIB_IsDictOuYu",
    // 0x10210
    "SDKLIB_CreateRichView", "SDKLIB_AddScrollBarToRichview", "SDKLIB_ChangeScrollBarToRichview",
    // 0x10213
    "SDKLIB_ChangeScrollBarPos", "SDKLIB_SetDisplayMode", "SDKLIB_SetShowSearchLayer",
    // 0x10216
    "SDKLIB_SetWindowState", "SDKLIB_GetWindowState", "SDKLIB_GetBaseLine",
    // 0x10219
    "SDKLIB_SetBaseLine", "SDKLIB_BackupWindowState", "SDKLIB_RestoreWindowState",
    // 0x1021c
    "SDKLIB_PRICHVIEW_draw", "SDKLIB_PRICHVIEW_handleEvent", "SDKLIB_GetMarkString",
    // 0x1021f
    "SDKLIB_GetRichWindowState", "SDKLIB_SetShowMode", "SDKLIB_PRICHVIEW_ShowSearchLayer",
    // 0x10222
    "SDKLIB_PRICHVIEW_SetStateForUser", "SDKLIB_PRICHVIEW_WriteString", "SDKLIB_RichViewSetColor",
    // 0x10225
    "SDKLIB_SetTotalLine", "SDKLIB_ShowRichContentOnly", "SDKLIB_PRICHVIEW_SetCttsType",
    // 0x10228
    "SDKLIB_SetDefLineEditorInfo", "SDKLIB_LineEditor", "SDKLIB_LineEditor_handleEvent",
    // 0x1022b
    "SDKLIB_DictEditor_handleEvent", "SDKLIB_LEModuleForUser", "SDKLIB_LineEditor_ModuleForUser",
    // 0x1022e
    "SDKLIB_LEDictWiseSearch", "SDKLIB_IsWildCard", "SDKLIB_LEditor_draw",
    // 0x10231
    "SDKLIB_LINEEDITOR_changeFocuseAct", "SDKLIB_LEDSK_handleEvent", "SDKLIB_LineEditorCompareStr",
    // 0x10234
    "SDKLIB_LineEditorWiseSearch", "SDKLIB_SearchDict", "SDKLIB_GetSearchDictShortName",
    // 0x10237
    "SDKLIB_GetCurrentMainDictNum", "SDKLIB_PRICHVIEW_OKSpeechForRich", "SDKLIB_GetIndexHcaOffset",
    // 0x1023a
    "SDKLIB_GetIndexIconOffset", "SDKLIB_GetAppIndexIconOffset", "SDKLIB_LoadHCAToGraphicByIdx",
    // 0x1023d
    "SDKLIB_LoadHCAToGraphicHeadByIdx", "SDKLIB_GetIndexHCAHeight", "SDKLIB_GetIndexHCAWidth",
    // 0x10240
    "SDKLIB_ShowHCAByOffset", "SDKLIB_SetHCATransparentMode", "SDKLIB_ReleaseHcaCache",
    // 0x10243
    "SDKLIB_ResetCache", "SDKLIB_SetLibDataindexOffset", "SDKLIB_GetLibAddrFromID",
    // 0x10246
    "SDKLIB_ShowBookProFromFile", "SDKLIB_RunBook", "SDKLIB_ShowBook",
    // 0x10249
    "SDKLIB_ShowBookPreview", "SDKLIB_ShowBookEx", "SDKLIB_USBMassStorageRun",
    // 0x1024c
    "SDKLIB_SetPassThroughCallBack", "SDKLIB_ctts_predict", "SDKLIB_ctts_nounce",
    // 0x1024f
    "SDKLIB_SetAllVoiceState", "SDKLIB_OpenPCMCodec", "SDKLIB_ClosePCMCodec",
    // 0x10252
    "SDKLIB_AudioPlayBackPause", "SDKLIB_AudioPlayBackContinue", "SDKLIB_PlayWaveData",
    // 0x10255
    "SDKLIB_StopWaveDataPlay", "SDKLIB_PauseWaveDataPlay", "SDKLIB_ContinueWaveDataPlay",
    // 0x10258
    "SDKLIB_RecordAdpcmEx", "SDKLIB_StopADPCMRecord", "SDKLIB_IsWaveDataPlayStopped",
    // 0x1025b
    "SDKLIB_PlayMP3Data", "SDKLIB_StopMP3DataPlay", "SDKLIB_PausePlayMP3Data",
    // 0x1025e
    "SDKLIB_ContinuePlayMP3Data", "SDKLIB_InitBestlkHandle", "SDKLIB_SetBestlkVoiceHandle",
    // 0x10261
    "SDKLIB_IME_RegistInputer", "SDKLIB_SetLanguageAttr", "SDKLIB_SetDialectAttr",
    // 0x10264
    "SDKLIB_SetLineEditorAttr", "SDKLIB_SetBookLibDataHFile", "SDKLIB_SetBookVocLibDataHFile",
    // 0x10267
    "SDKLIB_IME_SetGlobalVar", "SDKLIB_IME_Functions", "SDKLIB_LE_SupportMultiLangFunc",
    // 0x1026a
    "SDKLIB_ShowBookFromHANDLE", "SDKLIB__wfnsplit", "SDKLIB__wfnmerge",
    // 0x1026d
    "SDKLIB__wfcreate", "SDKLIB__wfcreateSz", "SDKLIB___wfopen",
    // 0x10270
    "SDKLIB__wfindfirst", "SDKLIB__wfindnext", "SDKLIB__wfgetattr",
    // 0x10273
    "SDKLIB__wfsetattr", "SDKLIB___wremove", "SDKLIB__wrename",
    // 0x10276
    "SDKLIB__wfcopy", "SDKLIB__wmkdir", "SDKLIB__wrmdir",
    // 0x10279
    "SDKLIB__wchdir", "SDKLIB__wgetcurdir", "SDKLIB__afsettime",
    // 0x1027c
    "SDKLIB__wfsettime", "SDKLIB__afullpath", "SDKLIB__wfullpath",
    // 0x1027f
    "SDKLIB_RunApplicationW", "SDKLIB_GetApplicationNameW", "SDKLIB_LoadProgramW",
    // 0x10282
    "SDKLIB_GetCurrentPathW", "SDKLIB_ProgramIsRunningW", "SDKLIB_LoadHFileProgramW",
    // 0x10285
    "SDKLIB_LoadHFileProgramA", "SDKLIB__LoadLibraryA", "SDKLIB__GetModuleFileNameA",
    // 0x10288
    "SDKLIB__GetModuleHandleA", "SDKLIB_GetApplicationProcA", "SDKLIB_StayResidentProgramA",
    // 0x1028b
    "SDKLIB_UnStayResidentProgramA", "SDKLIB_CheckProgramIsStayResident", "SDKLIB__FindResourceA",
    // 0x1028e
    "SDKLIB__FindResourceExA", "SDKLIB__LoadLibraryW", "SDKLIB__GetModuleFileNameW",
    // 0x10291
    "SDKLIB__GetModuleHandleW", "SDKLIB_GetApplicationProcW", "SDKLIB__FindResourceW",
    // 0x10294
    "SDKLIB__FindResourceExW", "SDKLIB_StayResidentProgramW", "SDKLIB_UnStayResidentProgramW",
    // 0x10297
    "SDKLIB__FreeLibrary", "SDKLIB__GetProcAddress", "SDKLIB__SizeofResource",
    // 0x1029a
    "SDKLIB__OpenResourceItemFile", "SDKLIB__CloseResourceItemFile", "SDKLIB_GetCardSN",
    // 0x1029d
    "SDKLIB_GetCardSize", "SDKLIB_GetThaiWord", "SDKLIB_LoadThaiGrammarLib",
    // 0x102a0
    "SDKLIB_FreeThaiGrammarLib", "SDKLIB_WriteComDebugMsg", "SDKLIB_CreateIconButton",
    // 0x102a3
    "SDKLIB_LoadImageFile", "SDKLIB_GetResourceCfg", "SDKLIB_GetSystemDefaultLangID",
    // 0x102a6
    "SDKLIB_SetSystemDefaultLangID", "SDKLIB_CreateFile", "SDKLIB_DeleteFile",
    // 0x102a9
    "SDKLIB_ReadFile", "SDKLIB_WriteFile", "SDKLIB_SetFilePointer",
    // 0x102ac
    "SDKLIB_DeviceIoControl", "SDKLIB_CloseHandle", "SDKLIB_DictLastWord",
    // 0x102af
    "SDKLIB_GetTransBuffer", "SDKLIB_DictIsYuanYinPhonetic", "SDKLIB_InsertButtonTeam",
    // 0x102b2
    "SDKLIB_CreateSearchInfo", "SDKLIB_FreeSearchInfo", "SDKLIB_DefProcessContent",
    // 0x102b5
    "SDKLIB_DefInsertPic", "SDKLIB_DefGetWholeWord", "SDKLIB_DefAddALine",
    // 0x102b8
    "SDKLIB_PRICHVIEW_GetFlagLength", "SDKLIB_PRICHVIEW_FilterMark", "SDKLIB_AddNewWord",
    // 0x102bb
    "SDKLIB_GetMaxSearchLayer", "SDKLIB_FormatMessage", "SDKLIB_SetFont",
    // 0x102be
    "SDKLIB_GetFont", "SDKLIB_GetFontWidth", "SDKLIB_GetStringLengthEx",
    // 0x102c1
    "SDKLIB_SetFontStyle", "SDKLIB_RegisterUserFont", "SDKLIB_UnRegisterUserFont",
    // 0x102c4
    "SDKLIB_SetCurrentVideoDevice", "SDKLIB_SetSupportDoubleLCD", "SDKLIB__GetDriverType",
    // 0x102c7
    "SDKLIB_EditControlFunc", "SDKLIB_GetMasterSerialNumber", "SDKLIB_GetMasterVendorInfo",
    // 0x102ca
    "SDKLIB_PRICHVIEW_SetDisplayPosition", "SDKLIB_GetApplicationHeadInfoA", "SDKLIB_GetApplicationHeadInfoW",
    // 0x102cd
    "SDKLIB__FreeFindResInfo", "SDKLIB_GetWholeWord", "SDKLIB_LoadWordGrammarLib",
    // 0x102d0
    "SDKLIB_FreeWordGrammarLib", "SDKLIB_mount_file_disk", "SDKLIB_umount_file_disk",
    // 0x102d3
    "SDKLIB___close", "SDKLIB___commit", "SDKLIB___creat",
    // 0x102d6
    "SDKLIB___dup", "SDKLIB___wcreat", "SDKLIB___eof",
    // 0x102d9
    "SDKLIB___get_errno", "SDKLIB___lseek", "SDKLIB___lseeki64",
    // 0x102dc
    "SDKLIB___open", "SDKLIB___wopen", "SDKLIB___read",
    // 0x102df
    "SDKLIB___set_errno", "SDKLIB___tell", "SDKLIB___telli64",
    // 0x102e2
    "SDKLIB___truncate", "SDKLIB___write", "SDKLIB__MultiByteToWideChar",
    // 0x102e5
    "SDKLIB__WideCharToMultiByte",
];
