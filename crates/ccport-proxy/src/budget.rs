use std::{sync::Arc, time::Duration};

use axum::{body::Body, response::Response};
use futures_util::{StreamExt, stream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

pub(crate) struct OpenAiBudget(Option<Arc<Semaphore>>);

impl OpenAiBudget {
    pub(crate) fn new(limit: usize) -> Self {
        Self((limit > 0).then(|| Arc::new(Semaphore::new(limit))))
    }

    pub(crate) async fn acquire(
        &self,
        cancel: &CancellationToken,
    ) -> Result<Option<Arc<OwnedSemaphorePermit>>, ()> {
        let Some(gate) = &self.0 else {
            return (!cancel.is_cancelled()).then_some(None).ok_or(());
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(()),
            next = tokio::time::timeout(Duration::from_secs(10), gate.clone().acquire_owned()) => {
                next.map_err(|_| ())?.map(|permit| Some(Arc::new(permit))).map_err(|_| ())
            }
        }
    }
}

/// The upstream stream is still active after the response headers arrive.
pub(crate) fn retain_budget(
    response: Response,
    lease: Option<Arc<OwnedSemaphorePermit>>,
    cancel: CancellationToken,
) -> Response {
    let (parts, body) = response.into_parts();
    let on_drop = cancel.clone().drop_guard();
    let body = stream::unfold(
        (body.into_data_stream(), lease, cancel, on_drop),
        |(mut stream, lease, cancel, on_drop)| async move {
            let chunk = tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                next = stream.next() => next,
            }?;
            Some((chunk, (stream, lease, cancel, on_drop)))
        },
    );
    Response::from_parts(parts, Body::from_stream(body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn default_eight_queue_timeout_and_unlimited() {
        let cancel = CancellationToken::new();
        let default = OpenAiBudget::new(crate::OpenAiRuntimeOptions::default().max_concurrent);
        let mut leases = Vec::new();
        for _ in 0..8 {
            leases.push(default.acquire(&cancel).await.unwrap().unwrap());
        }
        assert!(default.acquire(&cancel).await.is_err());
        leases.pop();
        assert!(default.acquire(&cancel).await.unwrap().is_some());
        let infinite = OpenAiBudget::new(0);
        for _ in 0..128 {
            assert!(infinite.acquire(&cancel).await.unwrap().is_none());
        }
        cancel.cancel();
        assert!(infinite.acquire(&cancel).await.is_err());
    }
}
