//! Memory bus for the HP Prime G2 SoC model.
//!
//! Four regions are modelled:
//!
//! * **DDR** at [`Bus::base`] — the loaded firmware image plus the RAM behind it.
//! * **Low registers** at `0x0000_0000` — a 64 KiB read/write register file.
//!   The firmware keeps a small object graph there (a struct at `0x34`, fields
//!   at `0x38`, `0x3c`, `0x40`, `0x54`, `0x58`, … and an all-zero sentinel at
//!   `0x0`).  PrimeShim offsets its guest so this window is real memory; here
//!   it is modelled as words that **read back what was written** and carry
//!   per-slot provenance (reads, writes, last reader/writer pc, and whether the
//!   slot was ever written at all).
//! * **Timer block** at `0x5100_0000` — the deterministic S3C2416 timer4
//!   register block ([`Bus::timer`]): every read and write of the `0x44`-byte
//!   range routes to it (a 32-bit read of `+0x40` is synthesized as the live
//!   counter; all other widths are the block's verbatim storage).  Its
//!   traffic is still counted and logged by `note_mmio` like any other
//!   device — but it is a *mapped* device, so [`Bus::unmapped`] no longer
//!   lists it.
//! * **MMIO** — every other address. Reads return 0, writes are swallowed, and
//!   the first touch of each address is recorded so the peripheral map the
//!   firmware expects can be discovered instead of guessed.
//!
//! Everything the *core* needs is unconditional. The heavier provenance
//! (`recent` access ring, `last_write` table) is behind [`Bus::trace`] so the
//! hot loop keeps its speed unless a diagnosis is being made.

use crate::timer::{self, TimerBlock};
use std::collections::BTreeMap;

/// Highest number of distinct MMIO addresses whose first touch is retained.
const FIRST_TOUCH_LIMIT: usize = 128;
/// How many device writes keep their pc/value for the report.
const DEVICE_WRITE_LIMIT: usize = 32;
/// Default depth of the recent-access ring.
pub const RECENT_LIMIT: usize = 512;
/// Default cap on distinct addresses tracked by [`Bus::last_write`].
pub const LAST_WRITE_LIMIT: usize = 1 << 16;
/// How many read-before-write low slots are retained.
const ORPHAN_LIMIT: usize = 64;

/// Size of the low-address register window (`0x0000..0x1_0000`).
pub const LOW_WINDOW: u32 = 0x1_0000;

/// Low-address words the firmware has been observed to write, with the evidence
/// for their role. They are plain read/write storage — the requirement is that a
/// read returns the last write instead of 0.
///
/// Evidence (see the CLI `low-address register file` report):
///
/// * `0x00` — written by `str r3,[r4]` at `0x30800114` with `r3 = 0x30cdae80`, a
///   pointer into the image: a vector-table slot filled by the object
///   constructor that is handed the struct at `0x34`.
/// * `0x38`, `0x54`, `0x58`, `0x288` — fields of the same object graph; the
///   constructor at `0x30800104` is entered with `r0 = 0x34` and stores
///   `[r4+4] = r0`, i.e. `0x38 = 0x34`.
pub const KNOWN_LOW_WORDS: &[(u32, &str)] = &[
    (0x0000, "vector/object slot 0 (constructor target 0x30cdae80)"),
    (0x0038, "object field, set to the object base 0x34"),
    (0x0054, "object field"),
    (0x0058, "object field"),
    (0x0288, "object field / global"),
];
/// Number of 32-bit slots in the low-address register window.
pub const LOW_SLOTS: usize = (LOW_WINDOW / 4) as usize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FirstTouch {
    pub addr: u32,
    pub write: bool,
    pub size: u8,
    pub pc: u32,
}

/// One 32-bit slot of the low-address register file.
#[derive(Debug, Clone, Copy, Default)]
pub struct LowSlot {
    /// Current back-store value (little endian, byte-addressable).
    pub value: u32,
    /// Number of accesses that wrote this slot.
    pub writes: u32,
    /// Number of accesses that read this slot.
    pub reads: u32,
    /// pc of the most recent writer (`0` until something writes).
    pub last_writer_pc: u32,
    /// pc of the most recent reader.
    pub last_reader_pc: u32,
    /// `false` while the slot still holds its reset value of 0.
    pub written: bool,
}

