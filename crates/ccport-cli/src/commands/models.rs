use std::fmt::Write;

use ccport_proxy::{
    EffortCapabilities, Freshness, ModelAvailability, ModelSource, ModelVisibility,
    ProfileRoutingPolicy, ResolveOptions,
};
use serde_json::json;

use super::LocalRuntime;
use crate::diagnostic::{Response, Result};

pub(crate) async fn run(
    runtime: &impl LocalRuntime,
    policy: &ProfileRoutingPolicy,
    refresh: bool,
    json_output: bool,
) -> Result<Response> {
    let options = ResolveOptions {
        routing: policy.clone(),
    };
    let snapshot = if refresh {
        runtime.refresh_catalog(&options).await?
    } else {
        runtime.catalog(&options).await?
    };
    let mut text = format!("Profile: {} (local model catalog)\n", policy.name.as_str());
    let models: Vec<_> = snapshot.entries().iter().filter(|entry| entry.visibility == ModelVisibility::Listed).map(|entry| {
        let availability = match entry.availability {
            ModelAvailability::Ready => "ready",
            ModelAvailability::NeedsCredential => "needs_credential",
            ModelAvailability::PlanNotVerified => "plan_not_verified",
            ModelAvailability::Unavailable => "unavailable",
            _ => "unknown",
        };
        let src = match entry.source {
            ModelSource::BuiltIn => "built_in", ModelSource::Profile => "profile", ModelSource::OpenAiCache => "openai_cache",
            ModelSource::GlmCapabilityTable => "glm_capability_table", _ => "unknown",
        };
        let (freshness, age_secs) = match entry.freshness {
            Freshness::BuiltIn => ("built_in", None), Freshness::Fresh { age } => ("fresh", Some(age.as_secs())),
            Freshness::Stale { age } => ("stale", Some(age.as_secs())), _ => ("unknown", None),
        };
        let effort = match &entry.capabilities.effort {
            EffortCapabilities::Unsupported => json!({"kind": "unsupported"}),
            EffortCapabilities::Levels { default, supported } => json!({"kind": "levels", "default": default.as_ref().map(|id| id.as_str()), "supported": supported.iter().map(|lvl| lvl.id.as_str()).collect::<Vec<_>>()}),
            _ => json!({"kind": "unknown"}),
        };
        let display_name = snapshot.display_name(&entry.public_id);
        // Keep each model on one terminal line even if the remote label contains control characters.
        let name = display_name.map(|name| name.replace(char::is_control, " "));
        let suffix = name.as_ref().map_or_else(String::new, |name| format!("\t{name}"));
        let _ = writeln!(text, "{}\t{}\t{availability}\t{freshness}{suffix}", entry.public_id, entry.provider.as_str());
        let mut model = json!({ "id": entry.public_id.as_str(), "provider": entry.provider.as_str(), "availability": availability, "source": src, "freshness": freshness, "age_secs": age_secs,
            "capabilities": { "max_context_tokens": entry.capabilities.max_context_tokens, "max_input_tokens": entry.capabilities.max_input_tokens, "max_output_tokens": entry.capabilities.max_output_tokens, "auto_compact_window": entry.capabilities.auto_compact_window, "effort": effort }
        });
        if let Some(name) = name {
            model["display_name"] = json!(name);
        }
        model
    }).collect();
    let stale = snapshot.entries().iter().any(|entry| {
        entry.visibility == ModelVisibility::Listed
            && matches!(entry.freshness, Freshness::Stale { .. })
    });
    let warning = stale.then_some(if refresh {
        "Showing stale local data because the current model catalog could not be fetched"
    } else {
        "The local model catalog is stale. Run ccport models --refresh if you need fresh data"
    });
    if let Some(warning) = warning {
        let _ = writeln!(text, "Warning: {warning}");
    }
    Ok(Response::display(
        json_output,
        json!({ "schema_version": 1, "profile": policy.name.as_str(), "generation": snapshot.generation(), "refresh_requested": refresh, "stale":stale, "stale_reason":warning, "models": models }),
        text,
        0,
    ))
}
