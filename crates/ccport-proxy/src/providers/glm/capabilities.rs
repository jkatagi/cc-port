use std::num::NonZeroU32;

use crate::{
    CapabilitySupport, CredentialProfileId, EffortCapabilities, EffortId, EffortLevel, Freshness,
    MediaCapabilities, ModelAvailability, ModelCapabilities, ModelEntry, ModelLane, ModelSource,
    ModelVisibility, ProviderId, ProxyError, PublicModelId,
};

use super::TABLE_JSON;

pub(super) fn version() -> Result<u32, ProxyError> {
    serde_json::from_str::<serde_json::Value>(TABLE_JSON)
        .ok()
        .and_then(|table| {
            table
                .get("schema_version")
                .and_then(serde_json::Value::as_u64)
        })
        .and_then(|value| u32::try_from(value).ok())
        .filter(|value| *value == 1)
        .ok_or(ProxyError::InvalidConfiguration(
            "invalid_glm_capability_table",
        ))
}

pub(super) fn entries(
    profile: &CredentialProfileId,
    availability: ModelAvailability,
    allow_highspeed: bool,
) -> Result<Vec<ModelEntry>, ProxyError> {
    version()?;
    let table: serde_json::Value = serde_json::from_str(TABLE_JSON)
        .map_err(|_| ProxyError::InvalidConfiguration("invalid_glm_capability_table"))?;
    let rows = table
        .get("models")
        .and_then(serde_json::Value::as_array)
        .ok_or(ProxyError::InvalidConfiguration(
            "invalid_glm_capability_table",
        ))?;
    let mut entries = Vec::new();
    for row in rows {
        let id = row.get("id").and_then(serde_json::Value::as_str).ok_or(
            ProxyError::InvalidConfiguration("invalid_glm_capability_table"),
        )?;
        if id == "glm-5.2-highspeed" && !allow_highspeed {
            continue;
        }
        let context = positive(row, "context")?;
        let compact = positive(row, "compact")?;
        let effort = row
            .get("effort")
            .and_then(serde_json::Value::as_array)
            .ok_or(ProxyError::InvalidConfiguration(
                "invalid_glm_capability_table",
            ))?
            .iter()
            .map(|item| {
                let value = item.as_str().ok_or(ProxyError::InvalidConfiguration(
                    "invalid_glm_capability_table",
                ))?;
                Ok(EffortLevel {
                    id: EffortId::new(value)?,
                    description: None,
                })
            })
            .collect::<Result<Vec<_>, ProxyError>>()?;
        let public_id = PublicModelId::new(format!("glm:{id}"))?;
        entries.push(ModelEntry {
            public_id,
            provider: ProviderId::Glm,
            upstream_id: id.to_owned(),
            credential_profile: profile.clone(),
            lane: ModelLane::Native,
            service_tier: None,
            capabilities: ModelCapabilities {
                effort: if effort.is_empty() {
                    EffortCapabilities::Unsupported
                } else {
                    EffortCapabilities::Levels {
                        default: None,
                        supported: effort,
                    }
                },
                max_context_tokens: Some(context),
                max_input_tokens: optional_positive(row, "input")?,
                max_output_tokens: optional_positive(row, "output")?,
                auto_compact_window: Some(compact),
                media: MediaCapabilities {
                    images: capability(row, "images")?,
                    documents: capability(row, "documents")?,
                },
                native_count_tokens: capability(row, "native_count_tokens")?,
                artifact_tools: CapabilitySupport::Unsupported,
            },
            availability,
            source: ModelSource::GlmCapabilityTable,
            freshness: Freshness::BuiltIn,
            visibility: ModelVisibility::Listed,
        });
    }
    Ok(entries)
}

fn capability(row: &serde_json::Value, field: &str) -> Result<CapabilitySupport, ProxyError> {
    match row.get(field).and_then(serde_json::Value::as_str) {
        Some("supported") => Ok(CapabilitySupport::Supported),
        Some("unsupported") => Ok(CapabilitySupport::Unsupported),
        Some("unknown") => Ok(CapabilitySupport::Unknown),
        _ => Err(ProxyError::InvalidConfiguration(
            "invalid_glm_capability_table",
        )),
    }
}

fn positive(row: &serde_json::Value, field: &str) -> Result<NonZeroU32, ProxyError> {
    optional_positive(row, field)?.ok_or(ProxyError::InvalidConfiguration(
        "invalid_glm_capability_table",
    ))
}

fn optional_positive(
    row: &serde_json::Value,
    field: &str,
) -> Result<Option<NonZeroU32>, ProxyError> {
    match row.get(field) {
        Some(serde_json::Value::Null) | None => Ok(None),
        Some(value) => value
            .as_u64()
            .and_then(|value| u32::try_from(value).ok())
            .and_then(NonZeroU32::new)
            .map(Some)
            .ok_or(ProxyError::InvalidConfiguration(
                "invalid_glm_capability_table",
            )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile() -> CredentialProfileId {
        CredentialProfileId::new("glm-test").unwrap()
    }

    #[test]
    fn model_table_has_expected_version_and_highspeed_is_opt_in() {
        assert_eq!(version().unwrap(), 1);
        let regular = entries(&profile(), ModelAvailability::Ready, false).unwrap();
        assert_eq!(regular.len(), 5);
        assert!(
            !regular
                .iter()
                .any(|entry| entry.upstream_id.ends_with("highspeed"))
        );
        let enabled = entries(&profile(), ModelAvailability::Ready, true).unwrap();
        assert_eq!(enabled.len(), 6);
        assert!(
            enabled
                .iter()
                .any(|entry| entry.upstream_id == "glm-5.2-highspeed")
        );
        assert_eq!(
            regular[0].capabilities.max_context_tokens.unwrap().get(),
            1_000_000
        );
        assert_eq!(
            regular[3].capabilities.max_context_tokens.unwrap().get(),
            204_800
        );
    }

    #[test]
    fn only_table_explicit_efforts_are_advertised() {
        let rows = entries(&profile(), ModelAvailability::NeedsCredential, false).unwrap();
        let supported = match &rows[0].capabilities.effort {
            EffortCapabilities::Levels { supported, .. } => supported,
            _ => panic!("expected declared effort levels"),
        };
        assert_eq!(
            supported
                .iter()
                .map(|level| level.id.as_str())
                .collect::<Vec<_>>(),
            ["low", "high", "max"]
        );
        assert_eq!(rows[3].capabilities.effort, EffortCapabilities::Unsupported);
    }
}
