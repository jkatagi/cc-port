use std::{
    collections::VecDeque,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::{Duration, Instant},
};

use bytes::Bytes;
use futures_util::Stream;

use super::errors::{ProviderFailure, classify_anthropic_error, classify_http_status};
use crate::diagnostics::{Diagnostics, FailureEvent};

const FAILURE_THRESHOLD: u8 = 3;
const OPEN_DURATION: Duration = Duration::from_secs(30);
const MAX_SSE_FRAME: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FailureDisposition {
    Success,
    Transient,
    Terminal,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BreakerOpen {
    pub retry_after: Duration,
}

#[derive(Debug, Default)]
struct State {
    consecutive_transient: u8,
    epoch: u64,
    open_until: Option<Instant>,
    half_open_reserved: bool,
}

/// A circuit breaker scoped to a destination, provider, and credential profile.
#[derive(Clone, Debug)]
pub struct CircuitBreaker {
    state: Arc<Mutex<State>>,
}

impl CircuitBreaker {
    pub fn new(_identity: impl Into<String>) -> Self {
        Self {
            state: Arc::new(Mutex::new(State::default())),
        }
    }

    /// Allows attempts normally, rejects them while open, and allows one attempt after the timeout.
    pub fn begin(&self) -> Result<Trial, BreakerOpen> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(until) = state.open_until {
            let now = Instant::now();
            if now < until {
                return Err(BreakerOpen {
                    retry_after: until.saturating_duration_since(now),
                });
            }
            if state.half_open_reserved {
                return Err(BreakerOpen {
                    retry_after: Duration::from_millis(100),
                });
            }
            state.half_open_reserved = true;
            return Ok(Trial {
                state: self.state.clone(),
                half_open: true,
                epoch: state.epoch,
                finished: false,
            });
        }
        Ok(Trial {
            state: self.state.clone(),
            half_open: false,
            epoch: state.epoch,
            finished: false,
        })
    }
}

/// Explicitly completes an attempt; Drop releases the Half-Open slot if it is unfinished.
pub struct Trial {
    state: Arc<Mutex<State>>,
    half_open: bool,
    epoch: u64,
    finished: bool,
}

impl Trial {
    pub fn finish(mut self, result: FailureDisposition) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if self.epoch != state.epoch {
            self.finished = true;
            return;
        }
        if self.half_open {
            state.half_open_reserved = false;
        }
        match result {
            FailureDisposition::Success => {
                state.consecutive_transient = 0;
                state.open_until = None;
            }
            FailureDisposition::Transient => {
                if self.half_open
                    || state.consecutive_transient.saturating_add(1) >= FAILURE_THRESHOLD
                {
                    state.consecutive_transient = FAILURE_THRESHOLD;
                    state.open_until = Some(Instant::now() + OPEN_DURATION);
                    state.epoch = state.epoch.wrapping_add(1);
                } else {
                    state.consecutive_transient += 1;
                }
            }
            FailureDisposition::Terminal => {
                if self.half_open {
                    state.consecutive_transient = 0;
                    state.open_until = None;
                }
            }
        }
        self.finished = true;
    }
}

impl Drop for Trial {
    fn drop(&mut self) {
        if !self.finished && self.half_open {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if state.epoch == self.epoch {
                state.half_open_reserved = false;
            }
        }
    }
}

pub fn disposition(failure: &ProviderFailure) -> FailureDisposition {
    if failure.is_transient() {
        FailureDisposition::Transient
    } else {
        FailureDisposition::Terminal
    }
}

/// Observes the response stream with a bounded buffer while preserving successful frame bytes.
/// Normalizes upstream error events and transport errors without including user data.
pub fn watch_response<S, E>(
    stream: S,
    status: u16,
    preserve_bytes: bool,
    trial: Trial,
    diagnostics: Option<(Diagnostics, FailureEvent)>,
) -> WatchResponse<S>
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: Send + 'static,
{
    WatchResponse::new(stream, status, preserve_bytes, trial, diagnostics)
}

pub struct WatchResponse<S> {
    inner: Pin<Box<S>>,
    pending: Vec<u8>,
    ready: VecDeque<Bytes>,
    initial_failure: Option<ProviderFailure>,
    trial: Option<Trial>,
    preserve_bytes: bool,
    diagnostics: Option<(Diagnostics, FailureEvent)>,
    saw_message_stop: bool,
    skipping_oversized_frame: bool,
    done: bool,
}

