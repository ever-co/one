// Runs with `node --test` (no test framework): Node strips the types of `qr.ts` on import.
import assert from "node:assert/strict";
import { test } from "node:test";
import {
  alignmentPositions,
  dataCodewords,
  encodeQr,
  formatBits,
  qrPath,
  rsDivisor,
  rsRemainder,
  rsSyndrome,
  versionBits,
} from "./qr.ts";

const OTPAUTH =
  "otpauth://totp/Ever%20One%3Aacc_01jab3c4d5e6f7g8h9j0k1m2n3?secret=JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP&issuer=Ever%20One&algorithm=SHA1&digits=6&period=30";

test("format bits match the standard's table for level M", () => {
  const table = [
    "101010000010010",
    "101000100100101",
    "101111001111100",
    "101101101001011",
    "100010111111001",
    "100000011001110",
    "100111110010111",
    "100101010100000",
  ];
  for (const [mask, bits] of table.entries()) {
    assert.equal(formatBits(mask).toString(2).padStart(15, "0"), bits, `mask ${mask}`);
  }
});

test("version bits, capacities and alignment positions match the standard", () => {
  assert.equal(versionBits(7), 0x07c94);
  assert.equal(versionBits(8), 0x085bc);
  assert.equal(versionBits(10), 0x0a4d3);
  assert.equal(versionBits(40), 0x28c69);
  assert.deepEqual(
    [1, 2, 3, 4, 5, 6, 7, 8, 9, 10].map(dataCodewords),
    [16, 28, 44, 64, 86, 108, 124, 154, 182, 216],
  );
  assert.equal(dataCodewords(40), 2334);
  assert.deepEqual(alignmentPositions(1), []);
  assert.deepEqual(alignmentPositions(2), [6, 18]);
  assert.deepEqual(alignmentPositions(7), [6, 22, 38]);
  assert.deepEqual(alignmentPositions(14), [6, 26, 46, 66]);
  assert.deepEqual(alignmentPositions(32), [6, 34, 60, 86, 112, 138]);
  assert.deepEqual(alignmentPositions(40), [6, 30, 58, 86, 114, 142, 170]);
});

test("Reed–Solomon: the worked HELLO WORLD 1-M example, and zero syndromes", () => {
  const data = [32, 91, 11, 120, 209, 114, 220, 77, 67, 64, 236, 17, 236, 17, 236, 17];
  const ecc = rsRemainder(data, rsDivisor(10));
  assert.deepEqual(ecc, [196, 35, 39, 119, 235, 215, 231, 226, 93, 23]);
  for (let i = 0; i < 10; i++) assert.equal(rsSyndrome([...data, ...ecc], i), 0);
  const other = Array.from({ length: 43 }, (_, i) => (i * 37 + 11) % 256);
  const ecc26 = rsRemainder(other, rsDivisor(26));
  for (let i = 0; i < 26; i++) assert.equal(rsSyndrome([...other, ...ecc26], i), 0);
  assert.notEqual(
    rsSyndrome([...other.slice(1), 0, ...ecc26], 0) +
      rsSyndrome([...other.slice(1), 0, ...ecc26], 1),
    0,
  );
});

// ── an independent reader, to round-trip what the encoder draws ─────────────

/** Reads a symbol back: format (both copies), unmask, zigzag, de-interleave, byte mode. */
function decode(code) {
  const { size, modules } = code;
  const version = (size - 17) / 4;
  const at = (x, y) => modules[y][x];
  let first = 0;
  for (let i = 0; i <= 5; i++) first |= (at(8, i) ? 1 : 0) << i;
  first |= (at(8, 7) ? 1 : 0) << 6;
  first |= (at(8, 8) ? 1 : 0) << 7;
  first |= (at(7, 8) ? 1 : 0) << 8;
  for (let i = 9; i < 15; i++) first |= (at(14 - i, 8) ? 1 : 0) << i;
  let second = 0;
  for (let i = 0; i < 8; i++) second |= (at(size - 1 - i, 8) ? 1 : 0) << i;
  for (let i = 8; i < 15; i++) second |= (at(8, size - 15 + i) ? 1 : 0) << i;
  assert.equal(first, second, "both format copies agree");
  const format = first ^ 0x5412;
  assert.equal(format >> 13, 0, "level M");
  const mask = (format >> 10) & 7;
  assert.equal(formatBits(mask), first);
  assert.equal(at(8, size - 8), true, "the dark module");

  // Function modules, the reader's own way.
  const fn = Array.from({ length: size }, () => new Array(size).fill(false));
  const mark = (x, y) => {
    if (x >= 0 && y >= 0 && x < size && y < size) fn[y][x] = true;
  };
  for (const [cx, cy] of [
    [0, 0],
    [size - 8, 0],
    [0, size - 8],
  ]) {
    for (let y = cy; y < cy + 8; y++) for (let x = cx; x < cx + 8; x++) mark(x, y);
  }
  for (let i = 0; i < size; i++) {
    mark(6, i);
    mark(i, 6);
  }
  for (let i = 0; i < 9; i++) {
    mark(8, i);
    mark(i, 8);
  }
  for (let i = 0; i < 8; i++) {
    mark(size - 1 - i, 8);
    mark(8, size - 1 - i);
  }
  const pos = alignmentPositions(version);
  const last = pos.length - 1;
  for (const [i, y] of pos.entries()) {
    for (const [j, x] of pos.entries()) {
      // Not where a finder pattern is (three corners).
      if ((i === 0 && j === 0) || (i === 0 && j === last) || (i === last && j === 0)) continue;
      for (let dy = -2; dy <= 2; dy++) for (let dx = -2; dx <= 2; dx++) mark(x + dx, y + dy);
    }
  }
  if (version >= 7) {
    for (let i = 0; i < 6; i++) {
      for (let j = 0; j < 3; j++) {
        mark(size - 11 + j, i);
        mark(i, size - 11 + j);
      }
    }
  }
  const masks = [
    (x, y) => (x + y) % 2 === 0,
    (_x, y) => y % 2 === 0,
    (x) => x % 3 === 0,
    (x, y) => (x + y) % 3 === 0,
    (x, y) => (Math.floor(x / 3) + Math.floor(y / 2)) % 2 === 0,
    (x, y) => ((x * y) % 2) + ((x * y) % 3) === 0,
    (x, y) => (((x * y) % 2) + ((x * y) % 3)) % 2 === 0,
    (x, y) => (((x + y) % 2) + ((x * y) % 3)) % 2 === 0,
  ];
  const bits = [];
  let upward = true;
  for (let right = size - 1; right > 0; right -= 2) {
    if (right === 6) right = 5;
    for (let n = 0; n < size; n++) {
      const y = upward ? size - 1 - n : n;
      for (const x of [right, right - 1]) {
        if (!fn[y][x]) bits.push(at(x, y) !== masks[mask](x, y));
      }
    }
    upward = !upward;
  }
  const bytes = [];
  for (let i = 0; i + 8 <= bits.length; i += 8) {
    let b = 0;
    for (let j = 0; j < 8; j++) b = (b << 1) | (bits[i + j] ? 1 : 0);
    bytes.push(b);
  }
  return { version, mask, bytes };
}

