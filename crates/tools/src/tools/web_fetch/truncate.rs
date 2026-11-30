use secret_guard::{FixedPointText, SecretRedactor, project_window};

/// モデルへ返す出力の最大バイト数。
pub(crate) const MAX_MODEL_OUTPUT_BYTES: usize = 50 * 1024;

/// 出力の切り詰め結果に関するメタデータ。
pub(crate) struct TruncationInfo {
    pub truncated: bool,
    pub original_bytes: usize,
}

/// モデル向け出力を UTF-8 の文字境界で最大長まで切り詰める。
pub(crate) fn truncate_model_output(s: String) -> (FixedPointText, TruncationInfo) {
    let original_bytes = s.len();
    let truncated = original_bytes > MAX_MODEL_OUTPUT_BYTES;
    let safe = if truncated {
        let end = s.floor_char_boundary(MAX_MODEL_OUTPUT_BYTES);
        let (body, right) = s.split_at(end);
        let mut safe = project_window(&SecretRedactor::from_env(), "", body, right);
        safe.text
            .truncate(safe.text.floor_char_boundary(MAX_MODEL_OUTPUT_BYTES));
        safe
    } else {
        FixedPointText {
            text: s,
            replacements: 0,
            omitted: false,
        }
    };
    (
        safe,
        TruncationInfo {
            truncated,
            original_bytes,
        },
    )
}
