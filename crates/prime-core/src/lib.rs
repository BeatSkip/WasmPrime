//! HP Prime G2 SoC emulation core.
//!
//! Milestone 0: ARMv7-A/Thumb-2 interpreter, DDR model at `0x8000_0000`, HLE
//! boot of an OS update image, and evidence collection for the peripherals the
//! firmware touches next.

pub mod bus;
pub mod cpu;
pub mod feed;
mod heap;
pub mod jit;
pub mod loader;
pub mod sched;
pub mod soc;
pub mod svc;
pub mod timer;
pub mod usb;
pub mod vfs;

pub use bus::{Bus, FirstTouch};
pub use cpu::{Cpu, CpuContext, Fault};
pub use feed::{Feed, FeedError};
pub use loader::{ImageInfo, LoadError, DEFAULT_BASE};
pub use sched::GuestThreadReport;
pub use soc::{RunReport, Soc, StopReason};
pub use vfs::{Entry, Vfs};

/// One-shot helper: boot `image` and run up to `max_steps` instructions.
pub fn boot_and_run(image: &[u8], max_steps: u64) -> Result<RunReport, LoadError> {
    let mut soc = Soc::boot(image)?;
    Ok(soc.run(max_steps))
}
