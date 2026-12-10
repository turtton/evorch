//! モデルカタログ操作で返すエラーを定義します。
//!
//! 取得 (`Fetch`) と解析 (`Parse`) の失敗は、下位エラーの実体
//! ([`reqwest::Error`]・[`serde_json::Error`]・HTTP ステータス) を
//! [`std::error::Error::source`] でたどれる型付きの原因として保持します
//! (`docs/dev/error-handling.md` ERR-01)。ログや履歴などの診断出口へ出してよい
//! 情報は、原因とは別の契約である [`ModelError::kind`] の固定分類
//! ([`ModelErrorKind::as_str`]) だけです (ERR-02)。
//!
//! [`ModelError`] は `Clone`・`PartialEq` を保つため、`Clone` を持たない
//! 下位エラーは [`Arc`] で共有し、等値比較は固定分類と構造化値
//! (HTTP ステータス・[`serde_json::error::Category`]・行・列など) で行います。
//! 表示文もアドレスも比較しません (ERR-03)。

use std::error::Error;
use std::fmt;
use std::sync::Arc;

use reqwest::StatusCode;

/// モデルカタログ関連の操作で発生するエラー。
///
/// [`std::error::Error`] は thiserror により自動実装される。`Fetch`・`Parse` は
/// 型付きの原因を `source()` に持つ。
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ModelError {
    /// カタログソース (models.dev 等) の取得に失敗した。
    #[error("catalog fetch failed: {0}")]
    Fetch(#[source] CatalogFetchCause),
    /// 取得したカタログの解析 (JSON デコード・検証) に失敗した。
    #[error("catalog parse failed: {0}")]
    Parse(#[source] CatalogParseCause),
    /// カタログキャッシュの読み書きに失敗した。
    #[error("catalog cache failed: {0}")]
    Cache(String),
    /// カタログ更新履歴の記録に失敗した。
    #[error("catalog history recording failed: {0}")]
    History(String),
}

impl ModelError {
    /// ログ・診断に出してよい固定分類を返す。
    ///
    /// `Display`・`Debug`・`source()` の内容には依存しない。
    pub fn kind(&self) -> ModelErrorKind {
        match self {
            Self::Fetch(CatalogFetchCause::Request(_)) => ModelErrorKind::FetchRequest,
            Self::Fetch(CatalogFetchCause::Body(_)) => ModelErrorKind::FetchBody,
            Self::Fetch(CatalogFetchCause::HttpStatus(_)) => ModelErrorKind::FetchHttpStatus,
            Self::Parse(CatalogParseCause::DocumentJson(_)) => ModelErrorKind::ParseDocumentJson,
            Self::Parse(CatalogParseCause::ModelJson { .. }) => ModelErrorKind::ParseModelJson,
            Self::Parse(CatalogParseCause::Shape(_)) => ModelErrorKind::ParseShape,
            Self::Cache(_) => ModelErrorKind::Cache,
            Self::History(_) => ModelErrorKind::History,
        }
    }
}

/// [`ModelError`] の固定分類。
///
/// カタログ更新履歴など、自由文を保存しない診断出口はこの分類
/// ([`Self::as_str`]) だけを出す。PR 取得用の `FetchErrorKind` とは別ドメイン。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelErrorKind {
    /// HTTP リクエストの送信・応答ヘッダの受信に失敗した。
    FetchRequest,
    /// 応答本文の読み取りに失敗した。
    FetchBody,
    /// HTTP ステータスが成功ではなかった。
    FetchHttpStatus,
    /// 応答本文が JSON として解析できなかった。
    ParseDocumentJson,
    /// 1 モデル分の値が期待する形状へデコードできなかった。
    ParseModelJson,
    /// ドキュメントの構造 (オブジェクトであるべき箇所) が期待と異なった。
    ParseShape,
    /// カタログキャッシュの読み書きに失敗した。
    Cache,
    /// カタログ更新履歴の記録に失敗した。
    History,
}

impl ModelErrorKind {
    /// 診断出力用の固定リテラルを返す。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FetchRequest => "fetch_request",
            Self::FetchBody => "fetch_body",
            Self::FetchHttpStatus => "fetch_http_status",
            Self::ParseDocumentJson => "parse_document_json",
            Self::ParseModelJson => "parse_model_json",
            Self::ParseShape => "parse_shape",
            Self::Cache => "cache",
            Self::History => "history",
        }
    }
}

/// カタログ取得 ([`ModelError::Fetch`]) の原因。
///
/// 下位エラーは `Arc` で共有し、[`Error::source`] は `Arc` ではなく
/// 実体 ([`reqwest::Error`]) を直接返すので `downcast_ref::<reqwest::Error>()` で
/// たどれる。
#[derive(Debug, Clone)]
pub enum CatalogFetchCause {
    /// リクエストの構築・送信、または応答ヘッダの受信に失敗した。
    Request(Arc<reqwest::Error>),
    /// 応答本文の読み取りに失敗した。
    Body(Arc<reqwest::Error>),
    /// 応答が成功ステータスではなかった。下位エラーはなく、ステータス自体が原因。
    HttpStatus(StatusCode),
}