impl<S, E> WatchResponse<S>
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: Send + 'static,
{
    fn new(
        stream: S,
        status: u16,
        preserve_bytes: bool,
        trial: Trial,
        diagnostics: Option<(Diagnostics, FailureEvent)>,
    ) -> Self {
        let initial_failure = if (200..300).contains(&status) {
            None
        } else {
            Some(classify_http_status(status))
        };
        Self {
            inner: Box::pin(stream),
            pending: Vec::new(),
            ready: VecDeque::new(),
            initial_failure,
            trial: Some(trial),
            preserve_bytes,
            diagnostics,
            saw_message_stop: false,
            skipping_oversized_frame: false,
            done: false,
        }
    }

    fn finish(&mut self, result: FailureDisposition) {
        if let Some(trial) = self.trial.take() {
            trial.finish(result);
        }
    }

    fn fail(&mut self, failure: &ProviderFailure) {
        if let Some((diagnostics, mut event)) = self.diagnostics.take() {
            let code = failure.http_mapping().code;
            event.failure_code = match code {
                "" => "provider_failure",
                code => code,
            };
            drop(diagnostics.record(event));
        }
        self.finish(disposition(failure));
    }

    fn observe_native_chunk(&mut self, chunk: &[u8]) {
        for byte in chunk {
            self.pending.push(*byte);
            if self.pending.ends_with(b"\n\n") || self.pending.ends_with(b"\r\n\r\n") {
                if !self.skipping_oversized_frame {
                    let frame = std::mem::take(&mut self.pending);
                    if frame_has_message_stop(&frame) {
                        self.saw_message_stop = true;
                    }
                    if let Some(failure) = frame_failure(&frame) {
                        self.fail(&failure);
                    }
                } else {
                    self.pending.clear();
                }
                self.skipping_oversized_frame = false;
            } else if self.pending.len() > MAX_SSE_FRAME {
                self.pending.clear();
                self.skipping_oversized_frame = true;
            } else if self.skipping_oversized_frame && self.pending.len() > 4 {
                self.pending.drain(..self.pending.len() - 4);
            }
        }
    }

    fn observe_normal_chunk(&mut self, chunk: &[u8]) {
        for byte in chunk {
            self.pending.push(*byte);
            if self.pending.ends_with(b"\n\n") || self.pending.ends_with(b"\r\n\r\n") {
                let frame = std::mem::take(&mut self.pending);
                self.queue_frame(frame);
                if self.done {
                    break;
                }
            } else if self.pending.len() > MAX_SSE_FRAME {
                self.pending.clear();
                let failure = ProviderFailure::ProtocolViolation;
                self.fail(&failure);
                self.ready
                    .push_back(Bytes::from(failure.anthropic_error_sse()));
                self.done = true;
                break;
            }
        }
    }

    fn queue_frame(&mut self, frame: Vec<u8>) {
        if frame_has_message_stop(&frame) {
            self.saw_message_stop = true;
        }
        if let Some(failure) = frame_failure(&frame) {
            self.fail(&failure);
            self.ready
                .push_back(Bytes::from(failure.anthropic_error_sse()));
            self.done = true;
        } else {
            self.ready.push_back(Bytes::from(frame));
        }
    }
}

impl<S, E> Stream for WatchResponse<S>
where
    S: Stream<Item = Result<Bytes, E>> + Send + 'static,
    E: Send + 'static,
{
    type Item = Result<Bytes, std::convert::Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.as_mut().get_mut();
        if let Some(failure) = this.initial_failure.take() {
            this.fail(&failure);
            if !this.preserve_bytes {
                this.done = true;
                return Poll::Ready(Some(Ok(Bytes::from(failure.anthropic_error_sse()))));
            }
        }
        if let Some(bytes) = this.ready.pop_front() {
            return Poll::Ready(Some(Ok(bytes)));
        }
        if this.done {
            return Poll::Ready(None);
        }
        loop {
            match this.inner.as_mut().poll_next(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => {
                    this.done = true;
                    if !this.pending.is_empty() {
                        let frame = std::mem::take(&mut this.pending);
                        if this.preserve_bytes {
                            if let Some(failure) = frame_failure(&frame) {
                                this.fail(&failure);
                            }
                        } else {
                            this.queue_frame(frame);
                        }
                    }
                    if this.trial.is_some() {
                        if this.preserve_bytes && !this.saw_message_stop {
                            this.fail(&ProviderFailure::UpstreamTransport);
                        } else {
                            this.finish(FailureDisposition::Success);
                        }
                    }
                    if let Some(bytes) = this.ready.pop_front() {
                        return Poll::Ready(Some(Ok(bytes)));
                    }
                    return Poll::Ready(None);
                }
                Poll::Ready(Some(Err(_))) => {
                    let failure = ProviderFailure::UpstreamTransport;
                    this.pending.clear();
                    this.fail(&failure);
                    this.done = true;
                    if this.preserve_bytes {
                        return Poll::Ready(None);
                    }
                    return Poll::Ready(Some(Ok(Bytes::from(failure.anthropic_error_sse()))));
                }
                Poll::Ready(Some(Ok(chunk))) => {
                    if this.preserve_bytes {
                        this.observe_native_chunk(&chunk);
                        return Poll::Ready(Some(Ok(chunk)));
                    }
                    this.observe_normal_chunk(&chunk);
                    if let Some(bytes) = this.ready.pop_front() {
                        return Poll::Ready(Some(Ok(bytes)));
                    }
                    if this.done {
                        return Poll::Ready(None);
                    }
                }
            }
        }
    }
}

