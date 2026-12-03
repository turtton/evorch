#![allow(dead_code)]

use std::{error::Error, fmt, io};

#[derive(Debug, thiserror::Error)]
enum Upper {
    #[error("{0}")]
    Text(String),
    #[error("{reason}")]
    Named { reason: String },
    #[error("could not load: {context}")]
    WithContext {
        context: String,
        #[source]
        cause: io::Error,
    },
    #[error("read failed")]
    Io(#[from] io::Error),
    #[error("details withheld")]
    Redacted,
}

use Upper::Text as TextError;

fn method(result: io::Result<()>) -> Result<(), Upper> {
    result.map_err(|err| TextError(err.to_string()))
}

fn capture(err: io::Error) -> Upper {
    Upper::Named {
        reason: format!("bad input: {err:?}"),
    }
}

fn explicit(err: &io::Error) -> Upper {
    TextError(format!("{}: {}", "invalid input", err))
}

fn generic<E: Error>(err: E) -> Upper {
    TextError(ToString::to_string(&err))
}

fn dynamic(err: Box<dyn Error + Send + Sync>) -> Upper {
    TextError(err.to_string())
}

fn distinct_causes(err: io::Error, other: io::Error) -> Upper {
    Upper::WithContext {
        context: format!("{err}"),
        cause: other,
    }
}

fn keep_cause(err: io::Error) -> Upper {
    Upper::WithContext {
        context: format!("failed to read: {err}"),
        cause: err,
    }
}

fn from_cause(result: io::Result<()>) -> Result<(), Upper> {
    Ok(result?)
}

fn fixed_redaction(_: io::Error) -> Upper {
    Upper::Redacted
}

fn display_only(value: impl fmt::Display, err: io::Error) -> Upper {
    eprintln!("{err:?}");
    TextError(format!("{value}"))
}

fn string_already(text: String) -> Upper {
    TextError(text.to_string())
}

enum Dto {
    Text(String),
}

fn final_view(err: io::Error) -> Dto {
    Dto::Text(err.to_string())
}

fn other_to_string(err: Custom) -> Upper {
    TextError(err.to_string())
}

#[derive(Debug, thiserror::Error)]
#[error("custom error")]
struct Custom;
impl Custom {
    fn to_string(&self) -> String {
        String::from("fixed code")
    }
}

#[cfg_attr(
    dylint_lib = "evorch_lints",
    allow(evorch_error_cause_stringified, reason = "final human-facing CLI exit")
)]
fn presentation(err: io::Error) -> Upper {
    // error-boundary: presentation — final human-facing CLI exit
    TextError(err.to_string())
}

#[cfg(feature = "invalid-suppression")]
mod invalid {
    use super::*;

    #[cfg_attr(dylint_lib = "evorch_lints", allow(evorch_error_cause_stringified))]
    fn no_reason(err: io::Error) -> Upper {
        // error-boundary: presentation — final human-facing CLI exit
        TextError(err.to_string())
    }

    #[cfg_attr(
        dylint_lib = "evorch_lints",
        allow(evorch_error_cause_stringified, reason = "final human-facing CLI exit")
    )]
    fn no_marker(err: io::Error) -> Upper {
        TextError(err.to_string())
    }

    fn marker_only(err: io::Error) -> Upper {
        // error-boundary: presentation — final human-facing CLI exit
        TextError(err.to_string())
    }

    #[cfg_attr(
        dylint_lib = "evorch_lints",
        allow(evorch_error_cause_stringified, reason = "final human-facing CLI exit")
    )]
    fn made_up_id(err: io::Error) -> Upper {
        // error-boundary: legacy — final human-facing CLI exit
        TextError(err.to_string())
    }

    #[cfg_attr(
        dylint_lib = "evorch_lints",
        allow(evorch_error_cause_stringified, reason = "final human-facing CLI exit")
    )]
    fn empty_marker_reason(err: io::Error) -> Upper {
        // error-boundary: presentation —
        TextError(err.to_string())
    }

    #[cfg_attr(
        dylint_lib = "evorch_lints",
        allow(evorch_error_cause_stringified, reason = "final human-facing CLI exit")
    )]
    fn marker_not_adjacent(err: io::Error) -> Upper {
        // error-boundary: presentation — final human-facing CLI exit
        eprintln!("leaving CLI");
        TextError(err.to_string())
    }

    #[allow(evorch_error_cause_stringified, reason = "final human-facing CLI exit")]
    fn unguarded_allow(err: io::Error) -> Upper {
        // error-boundary: presentation — final human-facing CLI exit
        TextError(err.to_string())
    }

    #[cfg_attr(
        dylint_lib = "evorch_lints",
        expect(evorch_error_cause_stringified, reason = "final human-facing CLI exit")
    )]
    fn expect_not_allow(err: io::Error) -> Upper {
        // error-boundary: presentation — final human-facing CLI exit
        TextError(err.to_string())
    }
}
