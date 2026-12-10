//! provider wire 形式の変換を提供します。

pub mod anthropic;
pub mod codex;
pub mod openai;
pub mod responses;

mod input_schema;
pub(crate) use input_schema::{chat_completions_input_schema, wire_input_schema};
