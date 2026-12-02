use serde_json::Value;

// Upstream detail fields may contain authentication responses or history, so M1 omits them.
pub(crate) struct Logger;

impl Logger {
    pub(crate) fn info(&self, _event: &str, _fields: Option<serde_json::Map<String, Value>>) {}
    pub(crate) fn warn(&self, _event: &str, _fields: Option<serde_json::Map<String, Value>>) {}
}

pub(crate) fn create_logger(_scope: &str) -> Logger {
    Logger
}
