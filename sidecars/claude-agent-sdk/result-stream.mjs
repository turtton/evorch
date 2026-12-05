// Ordered text and image blocks reach the bridge as a bounded stream of frames (ADR 0048).
// Two streams use the same shape; only the begin frame and its id differ:
//
//   tool_result_begin { call_id, is_error, blocks: [{ type, mimeType?, length }] }
//   tool_result_chunk { call_id, block, offset, data }   (any number, in order)
//   tool_result_end   { call_id }
//
//   input_begin { input: "turn" | "queue", id, blocks: [{ type, mimeType?, length }] }
//   input_chunk { id, block, offset, data }   (offset: bytes of the block before data)
//   input_end   { id }
//
// One stream can be larger than one frame (an image the host's own tools accept is
// up to 3,932,160 bytes, 5,242,880 as base64), so the content is cut into chunks of
// at most MAX_CHUNK_BYTES and put together here. Nothing is trimmed: the declared
// lengths must be met exactly, the blocks arrive in their declared order, and the
// total is bounded before anything is kept. A stream that is missing a chunk, repeats
// one, arrives out of order or ends early is a ProtocolError, never partial content.
// Keep the limits in sync with crates/providers/src/provider/claude_agent_sdk/protocol.rs.

import { createHash } from "node:crypto";
import { ProtocolError } from "./frames.mjs";

export const MAX_CHUNK_BYTES = 1024 * 1024;
export const MAX_RESULT_BYTES = 32 * 1024 * 1024;
export const MAX_RESULT_BLOCKS = 64;
const KINDS = new Set(["text", "image"]);

// The shared state machine. `label` names the stream in errors ("tool_result", "input").
class BlockStreamAssembler {
  #open = null;
  #label;

  constructor(label) {
    this.#label = label;
  }

  // The id of the stream being received, if any.
  get openId() {
    return this.#open?.id ?? null;
  }

  _begin(id, blocks, meta) {
    const label = this.#label;
    if (this.#open) throw new ProtocolError(`${label}_begin for ${id} while ${this.#open.id} is open`);
    if (typeof id !== "string" || id === "") throw new ProtocolError(`${label}_begin has no id`);
    if (!Array.isArray(blocks) || blocks.length === 0 || blocks.length > MAX_RESULT_BLOCKS) {
      throw new ProtocolError(`${label}_begin has an invalid block list`);
    }
    let total = 0;
    const heads = blocks.map((block) => {
      if (block === null || typeof block !== "object" || !KINDS.has(block.type)) {
        throw new ProtocolError(`${label}_begin has an unknown block type`);
      }
      if (!Number.isSafeInteger(block.length) || block.length < 0) throw new ProtocolError(`${label}_begin has an invalid length`);
      if (block.type === "image" && (typeof block.mimeType !== "string" || block.mimeType === "")) {
        throw new ProtocolError("an image block needs a mimeType");
      }
      if (block.type === "image" && block.length === 0) throw new ProtocolError("an image block needs data");
      total += block.length;
      if (total > MAX_RESULT_BYTES) throw new ProtocolError(`${label} exceeds ${MAX_RESULT_BYTES} bytes`);
      return { type: block.type, mimeType: block.mimeType, length: block.length, parts: [], received: 0 };
    });
    this.#open = { id, meta, heads, current: 0 };
    this.#skipComplete();
  }

  _chunk(id, block, offset, data) {
    const label = this.#label;
    const open = this.#open;
    if (!open || id !== open.id) throw new ProtocolError(`${label}_chunk for ${id} without its begin`);
    if (open.current >= open.heads.length) throw new ProtocolError(`${label}_chunk after the last block was complete`);
    if (block !== open.current) throw new ProtocolError(`${label}_chunk for block ${block}, expected ${open.current}`);
    if (typeof data !== "string" || data === "") throw new ProtocolError(`${label}_chunk has no data`);
    // A lone surrogate is not UTF-8: its byte count would not be what the host declared.
    if (!data.isWellFormed()) throw new ProtocolError(`${label}_chunk is not well-formed UTF-8`);
    const bytes = Buffer.byteLength(data, "utf8");
    if (bytes > MAX_CHUNK_BYTES) throw new ProtocolError(`${label}_chunk of ${bytes} bytes exceeds ${MAX_CHUNK_BYTES}`);
    const head = open.heads[open.current];
    if (offset !== head.received) throw new ProtocolError(`${label}_chunk of block ${block} starts at byte ${offset}, expected ${head.received}`);
    if (head.received + bytes > head.length) throw new ProtocolError(`block ${open.current} is longer than the ${head.length} bytes it declared`);
    head.parts.push(data);
    head.received += bytes;
    this.#skipComplete();
  }

  // The finished stream once every declared byte arrived.
  _end(id) {
    const label = this.#label;
    const open = this.#open;
    if (!open || id !== open.id) throw new ProtocolError(`${label}_end for ${id} without its begin`);
    if (open.current !== open.heads.length) throw new ProtocolError(`${label}_end before block ${open.current} was complete`);
    this.#open = null;
    return {
      id: open.id,
      meta: open.meta,
      content: open.heads.map((head) => {
        const data = head.parts.join("");
        return head.type === "text" ? { type: "text", text: data } : { type: "image", data, mimeType: head.mimeType };
      }),
    };
  }

  #skipComplete() {
    const open = this.#open;
    while (open.current < open.heads.length && open.heads[open.current].received === open.heads[open.current].length) {
      open.current += 1;
    }
  }
}

