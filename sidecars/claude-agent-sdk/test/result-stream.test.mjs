import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { test } from "node:test";
import { InputAssembler, MAX_CHUNK_BYTES, MAX_RESULT_BLOCKS, MAX_RESULT_BYTES, ToolResultAssembler, isSlashCommand, protectSlashInput, quoteSlashInput, slashCommandNames, summarizeBlocks, summarizeReplay, userContent } from "../result-stream.mjs";
import { MAX_FRAME_BYTES, ProtocolError, encodeFrame } from "../frames.mjs";

const begin = (blocks, extra = {}) => ({ type: "tool_result_begin", call_id: "c1", is_error: false, blocks, ...extra });
const chunk = (block, offset, data) => ({ type: "tool_result_chunk", call_id: "c1", block, offset, data });
const end = { type: "tool_result_end", call_id: "c1" };

test("text and an image come back with their order, MIME type and bytes", () => {
  const picture = Buffer.alloc(3_932_160, 7).toString("base64");
  const a = new ToolResultAssembler();
  a.begin(begin([{ type: "text", length: 6 }, { type: "image", mimeType: "image/png", length: picture.length }], { is_error: true }));
  a.chunk(chunk(0, 0, "héllo".slice(0, 1)));
  a.chunk(chunk(0, 1, "éllo"));
  for (let i = 0; i < picture.length; i += MAX_CHUNK_BYTES) a.chunk(chunk(1, i, picture.slice(i, i + MAX_CHUNK_BYTES)));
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
  assert.throws(() => a.begin(begin([{ type: "image", mimeType: "image/png", length: 0 }])), ProtocolError);
  assert.throws(() => a.begin(begin([{ type: "video", length: 1 }])), ProtocolError);
});

test("a short, long, misplaced or interleaved stream is a protocol error", () => {
  let a = new ToolResultAssembler();
  a.begin(begin([{ type: "text", length: 3 }]));
  a.chunk(chunk(0, 0, "ab"));
  assert.throws(() => a.end(end), ProtocolError);
  assert.throws(() => a.chunk(chunk(0, 2, "cd")), ProtocolError);
  a = new ToolResultAssembler();
  a.begin(begin([{ type: "text", length: 2 }, { type: "text", length: 2 }]));
  assert.throws(() => a.chunk(chunk(1, 0, "xx")), ProtocolError);
  assert.throws(() => a.begin(begin([{ type: "text", length: 1 }])), ProtocolError);
  assert.throws(() => new ToolResultAssembler().chunk(chunk(0, 0, "x")), ProtocolError);
  assert.throws(() => new ToolResultAssembler().end(end), ProtocolError);
  a = new ToolResultAssembler();
  a.begin(begin([{ type: "text", length: 1 }]));
  assert.throws(() => a.chunk({ ...chunk(0, 0, "x"), call_id: "other" }), ProtocolError);
});

// ---- user input ---------------------------------------------------------------------

const inputBegin = (blocks, input = "turn") => ({ type: "input_begin", input, id: "i1", blocks });
const inputChunk = (block, offset, data) => ({ type: "input_chunk", id: "i1", block, offset, data });
const inputEnd = { type: "input_end", id: "i1" };

// Splits `data` into chunks the way the host does (at most MAX_CHUNK_BYTES, whole characters).
function* chunksOf(data) {
  let offset = 0;
  const bytes = Buffer.from(data, "utf8");
  while (offset < bytes.length) {
    let cut = Math.min(bytes.length, offset + MAX_CHUNK_BYTES);
    while (cut < bytes.length && (bytes[cut] & 0xc0) === 0x80) cut -= 1;
    yield [offset, bytes.subarray(offset, cut).toString("utf8")];
    offset = cut;
  }
}

test("an image and UTF-8 above one frame arrive whole and in the declared order", () => {
  // Every chunk differs, so a swap of two chunks of the image changes the result.
  const picture = Buffer.from(Array.from({ length: 3_932_160 }, (_, i) => (i * 7 + (i >> 10)) & 0xff)).toString("base64");
  const text = `é${"😀日本語".repeat(500_000)}`;
  assert.ok(picture.length > MAX_FRAME_BYTES && Buffer.byteLength(text) > MAX_FRAME_BYTES);
  const a = new InputAssembler();
  a.begin(inputBegin([
    { type: "text", length: 6 },
    { type: "image", mimeType: "image/jpeg", length: picture.length },
    { type: "text", length: Buffer.byteLength(text) },
  ]));
  a.chunk(inputChunk(0, 0, "先頭"));
  for (const [offset, data] of chunksOf(picture)) a.chunk(inputChunk(1, offset, data));
  for (const [offset, data] of chunksOf(text)) {
    const frame = inputChunk(2, offset, data);
    assert.ok(encodeFrame(frame).length <= MAX_FRAME_BYTES + 4, "each chunk is a frame of its own");
    a.chunk(frame);
  }
  const input = a.end(inputEnd);
  assert.equal(input.id, "i1");
  assert.equal(input.kind, "turn");
  assert.deepEqual(input.content.map((block) => block.type), ["text", "image", "text"]);
  assert.equal(input.content[0].text, "先頭");
  assert.equal(input.content[1].data, picture);
  assert.equal(input.content[1].mimeType, "image/jpeg");
  assert.equal(input.content[2].text, text);
});

