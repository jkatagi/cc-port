pub mod error;
pub mod schema;
pub mod sse;

pub const MAX_ANTHROPIC_REQUEST_BYTES: usize = 64 * 1024 * 1024;

#[cfg(test)]
pub(crate) use self::sse::encode_sse_event;
pub(crate) use self::{error::json_error, schema::MessagesRequest, sse::parse_sse_events};