// Level M blocks and error correction codewords per block, from the standard's table.
const M_BLOCKS = {
  1: [1, 10],
  2: [1, 16],
  3: [1, 26],
  4: [2, 18],
  5: [2, 24],
  6: [4, 16],
  7: [4, 18],
  8: [4, 22],
  9: [5, 22],
  10: [5, 26],
  11: [5, 30],
  12: [8, 22],
};

/** De-interleaves, checks every block's error correction, and reads the byte-mode text. */
function readText(version, bytes) {
  const [blocks, ecc] = M_BLOCKS[version];
  const total = Math.floor(bytes.length);
  const dataTotal = dataCodewords(version);
  const short = blocks - ((dataTotal + blocks * ecc) % blocks);
  const shortData = Math.floor(dataTotal / blocks);
  const lens = Array.from({ length: blocks }, (_, i) => shortData + (i < short ? 0 : 1));
  const data = lens.map(() => []);
  let k = 0;
  for (let i = 0; i < shortData + 1; i++) {
    for (let b = 0; b < blocks; b++) if (i < lens[b]) data[b].push(bytes[k++]);
  }
  const eccs = lens.map(() => []);
  for (let i = 0; i < ecc; i++) for (let b = 0; b < blocks; b++) eccs[b].push(bytes[k++]);
  assert.ok(k <= total);
  for (let b = 0; b < blocks; b++) {
    for (let i = 0; i < ecc; i++) assert.equal(rsSyndrome([...data[b], ...eccs[b]], i), 0);
  }
  const stream = data.flat();
  const bitAt = (i) => (stream[i >> 3] >> (7 - (i & 7))) & 1;
  const read = (from, n) => {
    let v = 0;
    for (let i = 0; i < n; i++) v = (v << 1) | bitAt(from + i);
    return v;
  };
  assert.equal(read(0, 4), 0b0100, "byte mode");
  const countBits = version < 10 ? 8 : 16;
  const length = read(4, countBits);
  const out = [];
  for (let i = 0; i < length; i++) out.push(read(4 + countBits + i * 8, 8));
  return new TextDecoder().decode(new Uint8Array(out));
}

test("round trip: what is drawn reads back, in every mask and several versions", () => {
  for (const text of [
    "hi",
    "otpauth://totp/x?secret=ABC",
    OTPAUTH,
    `${OTPAUTH}&x=${"y".repeat(60)}`,
  ]) {
    for (let mask = 0; mask < 8; mask++) {
      const code = encodeQr(text, mask);
      const read = decode(code);
      assert.equal(read.mask, mask);
      assert.equal(readText(read.version, read.bytes), text, `${text.length} chars, mask ${mask}`);
    }
  }
  assert.equal(encodeQr("hi").version, 1);
  assert.equal(encodeQr(OTPAUTH).version, 8);
});

test("finder and timing patterns, and the picked mask", () => {
  const code = encodeQr(OTPAUTH);
  const { size, modules } = code;
  const ring = (cx, cy) => {
    for (let dy = -3; dy <= 3; dy++) {
      for (let dx = -3; dx <= 3; dx++) {
        const d = Math.max(Math.abs(dx), Math.abs(dy));
        assert.equal(modules[cy + dy][cx + dx], d !== 2, `finder at ${cx},${cy}`);
      }
    }
  };
  ring(3, 3);
  ring(size - 4, 3);
  ring(3, size - 4);
  for (let i = 8; i < size - 8; i++) {
    assert.equal(modules[6][i], i % 2 === 0);
    assert.equal(modules[i][6], i % 2 === 0);
  }
  assert.ok(code.mask >= 0 && code.mask < 8);
  assert.match(qrPath(code), /^(M\d+,\d+h1v1h-1z)+$/);
  assert.throws(() => encodeQr("x".repeat(3000)), RangeError);
});
