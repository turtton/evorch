// Also injected into Chromium. No DOM or module dependencies.
// Estimate vertical translation in physical pixels between two canvas strips.
// Zero is stationary; null means the pixels do not support a translation.
export function scrollDisplacement(previous, current, columns) {
  const height = current.length / columns;
  const maxShift = Math.floor(height / 3);
  const difference = shift => {
    let error = 0;
    for (let y = maxShift; y < height - maxShift; y += 3) {
      for (let x = 0; x < columns; x++) {
        error += Math.abs(current[y * columns + x] - previous[(y - shift) * columns + x]);
      }
    }
    return error;
  };
  const stationary = difference(0);
  if (stationary === 0) return 0;
  let best = stationary, displacement = 0;
  for (let shift = -maxShift; shift <= maxShift; shift++) {
    if (Math.abs(shift) < 2) continue;
    const error = difference(shift);
    if (error < best) {
      best = error;
      displacement = shift;
    }
  }
  return best < stationary * 0.45 ? displacement : null;
}

export function verifyScroll(samples, dpr) {
  const movement = sign => samples.filter(sample => Math.sign(sample.px) === sign);
  const up = movement(1), down = movement(-1);
  const travel = steps => Math.abs(steps.reduce((total, { px }) => total + px, 0)) / dpr;
  const proof = { samples: samples.length, up: up.length, down: down.length, upCssPx: travel(up), downCssPx: travel(down) };
  if (Math.min(proof.up, proof.down) < 3 || Math.min(proof.upCssPx, proof.downCssPx) < 48) {
    throw new Error(`Input did not visibly scroll the transcript in both directions: ${JSON.stringify(proof)}`);
  }
  return proof;
}

export function measureCoast(frames, dpr) {
  // The first drawing RAF may still show a delta integrated before release.
  const samples = frames.slice(1);
  const classified = samples.filter(p => p.px !== null);
  return {
    cssPx: classified.length ? classified.reduce((sum, p) => sum + Math.abs(p.px) / dpr, 0) : null,
    drawingRafs: frames.length, classified: classified.length, unclassified: samples.length - classified.length,
  };
}

// A drawing RAF may consume multiple moves. Credit a translated frame only
// to the newest preceding move, never to a release or twice to the same move.
export function matchTouchMotion(events, motion) {
  const samples = [];
  let i = 0, move, firstDraw, earlierFrames = 0, gesture = 0;
  const moved = new Set();
  for (const frame of motion) {
    while (i < events.length && events[i].t <= frame.start) {
      const event = events[i++];
      if (event.type === 'touchstart') gesture++;
      move = event.type === 'touchmove' ? event : undefined;
      firstDraw = undefined;
      earlierFrames = 0;
    }
    if (move && frame.px) {
      moved.add(gesture);
      samples.push({
        latency: frame.t - move.stamp,
        dispatch: move.t - move.stamp,
        handlerToMotion: frame.t - move.t,
        firstDrawToMotion: frame.t - (firstDraw ?? frame.t),
        earlierFrames,
      });
      move = undefined;
    } else if (move) {
      firstDraw ??= frame.t;
      earlierFrames++;
    }
  }
  return {
    moves: events.filter(e => e.type === 'touchmove').length,
    gestures: events.filter(e => e.type === 'touchstart').length,
    moved: [...moved],
    samples,
  };
}
