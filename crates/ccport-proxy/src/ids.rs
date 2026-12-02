use std::{fmt, str::FromStr};

use crate::ProxyError;

macro_rules! validated_id {
    ($name:ident, $check:path, $error:literal) => {
        #[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
        pub struct $name(String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Result<Self, ProxyError> {
                let value = value.into();
                if $check(&value) {
                    Ok(Self(value))
                } else {
                    Err(ProxyError::InvalidConfiguration($error))
                }
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                self.as_str()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl FromStr for $name {
            type Err = ProxyError;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Self::new(s)
            }
        }
    };
}

fn lower_name(value: &str, max_len: usize) -> bool {
    value.len() <= max_len
        && value.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"-_".contains(&byte))
}

fn profile_name(value: &str) -> bool {
    lower_name(value, 32)
        && !matches!(
            value,
            "auth"
                | "doctor"
                | "help"
                | "launch"
                | "models"
                | "profiles"
                | "serve"
                | "statusline"
                | "version"
        )
}

fn credential_id(value: &str) -> bool {
    lower_name(value, 64)
}

pub(crate) fn model_slug(value: &str) -> bool {
    value.len() <= 128
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
}

fn canonical_model_id(value: &str) -> bool {
    if let Some(model) = value.strip_prefix("claude-") {
        model_slug(model)
    } else if let Some((provider, model)) = value.split_once(':') {
        matches!(provider, "openai" | "glm") && model_slug(model)
    } else {
        false
    }
}

fn effort_id(value: &str) -> bool {
    lower_name(value, 64) && value != "ultracode"
}

validated_id!(ProfileName, profile_name, "invalid_profile_name");
validated_id!(
    CredentialProfileId,
    credential_id,
    "invalid_credential_profile_id"
);
validated_id!(PublicModelId, canonical_model_id, "invalid_public_model_id");
validated_id!(EffortId, effort_id, "invalid_effort_id");

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[non_exhaustive]
pub enum ProviderId {
    Claude,
    OpenAi,
    Glm,
}

impl ProviderId {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::OpenAi => "openai",
            Self::Glm => "glm",
        }
    }
}

impl fmt::Display for ProviderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ProviderId {
    type Err = ProxyError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "claude" => Ok(Self::Claude),
            "openai" => Ok(Self::OpenAi),
            "glm" => Ok(Self::Glm),
            _ => Err(ProxyError::InvalidConfiguration("unknown_provider")),
        }
    }
}

impl PublicModelId {
    pub fn provider(&self) -> ProviderId {
        if self.0.starts_with("openai:") {
            ProviderId::OpenAi
        } else if self.0.starts_with("glm:") {
            ProviderId::Glm
        } else {
            ProviderId::Claude
        }
    }
}
