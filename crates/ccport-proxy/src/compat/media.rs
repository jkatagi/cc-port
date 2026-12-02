use std::fmt::Display;

use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PruneOutcome {
    pub pruned_images: usize,
    pub serialized_bytes: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BodyTooLarge {
    pub budget: usize,
    pub actual: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireSizeError(pub String);

#[derive(Debug, Clone, Copy)]
enum ImageLocation {
    Responses { item: usize, part: usize },
    Anthropic { message: usize, part: usize },
}

/// Replaces only older images to fit within the actual wire-byte budget.
/// `request` is a Responses or Anthropic Messages request in JSON.
pub fn prune_old_images_to_fit<F, E>(
    request: &mut Value,
    byte_budget: usize,
    mut wire_size: F,
) -> Result<PruneOutcome, PruneError>
where
    F: FnMut(&Value) -> Result<usize, E>,
    E: Display,
{
    let initial_size = wire_size(request)
        .map_err(|error| PruneError::WireSize(WireSizeError(error.to_string())))?;
    if initial_size <= byte_budget {
        return Ok(PruneOutcome {
            pruned_images: 0,
            serialized_bytes: initial_size,
        });
    }

    let candidates = image_candidates(request);
    let mut actual = initial_size;
    for (index, candidate) in candidates.into_iter().enumerate() {
        replace_image(request, candidate);
        let pruned_images = index + 1;
        actual = wire_size(request)
            .map_err(|error| PruneError::WireSize(WireSizeError(error.to_string())))?;
        if actual <= byte_budget {
            return Ok(PruneOutcome {
                pruned_images,
                serialized_bytes: actual,
            });
        }
    }
    Err(PruneError::BodyTooLarge(BodyTooLarge {
        budget: byte_budget,
        actual,
    }))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PruneError {
    BodyTooLarge(BodyTooLarge),
    WireSize(WireSizeError),
}

impl From<BodyTooLarge> for PruneError {
    fn from(value: BodyTooLarge) -> Self {
        Self::BodyTooLarge(value)
    }
}

fn image_candidates(request: &Value) -> Vec<ImageLocation> {
    if let Some(input) = request.get("input").and_then(Value::as_array) {
        let newest_image_item = input.iter().enumerate().rev().find_map(|(index, item)| {
            (item.get("type").and_then(Value::as_str) == Some("message")
                && item
                    .get("content")
                    .and_then(Value::as_array)
                    .is_some_and(|parts| {
                        parts.iter().any(|part| is_image_part(part, "input_image"))
                    }))
            .then_some(index)
        });
        let mut out = Vec::new();
        for (item_index, item) in input.iter().enumerate() {
            if Some(item_index) == newest_image_item
                || item.get("type").and_then(Value::as_str) == Some("function_call_output")
            {
                continue;
            }
            let Some(parts) = item.get("content").and_then(Value::as_array) else {
                continue;
            };
            for (part_index, part) in parts.iter().enumerate() {
                if is_image_part(part, "input_image") {
                    out.push(ImageLocation::Responses {
                        item: item_index,
                        part: part_index,
                    });
                }
            }
        }
        return out;
    }

    let Some(messages) = request.get("messages").and_then(Value::as_array) else {
        return Vec::new();
    };
    let newest_image_message = messages
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, message)| {
            message
                .get("content")
                .and_then(Value::as_array)
                .is_some_and(|parts| parts.iter().any(|part| is_image_part(part, "image")))
                .then_some(index)
        });
    let mut out = Vec::new();
    for (message_index, message) in messages.iter().enumerate() {
        if Some(message_index) == newest_image_message {
            continue;
        }
        let Some(parts) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        // Preserve the entire message because tool inputs and outputs contain response linkage.
        if parts
            .iter()
            .any(|part| part.get("type").and_then(Value::as_str) == Some("tool_result"))
        {
            continue;
        }
        for (part_index, part) in parts.iter().enumerate() {
            if is_image_part(part, "image") {
                out.push(ImageLocation::Anthropic {
                    message: message_index,
                    part: part_index,
                });
            }
        }
    }
    out
}

fn is_image_part(part: &Value, image_type: &str) -> bool {
    part.get("type").and_then(Value::as_str) == Some(image_type)
}

fn replace_image(request: &mut Value, location: ImageLocation) {
    let target = match location {
        ImageLocation::Responses { item, part } => request
            .get_mut("input")
            .and_then(Value::as_array_mut)
            .and_then(|input| input.get_mut(item))
            .and_then(|item| item.get_mut("content"))
            .and_then(Value::as_array_mut)
            .and_then(|parts| parts.get_mut(part)),
        ImageLocation::Anthropic { message, part } => request
            .get_mut("messages")
            .and_then(Value::as_array_mut)
            .and_then(|messages| messages.get_mut(message))
            .and_then(|message| message.get_mut("content"))
            .and_then(Value::as_array_mut)
            .and_then(|parts| parts.get_mut(part)),
    };
    let Some(target) = target else { return };
    let text_type = match location {
        ImageLocation::Responses { .. } => "input_text",
        ImageLocation::Anthropic { .. } => "text",
    };
    *target = serde_json::json!({
        "type": text_type,
        "text": "[older image omitted to fit request size]"
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn serialized_size(value: &Value) -> Result<usize, String> {
        serde_json::to_vec(value)
            .map(|bytes| bytes.len())
            .map_err(|error| error.to_string())
    }

    #[test]
    fn prunes_old_responses_images_but_protects_newest_and_tool_output() {
        let mut request = json!({
            "input": [
                {"type":"message", "role":"user", "content":[{"type":"input_image", "image_url":format!("data:image/png;base64,{}", "A".repeat(256))}]},
                {"type":"function_call_output", "call_id":"c1", "output":[{"type":"input_image", "image_url":"data:image/png;base64,TOOL"}]},
                {"type":"message", "role":"user", "content":[{"type":"input_image", "image_url":"data:image/png;base64,NEW"}]},
                {"type":"function_call", "call_id":"c1", "name":"f", "arguments":"{}"}
            ]
        });
        let budget = serialized_size(&request).unwrap() - 20;
        let result = prune_old_images_to_fit(&mut request, budget, serialized_size).unwrap();
        assert_eq!(result.pruned_images, 1);
        assert_eq!(request["input"][0]["content"][0]["type"], "input_text");
        assert_eq!(
            request["input"][1]["output"][0]["image_url"],
            "data:image/png;base64,TOOL"
        );
        assert_eq!(
            request["input"][2]["content"][0]["image_url"],
            "data:image/png;base64,NEW"
        );
        assert_eq!(request["input"][3]["type"], "function_call");
    }

    #[test]
    fn protects_latest_anthropic_image_message_and_tool_results() {
        let mut request = json!({
            "messages": [
                {"role":"user", "content":[{"type":"image", "source":{"type":"base64", "media_type":"image/png", "data":"A".repeat(256)}}]},
                {"role":"user", "content":[{"type":"tool_result", "tool_use_id":"x", "content":[{"type":"image", "source":{"type":"base64", "data":"TOOL"}}]}]},
                {"role":"user", "content":[{"type":"image", "source":{"type":"base64", "media_type":"image/png", "data":"NEW"}}]}
            ]
        });
        let budget = serialized_size(&request).unwrap() - 20;
        prune_old_images_to_fit(&mut request, budget, serialized_size).unwrap();
        assert_eq!(request["messages"][0]["content"][0]["type"], "text");
        assert_eq!(
            request["messages"][1]["content"][0]["content"][0]["type"],
            "image"
        );
        assert_eq!(request["messages"][2]["content"][0]["type"], "image");
    }

    #[test]
    fn returns_typed_body_overflow_when_protected_content_exceeds_budget() {
        let mut request = json!({
            "input": [{"type":"message", "role":"user", "content":[{"type":"input_image", "image_url":"new"}]}]
        });
        let error = prune_old_images_to_fit(&mut request, 1, serialized_size).unwrap_err();
        assert!(matches!(
            error,
            PruneError::BodyTooLarge(BodyTooLarge { budget: 1, .. })
        ));
        assert_eq!(request["input"][0]["content"][0]["type"], "input_image");
    }

    #[test]
    fn does_not_change_request_that_fits() {
        let mut request = json!({"messages":[{"role":"user", "content":[{"type":"image", "source":{"type":"base64", "data":"x"}}]}]});
        let original = request.clone();
        let bytes = serialized_size(&request).unwrap();
        let result = prune_old_images_to_fit(&mut request, bytes, serialized_size).unwrap();
        assert_eq!(result.pruned_images, 0);
        assert_eq!(request, original);
    }
}
