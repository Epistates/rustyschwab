//! The queue between a stream's connection and its consumer.
//!
//! The connection task feeds a [`MessageSender`]; the consumer reads a
//! [`MessageReceiver`]. Each message carries the generation and readiness
//! it was produced under, so the receiver reports a gap (a reconnect, an
//! overflow, a frame that could not be parsed) as a state change before
//! anything produced after it, and drops what the gap made stale.

use crate::types::streaming::{StreamEnd, StreamMessage, StreamService, StreamStatus};
use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::mpsc;

/// Dedicated bounded capacity for `ACCT_ACTIVITY` and control (`response`,
/// `notify`, `state`) frames so quote bursts cannot drop them.
const PRIORITY_LANE_CAPACITY: usize = 1024;

/// A queued message with the stream state it was produced under.
#[derive(Debug)]
pub(crate) struct Queued {
    generation: u64,
    /// Whether the stream was ready. Messages produced while it was not
    /// (between a reconnect and its resubscription) are never delivered.
    ready: bool,
    /// Control and `ACCT_ACTIVITY` frames ride the dedicated priority lane and
    /// remain deliverable while only the regular quote lane is overflowed.
    bypass_overflow: bool,
    message: StreamMessage,
}

#[derive(Debug)]
struct SharedDelivery {
    /// Frames are being dropped until the consumer drains half the queue.
    overflowed: AtomicBool,
    /// The current session has logged in and replayed its subscriptions.
    /// An overflow that drains resumes ready only if it is; a session that
    /// becomes ready during an overflow is reported ready once it drains.
    session_ready: AtomicBool,
}

fn is_protected_control(msg: &StreamMessage) -> bool {
    matches!(
        msg,
        StreamMessage::Response(_) | StreamMessage::Notify(_) | StreamMessage::State(_)
    )
}

fn split_message(msg: StreamMessage) -> (Option<StreamMessage>, Option<StreamMessage>) {
    if is_protected_control(&msg) {
        return (Some(msg), None);
    }
    if let StreamMessage::Data(data) = msg {
        let mut priority = Vec::new();
        let mut normal = Vec::new();
        for item in data.data {
            if item.service == StreamService::AcctActivity.as_str() {
                priority.push(item);
            } else {
                normal.push(item);
            }
        }
        let priority_msg = (!priority.is_empty()).then_some(StreamMessage::Data(
            serde_json::from_value(serde_json::json!({ "data": priority }))
                .expect("StreamData serialization round-trip"),
        ));
        let normal_msg = (!normal.is_empty()).then_some(StreamMessage::Data(
            serde_json::from_value(serde_json::json!({ "data": normal }))
                .expect("StreamData serialization round-trip"),
        ));
        return (priority_msg, normal_msg);
    }
    (None, Some(msg))
}

/// Generation-tagged sender feeding the subscriber queue.
///
/// Every message carries the generation and readiness it was produced under,
/// so the receiver can tell pre-gap data from what follows a reconnect or a
/// gap. Queue overflow is never silent: it flips the shared [`StreamStatus`]
/// to not-ready and bumps `lost_messages` once per dropped frame. The
/// connection stays up: frames are dropped (and counted) until the consumer
/// has drained half the queue, then delivery resumes under a new generation,
/// so the consumer re-baselines as after a reconnect without a new LOGIN or
/// resubscription.
///
/// `ACCT_ACTIVITY` and control (`response`, `notify`) frames use a dedicated
/// bounded lane so quote bursts cannot drop them.
#[derive(Debug)]
pub(crate) struct MessageSender {
    tx: mpsc::Sender<Queued>,
    priority_tx: mpsc::Sender<Queued>,
    state: Arc<tokio::sync::watch::Sender<StreamStatus>>,
    shared: Arc<SharedDelivery>,
}

