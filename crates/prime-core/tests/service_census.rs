// Task 1: the service census and its parity gate, measured on the real boot.

mod support;
use prime_core::svc::{self, ServiceState};
use support::{boot, SERIAL};

#[test]
fn every_reached_service_has_a_state_that_agrees_with_the_implementation() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut soc) = boot() else { return };
    soc.run(2_000_000);
    for row in svc::census() {
        let implemented = svc::usage().iter().find(|u| u.number == row.number).unwrap().implemented;
        match row.state {
            ServiceState::Unreached => panic!("reached 0x{:05x} is reported Unreached", row.number),
            ServiceState::Unimplemented { .. } => assert!(!implemented,
                "0x{:05x} claims no implementation but invoke() implemented it", row.number),
            _ => assert!(implemented,
                "0x{:05x} claims {} but invoke() did not implement it", row.number, "a state"),
        }
    }
}

#[test]
fn the_gate_counts_the_wall_we_measured() {
    let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(mut soc) = boot() else { return };
    soc.run(2_000_000);
    let g = svc::gate();
    assert_eq!(g.reached, 40, "40 distinct services at 2M steps after P3 (OSWaitForEvent error loop gone; GetActiveLCD derived)");
    assert_eq!(g.unimplemented, 7,
        "the follow-ups 2M unimplemented list: __wfopen/__wremove/_wchdir, the profile strings, SetSystemVariable/SetAutoPowerOff (DeviceIoControl and CloseHandle left it for the \\\\?\\ device table)");
    assert_eq!(g.derived, 1, "GetActiveLCD derived from armfir-2025-15270.elf@0x306056b0");
}