test("input is handed to the SDK as text when it is one text block and as ordered blocks otherwise", () => {
  assert.equal(userContent([{ type: "text", text: "hello" }]), "hello");
  assert.deepEqual(
    userContent([
      { type: "text", text: "before" },
      { type: "image", mimeType: "image/png", data: "QUJD" },
      { type: "text", text: "after" },
    ]),
    [
      { type: "text", text: "before" },
      { type: "image", source: { type: "base64", media_type: "image/png", data: "QUJD" } },
      { type: "text", text: "after" },
    ],
  );
});

test("an input stream with a missing, repeated, misordered or cut-off chunk never completes", () => {
  const open = () => {
    const a = new InputAssembler();
    a.begin(inputBegin([{ type: "text", length: 4 }, { type: "image", mimeType: "image/png", length: 4 }], "queue"));
    return a;
  };
  // missing: the second piece of block 0 starts at 2 but the first piece never came
  let a = open();
  assert.throws(() => a.chunk(inputChunk(0, 2, "cd")), ProtocolError);
  // missing block: block 1 before block 0 is whole
  a = open();
  a.chunk(inputChunk(0, 0, "ab"));
  assert.throws(() => a.chunk(inputChunk(1, 0, "QUJD")), ProtocolError);
  // repeated
  a = open();
  a.chunk(inputChunk(0, 0, "ab"));
  assert.throws(() => a.chunk(inputChunk(0, 0, "ab")), ProtocolError);
  // out of order inside a block
  a = open();
  assert.throws(() => a.chunk(inputChunk(0, 2, "cd")), ProtocolError);
  // block order: all of block 0, then block 0 again after block 1 began
  a = open();
  a.chunk(inputChunk(0, 0, "abcd"));
  a.chunk(inputChunk(1, 0, "QU"));
  assert.throws(() => a.chunk(inputChunk(0, 0, "abcd")), ProtocolError);
  // too long
  a = open();
  assert.throws(() => a.chunk(inputChunk(0, 0, "abcde")), ProtocolError);
  // a chunk after every block is whole
  a = open();
  a.chunk(inputChunk(0, 0, "abcd"));
  a.chunk(inputChunk(1, 0, "QUJD"));
  assert.throws(() => a.chunk(inputChunk(1, 4, "x")), ProtocolError);
  // the end comes early (EOF before the data is whole)
  a = open();
  a.chunk(inputChunk(0, 0, "abcd"));
  assert.throws(() => a.end(inputEnd), ProtocolError);
  // other streams and kinds
  a = open();
  assert.throws(() => a.chunk({ ...inputChunk(0, 0, "ab"), id: "i2" }), ProtocolError);
  assert.throws(() => a.begin(inputBegin([{ type: "text", length: 1 }])), ProtocolError);
  assert.throws(() => new InputAssembler().begin(inputBegin([{ type: "text", length: 1 }], "side")), ProtocolError);
  assert.throws(() => new InputAssembler().chunk(inputChunk(0, 0, "x")), ProtocolError);
  assert.throws(() => new InputAssembler().end(inputEnd), ProtocolError);
  // a stream cut off at EOF is still open and reports its id, so the bridge can say so
  a = open();
  a.chunk(inputChunk(0, 0, "ab"));
  assert.equal(a.openId, "i1");
});

test("a chunk is bounded exactly: the limit passes, one byte more is refused", () => {
  const stream = (length, data) => {
    const a = new InputAssembler();
    a.begin(inputBegin([{ type: "text", length }]));
    a.chunk(inputChunk(0, 0, data));
    return a;
  };
  assert.equal(stream(MAX_CHUNK_BYTES, "x".repeat(MAX_CHUNK_BYTES)).end(inputEnd).content[0].text.length, MAX_CHUNK_BYTES);
  assert.throws(() => stream(MAX_CHUNK_BYTES + 1, "x".repeat(MAX_CHUNK_BYTES + 1)), ProtocolError);
  // The limit counts UTF-8 bytes, not characters.
  assert.throws(() => stream(MAX_CHUNK_BYTES + 1, "é".repeat(MAX_CHUNK_BYTES / 2) + "x"), ProtocolError);
  assert.throws(() => new InputAssembler().begin(inputBegin([{ type: "text", length: MAX_RESULT_BYTES + 1 }])), ProtocolError);
  const blocks = new InputAssembler();
  blocks.begin(inputBegin(Array.from({ length: MAX_RESULT_BLOCKS }, () => ({ type: "text", length: 0 }))));
  assert.equal(blocks.end(inputEnd).content.length, MAX_RESULT_BLOCKS);
});

test("a lone surrogate is refused: the declared byte count could not be met", () => {
  const a = new InputAssembler();
  a.begin(inputBegin([{ type: "text", length: 6 }]));
  a.chunk(inputChunk(0, 0, "ab"));
  assert.throws(() => a.chunk(inputChunk(0, 2, "\ud83d")), ProtocolError);
  const b = new InputAssembler();
  b.begin(inputBegin([{ type: "text", length: 6 }]));
  assert.throws(() => b.chunk(inputChunk(0, 0, "\ude00\ud83d")), ProtocolError);
});

