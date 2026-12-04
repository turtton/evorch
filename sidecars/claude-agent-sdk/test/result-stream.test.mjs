import assert from "node:assert/strict";
import { test } from "node:test";
import { MAX_CHUNK_BYTES, MAX_RESULT_BYTES, ToolResultAssembler } from "../result-stream.mjs";
import { ProtocolError } from "../frames.mjs";

const begin = (blocks, extra = {}) => ({ type: "tool_result_begin", call_id: "c1", is_error: false, blocks, ...extra });
const chunk = (block, data) => ({ type: "tool_result_chunk", call_id: "c1", block, data });
const end = { type: "tool_result_end", call_id: "c1" };

test("text and an image come back with their order, MIME type and bytes", () => {
  const picture = Buffer.alloc(3_932_160, 7).toString("base64");
  const a = new ToolResultAssembler();
  a.begin(begin([{ type: "text", length: 6 }, { type: "image", mimeType: "image/png", length: picture.length }], { is_error: true }));
  a.chunk(chunk(0, "héllo".slice(0, 1)));
  a.chunk(chunk(0, "éllo"));
  for (let i = 0; i < picture.length; i += MAX_CHUNK_BYTES) a.chunk(chunk(1, picture.slice(i, i + MAX_CHUNK_BYTES)));
  const result = a.end(end);
  assert.equal(result.callId, "c1");
  assert.equal(result.isError, true);
  assert.deepEqual(result.content[0], { type: "text", text: "héllo" });
  assert.equal(result.content[1].mimeType, "image/png");
  assert.equal(result.content[1].data, picture);
  assert.ok(picture.length > 4 * 1024 * 1024, "larger than one frame");
});

test("an empty text block needs no chunk", () => {
  const a = new ToolResultAssembler();
  a.begin(begin([{ type: "text", length: 0 }]));
  assert.deepEqual(a.end(end).content, [{ type: "text", text: "" }]);
});

test("a result is bounded before anything is kept", () => {
  const a = new ToolResultAssembler();
  assert.throws(() => a.begin(begin([{ type: "text", length: MAX_RESULT_BYTES }, { type: "text", length: 1 }])), ProtocolError);
  assert.throws(() => a.begin(begin([])), ProtocolError);
  assert.throws(() => a.begin(begin([{ type: "image", length: 1 }])), ProtocolError);
  assert.throws(() => a.begin(begin([{ type: "video", length: 1 }])), ProtocolError);
});

test("a short, long, misplaced or interleaved stream is a protocol error", () => {
  let a = new ToolResultAssembler();
  a.begin(begin([{ type: "text", length: 3 }]));
  a.chunk(chunk(0, "ab"));
  assert.throws(() => a.end(end), ProtocolError);
  assert.throws(() => a.chunk(chunk(0, "cd")), ProtocolError);
  a = new ToolResultAssembler();
  a.begin(begin([{ type: "text", length: 2 }, { type: "text", length: 2 }]));
  assert.throws(() => a.chunk(chunk(1, "xx")), ProtocolError);
  assert.throws(() => a.begin(begin([{ type: "text", length: 1 }])), ProtocolError);
  assert.throws(() => new ToolResultAssembler().chunk(chunk(0, "x")), ProtocolError);
  assert.throws(() => new ToolResultAssembler().end(end), ProtocolError);
  a = new ToolResultAssembler();
  a.begin(begin([{ type: "text", length: 1 }]));
  assert.throws(() => a.chunk({ ...chunk(0, "x"), call_id: "other" }), ProtocolError);
});