fn frame_has_message_stop(frame: &[u8]) -> bool {
    std::str::from_utf8(frame).is_ok_and(|text| {
        text.lines()
            .any(|line| line.trim() == "event: message_stop")
    })
}

fn frame_failure(frame: &[u8]) -> Option<ProviderFailure> {
    let text = std::str::from_utf8(frame).ok()?;
    let mut is_error = false;
    let mut data = String::new();
    for line in text.lines() {
        if let Some(value) = line.strip_prefix("event:") {
            is_error |= value.trim() == "error";
        }
        if let Some(value) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(value.trim_start());
        }
    }
    if !is_error {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(&data).ok()?;
    let error = value.get("error")?;
    Some(classify_anthropic_error(
        error.get("type").and_then(serde_json::Value::as_str),
        error.get("code").and_then(serde_json::Value::as_str),
        error.get("message").and_then(serde_json::Value::as_str),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{StreamExt, stream};

    #[test]
    fn opens_after_three_transient_and_allows_single_trial() {
        let breaker = CircuitBreaker::new("glm:profile-a");
        for _ in 0..3 {
            breaker
                .begin()
                .unwrap()
                .finish(FailureDisposition::Transient);
        }
        assert!(breaker.begin().is_err());
    }

    #[test]
    fn dropped_half_open_trial_releases_reservation() {
        let breaker = CircuitBreaker::new("claude:profile-b");
        for _ in 0..3 {
            breaker
                .begin()
                .unwrap()
                .finish(FailureDisposition::Transient);
        }
        breaker.state.lock().unwrap().open_until = Some(Instant::now() - Duration::from_millis(1));
        let trial = breaker.begin().unwrap();
        assert!(breaker.begin().is_err());
        drop(trial);
        breaker.begin().unwrap().finish(FailureDisposition::Success);
        assert!(breaker.begin().is_ok());
    }

    #[tokio::test]
    async fn native_observation_preserves_every_upstream_byte() {
        let breaker = CircuitBreaker::new("claude:p");
        let trial = breaker.begin().unwrap();
        let raw = b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
        let chunks = vec![Ok::<_, ()>(Bytes::from_static(raw))];
        let output: Vec<_> = watch_response(stream::iter(chunks), 200, true, trial, None)
            .collect()
            .await;
        assert_eq!(output.len(), 1);
        assert_eq!(output[0].as_ref().unwrap().as_ref(), raw);
    }

    #[tokio::test]
    async fn eof_flushes_pending_frame_without_repolling_inner_stream() {
        struct EndSensitive {
            state: u8,
        }
        impl Stream for EndSensitive {
            type Item = Result<Bytes, ()>;
            fn poll_next(
                mut self: Pin<&mut Self>,
                _: &mut Context<'_>,
            ) -> Poll<Option<Self::Item>> {
                match self.state {
                    0 => {
                        self.state = 1;
                        Poll::Ready(Some(Ok(Bytes::from_static(
                            b"event: message_start\ndata: {}",
                        ))))
                    }
                    1 => {
                        self.state = 2;
                        Poll::Ready(None)
                    }
                    _ => panic!("underlying stream was polled after EOF"),
                }
            }
        }

        let trial = CircuitBreaker::new("claude:p").begin().unwrap();
        let output: Vec<_> = watch_response(EndSensitive { state: 0 }, 200, false, trial, None)
            .collect()
            .await;
        assert_eq!(output.len(), 1);
        assert!(String::from_utf8_lossy(output[0].as_ref().unwrap()).contains("message_start"));
    }

    #[tokio::test]
    async fn watch_preserves_success_frames_and_sanitizes_failure_once() {
        let breaker = CircuitBreaker::new("claude:p");
        let trial = breaker.begin().unwrap();
        let chunks = vec![Ok::<_, ()>(Bytes::from_static(b"event: message_start\ndata: {\"type\":\"message_start\"}\n\n")), Ok(Bytes::from_static(b"event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"private\"}}\n\n"))];
        let output: Vec<_> = watch_response(stream::iter(chunks), 200, false, trial, None)
            .collect()
            .await;
        assert!(String::from_utf8_lossy(output[0].as_ref().unwrap()).contains("message_start"));
        let result = String::from_utf8_lossy(output[1].as_ref().unwrap());
        assert!(result.contains("event: error"));
        assert!(!result.contains("private"));
        assert_eq!(output.len(), 2);
    }
}
