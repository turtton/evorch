// A host tool result reaches the bridge as a bounded stream of frames (ADR 0048):
//
//   tool_result_begin { call_id, is_error, blocks: [{ type, mimeType?, length }] }
//   tool_result_chunk { call_id, block, data }   (any number, in order)
//   tool_result_end   { call_id }
//
// One result can be larger than one frame (an image the host's own tools accept is
// up to 3,932,160 bytes, 5,242,880 as base64), so the content is cut into chunks of
// at most MAX_CHUNK_BYTES and put together here. Nothing is trimmed: the declared
// lengths must be met exactly, and the total is bounded before anything is kept.
// Keep the limits in sync with crates/providers/src/provider/claude_agent_sdk/protocol.rs.

import { ProtocolError } from "./frames.mjs";

export const MAX_CHUNK_BYTES = 1024 * 1024;
export const MAX_RESULT_BYTES = 32 * 1024 * 1024;
export const MAX_RESULT_BLOCKS = 64;
const KINDS = new Set(["text", "image"]);

export class ToolResultAssembler {
  #open = null;

  // The call whose result is being received, if any.
  get callId() {
    return this.#open?.callId ?? null;
  }

  begin(frame) {
    if (this.#open) throw new ProtocolError(`tool_result_begin for ${frame.call_id} while ${this.#open.callId} is open`);
    if (typeof frame.call_id !== "string" || frame.call_id === "") throw new ProtocolError("tool_result_begin has no call_id");
    const blocks = frame.blocks;
    if (!Array.isArray(blocks) || blocks.length === 0 || blocks.length > MAX_RESULT_BLOCKS) {
      throw new ProtocolError("tool_result_begin has an invalid block list");
    }
    let total = 0;
    const heads = blocks.map((block) => {
      if (block === null || typeof block !== "object" || !KINDS.has(block.type)) {
        throw new ProtocolError("tool_result_begin has an unknown block type");
      }
      if (!Number.isSafeInteger(block.length) || block.length < 0) throw new ProtocolError("tool_result_begin has an invalid length");
      if (block.type === "image" && (typeof block.mimeType !== "string" || block.mimeType === "")) {
        throw new ProtocolError("an image block needs a mimeType");
      }
      total += block.length;
      if (total > MAX_RESULT_BYTES) throw new ProtocolError(`tool result exceeds ${MAX_RESULT_BYTES} bytes`);
      return { type: block.type, mimeType: block.mimeType, length: block.length, parts: [], received: 0 };
    });
    this.#open = { callId: frame.call_id, isError: frame.is_error === true, heads, current: 0 };
    this.#skipComplete();
  }

  chunk(frame) {
    const open = this.#open;
    if (!open || frame.call_id !== open.callId) throw new ProtocolError(`tool_result_chunk for ${frame.call_id} without its begin`);
    if (frame.block !== open.current) throw new ProtocolError(`tool_result_chunk for block ${frame.block}, expected ${open.current}`);
    if (typeof frame.data !== "string" || frame.data === "") throw new ProtocolError("tool_result_chunk has no data");
    const bytes = Buffer.byteLength(frame.data, "utf8");
    if (bytes > MAX_CHUNK_BYTES) throw new ProtocolError(`tool_result_chunk of ${bytes} bytes exceeds ${MAX_CHUNK_BYTES}`);
    const head = open.heads[open.current];
    if (head.received + bytes > head.length) throw new ProtocolError(`block ${open.current} is longer than the ${head.length} bytes it declared`);
    head.parts.push(frame.data);
    head.received += bytes;
    this.#skipComplete();
  }

  // Resolves to the MCP result of the call once every declared byte arrived.
  end(frame) {
    const open = this.#open;
    if (!open || frame.call_id !== open.callId) throw new ProtocolError(`tool_result_end for ${frame.call_id} without its begin`);
    if (open.current !== open.heads.length) throw new ProtocolError(`tool_result_end before block ${open.current} was complete`);
    this.#open = null;
    return {
      callId: open.callId,
      isError: open.isError,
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