impl MessageSender {
    pub(crate) fn channel(
        capacity: usize,
        state: tokio::sync::watch::Sender<StreamStatus>,
        status_rx: tokio::sync::watch::Receiver<StreamStatus>,
    ) -> (Self, MessageReceiver) {
        let (tx, rx) = mpsc::channel(capacity);
        let (priority_tx, priority_rx) = mpsc::channel(PRIORITY_LANE_CAPACITY);
        let state = Arc::new(state);
        let status_tx = Arc::downgrade(&state);
        let shared = Arc::new(SharedDelivery {
            overflowed: AtomicBool::new(false),
            session_ready: AtomicBool::new(false),
        });
        let sender = Self {
            tx,
            priority_tx,
            state,
            shared: shared.clone(),
        };
        let receiver = MessageReceiver::with_shared(rx, priority_rx, status_rx, status_tx, shared);
        (sender, receiver)
    }

    fn maybe_recover_overflow(&self) {
        if self.shared.overflowed.load(Ordering::Acquire)
            && self.tx.capacity() * 2 >= self.tx.max_capacity()
            && self
                .shared
                .overflowed
                .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            self.state.send_modify(|s| {
                if s.ended.is_none() {
                    let ready = self.shared.session_ready.load(Ordering::Acquire);
                    s.generation += 1;
                    s.ready = ready;
                }
            });
        }
    }

    /// Send a message tagged with the current generation. A full queue
    /// drops it and invalidates the stream until the consumer catches up.
    ///
    /// Returns `Err` only if the receiver has been dropped.
    pub(crate) fn send(&self, msg: StreamMessage) -> std::result::Result<(), String> {
        let (priority_msg, normal_msg) = split_message(msg);
        if let Some(msg) = priority_msg {
            self.send_priority(msg)?;
        }
        if let Some(msg) = normal_msg {
            self.send_normal(msg)?;
        }
        Ok(())
    }

    fn send_priority(&self, msg: StreamMessage) -> std::result::Result<(), String> {
        let generation = self.state.borrow().generation;
        let queued = Queued {
            generation,
            ready: self.shared.session_ready.load(Ordering::Acquire),
            bypass_overflow: true,
            message: msg,
        };
        match self.priority_tx.try_send(queued) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.record_loss();
                Ok(())
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.record_loss();
                Err("Stream receiver closed".into())
            }
        }
    }

    fn send_normal(&self, msg: StreamMessage) -> std::result::Result<(), String> {
        if self.shared.overflowed.load(Ordering::Acquire) {
            if self.tx.capacity() * 2 < self.tx.max_capacity() {
                self.record_loss();
                return Ok(());
            }
            // Drained: what follows starts a new generation, ready if the
            // session is and the stream has not ended.
            self.maybe_recover_overflow();
        }
        let (generation, ready) = {
            let state = self.state.borrow();
            (state.generation, state.ready)
        };
        let queued = Queued {
            generation,
            ready,
            bypass_overflow: false,
            message: msg,
        };
        match self.tx.try_send(queued) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.shared.overflowed.store(true, Ordering::Release);
                self.record_loss();
                Ok(())
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.record_loss();
                Err("Stream receiver closed".into())
            }
        }
    }

    /// A new connection starts clean and not ready, under a new generation:
    /// any gap belongs to the old one.
    pub(crate) fn begin_session(&self) {
        self.shared.session_ready.store(false, Ordering::Release);
        self.shared.overflowed.store(false, Ordering::Release);
        self.state.send_modify(|s| {
            s.generation += 1;
            s.ready = false;
            s.ended = None;
        });
    }

    /// The session logged in and replayed its subscriptions. During an
    /// overflow the stream turns ready when the queue drains.
    pub(crate) fn session_ready(&self) {
        self.shared.session_ready.store(true, Ordering::Release);
        if !self.shared.overflowed.load(Ordering::Acquire) {
            self.state.send_modify(|s| {
                if s.ended.is_none() {
                    s.ready = true;
                }
            });
        }
    }

    /// The session is gone (for now): nothing is ready until the next one.
    pub(crate) fn session_lost(&self) {
        self.shared.session_ready.store(false, Ordering::Release);
        self.state.send_modify(|s| s.ready = false);
    }

    /// The stream stopped for good; receivers end once drained.
    pub(crate) fn end(&self, reason: StreamEnd) {
        self.shared.session_ready.store(false, Ordering::Release);
        self.state.send_if_modified(|s| {
            if s.ended.is_some() {
                return false;
            }
            s.ready = false;
            s.ended = Some(reason);
            true
        });
    }

    pub(crate) fn record_dropped(&self) {
        self.record_loss();
    }

    /// A frame arrived that could not be parsed, so its data is lost. The
    /// connection is sound, so unlike an overflow nothing is waiting to turn
    /// the stream ready again: count the loss and start a new generation, ready
    /// if the session is, which tells the consumer to re-baseline (level-one
    /// updates are deltas, and the lost frame may have carried one).
    pub(crate) fn record_unparsed(&self) {
        self.state.send_modify(|s| {
            s.lost_messages += 1;
            if s.ended.is_none() {
                let ready = self.shared.session_ready.load(Ordering::Acquire)
                    && !self.shared.overflowed.load(Ordering::Acquire);
                s.generation += 1;
                s.ready = ready;
            }
        });
        metrics::counter!(crate::metrics::STREAM_DROPPED_MESSAGES_TOTAL).increment(1);
    }

    fn record_loss(&self) {
        self.state.send_modify(|s| {
            s.lost_messages += 1;
            s.ready = false;
        });
        metrics::counter!(crate::metrics::STREAM_DROPPED_MESSAGES_TOTAL).increment(1);
    }
}

