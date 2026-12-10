# USB connectivity: the firmware's HID driver, served by the emulator

Date: 2026-12-10. Firmware `armfir-2025-15270.elf` (a G1 build, PID `0x1541`).
Branch `feature/usb-connectivity`. Wasm built from this tree:
`2f4fac6e65baab327576a610f8831f7782ed792433e4b81aad5ea416ec14a37b` (451,206 B).

## What the firmware does

Measured by running it, with the disassembly of `armfir.elf` to read the calls.

- It opens `\\?\USB` and drives it with `DeviceIoControl`:
  - `4`: enable the port.
  - `258`: send a report. The result counts as sent when nonzero; on 0 it sends
    again, five times in all.
  - `259`: register the receive callback, with a 256-byte input at `0x309d045c`.
    The callback is called with `(buffer, 64)` for every report from the host.
  - `263`: status; 0 means a host has configured the device.
- Plugging in and out are system UI events (`0x100`): key code 45 then 47 for an
  insertion, 36 for an ejection, each followed by a `0x4000` timer event. This is
  what PrimeShim's `usbdhid.c` posts.
- Reports are 64 bytes both ways.
- The firmware connects its receiver a little after the `259` call. A report
  delivered at the call itself is lost, so the emulator waits two timer cycles.

## The protocol on 64-byte reports

As PrimeDev speaks it on a G2, with these differences:

- The legacy INFO reply (`00 fa`) is 108 bytes and does not fit one report. It
  continues in a second report behind a sequence byte (`01`). Build 15515 is at
  `len-36`, `V0.050.640` at `len-32`.
- Messages: start frame `[01][id LE4][size LE4][55 bytes]`, then `[seq][63 bytes]`,
  with sequence numbers wrapping from 253 to 2.
- As a receiver the calculator ACKs about every 77 frames (`fe 01 seq 00 [pos LE4][id LE4]`),
  with `pos < size` until the last one. As a sender it stops after about 241 frames
  until the host ACKs what it got. PrimeDev ACKs every 64 frames.
- Files go as `F7 01 [size BE4][type][namelen][CRC LE2][UTF-16LE name][content]`.
  The CRC is CRC-16/CCITT (poly `0x1021`, init 0) over the first `size` bytes of
  the message with the CRC field zeroed; it matched 44 files of 44 in backups.
  The firmware drops a file with a wrong CRC. It ignored every compressed
  (`F7 03`) variant tried.
- Program and note text is UTF-16LE ending in a NUL.
- Screenshot `fc 08` takes some 122 M instructions to encode, `fc 0b` 13 M. The
  reply has the PNG at offset 13.

## The emulator's side

- `usb.rs` holds the port: plugged, enabled, the callback, its buffer, and queues of
  4096 reports from the host and 65536 to it.
- At a timer boundary with no host thread running, `soc.rs` writes the next report
  into the callback's buffer and starts the callback as a guest thread
  (`Scheduler::spawn_host`). When it returns, the next report goes.
- `svc::plug_usb` posts the plug events; unplugging empties the queues and forgets
  the callback, so the next plug starts from scratch.

## Checks

```sh
cargo test --offline --release -p prime-core --test usb
node web/usb-check.mjs
```

`tests/usb.rs` plays the host: it uploads a small program and one long enough to
wrap the sequence numbers twice, checks that a damaged one is refused, gets all
three back in a backup with valid CRCs, takes a screenshot, and plugs out and in
again. It also connects during the first-run setup and at 1, 300, 1000 and
2000 ms into the boot. PrimeDev's session, collector and encoders, run against
this build headless, connect, back up 44 files, upload a 5,000-character program,
a note and an app (with its 1,391-byte header kept), and get them back intact.
