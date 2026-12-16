import assert from 'node:assert/strict';
import test from 'node:test';
import { matchTouchMotion, measureCoast, scrollDisplacement, verifyScroll } from './scroll.mjs';

test('coast samples measure only classified movement after the first drawing RAF', () => {
  assert.deepEqual(measureCoast([{ px: 20 }, { px: -4 }, { px: 6 }, { px: null }], 2), {
    cssPx: 5, drawingRafs: 4, classified: 2, unclassified: 1,
  });
  assert.deepEqual(measureCoast([{ px: 20 }, { px: 0 }], 2), {
    cssPx: 0, drawingRafs: 2, classified: 1, unclassified: 0,
  });
  assert.deepEqual(measureCoast([{ px: 20 }, { px: null }], 2), {
    cssPx: null, drawingRafs: 2, classified: 0, unclassified: 1,
  });
});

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

test('attributes a translated frame to the newest move, not unpainted motion or a release', () => {
  const events = [
    { type: 'touchstart', t: 1 },
    { type: 'touchmove', t: 3, stamp: 2 },
    { type: 'touchmove', t: 5, stamp: 4 },
    { type: 'touchend', t: 13 },
  ];
  const frames = [
    { start: 6, t: 7, px: 0 },
    { start: 8, t: 9, px: 5 },
    { start: 10, t: 11, px: 3 },
    { start: 14, t: 15, px: 3 },
  ];
  assert.deepEqual(matchTouchMotion(events, frames), {
    moves: 2, gestures: 1, moved: [1],
    samples: [{ latency: 5, dispatch: 1, handlerToMotion: 4, firstDrawToMotion: 2, earlierFrames: 1 }],
  });
});
