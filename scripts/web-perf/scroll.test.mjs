import assert from 'node:assert/strict';
import test from 'node:test';
import { scrollDisplacement, verifyScroll } from './scroll.mjs';

test('recognizes content translation in either direction, not a static or repainted strip', () => {
  const columns = 4, height = 180;
  const strip = (offset, seed) => Uint8Array.from({ length: columns * height }, (_, i) => {
    let n = (i - offset * columns) ^ seed;
    n = Math.imul(n ^ n >>> 16, 0x45d9f3b);
    return n ^ n >>> 16;
  });
  const before = strip(0, 11);
  assert.equal(scrollDisplacement(before, before, columns), 0);
  assert.equal(scrollDisplacement(before, strip(24, 11), columns), 24);
  assert.equal(scrollDisplacement(before, strip(-19, 11), columns), -19);
  assert.equal(scrollDisplacement(before, strip(0, 504), columns), null);
});

test('requires multiple translated frames and travel in both directions', () => {
  const samples = [52, 51, 50, null, 0, -51, -52, -53].map(px => ({ px }));
  assert.equal(verifyScroll(samples, 2.6).up, 3);
  assert.throws(() => verifyScroll(samples.slice(0, 6), 2.6), /did not visibly scroll/);
  assert.throws(() => verifyScroll(samples.map(({ px }) => ({ px: Math.sign(px) })), 2.6), /did not visibly scroll/);
  assert.throws(() => verifyScroll([], 2.6), /did not visibly scroll/);
});
