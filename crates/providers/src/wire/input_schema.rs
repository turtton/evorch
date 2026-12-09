/// provider が拒否するトップレベルの `oneOf` / `allOf` / `anyOf` / `not` を除いた tool 入力 schema を返します。
///
/// 除いた条件はツール実行前のローカル検証が元の schema で引き続き強制する。
/// ネストした位置の合成キーワードは受理されるため残す。
pub(crate) fn wire_input_schema(schema: &serde_json::Value) -> serde_json::Value {
    let mut schema = schema.clone();
    if let Some(object) = schema.as_object_mut() {
        for keyword in ["oneOf", "allOf", "anyOf", "not"] {
            object.remove(keyword);
        }
    }
    schema
}
