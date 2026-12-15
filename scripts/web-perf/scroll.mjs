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
    throw new Error(`Wheel input did not visibly scroll the transcript in both directions: ${JSON.stringify(proof)}`);
  }
  return proof;
}
