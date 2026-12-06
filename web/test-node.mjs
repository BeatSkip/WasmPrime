// Kept so older notes keep working. The real headless check is verify.mjs,
// which imports the same machine.js flow the page uses; arguments pass through.
//
//   node verify.mjs            # armfir.elf
//   node verify.mjs --fw=img   # HPPrime_OS.img
import './verify.mjs';
