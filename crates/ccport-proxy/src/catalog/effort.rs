use serde_json::Value;

use crate::{EffortCapabilities, ModelEntry};

/// `Catalog(None)` means the catalog confirmed the setting but has no default.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) enum Selection {
    #[default]
    Legacy,
    Catalog(Option<String>),
}

pub(crate) fn select(
    path: &str,
    body: &Value,
    model: &ModelEntry,
) -> Result<Selection, &'static str> {
    let field = match path {
        "/v1/messages" | "/v1/messages/count_tokens" => nested(body, "output_config", "effort")?,
        "/v1/chat/completions" => body.get("reasoning_effort"),
        "/v1/responses" => nested(body, "reasoning", "effort")?,
        _ => None,
    };
    let requested = match field {
        None => None,
        Some(Value::Null) if matches!(model.capabilities.effort, EffortCapabilities::Unknown) => {
            None
        }
        Some(Value::String(value)) if !value.is_empty() => Some(value.as_str()),
        Some(_) => return Err("effort must be a non-empty string"),
    };
    match &model.capabilities.effort {
        EffortCapabilities::Unknown => match requested {
            None | Some("low" | "medium" | "high" | "xhigh" | "max") => Ok(Selection::Legacy),
            Some("none") if path == "/v1/chat/completions" || path == "/v1/responses" => {
                Ok(Selection::Legacy)
            }
            _ => Err("the requested effort is not verified for this model"),
        },
        EffortCapabilities::Unsupported if requested.is_none() => Ok(Selection::Catalog(None)),
        EffortCapabilities::Unsupported => Err("this model does not support effort"),
        EffortCapabilities::Levels { default, supported } => {
            let selected = requested.or_else(|| default.as_ref().map(|id| id.as_str()));
            if selected
                .is_some_and(|choice| !supported.iter().any(|item| item.id.as_str() == choice))
            {
                return Err("the requested effort is not in this model's catalog");
            }
            Ok(Selection::Catalog(selected.map(str::to_owned)))
        }
    }
}

fn nested<'a>(
    body: &'a Value,
    container: &str,
    field: &str,
) -> Result<Option<&'a Value>, &'static str> {
    match body.get(container) {
        Some(Value::Object(value)) => Ok(value.get(field)),
        None | Some(Value::Null) => Ok(None),
        Some(_) => Err("effort settings must be a JSON object"),
    }
}

pub(crate) fn native_wire(body: &mut Value, selection: &Selection) {
    let Selection::Catalog(value) = selection else {
        return;
    };
    if let Some(value) = value {
        let Some(object) = body.as_object_mut() else {
            return;
        };
        let reasoning = object
            .entry("reasoning")
            .or_insert_with(|| serde_json::json!({}));
        if reasoning.is_null() {
            *reasoning = serde_json::json!({});
        }
        if let Some(reasoning) = reasoning.as_object_mut() {
            reasoning.insert("effort".to_owned(), Value::String(value.clone()));
        }
    }
}
