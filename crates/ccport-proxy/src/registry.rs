// M1 resolves the fixed upstream baseline and does not register aliases for other providers.
pub(crate) fn is_anthropic_alias(slug: &str) -> bool {
    slug.starts_with("claude-") || matches!(slug, "haiku" | "sonnet" | "opus" | "fable")
}

pub(crate) fn is_cursor_model(slug: &str) -> bool {
    slug == "cursor"
        || slug.starts_with("cursor:")
        || slug.starts_with("cursor-plan:")
        || slug.starts_with("cursor-ask:")
}

pub(crate) fn normalize_incoming_model(model: &str) -> String {
    model.trim_end_matches("[1m]").to_owned()
}
