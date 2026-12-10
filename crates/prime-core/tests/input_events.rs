//! P4's GetEvent packet ABI and deterministic input queue.

mod support;

use prime_core::svc::{self, TouchPhase, UI_EVENT_PACKET_BYTES};
use support::{boot, call, scratch, SERIAL};

const GET_EVENT: u32 = 0x1003f;
const EVENT_KEY_BATCH: u32 = 0x0010_0010;
const EVENT_TOUCH: u32 = 0x0000_000f;
const EVENT_INDICATOR_TIMER: u32 = 0x20;
const KEY_DOWN: u32 = 16;
const KEY_UP: u32 = 0x0010_0000;

fn read_u16(soc: &prime_core::Soc, addr: u32) -> u16 {
    let off = (addr - soc.cpu.bus.base) as usize;
    u16::from_le_bytes([soc.cpu.bus.ram[off], soc.cpu.bus.ram[off + 1]])
}

fn read_u32(soc: &prime_core::Soc, addr: u32) -> u32 {
    let off = (addr - soc.cpu.bus.base) as usize;
    u32::from_le_bytes([
        soc.cpu.bus.ram[off],
        soc.cpu.bus.ram[off + 1],
        soc.cpu.bus.ram[off + 2],
        soc.cpu.bus.ram[off + 3],
    ])
}

fn get_event(soc: &mut prime_core::Soc, out: u32) {
    assert_eq!(call(soc, GET_EVENT, [out, 0, 0, 0]), 0);
}

#[test]
fn key_press_and_release_use_the_reference_batch_layout() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    svc::reset();
    let Some(mut soc) = boot() else { return };
    let out = scratch(&soc, 20);

    // Events may be staged from a replay feed before the first guest SVC; the
    // service layer's lazy per-CPU initialization must not discard them.
    assert!(svc::queue_key_event(0xe047, true));
    assert!(svc::queue_key_event(0xe047, false));

    for (entry_type, index) in [(KEY_DOWN, 0), (KEY_UP, 1)] {
        let off = out + index * UI_EVENT_PACKET_BYTES as u32;
        // Make stale bytes visible: GetEvent must clear the complete struct.
        for i in 0..UI_EVENT_PACKET_BYTES {
            soc.cpu.bus.write8(off + i as u32, 0xcc);
        }
        get_event(&mut soc, off);
        assert_eq!(read_u32(&soc, off + 4), EVENT_KEY_BATCH);
        assert_eq!(read_u16(&soc, off + 24), 1);
        assert_eq!(read_u32(&soc, off + 28), entry_type);
        assert_eq!(read_u16(&soc, off + 34), 0xe047);
        assert_eq!(read_u32(&soc, off + 40), 0, "unused multipress slots are zero");
        assert_eq!(read_u32(&soc, off + 120), 0, "the final unused entry is zero");
    }
}

#[test]
fn touch_batch_encodes_phase_finger_and_coordinates() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    svc::reset();
    let Some(mut soc) = boot() else { return };
    let out = scratch(&soc, 20);
    get_event(&mut soc, out);

    assert!(svc::queue_touch_events(&[
        (3, 120, 45, TouchPhase::Begin),
        (3, 124, 48, TouchPhase::Move),
        (3, 124, 48, TouchPhase::End),
    ]));
    get_event(&mut soc, out);

    assert_eq!(read_u32(&soc, out + 4), EVENT_TOUCH);
    assert_eq!(read_u16(&soc, out + 24), 3);
    let first = out + 28;
    assert_eq!(read_u32(&soc, first), 1);
    assert_eq!(read_u16(&soc, first + 4), 3);
    assert_eq!(read_u16(&soc, first + 6), 120);
    assert_eq!(read_u16(&soc, first + 8), 45);
    let last = first + 24;
    assert_eq!(read_u32(&soc, last), 8);
    assert_eq!(read_u16(&soc, last + 6), 124);
    assert_eq!(read_u16(&soc, last + 8), 48);
}

#[test]
fn event_queue_is_fifo_bounded_to_eight_and_drops_newest() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    svc::reset();
    let Some(mut soc) = boot() else { return };
    let out = scratch(&soc, 20);
    get_event(&mut soc, out);

    for code in 1..=8 {
        assert!(svc::queue_key_event(code, true), "queue accepts slot {code}");
    }
    assert!(!svc::queue_key_event(9, true), "ninth packet is dropped");
    for code in 1..=8 {
        get_event(&mut soc, out);
        assert_eq!(read_u16(&soc, out + 34), code, "FIFO packet {code}");
    }
}

#[test]
fn idle_indicator_heartbeat_uses_virtual_milliseconds() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    svc::reset();
    let Some(mut soc) = boot() else { return };
    let out = scratch(&soc, 20);
    get_event(&mut soc, out);

    soc.cpu.instructions = 999_999;
    get_event(&mut soc, out);
    assert_eq!(read_u32(&soc, out + 4), 0, "heartbeat is not early");
    soc.cpu.instructions = 1_000_000;
    get_event(&mut soc, out);
    assert_eq!(read_u32(&soc, out + 4), EVENT_INDICATOR_TIMER);
    get_event(&mut soc, out);
    assert_eq!(read_u32(&soc, out + 4), 0, "one heartbeat per virtual second");
    soc.cpu.instructions = 2_000_000;
    get_event(&mut soc, out);
    assert_eq!(read_u32(&soc, out + 4), EVENT_INDICATOR_TIMER);
}

#[test]
fn null_or_out_of_ram_output_is_ignored_without_mmio_writes() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    svc::reset();
    let Some(mut soc) = boot() else { return };
    let before = soc.cpu.bus.mmio_writes;
    assert_eq!(call(&mut soc, GET_EVENT, [0, 0, 0, 0]), 0);
    let outside = soc.cpu.bus.base + soc.cpu.bus.ram.len() as u32 - 4;
    assert_eq!(call(&mut soc, GET_EVENT, [outside, 0, 0, 0]), 0);
    assert_eq!(soc.cpu.bus.mmio_writes, before);
}
