use axum::{
    Json,
    response::{IntoResponse, Response},
};
use http::StatusCode;
use serde_json::{Value, json};

use crate::{
    CatalogSnapshot, EffortCapabilities, Freshness, ModelEntry, ModelSource, ModelVisibility,
    ProviderId,
};

const PAGE_SIZE: usize = 100;

#[derive(Default)]
struct Page<'a> {
    limit: Option<usize>,
    after: Option<std::borrow::Cow<'a, str>>,
    before: Option<std::borrow::Cow<'a, str>>,
}

impl<'a> Page<'a> {
    fn parse(query: Option<&'a str>) -> Result<Self, &'static str> {
        let mut page = Self::default();
        for (key, value) in url::form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
            match key.as_ref() {
                "limit" if page.limit.is_none() => {
                    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                        return Err("limit must be an integer from 1 to 1000");
                    }
                    page.limit = Some(
                        value
                            .parse()
                            .ok()
                            .filter(|v| (1..=1000).contains(v))
                            .ok_or("limit must be an integer from 1 to 1000")?,
                    );
                }
                "after_id"
                    if page.after.is_none() && page.before.is_none() && !value.is_empty() =>
                {
                    page.after = Some(value)
                }
                "before_id"
                    if page.before.is_none() && page.after.is_none() && !value.is_empty() =>
                {
                    page.before = Some(value)
                }
                _ => return Err("invalid model list query"),
            }
        }
        Ok(page)
    }

    fn select<'e>(
        &self,
        entries: &[&'e ModelEntry],
    ) -> Result<(Vec<&'e ModelEntry>, bool), &'static str> {
        let limit = self.limit.unwrap_or(PAGE_SIZE);
        let find = |id: &str| {
            entries
                .iter()
                .position(|entry| entry.public_id.as_str() == id)
                .ok_or("cursor is not in the current model list")
        };
        let (start, end, more) = if let Some(before) = &self.before {
            let end = find(before)?;
            let start = end.saturating_sub(limit);
            (start, end, start > 0)
        } else {
            let start = match &self.after {
                Some(after) => find(after)? + 1,
                None => 0,
            };
            let end = start.saturating_add(limit).min(entries.len());
            (start, end, end < entries.len())
        };
        Ok((entries[start..end].to_vec(), more))
    }
}

pub(crate) fn list(snapshot: &CatalogSnapshot, query: Option<&str>) -> Response {
    let entries: Vec<_> = snapshot
        .entries()
        .iter()
        .filter(|entry| entry.visibility == ModelVisibility::Listed)
        .collect();
    let (entries, has_more) = match Page::parse(query).and_then(|page| page.select(&entries)) {
        Ok(page) => page,
        Err(message) => {
            return crate::anthropic::json_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                message,
            );
        }
    };
    Json(json!({
        "object": "list",
        "generation": snapshot.generation(),
        "first_id": entries.first().map(|entry| entry.public_id.as_str()),
        "last_id": entries.last().map(|entry| entry.public_id.as_str()),
        "has_more": has_more,
        "data": entries.into_iter().map(|entry| model_json(entry, snapshot.display_name(&entry.public_id))).collect::<Vec<_>>(),
    }))
    .into_response()
}

fn model_json(entry: &ModelEntry, name: Option<&str>) -> Value {
    let (source, freshness) = match (entry.source, entry.freshness) {
        (source, Freshness::BuiltIn) => (source_name(source), json!({"state":"built_in"})),
        (source, Freshness::Fresh { age }) => (
            source_name(source),
            json!({"state":"fresh","age_seconds":age.as_secs()}),
        ),
        (source, Freshness::Stale { age }) => (
            source_name(source),
            json!({"state":"stale","age_seconds":age.as_secs()}),
        ),
    };
    let mut value = json!({
        "id": entry.public_id.as_str(), "type": "model", "object": "model",
        "display_name": name.unwrap_or(&entry.upstream_id), "provider": entry.provider.as_str(),
        "owned_by": match entry.provider { ProviderId::Claude => "anthropic", ProviderId::OpenAi => "openai", ProviderId::Glm => "z.ai" },
        "created_at": "1970-01-01T00:00:00Z", "max_input_tokens": entry.capabilities.max_input_tokens,
        "max_tokens": entry.capabilities.max_output_tokens, "capabilities": null,
        "source": source, "freshness": freshness,
    });
    let (levels, default) = match &entry.capabilities.effort {
        EffortCapabilities::Unknown => return value,
        EffortCapabilities::Unsupported => (&[][..], None),
        EffortCapabilities::Levels { supported, default } => {
            (supported.as_slice(), default.as_ref())
        }
    };
    let mut effort = serde_json::Map::new();
    effort.insert("supported".into(), json!(!levels.is_empty()));
    for name in ["low", "medium", "high", "xhigh", "max"] {
        effort.insert(
            name.to_owned(),
            json!({"supported": levels.iter().any(|level| level.id.as_str() == name)}),
        );
    }
    let levels: Vec<_> = levels
        .iter()
        .map(|level| json!({"effort":level.id.as_str(), "description":level.description}))
        .collect();
    value["capabilities"] = json!({"effort": effort});
    value["supported_reasoning_levels"] = json!(levels);
    value["supported_reasoning_efforts"] = json!(levels);
    value["default_reasoning_effort"] = json!(default.map(|id| id.as_str()));
    value
}

fn source_name(source: ModelSource) -> &'static str {
    match source {
        ModelSource::BuiltIn => "built_in",
        ModelSource::Profile => "profile",
        ModelSource::OpenAiCache => "openai_cache",
        ModelSource::GlmCapabilityTable => "glm_capability_table",
    }
}