/// Which region an access landed in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Region {
    Ram,
    Low,
    Mmio,
}

impl Region {
    pub fn name(self) -> &'static str {
        match self {
            Region::Ram => "ram",
            Region::Low => "low",
            Region::Mmio => "mmio",
        }
    }
}

/// One entry of the recent-access ring.
#[derive(Debug, Clone, Copy)]
pub struct Access {
    /// Monotonic access counter (survives ring eviction).
    pub seq: u64,
    /// pc of the instruction that performed the access.
    pub pc: u32,
    pub addr: u32,
    /// 1, 2 or 4 bytes.
    pub size: u8,
    pub write: bool,
    pub region: Region,
    /// Value read or written.
    pub value: u32,
}

pub struct Bus {
    pub base: u32,
    pub ram: Vec<u8>,
    /// Bytes at the start of `ram` that hold read-only code, as the ELF says.
    pub code_len: usize,
    /// Something was written into them after all.
    pub code_written: bool,
    /// The timer block was written to since this was last cleared.
    pub timer_written: bool,
    /// Low-address register file (`0x0..0x1_0000`), one slot per aligned word.
    pub low: Vec<LowSlot>,
    /// The timer4 register block at `0x5100_0000` (a mapped device; see the
    /// module docs).
    pub timer: TimerBlock,
    /// addr -> (reads, writes); every address is word-aligned.
    pub mmio: BTreeMap<u32, (u32, u32)>,
    pub first_touch: Vec<FirstTouch>,
    pub mmio_reads: u64,
    pub mmio_writes: u64,
    /// The first [`DEVICE_WRITE_LIMIT`] device writes, oldest first:
    /// `(addr, size, pc, value)`. Since the timer block became a mapped
    /// device (P2) this is not only unmapped traffic — `note_mmio` records
    /// every device-addressed write, the timer block's included — and the
    /// retention is "first N" either way: once the cap is reached, later
    /// device writes are not recorded (contrast the `recent` ring, which
    /// drops the oldest). Reads dominate every MMIO list, so writes get their
    /// own log — "did anything reach the LCD?" must be answerable.
    pub device_writes: Vec<(u32, u8, u32, u32)>,
    /// PC of the instruction performing the most recent bus access.
    pub pc: u32,
    /// Retained CP15 writes: (opcode1, crn, crm, opcode2, value, pc)
    pub cp15: Vec<(u32, u32, u32, u32, u32, u32)>,

    // ---- diagnostics --------------------------------------------------------
    /// Enable the recent-access ring and the `last_write` provenance table.
    pub trace: bool,
    /// Monotonic counter of bus accesses; plain RAM traffic only counts while
    /// `trace` is on.
    pub seq: u64,
    /// Most recent accesses, oldest first (bounded by [`Bus::recent_limit`]).
    pub recent: Vec<Access>,
    pub recent_limit: usize,
    /// Byte address -> (value, pc, size) of the most recent write.
    pub last_write: BTreeMap<u32, (u32, u32, u8)>,
    pub last_write_limit: usize,
    /// Set when [`Bus::last_write`] hit its cap and stopped recording.
    pub last_write_overflow: bool,
    /// Low slots that were read before ever being written (first ones only).
    pub low_orphan_reads: Vec<u32>,
    pub low_reads: u64,
    pub low_writes: u64,
    /// Diagnostic A/B switch: make every low-window read return 0 while still
    /// storing writes. This reproduces the old "low registers read as zero"
    /// stub so the effect of the register file can be measured, not asserted.
    pub low_reads_zero: bool,
}

impl Bus {
    pub fn new(base: u32, ram: Vec<u8>) -> Self {
        Self {
            base,
            ram,
            code_len: 0,
            code_written: false,
            timer_written: false,
            low: vec![LowSlot::default(); LOW_SLOTS],
            timer: TimerBlock::new(),
            mmio: BTreeMap::new(),
            first_touch: Vec::new(),
            mmio_reads: 0,
            mmio_writes: 0,
            device_writes: Vec::new(),
            pc: 0,
            cp15: Vec::new(),
            trace: false,
            seq: 0,
            recent: Vec::new(),
            recent_limit: RECENT_LIMIT,
            last_write: BTreeMap::new(),
            last_write_limit: LAST_WRITE_LIMIT,
            last_write_overflow: false,
            low_orphan_reads: Vec::new(),
            low_reads: 0,
            low_writes: 0,
            low_reads_zero: false,
        }
    }

