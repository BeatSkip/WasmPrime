// Small instruction decoder for the demo's wall panel.
//
// Scope, stated up front: this decodes the encodings the firmware actually
// reaches (ARM branches, block transfers/pop-push, data processing, single
// data transfer, BX/BLX, MOVW/MOVT, SVC; Thumb-16 branches, push/pop, ALU,
// loads/stores) and prints `? 0x…` for everything else. It never guesses
// operands it is not sure about, and the raw word is always shown next to it,
// so the page and the CLI tell the same story without inventing one.
//
// Where the core is deliberately loose, this follows the core, not the ARM ARM:
// `prime-core` treats any word with cond=1111 and bits 27..25 = 101 as
// BLX-immediate (it ignores the H bit), so the demo prints `blx` there too and
// notes the mode switch.

const CONDITIONS = ['eq', 'ne', 'cs', 'cc', 'mi', 'pl', 'vs', 'vc', 'hi', 'ls', 'ge', 'lt', 'gt', 'le', '', ''];

const DP_OPS = [
  'and', 'eor', 'sub', 'rsb', 'add', 'adc', 'sbc', 'rsc',
  'tst', 'teq', 'cmp', 'cmn', 'orr', 'mov', 'bic', 'mvn',
];

const TEST_OPS = new Set(['tst', 'teq', 'cmp', 'cmn']);
const UNARY_OPS = new Set(['mov', 'mvn']);

/** `r0`..`r15`, with sp/lr/pc naming for the registers people read. */
export function regName(index) {
  if (index === 13) return 'sp';
  if (index === 14) return 'lr';
  if (index === 15) return 'pc';
  return 'r' + index;
}

export function hexWord(value) {
  return '0x' + (value >>> 0).toString(16);
}

function signExtend24(value) {
  return (value << 8) >> 8;
}

function signExtend8(value) {
  return (value << 24) >> 24;
}

/**
 * `{r4,r15}` — raw register numbers inside lists, matching the CLI's text.
 * Aliases (sp/lr/pc) are only used for operands, never inside a list.
 */
function regList(bits) {
  const names = [];
  for (let i = 0; i < 16; i += 1) {
    if (bits & (1 << i)) names.push('r' + i);
  }
  return '{' + names.join(',') + '}';
}

function armOperand2(word) {
  if ((word >>> 25) & 1) {
    // Immediate with 8-bit rotate.
    const imm8 = word & 0xff;
    const rotate = ((word >>> 8) & 0xf) * 2;
    const value = rotate === 0 ? imm8 : ((imm8 >>> rotate) | (imm8 << (32 - rotate))) >>> 0;
    return '#0x' + value.toString(16);
  }
  const rm = word & 0xf;
  const shiftType = (word >>> 5) & 3;
  const shiftNames = ['lsl', 'lsr', 'asr', 'ror'];
  let text = regName(rm);
  if ((word >>> 4) & 1) {
    text += ', ' + shiftNames[shiftType] + ' ' + regName((word >>> 8) & 0xf);
  } else {
    const amount = (word >>> 7) & 0x1f;
    if (amount !== 0) text += ', ' + shiftNames[shiftType] + ' #' + amount;
  }
  return text;
}

function armBlockTransfer(word, suffix) {
  const load = (word >>> 20) & 1;
  const writeback = (word >>> 21) & 1;
  const pre = (word >>> 24) & 1;
  const up = (word >>> 23) & 1;
  const rn = (word >>> 16) & 0xf;
  const list = regList(word & 0xffff);
  if (rn === 13 && writeback) {
    if (load) return 'pop' + suffix + ' ' + list;
    return 'push' + suffix + ' ' + list;
  }
  const addressing = pre ? (up ? 'ib' : 'da') : (up ? 'ia' : 'db');
  const base = regName(rn) + (writeback ? '!' : '');
  const mnemonic = (load ? 'ldm' : 'stm') + addressing + suffix;
  return `${mnemonic} ${base}${list.startsWith('{') ? ',' + list : ' ' + list}`;
}

function armSingleTransfer(word, suffix) {
  const load = (word >>> 20) & 1;
  const byte = (word >>> 22) & 1;
  const pre = (word >>> 24) & 1;
  const up = (word >>> 23) & 1;
  const writeback = (word >>> 21) & 1;
  const rn = (word >>> 16) & 0xf;
  const rd = (word >>> 12) & 0xf;
  const immediate = word & 0xfff;
  const mnemonic = (load ? 'ldr' : 'str') + (byte ? 'b' : '') + suffix;
  const offset = immediate === 0 ? '' : (up ? `,#${immediate}` : `,#-${immediate}`);
  const bang = writeback ? '!' : '';
  if (pre) return `${mnemonic} ${regName(rd)},[${regName(rn)}${offset}]${bang}`;
  return `${mnemonic} ${regName(rd)},[${regName(rn)}],${up ? '' : '-'}#${immediate}`;
}

