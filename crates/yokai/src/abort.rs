//! Graceful abort of agent turns (ADR-0071).
//!
//! Every place yokai stops a run or a preparation job while an agent turn may be
//! live goes through an [`AbortHandle`]: the first request cancels the turn with
//! ACP `session/cancel` (Tori's [`tori::CancelToken`]) so the agent stops cleanly
//! and its session stays resumable (ADR-0041); a second request, or
//! [`STOP_BOUND`] running out, drops the work, which kills the adapter at once.
//!
//! The handle reaches every turn through [`CancellableConnector`], a wrapper
//! around the real connector that puts the current token on each
//! [`TurnRequest`] that has none and counts the turns in flight, so the caller
//! knows whether there is anything to wait for.

use anyhow::Result;
use async_trait::async_trait;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc::Sender;
use tori::{AgentConnector, CancelToken, ProgressEvent, TurnErrorKind, TurnRequest, TurnSummary};

/// The longest a graceful stop waits before falling back to dropping the work:
/// Tori's own bound on a cancelled turn (`CANCEL_GRACE` + `SHUTDOWN_SLACK`) plus
/// a margin for the turn's caller to unwind.
pub const STOP_BOUND: Duration =
    Duration::from_secs(tori::CANCEL_GRACE.as_secs() + tori::SHUTDOWN_SLACK.as_secs() + 2);

/// What an abort request did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbortRequest {
    /// A turn was live: `session/cancel` is on its way; wait (bounded) for it.
    Graceful,
    /// No turn was live (sensors, the gate, idle): drop the work now.
    Immediate,
}

/// Shared "stop the turn" switch for one run or one preparation job. Cheap to
/// clone; every clone sees the same state.
#[derive(Clone, Default, Debug)]
pub struct AbortHandle(Arc<Inner>);

#[derive(Default, Debug)]
struct Inner {
    token: Mutex<CancelToken>,
    in_flight: AtomicUsize,
}

impl AbortHandle {
    pub fn new() -> Self {
        Self::default()
    }

    /// The token new turns get. Replaced by [`Self::reset`].
    pub fn token(&self) -> CancelToken {
        self.0.token.lock().unwrap().clone()
    }

    /// Ask every live (and every later) turn to stop. Returns whether there was
    /// a turn to wait for.
    pub fn abort(&self) -> AbortRequest {
        self.token().cancel();
        if self.in_flight() > 0 {
            AbortRequest::Graceful
        } else {
            AbortRequest::Immediate
        }
    }

    pub fn is_aborted(&self) -> bool {
        self.token().is_cancelled()
    }

    /// Turns currently running through a [`CancellableConnector`] on this handle.
    pub fn in_flight(&self) -> usize {
        self.0.in_flight.load(Ordering::SeqCst)
    }

    /// A fresh token for the turns after a resume.
    pub fn reset(&self) {
        *self.0.token.lock().unwrap() = CancelToken::new();
    }
}

/// Decrements the in-flight count even when the turn future is dropped.
struct InFlight<'a>(&'a AtomicUsize);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The summary of a turn that never started because the run was already
/// aborted: no adapter is spawned.
pub fn cancelled_summary(agent: &str) -> TurnSummary {
    TurnSummary {
        is_error: true,
        error: Some("agent turn cancelled".into()),
        error_kind: Some(TurnErrorKind::Cancelled),
        agent: Some(agent.to_string()),
        ..TurnSummary::default()
    }
}

/// A connector that ties every turn to an [`AbortHandle`].
pub struct CancellableConnector {
    inner: Arc<dyn AgentConnector>,
    abort: AbortHandle,
}

impl CancellableConnector {
    pub fn new(inner: Arc<dyn AgentConnector>, abort: AbortHandle) -> Self {
        Self { inner, abort }
    }
}

