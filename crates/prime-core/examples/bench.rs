//! Speed of the interpreter on real work, with a fingerprint of the complete
//! machine after each phase: an optimisation may change the times, never the
//! fingerprints.
//!
//!   cargo run --offline --release -p prime-core --example bench [--reference] [SHOTS_DIR]

use prime_core::{svc, Soc, StopReason, Vfs};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::Instant;

/// `--reference`: step by step through `Soc::run` instead of `Soc::run_fast`.
static REFERENCE: AtomicBool = AtomicBool::new(false);

const STEPS_PER_TICK: u32 = 1600;

fn run(soc: &mut Soc, ms: u64) {
    let steps = ms * 1000 * STEPS_PER_TICK as u64 / 80;
    let alive = if REFERENCE.load(Relaxed) {
        matches!(soc.run(steps).stop, StopReason::Budget)
    } else {
        soc.run_fast(steps)
    };
    assert!(alive, "fault {} at {:08x}", soc.last_fault, soc.cpu.r[15]);
}

fn press(soc: &mut Soc, keys: &[u16]) {
    for &key in keys {
        for down in [true, false] {
            assert!(svc::queue_key_event(key, down));
            run(soc, 100);
        }
    }
    run(soc, 2_000);
}

fn main() {
    let shots = std::env::args().skip(1).find(|a| !a.starts_with("--"));
    REFERENCE.store(std::env::args().any(|a| a == "--reference"), Relaxed);
    let image = std::fs::read("firmware/armfir-2025-15270.elf").expect("run from the repository root");
    let mut soc = Soc::boot(&image).unwrap();
    soc.cpu.bus.timer.set_steps_per_tick(STEPS_PER_TICK);
    svc::attach_workspace(Vfs::from_dir("workspace".as_ref()).unwrap());

    type Phase = fn(&mut Soc);
    let phases: [(&str, Phase); 5] = [
        ("boot", |soc| run(soc, 3_000)),
        ("2^9999 in CAS", |soc| press(soc, &[181, 90, 70, 83, 83, 83, 83, 13])),
        ("library", |soc| press(soc, &[177])),
        ("function app", |soc| press(soc, &[13, 145, 71, 68, 13])),
        ("plot and zoom", |soc| {
            for key in [178, 185, 185, 183, 183, 185, 183] {
                press(soc, &[key]);
            }
        }),
    ];
    let (mut total, mut total_time) = (0, 0.0);
    for (name, phase) in phases {
        let busy = |soc: &Soc| soc.cpu.instructions - soc.sched.idle_steps;
        let before = busy(&soc);
        let start = Instant::now();
        phase(&mut soc);
        let time = start.elapsed().as_secs_f64();
        let ran = busy(&soc) - before;
        println!(
            "{name:14} {:7.1} M  {:6.0} ms  {:6.1} MIPS  {:016x}",
            ran as f64 / 1e6, time * 1e3, ran as f64 / time / 1e6, soc.fingerprint()
        );
        total += ran;
        total_time += time;
        if let (Some(dir), Some(lcd)) = (&shots, svc::active_lcd(&soc.cpu)) {
            let at = (lcd.buffer_va - soc.cpu.bus.base) as usize;
            let pixels = &soc.cpu.bus.ram[at..at + 320 * 240 * 4];
            std::fs::write(format!("{dir}/{name}.raw"), pixels).unwrap();
        }
    }
    println!("{:14} {:7.1} M  {:6.0} ms  {:6.1} MIPS", "total", total as f64 / 1e6, total_time * 1e3, total as f64 / total_time / 1e6);
}