    #[inline]
    fn ram_index(&self, addr: u32, size: u8) -> Option<usize> {
        let delta = addr.wrapping_sub(self.base) as usize;
        let end = delta.checked_add(size as usize)?;
        if end <= self.ram.len() {
            Some(delta)
        } else {
            None
        }
    }

    /// Offset into the timer block when `[addr, addr+size)` lies fully inside
    /// `timer::BASE..BASE+timer::SIZE` — the one mapped device.
    ///
    /// An access that straddles the block's end stays on the MMIO
    /// fallthrough (the block is exactly `0x44` bytes,
    /// `refs/primeshim/src/timer.c:255`): reads there return 0 and writes
    /// are swallowed, as for any other unmapped address.
    #[inline]
    fn timer_offset(&self, addr: u32, size: u8) -> Option<u32> {
        let off = addr.wrapping_sub(timer::BASE);
        if off < timer::SIZE && off + size as u32 <= timer::SIZE {
            Some(off)
        } else {
            None
        }
    }

    #[inline]
    fn record(&mut self, addr: u32, size: u8, write: bool, region: Region, value: u32) {
        let light = self.trace;
        self.seq += 1;
        if !light {
            return;
        }
        if write {
            if self.last_write.len() < self.last_write_limit {
                self.last_write.insert(addr, (value, self.pc, size));
            } else if !self.last_write.contains_key(&addr) {
                // Cap reached: later writes to new addresses are not tracked.
                self.last_write_overflow = true;
            }
        }
        let acc = Access { seq: self.seq, pc: self.pc, addr, size, write, region, value };
        if self.recent.len() >= self.recent_limit {
            // Bounded ring: drop the oldest entry.
            self.recent.remove(0);
        }
        self.recent.push(acc);
    }

    fn note_mmio(&mut self, addr: u32, write: bool, size: u8, value: u32) {
        if write && self.device_writes.len() < DEVICE_WRITE_LIMIT {
            self.device_writes.push((addr, size, self.pc, value));
        }
        let entry = self.mmio.entry(addr).or_insert((0, 0));
        let first = entry.0 == 0 && entry.1 == 0;
        if write {
            entry.1 += 1;
            self.mmio_writes += 1;
        } else {
            entry.0 += 1;
            self.mmio_reads += 1;
        }
        if first && self.first_touch.len() < FIRST_TOUCH_LIMIT {
            self.first_touch.push(FirstTouch { addr, write, size, pc: self.pc });
        }
    }

    // ---- low register file --------------------------------------------------

    #[inline]
    fn low_read(&mut self, addr: u32, size: u8) -> u32 {
        let mut value = 0u32;
        let mut orphan = false;
        // One counter bump per slot touched, not per byte.
        let first_slot = ((addr % LOW_WINDOW) >> 2) as usize;
        let last_slot = (((addr.wrapping_add(size as u32 - 1)) % LOW_WINDOW) >> 2) as usize;
        for k in 0..size as u32 {
            let a = addr.wrapping_add(k);
            let slot = &mut self.low[((a % LOW_WINDOW) >> 2) as usize];
            let byte = (slot.value >> ((a & 3) * 8)) & 0xff;
            value |= byte << (k * 8);
            if !slot.written {
                orphan = true;
            }
        }
        for idx in first_slot..=last_slot {
            let slot = &mut self.low[idx];
            slot.reads += 1;
            slot.last_reader_pc = self.pc;
        }
        self.low_reads += 1;
        if self.low_reads_zero {
            value = 0;
        }
        if orphan && self.low_orphan_reads.len() < ORPHAN_LIMIT {
            let word = addr & !3;
            if !self.low_orphan_reads.contains(&word) {
                self.low_orphan_reads.push(word);
            }
        }
        value
    }