#[async_trait]
impl AgentConnector for CancellableConnector {
    async fn run_turn(
        &self,
        mut req: TurnRequest,
        events: Sender<ProgressEvent>,
    ) -> Result<TurnSummary> {
        let token = req.cancel.get_or_insert_with(|| self.abort.token()).clone();
        if token.is_cancelled() {
            return Ok(cancelled_summary(&req.agent));
        }
        self.abort.0.in_flight.fetch_add(1, Ordering::SeqCst);
        let _guard = InFlight(&self.abort.0.in_flight);
        self.inner.run_turn(req, events).await
    }

    fn for_parallel(&self) -> Box<dyn AgentConnector> {
        Box::new(CancellableConnector {
            inner: Arc::from(self.inner.for_parallel()),
            abort: self.abort.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Waits for its token (like Tori) and reports how it ended.
    struct Waits;

    #[async_trait]
    impl AgentConnector for Waits {
        async fn run_turn(
            &self,
            req: TurnRequest,
            _events: Sender<ProgressEvent>,
        ) -> Result<TurnSummary> {
            req.cancel
                .expect("the wrapper sets a token")
                .cancelled()
                .await;
            Ok(cancelled_summary(&req.agent))
        }
        fn for_parallel(&self) -> Box<dyn AgentConnector> {
            Box::new(Waits)
        }
    }

    fn req() -> TurnRequest {
        TurnRequest {
            continuation_prompt: None,
            repo: ".".into(),
            agent: "cursor".into(),
            model: None,
            effort: None,
            session_options: Default::default(),
            timeout: None,
            prompt: "p".into(),
            permission: tori::PermissionMode::ApproveAll,
            live_session_path: None,
            live_session_role: None,
            resume_session_id: None,
            keep_open: None,
            images: Default::default(),
            cancel: None,
        }
    }

    #[tokio::test]
    async fn abort_cancels_the_live_turn_and_every_later_one_until_reset() {
        let abort = AbortHandle::new();
        let conn = CancellableConnector::new(Arc::new(Waits), abort.clone());
        assert_eq!(abort.abort(), AbortRequest::Immediate);
        abort.reset();
        let (tx, _rx) = tori::progress_channel();
        let live = {
            let tx = tx.clone();
            let conn = &conn;
            async move { conn.run_turn(req(), tx).await }
        };
        tokio::pin!(live);
        // Let the turn start, then abort it.
        tokio::select! {
            _ = &mut live => panic!("the turn waits for its token"),
            _ = tokio::time::sleep(Duration::from_millis(20)) => {}
        }
        assert_eq!(abort.in_flight(), 1);
        assert_eq!(abort.abort(), AbortRequest::Graceful);
        let s = tokio::time::timeout(Duration::from_secs(1), live)
            .await
            .expect("the cancelled turn ends")
            .unwrap();
        assert_eq!(s.error_kind, Some(TurnErrorKind::Cancelled));
        assert_eq!(abort.in_flight(), 0);
        // A turn started after the abort never reaches the agent.
        let s = conn.run_turn(req(), tx.clone()).await.unwrap();
        assert_eq!(s.error_kind, Some(TurnErrorKind::Cancelled));
        // Resume: a fresh token.
        abort.reset();
        assert!(!abort.is_aborted());
    }

    #[tokio::test]
    async fn a_dropped_turn_is_no_longer_counted_in_flight() {
        let abort = AbortHandle::new();
        let conn = CancellableConnector::new(Arc::new(Waits), abort.clone());
        let (tx, _rx) = tori::progress_channel();
        {
            let live = conn.run_turn(req(), tx);
            tokio::pin!(live);
            tokio::select! {
                _ = &mut live => panic!("waits"),
                _ = tokio::time::sleep(Duration::from_millis(20)) => {}
            }
            assert_eq!(abort.in_flight(), 1);
        }
        assert_eq!(abort.in_flight(), 0);
        assert_eq!(abort.abort(), AbortRequest::Immediate);
    }
}