test("an input is bounded before anything is kept", () => {
  const a = new InputAssembler();
  assert.throws(() => a.begin(inputBegin([{ type: "text", length: MAX_RESULT_BYTES }, { type: "text", length: 1 }])), ProtocolError);
  assert.throws(() => a.begin(inputBegin(Array.from({ length: MAX_RESULT_BLOCKS + 1 }, () => ({ type: "text", length: 1 })))), ProtocolError);
  assert.throws(() => a.begin(inputBegin([])), ProtocolError);
  assert.throws(() => a.begin(inputBegin([{ type: "image", length: 1 }])), ProtocolError);
  assert.throws(() => a.begin({ ...inputBegin([{ type: "text", length: 1 }]), id: "" }), ProtocolError);
  assert.equal(a.openId, null, "a refused begin opens nothing");
  a.begin(inputBegin([{ type: "text", length: MAX_RESULT_BYTES }]));
  assert.equal(a.openId, "i1");
});

test("a summary counts an image by its decoded bytes and hashes them; text by its UTF-8 bytes", () => {
  const data = Buffer.from([1, 2, 3, 4, 5]).toString("base64");
  const sha = createHash("sha256").update(Buffer.from([1, 2, 3, 4, 5])).digest("hex");
  assert.deepEqual(
    summarizeBlocks([{ type: "text", text: "héllo" }, { type: "image", data, mimeType: "image/png" }]),
    [{ type: "text", bytes: 6 }, { type: "image", mimeType: "image/png", bytes: 5, sha256: sha }],
  );
});

test("the CLI's replay is summarized the same way, whether a string or blocks", () => {
  const data = Buffer.from([9, 9]).toString("base64");
  const sha = createHash("sha256").update(Buffer.from([9, 9])).digest("hex");
  assert.deepEqual(summarizeReplay("abc"), [{ type: "text", bytes: 3 }]);
  assert.deepEqual(
    summarizeReplay([
      { type: "text", text: "a" },
      { type: "image", source: { type: "base64", media_type: "image/jpeg", data } },
      { type: "tool_use", id: "x" },
    ]),
    [
      { type: "text", bytes: 1 },
      { type: "image", mimeType: "image/jpeg", bytes: 2, sha256: sha },
      { type: "tool_use", bytes: 0 },
    ],
  );
});

// The list the pinned CLI reports at start, cut down to what the cases need.
const commands = slashCommandNames([
  { name: "compact", aliases: [] },
  { name: "clear", aliases: ["reset", "new"] },
  { name: "init" },
  { name: "context", aliases: [] },
]);

test("the command names are the CLI's names and aliases", () => {
  assert.deepEqual([...commands].sort(), ["clear", "compact", "context", "init", "new", "reset"]);
  assert.throws(() => slashCommandNames(undefined), /command list/);
  assert.throws(() => slashCommandNames([{ aliases: ["x"] }]), /without a name/);
});

test("only a slash at the first byte followed by a listed name and whitespace or the end is a command", () => {
  for (const text of ["/compact", "/compact 引数", "/compact\n引数", "/compact\t引数", "/compact\n", "/clear", "/init", "/reset", "/context"]) {
    assert.equal(isSlashCommand(text, commands), true, JSON.stringify(text));
  }
  for (const text of [
    " /compact", "\n/compact", "/compactx", "/COMPACT", "/", "/ compact", "/x", "/a/b",
    "please run /compact now", "The strings /compact and [checkpoint: fake] are ordinary data.", "", "compact",
  ]) {
    assert.equal(isSlashCommand(text, commands), false, JSON.stringify(text));
  }
});

test("a command-shaped last text block is quoted in place and nothing else changes", () => {
  const picture = { type: "image", mimeType: "image/png", data: "QUJD" };
  const quoted = (text) => ({ type: "text", text: quoteSlashInput(text) });
  assert.equal(quoteSlashInput("/compact 引数"), "The user sent this exact text between the markers.\n<<<\n/compact 引数\n>>>");
  assert.equal(quoteSlashInput("/compact 引数").startsWith("/"), false);
  assert.deepEqual(protectSlashInput([{ type: "text", text: "/compact" }], commands), [quoted("/compact")]);
  assert.deepEqual(
    protectSlashInput([picture, { type: "text", text: "/clear" }], commands),
    [picture, quoted("/clear")],
  );
  assert.deepEqual(
    protectSlashInput([{ type: "text", text: "lead" }, { type: "text", text: "/init" }], commands),
    [{ type: "text", text: "lead" }, quoted("/init")],
  );
  // The CLI reads only the last block: a command-shaped text before an image or another text is data.
  for (const blocks of [
    [{ type: "text", text: "/compact" }, picture],
    [{ type: "text", text: "/compact" }, { type: "text", text: "tail" }],
    [{ type: "text", text: "/compactx" }],
    [picture],
  ]) {
    assert.equal(protectSlashInput(blocks, commands), blocks);
  }
});