    #[inline]
    fn low_write(&mut self, addr: u32, size: u8, value: u32) {
        let first_slot = ((addr % LOW_WINDOW) >> 2) as usize;
        let last_slot = (((addr.wrapping_add(size as u32 - 1)) % LOW_WINDOW) >> 2) as usize;
        for k in 0..size as u32 {
            let a = addr.wrapping_add(k);
            let shift = (a & 3) * 8;
            let slot = &mut self.low[((a % LOW_WINDOW) >> 2) as usize];
            let byte = (value >> (k * 8)) & 0xff;
            slot.value = (slot.value & !(0xff << shift)) | (byte << shift);
            slot.written = true;
        }
        for idx in first_slot..=last_slot {
            let slot = &mut self.low[idx];
            slot.writes += 1;
            slot.last_writer_pc = self.pc;
        }
        self.low_writes += 1;
    }

    // ---- CPU-facing reads/writes -------------------------------------------

    #[inline]
    pub fn read8(&mut self, addr: u32) -> u32 {
        if !self.trace && addr >= LOW_WINDOW {
            let i = addr.wrapping_sub(self.base) as usize;
            if let Some(byte) = self.ram.get(i) {
                return *byte as u32;
            }
        }
        let (value, region) = if addr < LOW_WINDOW {
            (self.low_read(addr, 1), Region::Low)
        } else if let Some(i) = self.ram_index(addr, 1) {
            (self.ram[i] as u32, Region::Ram)
        } else if let Some(off) = self.timer_offset(addr, 1) {
            self.note_mmio(addr & !3, false, 1, 0);
            (self.timer.read8(off) as u32, Region::Mmio)
        } else {
            self.note_mmio(addr & !3, false, 1, 0);
            (0, Region::Mmio)
        };
        self.record(addr, 1, false, region, value);
        value
    }

    #[inline]
    pub fn read16(&mut self, addr: u32) -> u32 {
        if !self.trace && addr >= LOW_WINDOW {
            let i = addr.wrapping_sub(self.base) as usize;
            if let Some(Ok(bytes)) = self.ram.get(i..i.wrapping_add(2)).map(<[u8; 2]>::try_from) {
                return u16::from_le_bytes(bytes) as u32;
            }
        }
        let (value, region) = if addr < LOW_WINDOW {
            (self.low_read(addr, 2), Region::Low)
        } else if let Some(i) = self.ram_index(addr, 2) {
            (u16::from_le_bytes([self.ram[i], self.ram[i + 1]]) as u32, Region::Ram)
        } else if let Some(off) = self.timer_offset(addr, 2) {
            self.note_mmio(addr & !3, false, 2, 0);
            (self.timer.read16(off) as u32, Region::Mmio)
        } else {
            self.note_mmio(addr & !3, false, 2, 0);
            (0, Region::Mmio)
        };
        self.record(addr, 2, false, region, value);
        value
    }

    #[inline]
    pub fn read32(&mut self, addr: u32) -> u32 {
        // Nearly every access: plain RAM, nobody tracing.
        if !self.trace && addr >= LOW_WINDOW {
            let i = addr.wrapping_sub(self.base) as usize;
            if let Some(Ok(bytes)) = self.ram.get(i..i.wrapping_add(4)).map(<[u8; 4]>::try_from) {
                return u32::from_le_bytes(bytes);
            }
        }
        self.read32_any(addr)
    }

    fn read32_any(&mut self, addr: u32) -> u32 {
        let (value, region) = if addr < LOW_WINDOW {
            (self.low_read(addr, 4), Region::Low)
        } else if let Some(i) = self.ram_index(addr, 4) {
            (
                u32::from_le_bytes([self.ram[i], self.ram[i + 1], self.ram[i + 2], self.ram[i + 3]]),
                Region::Ram,
            )
        } else if let Some(off) = self.timer_offset(addr, 4) {
            self.note_mmio(addr & !3, false, 4, 0);
            (self.timer.read32(off), Region::Mmio)
        } else {
            self.note_mmio(addr & !3, false, 4, 0);
            (0, Region::Mmio)
        };
        self.record(addr, 4, false, region, value);
        value
    }