/// Subscriber-side handle for stream messages.
///
/// Messages arrive in order, each under the [`StreamStatus`] last reported
/// to the consumer: a [`StreamMessage::State`] is interleaved whenever
/// readiness or the generation changes, so consumers can re-baseline. What
/// was queued before a gap (an overflow or a reconnect) is complete,
/// in-order data, so it is delivered ahead of the `State` that reports the
/// gap; `lost_messages` counts exactly the frames that were dropped.
/// Messages produced while the stream was not ready are never delivered.
#[derive(Debug)]
pub struct MessageReceiver {
    rx: mpsc::Receiver<Queued>,
    priority_rx: mpsc::Receiver<Queued>,
    priority_open: bool,
    pending: Option<Queued>,
    state: tokio::sync::watch::Receiver<StreamStatus>,
    status_tx: Weak<tokio::sync::watch::Sender<StreamStatus>>,
    shared: Arc<SharedDelivery>,
    /// The status last reported to the consumer (at first, the status when
    /// the receiver was created).
    reported: StreamStatus,
    /// The status changed since it was last reported. Awaiting a change
    /// marks it seen, so this remembers it until it is reported.
    unreported: bool,
}

impl MessageReceiver {
    fn with_shared(
        rx: mpsc::Receiver<Queued>,
        priority_rx: mpsc::Receiver<Queued>,
        mut state: tokio::sync::watch::Receiver<StreamStatus>,
        status_tx: Weak<tokio::sync::watch::Sender<StreamStatus>>,
        shared: Arc<SharedDelivery>,
    ) -> Self {
        let reported = state.borrow_and_update().clone();
        Self {
            rx,
            priority_rx,
            priority_open: true,
            pending: None,
            state,
            status_tx,
            shared,
            reported,
            unreported: false,
        }
    }

    fn maybe_recover_overflow(&self) {
        if !self.shared.overflowed.load(Ordering::Acquire) {
            return;
        }
        if self.rx.len() * 2 > self.rx.max_capacity() {
            return;
        }
        if self
            .shared
            .overflowed
            .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
            && let Some(status_tx) = self.status_tx.upgrade()
        {
            status_tx.send_modify(|s| {
                if s.ended.is_none() {
                    let ready = self.shared.session_ready.load(Ordering::Acquire);
                    s.generation += 1;
                    s.ready = ready;
                }
            });
        }
    }

