// Headless check of the USB port in the wasm build, through the same runtime
// code as the page: plug in, identify, replug, survive a restart.
//
//   node web/usb-check.mjs

import { readFile } from 'node:fs/promises';
import { instantiateWasm } from './machine.js';
import { Calculator } from './calculator-runtime.js';

const file = async (path) => new Uint8Array(await readFile(new URL(path, import.meta.url)));
let failed = 0;
function check(name, ok, detail = '') {
  console.log(`${ok ? 'ok    ' : 'FAILED'} ${name}${detail ? ` — ${detail}` : ''}`);
  if (!ok) failed += 1;
}

const machine = await instantiateWasm(await file('./prime_wasm.wasm'));
machine.attachDisk(await file('./disk.bin'));
const calc = new Calculator(machine, await file('../firmware/armfir-2025-15270.elf'));
const advance = (ms) => {
  for (let i = 0; i < ms; i += 1) calc.advance(1);
  calc.translator.compileNow();
};

/** Plug in, ask for the device information, and collect what comes back. */
function connect() {
  const seen = { reports: [], ready: false, closed: null };
  calc.plug({
    onReport: (report) => seen.reports.push(report),
    onReady: () => { seen.ready = true; },
    onClose: (reason) => { seen.closed = reason; },
  });
  calc.sendReport(new Uint8Array([0x00, 0xfa]));
  return seen;
}
const identified = ({ reports }) => reports.length >= 2 && reports[0].length === 64 && reports[0][1] === 0xfa;

const first = connect();
advance(6000);
check('a cable plugged in at power-on is noticed', first.ready && identified(first), `${first.reports.length} reports`);

const second = connect();
check('a second connection ends the first', first.closed !== null, first.closed);
advance(4000);
check('and starts from scratch', second.ready && identified(second));

calc.restart();
check('a restart ends the connection', second.closed !== null, second.closed);
const third = connect();
advance(6000);
check('it can be plugged in again', identified(third));

calc.unplug();
const before = third.reports.length;
calc.sendReport(new Uint8Array([0x00, 0xfa]));
advance(1000);
check('nothing arrives after unplugging', third.reports.length === before && third.closed === null);
check('the port is unplugged', machine.ex.prime_usb_state() === 0);
check('the machine is alive', calc.alive);
process.exitCode = failed ? 1 : 0;
