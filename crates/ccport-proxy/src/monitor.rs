#[derive(Clone, Debug)]
pub(crate) struct MonitorHandle;

impl MonitorHandle {
    pub(crate) fn model_resolved(&self, _id: &str, _model: &str) {}
    pub(crate) fn upstream_started(&self, _id: &str) {}
    pub(crate) fn compaction_started(&self, _id: &str) {}
    pub(crate) fn generation_started(&self, _id: &str) {}
    pub(crate) fn usage_updated(&self, _id: &str, _input: Option<u64>, _output: Option<u64>) {}
    pub(crate) fn stream_progress(
        &self,
        _id: &str,
        _bytes: u64,
        _events: u64,
        _input: Option<u64>,
        _output: Option<u64>,
    ) {
    }
}

pub(crate) fn usage_from_anthropic_sse(bytes: &[u8]) -> (Option<u64>, Option<u64>) {
    let mut context = (None, None);
    for event in crate::anthropic::parse_sse_events(bytes) {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&event.data) else {
            continue;
        };
        for usage in [
            value.pointer("/usage"),
            value.pointer("/delta/usage"),
            value.pointer("/message/usage"),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(n) = usage
                .get("input_tokens")
                .and_then(serde_json::Value::as_u64)
            {
                context.0 = Some(n);
            }
            if let Some(n) = usage
                .get("output_tokens")
                .and_then(serde_json::Value::as_u64)
            {
                context.1 = Some(n);
            }
        }
    }
    context
}