impl CatalogFetchCause {
    /// リクエスト送信の失敗から原因を構成する。
    pub fn request(error: reqwest::Error) -> Self {
        Self::Request(Arc::new(error))
    }

    /// 応答本文の読み取り失敗から原因を構成する。
    pub fn body(error: reqwest::Error) -> Self {
        Self::Body(Arc::new(error))
    }
}

impl fmt::Display for CatalogFetchCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Request(_) => f.write_str("request failed"),
            Self::Body(_) => f.write_str("response body read failed"),
            Self::HttpStatus(status) => write!(f, "unsuccessful HTTP status {status}"),
        }
    }
}

impl Error for CatalogFetchCause {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Request(error) | Self::Body(error) => Some(error.as_ref()),
            Self::HttpStatus(_) => None,
        }
    }
}

impl PartialEq for CatalogFetchCause {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Request(a), Self::Request(b)) | (Self::Body(a), Self::Body(b)) => {
                reqwest_error_shape(a) == reqwest_error_shape(b)
            }
            (Self::HttpStatus(a), Self::HttpStatus(b)) => a == b,
            _ => false,
        }
    }
}

/// [`reqwest::Error`] の比較に使う構造化値 (分類フラグと HTTP ステータス)。
fn reqwest_error_shape(error: &reqwest::Error) -> ([bool; 8], Option<StatusCode>) {
    (
        [
            error.is_builder(),
            error.is_redirect(),
            error.is_status(),
            error.is_timeout(),
            error.is_request(),
            error.is_connect(),
            error.is_body(),
            error.is_decode(),
        ],
        error.status(),
    )
}

/// カタログ解析 ([`ModelError::Parse`]) の原因。
#[derive(Debug, Clone)]
pub enum CatalogParseCause {
    /// 応答本文が JSON として解析できなかった。
    DocumentJson(Arc<serde_json::Error>),
    /// 1 モデル分の値が期待する形状へデコードできなかった。
    ModelJson {
        /// 対象のモデル ID (構造化値。履歴などの診断出口へは出さない)。
        model_id: String,
        /// デコードエラーの実体。
        error: Arc<serde_json::Error>,
    },
    /// ドキュメントの構造が期待と異なった。下位エラーはなく、問題の種類自体が原因。
    Shape(CatalogShapeProblem),
}

impl CatalogParseCause {
    /// 応答本文の JSON 解析失敗から原因を構成する。
    pub fn document_json(error: serde_json::Error) -> Self {
        Self::DocumentJson(Arc::new(error))
    }

    /// 1 モデル分のデコード失敗から原因を構成する。
    pub fn model_json(model_id: impl Into<String>, error: serde_json::Error) -> Self {
        Self::ModelJson {
            model_id: model_id.into(),
            error: Arc::new(error),
        }
    }
}

impl fmt::Display for CatalogParseCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DocumentJson(_) => f.write_str("response body is not valid JSON"),
            Self::ModelJson { model_id, .. } => {
                write!(f, "model `{model_id}` could not be decoded")
            }
            Self::Shape(problem) => write!(f, "{problem}"),
        }
    }
}

impl Error for CatalogParseCause {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::DocumentJson(error) | Self::ModelJson { error, .. } => Some(error.as_ref()),
            // 形状違反は下位エラーを持たない検証違反なので、架空の source は作らない。
            Self::Shape(_) => None,
        }
    }
}

impl PartialEq for CatalogParseCause {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::DocumentJson(a), Self::DocumentJson(b)) => {
                serde_json_error_shape(a) == serde_json_error_shape(b)
            }
            (
                Self::ModelJson {
                    model_id: id_a,
                    error: a,
                },
                Self::ModelJson {
                    model_id: id_b,
                    error: b,
                },
            ) => id_a == id_b && serde_json_error_shape(a) == serde_json_error_shape(b),
            (Self::Shape(a), Self::Shape(b)) => a == b,
            _ => false,
        }
    }
}

/// [`serde_json::Error`] の比較に使う構造化値 (分類・行・列)。
fn serde_json_error_shape(
    error: &serde_json::Error,
) -> (serde_json::error::Category, usize, usize) {
    (error.classify(), error.line(), error.column())
}

/// models.dev ドキュメントの構造違反の種類。下位エラーを持たない検証違反。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CatalogShapeProblem {
    /// トップレベルが JSON オブジェクトではない。
    #[error("top level is not a JSON object")]
    RootNotObject,
    /// プロバイダの値がオブジェクトではない。
    #[error("value of provider `{provider}` is not an object")]
    ProviderNotObject {
        /// 対象のプロバイダ slug。
        provider: String,
    },
    /// プロバイダの `models` がオブジェクトではない。
    #[error("`models` of provider `{provider}` is not an object")]
    ModelsNotObject {
        /// 対象のプロバイダ slug。
        provider: String,
    },
}