/** ARM (32-bit, A32) word → mnemonic text. */
export function decodeArm(word, pc) {
  const cond = (word >>> 28) & 0xf;
  const suffix = cond === 0xe ? '' : CONDITIONS[cond];
  const group = (word >>> 25) & 7;

  if (cond === 0xf) {
    if (group === 5) {
      // The core decodes cond=1111 + 101 as BLX-immediate (H bit ignored).
      const offset = signExtend24(word & 0xffffff) << 2;
      const target = (pc + 8 + offset) >>> 0;
      return `blx ${hexWord(target)}  (core: mode switch to thumb)`;
    }
    if (group === 7) return `svc #${word & 0xffffff}`;
    return '? ' + hexWord(word);
  }

  if (group === 5) {
    const link = (word >>> 24) & 1;
    const offset = signExtend24(word & 0xffffff) << 2;
    const target = (pc + 8 + offset) >>> 0;
    return `${link ? 'bl' : 'b'}${suffix} ${hexWord(target)}`;
  }
  if (group === 4) return armBlockTransfer(word, suffix);
  if ((word & 0x0ffffff0) === 0x012fff10) return `bx${suffix} ${regName(word & 0xf)}`;
  if ((word & 0x0ffffff0) === 0x012fff30) return `blx${suffix} ${regName(word & 0xf)}`;
  if ((word & 0x0fb00ff0) === 0x01000090) {
    const byte = (word >>> 22) & 1;
    const rn = (word >>> 16) & 0xf;
    const rd = (word >>> 12) & 0xf;
    const rm = word & 0xf;
    return `swp${byte ? 'b' : ''}${suffix} ${regName(rd)},${regName(rm)},[${regName(rn)}]`;
  }
  if ((word & 0x0ff00000) === 0x03000000) {
    const imm = (((word >>> 4) & 0xf000) | (word & 0xfff)) >>> 0;
    return `movw${suffix} ${regName((word >>> 12) & 0xf)},#${hexWord(imm)}`;
  }
  if ((word & 0x0ff00000) === 0x03400000) {
    const imm = (((word >>> 4) & 0xf000) | (word & 0xfff)) >>> 0;
    return `movt${suffix} ${regName((word >>> 12) & 0xf)},#${hexWord(imm)}`;
  }
  if (group === 2) return armSingleTransfer(word, suffix);
  if (group === 0 || group === 1) {
    const opcode = (word >>> 21) & 0xf;
    const name = DP_OPS[opcode];
    const setFlags = (word >>> 20) & 1;
    const sFlag = setFlags ? 's' : '';
    const rn = (word >>> 16) & 0xf;
    const rd = (word >>> 12) & 0xf;
    const operand2 = armOperand2(word);
    if (TEST_OPS.has(name)) return `${name}${suffix} ${regName(rn)},${operand2}`;
    if (UNARY_OPS.has(name)) return `${name}${suffix}${sFlag} ${regName(rd)},${operand2}`;
    return `${name}${suffix}${sFlag} ${regName(rd)},${regName(rn)},${operand2}`;
  }
  return '? ' + hexWord(word);
}