export class ToolResultAssembler extends BlockStreamAssembler {
  constructor() {
    super("tool_result");
  }

  // The call whose result is being received, if any.
  get callId() {
    return this.openId;
  }

  begin(frame) {
    this._begin(frame.call_id, frame.blocks, { isError: frame.is_error === true });
  }

  chunk(frame) {
    this._chunk(frame.call_id, frame.block, frame.offset, frame.data);
  }

  // The MCP result of the call once every declared byte arrived.
  end(frame) {
    const done = this._end(frame.call_id);
    return { callId: done.id, isError: done.meta.isError, content: done.content };
  }
}

const INPUT_KINDS = new Set(["turn", "queue"]);

// User-side input: one turn, or text and images queued behind a running turn's tool results.
export class InputAssembler extends BlockStreamAssembler {
  constructor() {
    super("input");
  }

  begin(frame) {
    if (!INPUT_KINDS.has(frame.input)) throw new ProtocolError("input_begin has an unknown input kind");
    this._begin(frame.id, frame.blocks, { kind: frame.input });
  }

  chunk(frame) {
    this._chunk(frame.id, frame.block, frame.offset, frame.data);
  }

  // `{ id, kind, content }`, the blocks in the order the host declared them.
  end(frame) {
    const done = this._end(frame.id);
    return { id: done.id, kind: done.meta.kind, content: done.content };
  }
}

// The SDK user-message content for received blocks. A single text block stays a plain
// string, exactly as a text-only input has always been handed to the SDK; anything else
// is an ordered block array in the Anthropic message shape.
export function userContent(blocks) {
  if (blocks.length === 1 && blocks[0].type === "text") return blocks[0].text;
  return blocks.map((block) =>
    block.type === "text"
      ? { type: "text", text: block.text }
      : { type: "image", source: { type: "base64", media_type: block.mimeType, data: block.data } },
  );
}

const sha256 = (bytes) => createHash("sha256").update(bytes).digest("hex");

// What each block comes to: kind, MIME type, bytes (an image's decoded bytes, not its base64
// text) and an image's SHA-256. `blocks` are received blocks (`text`, or `data` and `mimeType`).
// Keep the shape in sync with `BlockSummary` in protocol.rs.
export function summarizeBlocks(blocks) {
  return blocks.map((block) => {
    if (block.type === "text") return { type: "text", bytes: Buffer.byteLength(block.text, "utf8") };
    const bytes = Buffer.from(block.data, "base64");
    return { type: "image", mimeType: block.mimeType, bytes: bytes.length, sha256: sha256(bytes) };
  });
}

// The same summary of the content of a user message as the CLI replays it: a string, or blocks
// in the Anthropic message shape. A block of another kind is reported by its type alone.
export function summarizeReplay(content) {
  const blocks = typeof content === "string" ? [{ type: "text", text: content }] : Array.isArray(content) ? content : [];
  return blocks.map((block) => {
    if (block?.type === "text") return { type: "text", bytes: Buffer.byteLength(String(block.text ?? ""), "utf8") };
    if (block?.type === "image" && block.source?.type === "base64") {
      const bytes = Buffer.from(String(block.source.data ?? ""), "base64");
      return { type: "image", mimeType: block.source.media_type, bytes: bytes.length, sha256: sha256(bytes) };
    }
    return { type: String(block?.type ?? "unknown"), bytes: 0 };
  });
}