    /// Receive the next deliverable message.
    ///
    /// Returns `None` once the stream has ended (a [`StreamMessage::State`]
    /// with [`StreamStatus::ended`] set has been delivered) or the client
    /// has been dropped, and everything deliverable has been received. A
    /// later [`StreamClient::connect`](crate::StreamClient::connect) starts a new session this receiver
    /// can keep reading.
    pub async fn recv(&mut self) -> Option<StreamMessage> {
        loop {
            let next = self
                .pending
                .take()
                .or_else(|| self.priority_rx.try_recv().ok())
                .or_else(|| self.rx.try_recv().ok());
            if let Some(queued) = next {
                if self.deliverable(&queued) {
                    if !self.changed() {
                        self.maybe_recover_overflow();
                    }
                    return Some(queued.message);
                }
                if self.changed() {
                    // Newer than what the consumer knows: report the change
                    // first (preserving any not-ready gap before recovering
                    // overflow), then judge the message against it.
                    self.pending = Some(queued);
                    return Some(self.report());
                }
                // Produced before a restart the consumer was already told
                // of, or while the stream was not ready.
                self.maybe_recover_overflow();
                continue;
            }
            if !self.changed() {
                self.maybe_recover_overflow();
            }
            if self.reported.ended.is_some()
                && self.state.borrow().ended.is_some()
                && self.state.borrow().generation == self.reported.generation
            {
                return None;
            }
            if self.changed() {
                return Some(self.report());
            }
            let Self {
                rx,
                priority_rx,
                priority_open,
                state,
                unreported,
                pending,
                ..
            } = self;
            if state.has_changed().is_ok() {
                tokio::select! {
                    biased;
                    changed = state.changed() => *unreported |= changed.is_ok(),
                    item = priority_rx.recv(), if *priority_open => {
                        match item {
                            Some(item) => *pending = Some(item),
                            None => *priority_open = false,
                        }
                    }
                    item = rx.recv() => *pending = Some(item?),
                }
            } else {
                // The client is gone: drain what it queued, then end.
                *pending = Some(rx.recv().await?);
            }
        }
    }

    /// Whether the status changed since it was last reported.
    fn changed(&self) -> bool {
        self.unreported || self.state.has_changed().unwrap_or(false)
    }

    fn deliverable(&self, queued: &Queued) -> bool {
        if queued.bypass_overflow {
            queued.ready
                && queued.generation == self.reported.generation
                && self.reported.ended.is_none()
        } else {
            self.reported.ready && queued.ready && queued.generation == self.reported.generation
        }
    }

