// Versioned frames between the Rust core and this bridge (ADR 0048, decision 1).
//
// A frame is a 4-byte big-endian length followed by that many bytes of one UTF-8
// JSON object with a string `type`. The bridge's stdin carries host frames, its
// stdout carries bridge frames and nothing else; diagnostics go to stderr and are
// never interpreted. Any other byte sequence, an oversized length or a malformed
// object is a protocol error, not something to skip over.

// Keep in sync with PROTOCOL_VERSION in crates/providers/src/provider/claude_agent_sdk/protocol.rs.
export const PROTOCOL_VERSION = 10;
// Keep in sync with MAX_FRAME_BYTES in crates/providers/src/provider/claude_agent_sdk/protocol.rs.
export const MAX_FRAME_BYTES = 4 * 1024 * 1024;

export class ProtocolError extends Error {}

export function encodeFrame(frame) {
  const body = Buffer.from(JSON.stringify(frame), "utf8");
  if (body.length > MAX_FRAME_BYTES) {
    throw new ProtocolError(`frame of ${body.length} bytes exceeds ${MAX_FRAME_BYTES}`);
  }
  const head = Buffer.alloc(4);
  head.writeUInt32BE(body.length);
  return Buffer.concat([head, body]);
}

// Incremental decoder: push chunks, take whole frames. Throws ProtocolError.
export class FrameDecoder {
  #buffered = Buffer.alloc(0);

  push(chunk) {
    this.#buffered = this.#buffered.length ? Buffer.concat([this.#buffered, chunk]) : chunk;
    const frames = [];
    for (;;) {
      if (this.#buffered.length < 4) break;
      const length = this.#buffered.readUInt32BE(0);
      if (length === 0 || length > MAX_FRAME_BYTES) {
        throw new ProtocolError(`invalid frame length ${length}`);
      }
      if (this.#buffered.length < 4 + length) break;
      const body = this.#buffered.subarray(4, 4 + length);
      this.#buffered = this.#buffered.subarray(4 + length);
      let frame;
      try {
        frame = JSON.parse(body.toString("utf8"));
      } catch {
        throw new ProtocolError("frame is not valid JSON");
      }
      if (frame === null || typeof frame !== "object" || Array.isArray(frame) || typeof frame.type !== "string") {
        throw new ProtocolError("frame is not an object with a string type");
      }
      frames.push(frame);
    }
    return frames;
  }

  // Bytes of an incomplete frame still buffered; non-zero at EOF is truncation.
  get pending() {
    return this.#buffered.length;
  }
}
