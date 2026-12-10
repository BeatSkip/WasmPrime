//! The calculator as a user meets it: real firmware, real disk, real input, and
//! the pixels that come out. Every pinned screen was looked at before it was
//! pinned (docs/evidence/2026-12-10-boot-to-home.md).

mod support;
use prime_core::{feed::Fnv64, svc, svc::TouchPhase, Soc, Vfs};
use support::{boot, workspace, SERIAL};

const KEY_1: u16 = 89;
const KEY_2: u16 = 90;
const KEY_PLUS: u16 = 185;
const KEY_ENTER: u16 = 13;
const KEY_APPS: u16 = 177;

/// 800 steps per 80 µs tick: a 10 MIPS calculator. At the 1 MIPS default the
/// firmware cannot keep up with a finger, and gestures get lost.
const STEPS_PER_TICK: u32 = 800;

fn run(soc: &mut Soc, ms: u64) {
    let report = soc.run(ms * 1000 * STEPS_PER_TICK as u64 / 80);
    assert!(matches!(report.stop, prime_core::StopReason::Budget), "{:?}", report.stop);
}

fn press(soc: &mut Soc, code: u16) {
    for down in [true, false] {
        assert!(svc::queue_key_event(code, down));
        run(soc, 100);
    }
}

fn touch(soc: &mut Soc, path: &[(u16, u16)]) {
    let last = path[path.len() - 1];
    for (i, &(x, y)) in path.iter().enumerate() {
        let phase = if i == 0 { TouchPhase::Begin } else { TouchPhase::Move };
        assert!(svc::queue_touch_events(&[(0, x, y, phase)]));
        run(soc, 30);
    }
    assert!(svc::queue_touch_events(&[(0, last.0, last.1, TouchPhase::End)]));
    run(soc, 100);
}

/// Hash of the screen below the title bar, whose clock moves. With
/// `PRIME_SHOTS=dir` the whole 320x240 BGRX screen is also saved as `name.raw`.
fn screen(soc: &Soc, name: &str) -> u64 {
    let lcd = svc::active_lcd(&soc.cpu).expect("the firmware set up its screen");
    let start = (lcd.buffer_va - soc.cpu.bus.base) as usize;
    let pixels = &soc.cpu.bus.ram[start..start + 320 * 240 * 4];
    if let Ok(dir) = std::env::var("PRIME_SHOTS") {
        std::fs::write(format!("{dir}/{name}.raw"), pixels).unwrap();
    }
    let mut hash = Fnv64::new();
    hash.write(&pixels[20 * 320 * 4..]);
    hash.finish()
}

fn calculator(fresh: bool) -> Option<Soc> {
    let mut soc = boot()?;
    soc.cpu.bus.timer.set_steps_per_tick(STEPS_PER_TICK);
    let mut vfs = Vfs::from_dir(&workspace()).unwrap();
    if fresh {
        vfs.forget_settings();
    }
    svc::attach_workspace(vfs);
    Some(soc)
}

#[test]
fn one_plus_two_is_three() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut soc) = calculator(false) else { return };
    run(&mut soc, 3_000);
    let home = screen(&soc, "1-home");
    for key in [KEY_1, KEY_PLUS, KEY_2, KEY_ENTER] {
        press(&mut soc, key);
    }
    run(&mut soc, 1_000);
    let sum = screen(&soc, "2-sum");
    press(&mut soc, KEY_APPS);
    run(&mut soc, 1_000);
    let library = screen(&soc, "3-library");
    assert_eq!(
        [home, sum, library],
        [206901947893582943, 11819605507994457368, 1566455746944596792],
        "home, `1+2 = 3` in the history, application library"
    );
    assert!(soc.report(prime_core::StopReason::Budget).idle_steps > 5_000_000, "it waits for input");
    assert_eq!(svc::gate().unimplemented, 0);
}

#[test]
fn a_fresh_calculator_walks_through_its_first_run_setup_in_english() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut soc) = calculator(true) else { return };
    run(&mut soc, 3_000);
    let slide: Vec<_> = (0..=10).map(|i| (160 + 15 * i, 120)).collect();
    touch(&mut soc, &slide);
    run(&mut soc, 1_000);
    let language = screen(&soc, "4-language");
    for _ in 0..4 {
        touch(&mut soc, &[(295, 230)]); // OK
        run(&mut soc, 1_000);
    }
    let home = screen(&soc, "5-english-home");
    assert_eq!(
        [language, home],
        [2303913743018025563, 13930505094996451575],
        "language list, English home"
    );
}

/// `run_fast` is an optimisation, not another calculator: after the same input
/// in uneven slices, and through a change of speed, every register and every
/// byte of RAM agrees with the step-by-step reference.
#[test]
fn running_fast_changes_nothing() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut prints = Vec::new();
    for fast in [false, true] {
        let Some(mut soc) = calculator(false) else { return };
        let mut go = |steps: u64| {
            for slice in [1, steps / 7, steps - steps / 7 - 1] {
                if fast {
                    assert!(soc.run_fast(slice));
                } else {
                    assert!(matches!(soc.run(slice).stop, prime_core::StopReason::Budget));
                }
            }
            soc.fingerprint()
        };
        let mut print = vec![go(20_000_000)];
        for key in [KEY_1, KEY_PLUS, KEY_2, KEY_ENTER, KEY_APPS] {
            for down in [true, false] {
                assert!(svc::queue_key_event(key, down));
                go(1_000_000);
            }
        }
        print.push(go(5_000_000));
        let before = svc::clock_ms(&soc.cpu);
        soc.set_speed(4 * STEPS_PER_TICK);
        assert_eq!(svc::clock_ms(&soc.cpu), before, "a change of speed does not move the clock");
        for steps in [40_000_000, 777] {
            assert!(if fast { soc.run_fast(steps) } else { matches!(soc.run(steps).stop, prime_core::StopReason::Budget) });
        }
        assert_eq!(svc::clock_ms(&soc.cpu) - before, 1_000, "40 MIPS for a second");
        print.push(soc.fingerprint());
        prints.push(print);
    }
    assert_eq!(prints[0], prints[1]);
}