    #[inline]
    pub fn write8(&mut self, addr: u32, value: u32) {
        if !self.trace && addr >= LOW_WINDOW {
            let i = addr.wrapping_sub(self.base) as usize;
            if let Some(byte) = self.ram.get_mut(i) {
                self.code_written |= i < self.code_len;
                *byte = value as u8;
                return;
            }
        }
        let region = if addr < LOW_WINDOW {
            self.low_write(addr, 1, value);
            Region::Low
        } else if let Some(i) = self.ram_index(addr, 1) {
            self.ram[i] = value as u8;
            Region::Ram
        } else if let Some(off) = self.timer_offset(addr, 1) {
            self.note_mmio(addr & !3, true, 1, value);
            self.timer_written = true;
            self.timer.write8(off, value as u8);
            Region::Mmio
        } else {
            self.note_mmio(addr & !3, true, 1, value);
            Region::Mmio
        };
        self.record(addr, 1, true, region, value);
    }

    #[inline]
    pub fn write16(&mut self, addr: u32, value: u32) {
        if !self.trace && addr >= LOW_WINDOW {
            let i = addr.wrapping_sub(self.base) as usize;
            if let Some(bytes) = self.ram.get_mut(i..i.wrapping_add(2)) {
                self.code_written |= i < self.code_len;
                bytes.copy_from_slice(&(value as u16).to_le_bytes());
                return;
            }
        }
        let region = if addr < LOW_WINDOW {
            self.low_write(addr, 2, value);
            Region::Low
        } else if let Some(i) = self.ram_index(addr, 2) {
            self.ram[i] = value as u8;
            self.ram[i + 1] = (value >> 8) as u8;
            Region::Ram
        } else if let Some(off) = self.timer_offset(addr, 2) {
            self.note_mmio(addr & !3, true, 2, value);
            self.timer_written = true;
            self.timer.write16(off, value as u16);
            Region::Mmio
        } else {
            self.note_mmio(addr & !3, true, 2, value);
            Region::Mmio
        };
        self.record(addr, 2, true, region, value);
    }

    #[inline]
    pub fn write32(&mut self, addr: u32, value: u32) {
        if !self.trace && addr >= LOW_WINDOW {
            let i = addr.wrapping_sub(self.base) as usize;
            if let Some(bytes) = self.ram.get_mut(i..i.wrapping_add(4)) {
                self.code_written |= i < self.code_len;
                bytes.copy_from_slice(&value.to_le_bytes());
                return;
            }
        }
        let region = if addr < LOW_WINDOW {
            self.low_write(addr, 4, value);
            Region::Low
        } else if let Some(i) = self.ram_index(addr, 4) {
            self.ram[i..i + 4].copy_from_slice(&value.to_le_bytes());
            Region::Ram
        } else if let Some(off) = self.timer_offset(addr, 4) {
            self.note_mmio(addr & !3, true, 4, value);
            self.timer_written = true;
            self.timer.write32(off, value);
            Region::Mmio
        } else {
            self.note_mmio(addr & !3, true, 4, value);
            Region::Mmio
        };
        self.record(addr, 4, true, region, value);
    }

    // ---- diagnostics --------------------------------------------------------

    /// Word address of every low slot that has been touched, ascending.
    pub fn low_touched(&self) -> Vec<(u32, LowSlot)> {
        let mut out = Vec::new();
        for (i, slot) in self.low.iter().enumerate() {
            if slot.writes > 0 || slot.reads > 0 {
                out.push((i as u32 * 4, *slot));
            }
        }
        out
    }

    /// Addresses that are still unmapped, ascending.
    ///
    /// The timer block (`timer::BASE..+timer::SIZE`) is a mapped device: its
    /// traffic is still counted and logged by `note_mmio` (counters, the
    /// per-address map, `device_writes`, `first_touch`), but it is not
    /// "unmapped" any more, so it no longer appears here.
    pub fn unmapped(&self) -> Vec<u32> {
        self.mmio
            .keys()
            .copied()
            .filter(|a| !(timer::BASE..timer::BASE + timer::SIZE).contains(a))
            .collect()
    }

    /// Value written to `addr`, with the pc that wrote it.
    ///
    /// `None` means "never written since boot" as far as the (bounded) log
    /// knows; [`Bus::last_write_overflow`] says whether the log was truncated.
    pub fn last_writer(&self, addr: u32) -> Option<(u32, u32, u8)> {
        self.last_write.get(&addr).copied()
    }