/** Thumb-16 halfword → mnemonic text. */
export function decodeThumb16(hw, pc) {
  const top = hw >>> 12;

  // push/pop
  if ((hw & 0xf600) === 0xb400) {
    const bits = (hw & 0xff) | ((hw >>> 8) & 1 ? (hw & 0x0800 ? 1 << 15 : 1 << 14) : 0);
    const name = (hw & 0x0800) ? 'pop' : 'push';
    return `${name} ${regList(bits)}`;
  }
  // bx / blx register. Mask 0xff07 keeps bit 7 (the link bit) variable and
  // forces the low three bits to 000, so both 0x47_0 (bx) and 0x47_8 (blx) hit;
  // masking bit 7 out here is what once rendered `blx r2` as `bics r0,r2`.
  if ((hw & 0xff07) === 0x4700) {
    const rm = (hw >>> 3) & 0xf;
    return `${(hw & 0x0080) ? 'blx' : 'bx'} ${regName(rm)}`;
  }
  // ldr/str rd,[sp,#imm]
  if (top === 0x9) {
    const load = (hw >>> 11) & 1;
    return `${load ? 'ldr' : 'str'} r${(hw >>> 8) & 7},[sp,#${(hw & 0xff) * 4}]`;
  }
  // conditional branch
  if (top === 0xd && ((hw >>> 8) & 0xf) < 0xe) {
    const cond = (hw >>> 8) & 0xf;
    const offset = signExtend8(hw & 0xff) << 1;
    const target = (pc + 4 + offset) >>> 0;
    return `b${CONDITIONS[cond]} ${hexWord(target)}`;
  }
  if (top === 0xd && ((hw >>> 8) & 0xf) === 0xf) return `svc #${hw & 0xff}`;
  // unconditional branch
  if (top === 0xe) {
    const offset = signExtend8(hw & 0x7ff) << 1;
    const target = (pc + 4 + offset) >>> 0;
    return `b ${hexWord(target)}`;
  }
  // movs/cmp/adds/subs #imm8 (format 2): bits 15:13 = 001, bits 12:11 pick the
  // operation, bits 10:8 the register, bits 7:0 the immediate. Deriving the
  // mnemonic from the op field is what keeps `cmp #imm8` from printing as
  // `movs` — the old `top === 0x2` branch named only the movs half.
  if ((hw & 0xe000) === 0x2000) {
    const op = (hw >>> 11) & 3;
    return `${['movs', 'cmp', 'adds', 'subs'][op]} r${(hw >>> 8) & 7},#${hw & 0xff}`;
  }
  // ALU register ops
  if (top === 0x4) {
    const op = (hw >>> 6) & 0xf;
    const names = ['ands', 'eors', 'lsls', 'lsrs', 'asrs', 'adcs', 'sbcs', 'rors', 'tst', 'rsbs', 'cmp', 'cmn', 'orrs', 'muls', 'bics', 'mvns'];
    return `${names[op]} r${hw & 7},r${(hw >>> 3) & 7}`;
  }
  // loads/stores, register offset
  if (top === 0x5) {
    const load = (hw >>> 11) & 1;
    const byte = (hw >>> 12) & 1;
    const op = (hw >>> 9) & 3;
    const kind = byte ? (op === 0 ? 'strb' : op === 1 ? 'ldrb' : op === 2 ? 'ldrsb' : 'ldrsb') : (load ? 'ldr' : 'str');
    return `${kind} r${hw & 7},[r${(hw >>> 3) & 7},r${(hw >>> 6) & 7}]`;
  }
  if (top === 0x6 || top === 0x7 || top === 0x8) {
    const load = (hw >>> 11) & 1;
    const byte = (hw >>> 12) & 1;
    const imm = ((hw >>> 6) & 0x1f) * (byte ? 1 : 4);
    const name = (load ? 'ldr' : 'str') + (byte ? 'b' : '');
    return `${name} r${hw & 7},[r${(hw >>> 3) & 7},#${imm}]`;
  }
  if (top === 0xa) return `add r${(hw >>> 8) & 7},pc,#${(hw & 0xff) * 4}`;
  if ((hw & 0xff00) === 0xb000) {
    const imm = (hw & 0x7f) * 4;
    return (hw & 0x80) ? `sub sp,#${imm}` : `add sp,#${imm}`;
  }
  if ((hw & 0xf000) === 0xc000) {
    const load = (hw >>> 11) & 1;
    const rn = (hw >>> 8) & 7;
    return `${load ? 'ldmia' : 'stmia'} r${rn}!,${regList(hw & 0xff)}`;
  }
  return '? ' + hexWord(hw);
}

