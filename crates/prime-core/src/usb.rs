//! The calculator's USB device port: 64-byte HID reports between the firmware
//! and whatever the host plugged in.
//!
//! The firmware speaks HP's connectivity protocol itself. It opens `\\?\USB`,
//! registers a receive callback (ioctl 259) and sends with ioctl 258
//! (refs/primeshim/src/usbdhid.c, `usbd_deviceio_handler`). This module is only
//! the cable: it carries reports and knows nothing about their contents.
//!
//! PrimeShim calls the receive callback from a host thread of its own, one
//! report at a time. Here that is a guest thread ([`crate::sched`]) started by
//! [`crate::Soc`] per report, so it is scheduled like any other.

use std::collections::VecDeque;

/// Every report is this long in both directions (the report descriptor in
/// refs/primeshim/src/usbdhid.c); shorter data is padded with zeros.
pub const REPORT_BYTES: usize = 64;

pub type Report = [u8; REPORT_BYTES];

/// Reports waiting for the firmware. Enough for the largest message of the
/// protocol, with the sender still told to hold back eventually.
const RX_CAPACITY: usize = 4096;
/// Reports waiting for the host. A host that stops reading loses the newest.
const TX_CAPACITY: usize = 1 << 16;

#[derive(Debug, Default)]
pub struct Usb {
    plugged: bool,
    /// The firmware enabled reception (ioctl 4).
    pub(crate) enabled: bool,
    /// Guest function `void on_report(const uint8_t *data, int len)`.
    pub(crate) callback: u32,
    /// Timer cycles to wait before the callback may run. The firmware registers
    /// it just before it connects the receiver behind it (0x309fb960), and a
    /// report in between would be dropped.
    settle: u32,
    /// Guest buffer the callback reads its report from.
    pub(crate) buffer: u32,
    /// Scheduler id of the thread running the callback.
    pub(crate) thread: Option<u32>,
    rx: VecDeque<Report>,
    tx: VecDeque<Report>,
}

impl Usb {
    pub fn plugged(&self) -> bool {
        self.plugged
    }

    /// Connect or disconnect the cable. Reports under way are lost, and the
    /// firmware sets up reception anew for every connection.
    pub(crate) fn set_plugged(&mut self, plugged: bool) {
        self.plugged = plugged;
        self.enabled = false;
        self.callback = 0;
        self.rx.clear();
        self.tx.clear();
    }

    /// Can the firmware receive? It sets that up some time after the plug-in.
    pub fn ready(&self) -> bool {
        self.plugged && self.enabled && self.callback != 0
    }

    /// Queue one report for the firmware. `false`: not plugged in, longer than
    /// a report, or the queue is full and it must be sent again later.
    pub fn host_send(&mut self, data: &[u8]) -> bool {
        if !self.plugged || data.len() > REPORT_BYTES || self.rx.len() >= RX_CAPACITY {
            return false;
        }
        self.rx.push_back(padded(data));
        true
    }

    /// Take the oldest report the firmware sent.
    pub fn host_receive(&mut self) -> Option<Report> {
        self.tx.pop_front()
    }

    /// The firmware registers its receive callback.
    pub(crate) fn register(&mut self, callback: u32) {
        self.callback = callback;
        self.settle = 2;
    }

    /// One cycle of the calculator's timer passed.
    pub(crate) fn on_timer(&mut self) {
        self.settle = self.settle.saturating_sub(1);
    }

    /// The next report for the callback, when there is one to run.
    pub(crate) fn take_rx(&mut self) -> Option<Report> {
        if self.ready() && self.settle == 0 && self.buffer != 0 { self.rx.pop_front() } else { None }
    }

    /// The firmware sends `data`, split into reports. `false` when nobody is
    /// listening.
    pub(crate) fn guest_send(&mut self, data: &[u8]) -> bool {
        let reports = data.len().div_ceil(REPORT_BYTES);
        if !self.plugged || reports == 0 || self.tx.len() + reports > TX_CAPACITY {
            return false;
        }
        self.tx.extend(data.chunks(REPORT_BYTES).map(padded));
        true
    }
}

fn padded(data: &[u8]) -> Report {
    let mut report = [0; REPORT_BYTES];
    report[..data.len()].copy_from_slice(data);
    report
}