    /// Recent accesses performed by the instruction at `pc`, excluding the
    /// instruction fetch itself.
    pub fn accesses_by(&self, pc: u32) -> Vec<Access> {
        self.recent
            .iter()
            .filter(|a| a.pc == pc && !(a.addr == pc && !a.write))
            .copied()
            .collect()
    }

    /// Forget all diagnostics (keeps memory and low-register contents).
    pub fn clear_logs(&mut self) {
        self.recent.clear();
        self.last_write.clear();
        self.last_write_overflow = false;
        self.low_orphan_reads.clear();
        self.first_touch.clear();
        self.mmio.clear();
        self.mmio_reads = 0;
        self.mmio_writes = 0;
        self.device_writes.clear();
        self.low_reads = 0;
        self.low_writes = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bus() -> Bus {
        // 4 KiB of DRAM at 0x8000_0000, everything else is low/MMIO.
        Bus::new(0x8000_0000, vec![0u8; 0x1000])
    }

    #[test]
    fn low_words_read_back_what_was_written() {
        let mut b = bus();
        for (i, (addr, _)) in KNOWN_LOW_WORDS.iter().enumerate() {
            let value = 0x30cd_0000 + i as u32;
            assert_eq!(b.read32(*addr), 0, "slot {addr:#x} starts at its reset value");
            b.write32(*addr, value);
            assert_eq!(b.read32(*addr), value, "slot {addr:#x} must read back");
            // The word must be visible through a byte and a halfword read too.
            assert_eq!(b.read8(*addr), value & 0xff);
            assert_eq!(b.read16(*addr), value & 0xffff);
        }
    }

    #[test]
    fn partial_writes_merge_into_the_word() {
        let mut b = bus();
        b.write8(0x288, 0x11);
        b.write8(0x289, 0x22);
        b.write16(0x28a, 0x3344);
        assert_eq!(b.read32(0x288), 0x3344_2211);
        // A word write replaces the whole slot again.
        b.write32(0x288, 0xdead_beef);
        assert_eq!(b.read32(0x288), 0xdead_beef);
    }

    #[test]
    fn provenance_names_the_writer_and_flags_orphan_reads() {
        let mut b = bus();
        b.pc = 0x3060_0000;
        b.write32(0x54, 0x1234_5678);
        let slot = b.low_touched().into_iter().find(|(a, _)| *a == 0x54).unwrap().1;
        assert_eq!(slot.writes, 1);
        assert!(slot.written);
        assert_eq!(slot.last_writer_pc, 0x3060_0000);
        assert_eq!(slot.value, 0x1234_5678);

        b.pc = 0x3060_0004;
        assert_eq!(b.read32(0x58), 0);
        assert!(b.low_orphan_reads.contains(&0x58), "read-before-write is recorded");
        assert!(!b.low_orphan_reads.contains(&0x54));
    }

    #[test]
    fn mmio_still_returns_zero_and_is_logged() {
        let mut b = bus();
        b.pc = 0x3060_0100;
        assert_eq!(b.read32(0xb000_0000), 0);
        b.write32(0xb000_0004, 0xabcd);
        assert_eq!(b.mmio_reads, 1);
        assert_eq!(b.mmio_writes, 1);
        assert_eq!(b.unmapped(), vec![0xb000_0000, 0xb000_0004]);
        assert_eq!(b.first_touch.len(), 2);
        assert_eq!(b.first_touch[0].pc, 0x3060_0100);
    }

    #[test]
    fn ram_and_low_do_not_alias() {
        let mut b = bus();
        b.write32(0x8000_0000, 0xaabb_ccdd);
        assert_eq!(b.read32(0x8000_0000), 0xaabb_ccdd);
        b.write32(0x0, 0x1122_3344);
        assert_eq!(b.read32(0x0), 0x1122_3344);
        assert_eq!(b.read32(0x8000_0000), 0xaabb_ccdd, "low word must not shadow DRAM");
    }

    #[test]
    fn last_write_tracks_the_writer_pc() {
        let mut b = bus();
        b.trace = true;
        b.pc = 0x3060_0abc;
        b.write32(0x38, 0x34);
        assert_eq!(b.last_writer(0x38), Some((0x34, 0x3060_0abc, 4)));
        assert_eq!(b.last_writer(0x3c), None);
    }
}
