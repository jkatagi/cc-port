use serde_json::Value;

// M1 does not capture traffic; keep only the types used by the translator.
#[derive(Debug)]
pub(crate) struct TrafficCapture(());

impl TrafficCapture {
    pub(crate) fn write_json(&self, _name: &str, _value: &Value) {}
    pub(crate) fn write_json_event(&self, _name: &str, _value: &Value) {}
    pub(crate) fn write_bytes(&self, _name: &str, _bytes: &[u8]) {}
    pub(crate) fn write_text(&self, _name: &str, _text: &str) {}
}

pub(crate) const MAX_SSE_CAPTURE_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const MAX_STREAM_CAPTURE_EVENT_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const MAX_STREAM_CAPTURE_EVENTS: usize = 1024;
pub(crate) const MAX_STREAM_CAPTURE_FRAME_BYTES: usize = 64 * 1024;
