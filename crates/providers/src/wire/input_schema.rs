/// provider が拒否するトップレベルの `oneOf` / `allOf` / `anyOf` を除いた tool 入力 schema を返します。
///
/// 除いた条件はツール実行前のローカル検証が元の schema で引き続き強制する。
/// ネストした位置の合成キーワードは受理されるため残す。
pub(crate) fn wire_input_schema(schema: &serde_json::Value) -> serde_json::Value {
    let mut schema = schema.clone();
    if let Some(object) = schema.as_object_mut() {
        for keyword in ["oneOf", "allOf", "anyOf"] {
            object.remove(keyword);
        }
    }
    schema
}

/// Chat Completions 向けに、[`wire_input_schema`] に加えてトップレベルの `not` も除きます。
///
/// OpenAI の Chat Completions はトップレベルの `not` も拒否する。Anthropic は `not` を
/// 受理するため、Anthropic の wire は [`wire_input_schema`] のまま変えない。
pub(crate) fn chat_completions_input_schema(schema: &serde_json::Value) -> serde_json::Value {
    let mut schema = wire_input_schema(schema);
    if let Some(object) = schema.as_object_mut() {
        object.remove("not");
    }
    schema
}
