//! The firmware's own connectivity protocol over the emulated USB port, with a
//! minimal host on the other side. What the tests send and expect was measured
//! on this firmware: docs/evidence/2026-12-10-usb-connectivity.md.

mod support;
use prime_core::{svc, usb::REPORT_BYTES, Soc, Vfs};
use support::{boot, workspace, SERIAL};

const INFOS: u8 = 0xfa;
const SCREEN: u8 = 0xfc;
const BACKUP: u8 = 0xf9;
const FILE: u8 = 0xf7;
const PROGRAM: u8 = 6;

/// Frames the host takes in before it acknowledges; the calculator waits for
/// that after some 240.
const WINDOW: usize = 64;

struct Incoming {
    id: u32,
    size: usize,
    data: Vec<u8>,
    sequence: u8,
    frames: usize,
}

struct Host {
    soc: Soc,
    next_id: u32,
    incoming: Option<Incoming>,
    legacy: Vec<u8>,
}

fn next(sequence: u8) -> u8 {
    if sequence == 253 { 2 } else { sequence + 1 }
}

impl Host {
    fn new(fresh: bool) -> Option<Self> {
        let mut soc = boot()?;
        soc.cpu.bus.timer.set_steps_per_tick(800);
        let mut vfs = Vfs::from_dir(&workspace()).unwrap();
        if fresh {
            vfs.forget_settings();
        }
        svc::attach_workspace(vfs);
        Some(Self { soc, next_id: 1, incoming: None, legacy: Vec::new() })
    }

    /// Plug in and switch to protocol version 2.
    fn connect(&mut self) {
        assert!(svc::plug_usb(&mut self.soc.cpu, true));
        assert!(self.soc.usb_send(&[0, INFOS]), "queued until the firmware listens");
        self.run(4_000);
        assert_eq!(self.legacy[..6], [INFOS, 1, 0, 0, 0, 0x6c], "identified itself");
        assert!(self.soc.usb_send(&[0xff, 0xec]));
    }

    /// Run for `ms` and return the messages that arrived.
    fn run(&mut self, ms: u64) -> Vec<Vec<u8>> {
        let mut messages = Vec::new();
        for _ in 0..ms {
            assert!(self.soc.run_fast(10_000), "the firmware crashed");
            while let Some(report) = self.soc.cpu.usb.host_receive() {
                messages.extend(self.receive(&report));
            }
        }
        messages
    }

    fn receive(&mut self, report: &[u8; REPORT_BYTES]) -> Option<Vec<u8>> {
        let word = |at: usize| u32::from_le_bytes(report[at..at + 4].try_into().unwrap());
        match (report[0], &mut self.incoming) {
            (0xfe | 0xff, _) => return None,
            (1, None) if self.legacy.len() < 0x72 => self.legacy.extend(&report[1..]),
            (0, None) => self.legacy = report[1..].to_vec(),
            (1, None) => {
                let (id, size, data) = (word(1), word(5) as usize, report[9..].to_vec());
                self.incoming = Some(Incoming { id, size, data, sequence: 1, frames: 1 });
            }
            (sequence, Some(m)) => {
                assert_eq!(sequence, next(m.sequence), "frames arrive in order");
                m.data.extend(&report[1..]);
                m.sequence = sequence;
                m.frames += 1;
            }
            _ => panic!("a frame without a start: {report:02x?}"),
        }
        let m = self.incoming.as_ref()?;
        let complete = m.data.len() >= m.size;
        if complete || m.frames % WINDOW == 0 {
            let mut ack = vec![0xfe, 1, m.sequence, 0];
            ack.extend((m.data.len().min(m.size) as u32).to_le_bytes());
            ack.extend(m.id.to_le_bytes());
            assert!(self.soc.usb_send(&ack));
        }
        if !complete {
            return None;
        }
        let mut m = self.incoming.take()?;
        m.data.truncate(m.size);
        Some(m.data)
    }

