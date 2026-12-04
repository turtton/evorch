import assert from "node:assert/strict";
import { test } from "node:test";
import { FrameDecoder, MAX_FRAME_BYTES, ProtocolError, encodeFrame } from "../frames.mjs";

test("a frame round-trips, also when split at every byte", () => {
  const frame = { type: "input_begin", input: "turn", id: "t1", blocks: [{ type: "text", length: 15 }] };
  const bytes = encodeFrame(frame);
  const decoder = new FrameDecoder();
  const out = [];
  for (const byte of bytes) out.push(...decoder.push(Buffer.from([byte])));
  assert.deepEqual(out, [frame]);
  assert.equal(decoder.pending, 0);
});

test("a frame of exactly MAX_FRAME_BYTES is carried and one byte more is refused", () => {
  const frameOf = (size) => {
    const empty = Buffer.byteLength(JSON.stringify({ type: "x", data: "" }));
    return { type: "x", data: "a".repeat(size - empty) };
  };
  const exact = encodeFrame(frameOf(MAX_FRAME_BYTES));
  assert.equal(exact.length, 4 + MAX_FRAME_BYTES);
  assert.equal(new FrameDecoder().push(exact).length, 1);
  assert.throws(() => encodeFrame(frameOf(MAX_FRAME_BYTES + 1)), ProtocolError);
});

test("two frames in one chunk are both returned", () => {
  const a = { type: "a" };
  const b = { type: "b" };
  assert.deepEqual(new FrameDecoder().push(Buffer.concat([encodeFrame(a), encodeFrame(b)])), [a, b]);
});

test("diagnostic text on the pipe is a protocol error, never a frame", () => {
  assert.throws(() => new FrameDecoder().push(Buffer.from("Warning: something happened\n")), ProtocolError);
});

test("an oversized or zero length is rejected before any allocation", () => {
  const head = Buffer.alloc(4);
  head.writeUInt32BE(MAX_FRAME_BYTES + 1);
  assert.throws(() => new FrameDecoder().push(head), ProtocolError);
  assert.throws(() => new FrameDecoder().push(Buffer.alloc(4)), ProtocolError);
  assert.throws(() => encodeFrame({ type: "x", blob: "a".repeat(MAX_FRAME_BYTES) }), ProtocolError);
});

test("invalid JSON and non-object frames are rejected", () => {
  const raw = (text) => {
    const body = Buffer.from(text);
    const head = Buffer.alloc(4);
    head.writeUInt32BE(body.length);
    return Buffer.concat([head, body]);
  };
  assert.throws(() => new FrameDecoder().push(raw("{nope")), ProtocolError);
  assert.throws(() => new FrameDecoder().push(raw("[1]")), ProtocolError);
  assert.throws(() => new FrameDecoder().push(raw('{"type":1}')), ProtocolError);
});

test("a truncated frame stays pending", () => {
  const decoder = new FrameDecoder();
  assert.deepEqual(decoder.push(encodeFrame({ type: "x" }).subarray(0, 6)), []);
  assert.equal(decoder.pending, 6);
});
