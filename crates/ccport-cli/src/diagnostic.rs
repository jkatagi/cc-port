use std::{
    borrow::Cow,
    io::{self, Write},
};

use ccport_proxy::{ProxyError, ProxyErrorKind};
use serde::Serialize;
use serde_json::{Value, json};

pub(crate) type Result<T> = std::result::Result<T, CliError>;

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub(crate) struct CliError {
    code: &'static str,
    message: Cow<'static, str>,
    pub(crate) exit: u8,
}

impl CliError {
    pub(crate) const fn invalid(code: &'static str, message: &'static str) -> Self {
        Self {
            code,
            message: Cow::Borrowed(message),
            exit: 2,
        }
    }

    pub(crate) const fn failure(code: &'static str, message: &'static str) -> Self {
        Self {
            code,
            message: Cow::Borrowed(message),
            exit: 1,
        }
    }

    pub(crate) fn with_safe_detail(mut self, detail: impl std::fmt::Display) -> Self {
        self.message = Cow::Owned(format!("{}: {detail}", self.message));
        self
    }

    pub(crate) fn document(&self) -> Value {
        json!({"schema_version": 1, "error": {"code": self.code, "message": self.message}})
    }
}

impl From<ProxyError> for CliError {
    fn from(error: ProxyError) -> Self {
        let code = error.code();
        match error.kind() {
            ProxyErrorKind::InvalidConfiguration => {
                Self::invalid(code, "Invalid proxy configuration")
            }
            ProxyErrorKind::MissingCredential => Self::invalid(code, "Credentials are missing"),
            ProxyErrorKind::NotImplemented => {
                Self::failure(code, "This proxy feature is not yet available")
            }
            ProxyErrorKind::AuthenticationFailed => Self::failure(code, "Authentication failed"),
            ProxyErrorKind::AuthenticationCancelled => {
                Self::failure(code, "Authentication was cancelled")
            }
            ProxyErrorKind::CredentialStoreFailure => {
                Self::failure(code, "Could not access the credential store")
            }
            _ => Self::failure(code, "A local proxy operation failed"),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Status {
    Ok,
    Warning,
    Skipped,
    SetupRequired,
    Error,
}

#[derive(Debug, Serialize)]
pub(crate) struct Check {
    pub(crate) code: &'static str,
    pub(crate) status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) provider: Option<&'static str>,
    pub(crate) message: &'static str,
}

pub(crate) fn checks_exit(checks: &[Check]) -> u8 {
    if checks.iter().any(|check| check.status == Status::Error) {
        1
    } else if checks
        .iter()
        .any(|check| check.status == Status::SetupRequired)
    {
        2
    } else {
        0
    }
}

pub(crate) enum Output {
    Json(Value),
    Text(String),
}

impl Output {
    pub(crate) fn write(self, mut writer: impl Write) -> io::Result<()> {
        match self {
            Self::Json(value) => {
                serde_json::to_writer(&mut writer, &value)?;
                writeln!(writer)
            }
            Self::Text(text) => writer.write_all(text.as_bytes()),
        }
    }
}

pub(crate) struct Response {
    pub(crate) output: Output,
    pub(crate) exit: u8,
}

impl Response {
    pub(crate) fn display(
        json: bool,
        mut document: Value,
        text: impl Into<String>,
        exit: u8,
    ) -> Self {
        if json && let Some(object) = document.as_object_mut() {
            let error = match exit {
                2 => Some(CliError::invalid("setup_required", "Check your setup")),
                1 => Some(CliError::failure(
                    "operation_failed",
                    "Review the failed checks",
                )),
                _ => None,
            };
            if let Some(error) = error {
                object.insert(
                    "error".into(),
                    json!({"code": error.code, "message": error.message}),
                );
            }
        }
        Self {
            output: if json {
                Output::Json(document)
            } else {
                Output::Text(text.into())
            },
            exit,
        }
    }
}