    fn send(&mut self, message: &[u8]) {
        let (first, rest) = message.split_at(message.len().min(REPORT_BYTES - 9));
        let mut frame = vec![1];
        frame.extend(self.next_id.to_le_bytes());
        frame.extend((message.len() as u32).to_le_bytes());
        frame.extend(first);
        self.next_id += 1;
        assert!(self.soc.usb_send(&frame));
        let mut sequence = 1;
        for chunk in rest.chunks(REPORT_BYTES - 1) {
            sequence = next(sequence);
            assert!(self.soc.usb_send(&[&[sequence], chunk].concat()));
        }
    }
}

fn utf16(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

/// CRC-16/CCITT over the first `size` bytes of the message, its own field zero.
fn crc(message: &[u8]) -> u16 {
    let size = u32::from_be_bytes(message[2..6].try_into().unwrap()) as usize;
    let mut zeroed = message.to_vec();
    zeroed[8..10].fill(0);
    zeroed[..size].iter().fold(0, |crc, byte| {
        (0..8).fold(crc ^ (*byte as u16) << 8, |c, _| if c & 0x8000 != 0 { c << 1 ^ 0x1021 } else { c << 1 })
    })
}

fn file(kind: u8, name: &str, content: &[u8]) -> Vec<u8> {
    let name = utf16(name);
    let mut message = vec![FILE, 1];
    message.extend((4 + name.len() as u32 + content.len() as u32).to_be_bytes());
    message.extend([kind, name.len() as u8, 0, 0]);
    message.extend([&name, content].concat());
    let crc = crc(&message);
    message[8..10].copy_from_slice(&crc.to_le_bytes());
    message
}

fn has(path: &str) -> bool {
    svc::with_workspace(|vfs| vfs.file(path).is_some()).unwrap()
}

#[test]
fn files_travel_both_ways() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut host) = Host::new(false) else { return };
    host.run(3_000);
    host.connect();

    let source = |name: &str, lines| format!("EXPORT {name}()\nBEGIN\nEND;\n{}\0", "// filler\n".repeat(lines));
    let small = file(PROGRAM, "SMALL", &utf16(&source("SMALL", 0)));
    // Long enough for the sequence numbers to wrap, twice.
    let large = file(PROGRAM, "LARGE", &utf16(&source("LARGE", 1_900)));
    assert!(large.len() > 2 * 252 * 63);
    let mut damaged = file(PROGRAM, "DAMAGED", &utf16(&source("DAMAGED", 0)));
    damaged[8] ^= 1;
    for message in [&small, &large, &damaged] {
        host.send(message);
        host.run(3_000);
    }
    assert!(has("C:\\DATA\\SMALL.hpprgm") && has("C:\\DATA\\LARGE.hpprgm"));
    assert!(!has("C:\\DATA\\DAMAGED.hpprgm"), "the firmware checks the CRC");

    host.send(&[BACKUP, 1]);
    let backup = host.run(15_000);
    let (end, files) = backup.split_last().expect("a backup");
    assert_eq!(end[..], [BACKUP, 1, 0, 0, 0, 0]);
    assert!(files.len() > 40 && files.iter().all(|m| m[0] == FILE && crc(m).to_le_bytes() == m[8..10]));
    let content = |m: &[u8]| m[10 + m[7] as usize..].to_vec();
    for sent in [small, large] {
        let name = &sent[6..10 + sent[7] as usize];
        let got = files.iter().find(|m| m[6..8] == name[..2] && m[10..].starts_with(&name[4..])).expect("sent back");
        assert!(content(got).starts_with(&content(&sent)));
    }

    host.send(&[SCREEN, 11]);
    let screen = host.run(3_000);
    assert!(screen.iter().any(|m| m[0] == SCREEN && m[13..17] == *b"\x89PNG"), "a screenshot");

    assert!(svc::plug_usb(&mut host.soc.cpu, false));
    host.run(1_000);
    assert!(!host.soc.usb_send(&[0, INFOS]), "unplugged");
    host.legacy.clear();
    host.connect();
    assert_eq!(svc::gate().unimplemented, 0);
}

#[test]
fn a_calculator_in_its_first_run_setup_answers_too() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut host) = Host::new(true) else { return };
    host.run(3_000);
    host.connect();
}

#[test]
fn plugging_in_during_the_boot() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for ms in [1, 300, 1_000, 2_000] {
        let Some(mut host) = Host::new(false) else { return };
        host.run(ms);
        eprintln!("plug at {ms} ms");
        host.connect();
    }
}