    /// Report the current status, dropping queued messages it makes stale so
    /// an overflowed sender sees the capacity it waits for.
    fn report(&mut self) -> StreamMessage {
        self.reported = self.state.borrow_and_update().clone();
        self.unreported = false;
        let mut next = self
            .pending
            .take()
            .or_else(|| self.priority_rx.try_recv().ok())
            .or_else(|| self.rx.try_recv().ok());
        loop {
            match next {
                Some(queued) if self.deliverable(&queued) => {
                    self.pending = Some(queued);
                    break;
                }
                Some(_) => {
                    next = self
                        .priority_rx
                        .try_recv()
                        .ok()
                        .or_else(|| self.rx.try_recv().ok());
                }
                None => break,
            }
        }
        self.maybe_recover_overflow();
        StreamMessage::State(self.reported.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn quote(sym: &str) -> StreamMessage {
        serde_json::from_value(serde_json::json!({
            "data": [{
                "service": "LEVELONE_EQUITIES",
                "timestamp": 1,
                "command": "SUBS",
                "content": [{"key": sym}]
            }]
        }))
        .unwrap()
    }

    fn acct_activity() -> StreamMessage {
        serde_json::from_value(serde_json::json!({
            "data": [{
                "service": "ACCT_ACTIVITY",
                "timestamp": 1,
                "command": "SUBS",
                "content": [{"key": "Account Activity"}]
            }]
        }))
        .unwrap()
    }

    /// Overflow drops frames (counted) while the queue is full, then, once
    /// half of it has drained, resumes delivery under a new generation
    /// without tearing the connection down.
    #[tokio::test]
    async fn overflow_recovers_under_a_new_generation_once_drained() {
        let (health, status_rx) = tokio::sync::watch::channel(StreamStatus {
            ready: true,
            generation: 1,
            lost_messages: 0,
            ..Default::default()
        });
        let (sender, mut receiver) = MessageSender::channel(2, health, status_rx);
        sender.session_ready();
        sender.send(quote("A")).unwrap();
        sender.send(quote("B")).unwrap();
        // Full: dropped, counted, not ready; the socket is not closed.
        sender.send(quote("C")).unwrap();
        let status = sender.state.borrow().clone();
        assert!(!status.ready);
        assert_eq!((status.generation, status.lost_messages), (1, 1));
        // Still full: dropped again.
        sender.send(quote("D")).unwrap();
        assert_eq!(sender.state.borrow().lost_messages, 2);
        // Draining via receiver delivers pre-gap frames first, then the gap
        // state, then recovers overflow automatically without waiting for
        // another producer frame.
        assert!(matches!(
            receiver.recv().await,
            Some(StreamMessage::Data(_))
        ));
        assert!(matches!(
            receiver.recv().await,
            Some(StreamMessage::Data(_))
        ));
        assert!(matches!(
            receiver.recv().await,
            Some(StreamMessage::State(s)) if !s.ready && s.generation == 1 && s.lost_messages == 2
        ));
        assert!(matches!(
            receiver.recv().await,
            Some(StreamMessage::State(s)) if s.ready && s.generation == 2 && s.lost_messages == 2
        ));
        // A dropped receiver is the only error.
        drop(receiver);
        assert!(sender.send(quote("E")).is_err());
    }

    /// `ACCT_ACTIVITY` and control frames ride the dedicated priority lane and
    /// are delivered even when quote bursts overflow the regular queue.
    #[tokio::test]
    async fn acct_activity_and_control_frames_survive_quote_overflow() {
        let (health, status_rx) = tokio::sync::watch::channel(StreamStatus::default());
        let (sender, mut receiver) = MessageSender::channel(2, health, status_rx);
        sender.begin_session();
        sender.session_ready();
        assert!(matches!(
            receiver.recv().await,
            Some(StreamMessage::State(s)) if s.ready
        ));
        sender.send(quote("A")).unwrap();
        sender.send(quote("B")).unwrap();
        sender.send(quote("OVERFLOW")).unwrap();
        assert_eq!(sender.state.borrow().lost_messages, 1);
        // Priority frames must not be dropped.
        sender.send(acct_activity()).unwrap();
        sender.send(heartbeat("keep")).unwrap();
        assert_eq!(sender.state.borrow().lost_messages, 1);

        let mut got_acct = false;
        let mut got_hb = false;
        for _ in 0..5 {
            match tokio::time::timeout(Duration::from_secs(1), receiver.recv())
                .await
                .unwrap()
            {
                Some(StreamMessage::Data(d))
                    if d.data.iter().any(|i| i.service == "ACCT_ACTIVITY") =>
                {
                    got_acct = true;
                }
                Some(StreamMessage::Notify(n))
                    if n.notify[0].heartbeat.as_deref() == Some("keep") =>
                {
                    got_hb = true;
                }
                Some(_) => {}
                None => break,
            }
        }
        assert!(
            got_acct,
            "ACCT_ACTIVITY must not be dropped during quote burst"
        );
        assert!(
            got_hb,
            "control frames must not be dropped during quote burst"
        );
    }

    /// An overflow that begins while a new session replays its
    /// subscriptions, and drains after the session turned ready, resumes
    /// ready: readiness follows the session, not the moment the gap began.
    #[test]
    fn an_overflow_during_replay_resumes_ready_once_the_session_is() {
        let (health, status_rx) = tokio::sync::watch::channel(StreamStatus::default());
        let (sender, mut receiver) = MessageSender::channel(2, health, status_rx);
        sender.begin_session();
        for _ in 0..3 {
            sender.send(quote("A")).unwrap();
        }
        // Ready while overflowed: reported once the queue drains.
        sender.session_ready();
        assert!(!sender.state.borrow().ready);
        receiver.rx.try_recv().unwrap();
        receiver.rx.try_recv().unwrap();
        sender.send(quote("B")).unwrap();
        let status = sender.state.borrow().clone();
        assert!(status.ready);
        let delivered = receiver.rx.try_recv().unwrap();
        assert!(delivered.ready);
        assert_eq!(delivered.generation, status.generation);
    }

    /// A stream that ends says why, and its receiver then ends too.
    #[tokio::test]
    async fn an_ended_stream_ends_its_receiver() {
        let (health, status_rx) = tokio::sync::watch::channel(StreamStatus::default());
        let (sender, mut receiver) = MessageSender::channel(4, health, status_rx);
        sender.end(StreamEnd::Replaced);
        let Some(StreamMessage::State(state)) = receiver.recv().await else {
            panic!("the end is reported first");
        };
        assert_eq!(state.ended, Some(StreamEnd::Replaced));
        assert!(receiver.recv().await.is_none());
    }

    /// A ready receiver plus the sender halves that feed it.
    fn tracked_receiver(
        capacity: usize,
        initial: StreamStatus,
    ) -> (
        mpsc::Sender<Queued>,
        Arc<tokio::sync::watch::Sender<StreamStatus>>,
        MessageReceiver,
    ) {
        let (tx, rx) = mpsc::channel(capacity);
        let (_priority_tx, priority_rx) = mpsc::channel(PRIORITY_LANE_CAPACITY);
        let (status, state) = tokio::sync::watch::channel(initial);
        let status = Arc::new(status);
        let shared = Arc::new(SharedDelivery {
            overflowed: AtomicBool::new(false),
            session_ready: AtomicBool::new(true),
        });
        let receiver =
            MessageReceiver::with_shared(rx, priority_rx, state, Arc::downgrade(&status), shared);
        (tx, status, receiver)
    }

    fn queued(generation: u64, ready: bool, message: StreamMessage) -> Queued {
        Queued {
            generation,
            ready,
            bypass_overflow: false,
            message,
        }
    }

    fn heartbeat_id(message: Option<StreamMessage>) -> Option<String> {
        match message {
            Some(StreamMessage::Notify(notify)) => notify.notify[0].heartbeat.clone(),
            _ => None,
        }
    }

    /// A status change while the receiver waits on an empty queue is
    /// reported, not swallowed by the wait that noticed it.
    #[tokio::test]
    async fn a_change_while_waiting_is_reported() {
        let ready = StreamStatus {
            ready: true,
            generation: 1,
            lost_messages: 0,
            ..Default::default()
        };
        let (_tx, status, mut receiver) = tracked_receiver(1, ready);
        let waiting = tokio::spawn(async move { receiver.recv().await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        status.send_modify(|s| s.ready = false);
        let reported = tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .expect("the change must wake the receiver")
            .unwrap();
        assert!(matches!(reported, Some(StreamMessage::State(s)) if !s.ready));
    }

    /// What was queued before an overflow or a reconnect is delivered, in
    /// order, ahead of the state change that reports the gap; data queued
    /// while the stream was not ready never is.
    #[tokio::test]
    async fn pre_gap_messages_arrive_before_the_gap_is_reported() {
        let ready = StreamStatus {
            ready: true,
            generation: 1,
            lost_messages: 0,
            ..Default::default()
        };
        let (tx, status, mut receiver) = tracked_receiver(4, ready);
        tx.send(queued(1, true, heartbeat("a"))).await.unwrap();
        tx.send(queued(1, true, heartbeat("b"))).await.unwrap();
        // Overflow: the gap is recorded after both were queued.
        status.send_modify(|s| {
            s.ready = false;
            s.lost_messages = 3;
        });
        assert_eq!(heartbeat_id(receiver.recv().await).as_deref(), Some("a"));
        assert_eq!(heartbeat_id(receiver.recv().await).as_deref(), Some("b"));
        assert!(matches!(
            receiver.recv().await,
            Some(StreamMessage::State(s)) if !s.ready && s.lost_messages == 3
        ));
        // A reconnect: frames before it are delivered, frames before its
        // resubscription completes are not, and what follows is.
        status.send_modify(|s| {
            s.ready = true;
            s.generation = 2;
        });
        assert!(matches!(
            receiver.recv().await,
            Some(StreamMessage::State(s)) if s.generation == 2 && s.ready
        ));
        tx.send(queued(2, true, heartbeat("c"))).await.unwrap();
        status.send_modify(|s| {
            s.ready = false;
            s.generation = 3;
        });
        tx.send(queued(3, false, heartbeat("unready")))
            .await
            .unwrap();
        assert_eq!(heartbeat_id(receiver.recv().await).as_deref(), Some("c"));
        assert!(matches!(
            receiver.recv().await,
            Some(StreamMessage::State(s)) if s.generation == 3 && !s.ready
        ));
        status.send_modify(|s| s.ready = true);
        tx.send(queued(3, true, heartbeat("d"))).await.unwrap();
        assert!(matches!(
            receiver.recv().await,
            Some(StreamMessage::State(s)) if s.generation == 3 && s.ready
        ));
        assert_eq!(heartbeat_id(receiver.recv().await).as_deref(), Some("d"));
    }

    fn heartbeat(id: &str) -> StreamMessage {
        serde_json::from_value(serde_json::json!({"notify": [{"heartbeat": id}]})).unwrap()
    }

    #[tokio::test]
    async fn receiver_delivers_current_generation_and_drops_stale_messages() {
        let ready = StreamStatus {
            ready: true,
            generation: 2,
            lost_messages: 0,
            ..Default::default()
        };
        let (tx, _status, mut receiver) = tracked_receiver(10, ready);
        tx.send(queued(1, true, heartbeat("stale"))).await.unwrap();
        tx.send(queued(2, true, heartbeat("current")))
            .await
            .unwrap();

        match receiver.recv().await {
            Some(StreamMessage::Notify(notify)) => {
                assert_eq!(notify.notify[0].heartbeat.as_deref(), Some("current"));
            }
            other => panic!("expected the current-generation heartbeat, got {other:?}"),
        }
    }

    /// A frame that cannot be parsed is lost data. The consumer is told (a
    /// count and a new generation) and the stream stays ready, so what
    /// follows is delivered; nothing else would ever turn it back on.
    #[tokio::test]
    async fn an_unparseable_frame_is_reported_as_a_gap_and_delivery_continues() {
        let (status, status_rx) = tokio::sync::watch::channel(StreamStatus::default());
        let (sender, mut receiver) = MessageSender::channel(8, status, status_rx);
        sender.begin_session();
        sender.session_ready();
        assert!(matches!(
            receiver.recv().await,
            Some(StreamMessage::State(s)) if s.ready && s.lost_messages == 0
        ));

        sender.send(heartbeat("before")).unwrap();
        sender.record_unparsed();
        sender.send(heartbeat("after")).unwrap();
        // What arrived before the lost frame comes first, then the gap...
        assert_eq!(
            heartbeat_id(receiver.recv().await).as_deref(),
            Some("before")
        );
        let Some(StreamMessage::State(gap)) = receiver.recv().await else {
            panic!("the lost frame must be reported");
        };
        assert!(gap.ready, "the connection is sound; delivery continues");
        assert_eq!(gap.lost_messages, 1);
        assert_eq!(gap.generation, 2);
        // ...and what follows the gap is delivered.
        assert_eq!(
            heartbeat_id(receiver.recv().await).as_deref(),
            Some("after")
        );
    }

    #[tokio::test]
    async fn receiver_ends_when_sender_and_status_are_dropped() {
        let (tx, status, mut receiver) = tracked_receiver(1, StreamStatus::default());
        drop(tx);
        drop(status);
        assert!(receiver.recv().await.is_none());
    }

    #[tokio::test]
    async fn state_notifications_drain_stale_queue_without_losing_current_data() {
        let (tx, status, mut receiver) = tracked_receiver(
            2,
            StreamStatus {
                ready: false,
                generation: 1,
                lost_messages: 0,
                ..Default::default()
            },
        );
        let message = || {
            StreamMessage::State(StreamStatus {
                ready: true,
                generation: 2,
                lost_messages: 0,
                ..Default::default()
            })
        };
        tx.send(queued(1, false, message())).await.unwrap();
        tx.send(queued(2, true, message())).await.unwrap();
        status
            .send(StreamStatus {
                ready: true,
                generation: 2,
                lost_messages: 1,
                ..Default::default()
            })
            .unwrap();
        assert!(
            matches!(receiver.recv().await, Some(StreamMessage::State(s)) if s.lost_messages == 1)
        );
        assert_eq!(
            tx.capacity(),
            2,
            "state delivery must free stale queue capacity"
        );
        assert!(matches!(
            receiver.recv().await,
            Some(StreamMessage::State(s)) if s.lost_messages == 0 && s.generation == 2
        ));
    }

    #[tokio::test]
    async fn end_is_idempotent_and_receiver_stops_after_terminal_state() {
        let (status, status_rx) = tokio::sync::watch::channel(StreamStatus::default());
        let (sender, mut receiver) = MessageSender::channel(4, status.clone(), status_rx);

        sender.end(StreamEnd::ServerClosed);
        sender.end(StreamEnd::Idle);

        assert!(matches!(
            receiver.recv().await,
            Some(StreamMessage::State(s)) if s.ended == Some(StreamEnd::ServerClosed)
        ));
        // Even if another state change were published, once ended is reported recv stops.
        let _ = status.send(StreamStatus {
            ended: Some(StreamEnd::Idle),
            ..Default::default()
        });
        assert!(receiver.recv().await.is_none());
    }

    #[tokio::test]
    async fn receiver_resumes_reading_after_begin_session() {
        let (status, status_rx) = tokio::sync::watch::channel(StreamStatus::default());
        let (sender, mut receiver) = MessageSender::channel(4, status, status_rx);

        sender.end(StreamEnd::Disconnected);
        assert!(matches!(
            receiver.recv().await,
            Some(StreamMessage::State(s)) if s.ended == Some(StreamEnd::Disconnected)
        ));
        assert!(receiver.recv().await.is_none());

        sender.begin_session();
        sender.session_ready();
        let beat = serde_json::from_str::<StreamMessage>(r#"{"notify":[]}"#).unwrap();
        sender.send(beat).unwrap();

        assert!(matches!(
            receiver.recv().await,
            Some(StreamMessage::State(s)) if s.ready && s.ended.is_none() && s.generation == 1
        ));
        assert!(matches!(
            receiver.recv().await,
            Some(StreamMessage::Notify(_))
        ));
    }

    #[test]
    fn overflow_recovery_and_unparsed_never_re_enable_ended_stream() {
        let (health, status_rx) = tokio::sync::watch::channel(StreamStatus::default());
        let (sender, mut receiver) = MessageSender::channel(2, health, status_rx);
        sender.begin_session();
        sender.session_ready();
        sender.send(quote("A")).unwrap();
        sender.send(quote("B")).unwrap();
        sender.send(quote("C")).unwrap(); // triggers overflow
        sender.end(StreamEnd::Replaced);
        receiver.rx.try_recv().unwrap();
        receiver.rx.try_recv().unwrap();
        // Sending after drain must NOT mark the ended stream ready.
        sender.send(quote("D")).unwrap();
        let status = sender.state.borrow().clone();
        assert!(!status.ready);
        assert_eq!(status.ended, Some(StreamEnd::Replaced));
        sender.record_unparsed();
        let status = sender.state.borrow().clone();
        assert!(!status.ready);
        assert_eq!(status.ended, Some(StreamEnd::Replaced));
    }
}