/** Thumb-2 (32-bit) word → mnemonic text. Only clear cases, else `?`. */
export function decodeThumb32(word, pc) {
  const hw1 = word & 0xffff;
  const hw2 = (word >>> 16) & 0xffff;
  if ((hw1 & 0xfbf0) === 0xf240) {
    const rd = ((hw2 >>> 8) & 0xf);
    const imm = (((hw1 >>> 10) & 1) << 11) | (((hw1 >>> 12) & 7) << 12) | (((hw2 >>> 12) & 7) * 0); // nibbles
    const value = ((hw1 & 0xf) << 12) | (((hw2 >>> 12) & 7) << 8) | (hw2 & 0xff);
    void imm;
    return `movw r${rd},#${hexWord(value)}`;
  }
  if ((hw1 & 0xfbf0) === 0xf2c0) {
    const rd = ((hw2 >>> 8) & 0xf);
    const value = ((hw1 & 0xf) << 12) | (((hw2 >>> 12) & 7) << 8) | (hw2 & 0xff);
    return `movt r${rd},#${hexWord(value)}`;
  }
  // Conditional/unconditional B.W and BL are common; decode the branch family.
  if ((hw1 & 0xf800) === 0xf000 && (hw2 & 0xd000) === 0x8000) {
    const cond = (hw1 >>> 6) & 0xf;
    const s = (hw1 >>> 10) & 1;
    const j1 = (hw2 >>> 13) & 1;
    const j2 = (hw2 >>> 11) & 1;
    const imm10 = hw1 & 0x3ff;
    const imm11 = hw2 & 0x7ff;
    const i1 = 1 - (j1 ^ s);
    const i2 = 1 - (j2 ^ s);
    let offset = (s << 24) | (i1 << 23) | (i2 << 22) | (imm10 << 12) | (imm11 << 1);
    if (s) offset |= 0xfe000000;
    offset = offset | 0;
    const target = (pc + 4 + offset) >>> 0;
    return cond === 0xe || cond === 0xf ? `b.w ${hexWord(target)}` : `b${CONDITIONS[cond]}.w ${hexWord(target)}`;
  }
  if ((hw1 & 0xf800) === 0xf000 && (hw2 & 0xd000) === 0xd000) {
    const s = (hw1 >>> 10) & 1;
    const j1 = (hw2 >>> 13) & 1;
    const j2 = (hw2 >>> 11) & 1;
    const imm10 = hw1 & 0x3ff;
    const imm11 = hw2 & 0x7ff;
    const i1 = 1 - (j1 ^ s);
    const i2 = 1 - (j2 ^ s);
    let offset = (s << 24) | (i1 << 23) | (i2 << 22) | (imm10 << 12) | (imm11 << 1);
    if (s) offset |= 0xfe000000;
    offset = offset | 0;
    const target = (pc + 4 + offset) >>> 0;
    return `bl ${hexWord(target)}`;
  }
  return '? ' + hexWord(word);
}

/**
 * Decode one fetched instruction.
 * @param {number} word  full little-endian word at `pc`
 * @param {number} pc    address of the instruction
 * @param {{thumb: boolean, wide?: boolean}} mode
 */
export function decodeInstruction(word, pc, { thumb, wide = false }) {
  if (thumb) return wide ? decodeThumb32(word >>> 0, pc >>> 0) : decodeThumb16(word & 0xffff, pc >>> 0);
  return decodeArm(word >>> 0, pc >>> 0);
}

/** Words with their expected text, checked by verify.mjs. */
export const DECODER_TESTS = [
  { word: 0xe8bd8010, pc: 0x307a067c, mode: { thumb: false }, expect: 'pop {r4,r15}' },
  { word: 0xe92d4010, pc: 0x307a05e0, mode: { thumb: false }, expect: 'push {r4,r14}' },
  { word: 0xe1a00004, pc: 0x307a0678, mode: { thumb: false }, expect: 'mov r0,r4' },
  { word: 0xe5910004, pc: 0x307a0688, mode: { thumb: false }, expect: 'ldr r0,[r1,#4]' },
  { word: 0xe5840004, pc: 0x307a068c, mode: { thumb: false }, expect: 'str r0,[r4,#4]' },
  { word: 0xeafffff8, pc: 0x307a0690, mode: { thumb: false }, expect: 'b 0x307a0678' },
  { word: 0xebfe80de, pc: 0x30800260, mode: { thumb: false }, expect: 'bl 0x307a05e0' },
  { word: 0xfa070ded, pc: 0x3063c904, mode: { thumb: false }, expect: 'blx 0x308000c0  (core: mode switch to thumb)' },
  { word: 0xbd10, pc: 0x30800262, mode: { thumb: true }, expect: 'pop {r4,r15}' },
  { word: 0xb510, pc: 0x30800264, mode: { thumb: true }, expect: 'push {r4,r14}' },
  { word: 0x4770, pc: 0x30800266, mode: { thumb: true }, expect: 'bx lr' },
  // Frozen-core wall: `ldr r2,[sp,#40]` loads zero, then `blx r2` branches to it.
  { word: 0x9a0a, pc: 0x30601968, mode: { thumb: true }, expect: 'ldr r2,[sp,#40]' },
  { word: 0x4790, pc: 0x30601972, mode: { thumb: true }, expect: 'blx r2' },
  // Thumb format 2 (001 op Rd imm8) regression, the case the P1 final review
  // deferred: the mnemonic comes from the op field and Rd from bits 10:8, so
  // `cmp #imm8` must not print as `movs`/`adds`. The CLI side of the same
  // encoding is pinned by thumb_format2_reads_register_from_bits_10_8.
  { word: 0x2b10, pc: 0x306169fe, mode: { thumb: true }, expect: 'cmp r3,#16' },
];
