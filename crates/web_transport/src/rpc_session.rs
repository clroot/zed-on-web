use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    rc::Rc,
};

use anyhow::{Context as _, Result, anyhow};
use futures::{
    FutureExt as _,
    channel::{mpsc, oneshot},
    future::LocalBoxFuture,
};
use proto::{Envelope, EnvelopedMessage, RequestMessage, RpcError, envelope::Payload};

/// How the server relates to what this session already knows after attaching to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Attachment {
    /// This session had never been attached before.
    New,
    /// Nothing was lost. Messages missed while detached have been delivered.
    Resumed,
    /// The server was restarted, or served another session that received messages meant for this
    /// one. Worktrees and buffers have to be opened again.
    Reset,
}

/// A message the server sent on its own initiative.
#[derive(Clone, Debug)]
pub struct IncomingMessage {
    pub id: u32,
    pub payload: Payload,
}

/// Correlates requests with responses over a transport that carries one encoded
/// [`Envelope`] per message. It outlives individual connections: see [`RpcSession::attach`].
#[derive(Clone)]
pub struct RpcSession {
    state: Rc<RefCell<SessionState>>,
}

struct SessionState {
    next_message_id: u32,
    next_worktree_id: u64,
    last_received_id: Option<u32>,
    has_attached: bool,
    remote_started: bool,
    /// The ids received since attaching, until the attachment is complete.
    received_ids: Option<HashSet<u32>>,
    outgoing: Option<mpsc::UnboundedSender<Vec<u8>>>,
    pending_requests: HashMap<u32, oneshot::Sender<Envelope>>,
    subscribers: Vec<mpsc::UnboundedSender<IncomingMessage>>,
}

impl RpcSession {
    /// The server keeps running across page loads, so it may deliver responses meant for an
    /// earlier page, and it requires worktree ids to stay unique. `seed` should therefore differ
    /// between pages, which keeps the ids each of them generates apart.
    pub fn new(seed: u32) -> Self {
        // Leaves room to count up without overflowing, and avoids the invalid id 0.
        let first_id = (seed >> 1).max(1);
        Self {
            state: Rc::new(RefCell::new(SessionState {
                next_message_id: first_id,
                next_worktree_id: u64::from(first_id),
                last_received_id: None,
                has_attached: false,
                remote_started: false,
                received_ids: None,
                outgoing: None,
                pending_requests: HashMap::new(),
                subscribers: Vec::new(),
            })),
        }
    }

    /// Returns every message the server sends from now on other than responses, in order.
    ///
    /// Reattaching can deliver a message twice, so handling one must be idempotent.
    pub fn subscribe(&self) -> mpsc::UnboundedReceiver<IncomingMessage> {
        let (sender, receiver) = mpsc::unbounded();
        self.state.borrow_mut().subscribers.push(sender);
        receiver
    }

    /// Starts sending through `outgoing`, and synchronizes with the server behind it. The caller
    /// must pass what that server sends to [`RpcSession::handle_message`] meanwhile.
    pub fn attach(
        &self,
        outgoing: mpsc::UnboundedSender<Vec<u8>>,
    ) -> LocalBoxFuture<'static, Result<Attachment>> {
        self.detach();
        let (was_attached, last_received_id) = {
            let mut state = self.state.borrow_mut();
            state.outgoing = Some(outgoing);
            state.remote_started = false;
            state.received_ids = Some(HashSet::new());
            (state.has_attached, state.last_received_id)
        };

        // A page that never attached must not ask for buffered messages: they belong to an
        // earlier page. The server discards them once this page acknowledges a newer message.
        let response = if was_attached {
            self.request_envelope(proto::FlushBufferedMessages {})
        } else {
            self.request_envelope(proto::Ping {})
        };
        let session = self.clone();
        async move {
            let response = response.await?;
            let mut state = session.state.borrow_mut();
            state.has_attached = true;
            let received_ids = state.received_ids.take().unwrap_or_default();
            if !was_attached {
                return Ok(Attachment::New);
            }
            // The server numbers its messages consecutively, and replays those it still has before
            // it responds. A smaller id thus comes from a new process, and a gap from messages
            // that another session has acknowledged.
            let is_continuous = last_received_id.is_none_or(|last_received_id| {
                response.id > last_received_id
                    && (last_received_id + 1..response.id).all(|id| received_ids.contains(&id))
            });
            Ok(if state.remote_started || !is_continuous {
                Attachment::Reset
            } else {
                Attachment::Resumed
            })
        }
        .boxed_local()
    }

    /// Fails all pending requests, and any new ones until the next [`RpcSession::attach`].
    pub fn detach(&self) {
        let pending_requests = {
            let mut state = self.state.borrow_mut();
            state.outgoing = None;
            std::mem::take(&mut state.pending_requests)
        };
        // Dropping the senders wakes the requests, so it happens outside of the borrow.
        drop(pending_requests);
    }

    /// Sends a request right away. The returned future only waits for the response.
    pub fn request<T: RequestMessage>(
        &self,
        message: T,
    ) -> LocalBoxFuture<'static, Result<T::Response>> {
        let response = self.request_envelope(message);
        async move {
            T::Response::from_envelope(response.await?)
                .with_context(|| format!("{} got a response of the wrong type", T::NAME))
        }
        .boxed_local()
    }

    pub fn send<T: EnvelopedMessage>(&self, message: T) -> Result<()> {
        self.state.borrow_mut().send(message, None).map(drop)
    }

    pub fn respond<T: EnvelopedMessage>(&self, request_id: u32, response: T) -> Result<()> {
        self.state
            .borrow_mut()
            .send(response, Some(request_id))
            .map(drop)
    }

    fn request_envelope<T: RequestMessage>(
        &self,
        message: T,
    ) -> LocalBoxFuture<'static, Result<Envelope>> {
        let (sender, receiver) = oneshot::channel();
        let sent = {
            let mut state = self.state.borrow_mut();
            state.send(message, None).map(|message_id| {
                state.pending_requests.insert(message_id, sender);
            })
        };
        async move {
            sent.with_context(|| format!("could not send {}", T::NAME))?;
            let response = receiver
                .await
                .map_err(|_| anyhow!("connection lost while waiting for {}", T::NAME))?;
            if let Some(Payload::Error(error)) = &response.payload {
                return Err(RpcError::from_proto(error, T::NAME));
            }
            Ok(response)
        }
        .boxed_local()
    }

    /// Processes one encoded envelope received from the server.
    pub fn handle_message(&self, bytes: &[u8]) -> Result<()> {
        let envelope =
            Envelope::decode_from_slice(bytes).context("received a malformed message")?;
        let mut state = self.state.borrow_mut();
        state.last_received_id = Some(envelope.id);
        if let Some(received_ids) = &mut state.received_ids {
            received_ids.insert(envelope.id);
        }

        if let Some(request_id) = envelope.responding_to {
            let sender = state.pending_requests.remove(&request_id);
            drop(state);
            let Some(sender) = sender else {
                log::debug!("ignoring response to unknown request {request_id}");
                return Ok(());
            };
            if sender.send(envelope).is_err() {
                log::debug!("response to request {request_id} is no longer awaited");
            }
            return Ok(());
        }

        let message_id = envelope.id;
        let payload = envelope
            .payload
            .with_context(|| format!("message {message_id} has no payload that is known"))?;
        match &payload {
            Payload::RemoteStarted(_) => {
                state.remote_started = true;
                state.send(proto::Ack {}, Some(message_id))?;
            }
            Payload::Ping(_) | Payload::UpdateBuffer(_) => {
                state.send(proto::Ack {}, Some(message_id))?;
            }
            // The server leaves the choice of ids to its client.
            Payload::AllocateWorktreeId(_) => {
                let worktree_id = state.next_worktree_id;
                state.next_worktree_id += 1;
                state.send(
                    proto::AllocateWorktreeIdResponse { worktree_id },
                    Some(message_id),
                )?;
                return Ok(());
            }
            _ => {}
        }
        state.subscribers.retain(|subscriber| {
            subscriber
                .unbounded_send(IncomingMessage {
                    id: message_id,
                    payload: payload.clone(),
                })
                .is_ok()
        });
        Ok(())
    }
}

impl SessionState {
    fn send<T: EnvelopedMessage>(&mut self, message: T, responding_to: Option<u32>) -> Result<u32> {
        let outgoing = self.outgoing.as_ref().context("not connected")?;
        let message_id = self.next_message_id;
        let mut envelope = message.into_envelope(message_id, responding_to, None);
        envelope.ack_id = self.last_received_id;
        let mut bytes = Vec::with_capacity(envelope.encoded_size());
        envelope.encode_to_buffer(&mut bytes)?;
        outgoing
            .unbounded_send(bytes)
            .map_err(|_| anyhow!("not connected"))?;
        self.next_message_id = message_id.wrapping_add(1);
        Ok(message_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::executor::block_on;
    use proto::{ErrorCode, ErrorCodeExt as _, ErrorExt as _};

    fn receive(outgoing: &mut mpsc::UnboundedReceiver<Vec<u8>>) -> Envelope {
        let bytes = outgoing.try_recv().expect("nothing was sent");
        Envelope::decode_from_slice(&bytes).expect("sent a malformed envelope")
    }

    fn deliver(
        session: &RpcSession,
        id: u32,
        responding_to: Option<u32>,
        message: impl EnvelopedMessage,
    ) {
        let envelope = message.into_envelope(id, responding_to, None);
        let mut bytes = Vec::new();
        envelope.encode_to_buffer(&mut bytes).expect("encode");
        session.handle_message(&bytes).expect("handle message");
    }

    fn attached_session() -> (RpcSession, mpsc::UnboundedReceiver<Vec<u8>>) {
        let session = RpcSession::new(200);
        let (sender, mut outgoing) = mpsc::unbounded();
        let attachment = session.attach(sender);
        let ping = receive(&mut outgoing);
        assert!(matches!(ping.payload, Some(Payload::Ping(_))));
        assert_eq!((ping.id, ping.ack_id), (100, None));
        deliver(&session, 10, Some(ping.id), proto::Ack {});
        assert_eq!(block_on(attachment).expect("attach"), Attachment::New);
        (session, outgoing)
    }

    #[test]
    fn test_envelope_survives_encoding() {
        let message = proto::AddWorktree {
            path: "/작업/hello".into(),
            project_id: proto::REMOTE_SERVER_PROJECT_ID,
            visible: true,
        };
        let envelope = message.clone().into_envelope(7, Some(3), None);
        let mut bytes = Vec::new();
        envelope.encode_to_buffer(&mut bytes).expect("encode");
        assert_eq!(bytes.len(), envelope.encoded_size());
        let decoded = Envelope::decode_from_slice(&bytes).expect("decode");
        assert_eq!((decoded.id, decoded.responding_to), (7, Some(3)));
        assert_eq!(proto::AddWorktree::from_envelope(decoded), Some(message));
    }

    #[test]
    fn test_responses_reach_their_requests_in_any_order() {
        let (session, mut outgoing) = attached_session();
        let open = |path: &str| {
            session.request(proto::OpenBufferByPath {
                project_id: proto::REMOTE_SERVER_PROJECT_ID,
                worktree_id: 1,
                path: path.into(),
            })
        };
        let first = open("a.txt");
        let second = open("b.txt");
        let first_id = receive(&mut outgoing).id;
        let second_request = receive(&mut outgoing);
        assert_eq!(second_request.ack_id, Some(10));

        deliver(&session, 11, Some(999), proto::Ack {});
        deliver(
            &session,
            12,
            Some(second_request.id),
            proto::OpenBufferResponse { buffer_id: 2 },
        );
        deliver(
            &session,
            13,
            Some(first_id),
            proto::OpenBufferResponse { buffer_id: 1 },
        );
        assert_eq!(block_on(first).expect("first").buffer_id, 1);
        assert_eq!(block_on(second).expect("second").buffer_id, 2);
    }

    #[test]
    fn test_error_response_keeps_code_and_message() {
        let (session, mut outgoing) = attached_session();
        let request = session.request(proto::SaveBuffer::default());
        let error = ErrorCode::Forbidden
            .message("read-only file".into())
            .with_tag("path", "a.txt");
        deliver(
            &session,
            11,
            Some(receive(&mut outgoing).id),
            error.to_proto(),
        );
        let error = block_on(request).expect_err("the request should fail");
        assert_eq!(error.error_code(), ErrorCode::Forbidden);
        assert_eq!(error.error_tag("path"), Some("a.txt"));
        assert!(error.to_string().contains("read-only file"), "{error}");
    }

    #[test]
    fn test_response_of_wrong_type_is_an_error() {
        let (session, mut outgoing) = attached_session();
        let request = session.request(proto::SaveBuffer::default());
        deliver(&session, 11, Some(receive(&mut outgoing).id), proto::Ack {});
        block_on(request).expect_err("an Ack does not answer SaveBuffer");
    }

    #[test]
    fn test_notifications_are_dispatched_in_order() {
        let (session, mut outgoing) = attached_session();
        let mut first = session.subscribe();
        drop(session.subscribe());
        deliver(
            &session,
            11,
            None,
            proto::UpdateWorktree {
                worktree_id: 5,
                ..Default::default()
            },
        );
        deliver(&session, 12, None, proto::UpdateBuffer::default());
        let message = first.try_recv().expect("first notification");
        assert!(
            matches!(message.payload, Payload::UpdateWorktree(update) if update.worktree_id == 5)
        );
        let message = first.try_recv().expect("second notification");
        assert!(matches!(message.payload, Payload::UpdateBuffer(_)));

        let acknowledgement = receive(&mut outgoing);
        assert_eq!(acknowledgement.responding_to, Some(12));
        assert!(matches!(acknowledgement.payload, Some(Payload::Ack(_))));
    }

    #[test]
    fn test_worktree_ids_are_allocated_without_repeating() {
        let (session, mut outgoing) = attached_session();
        let mut allocate = |id| {
            deliver(&session, id, None, proto::AllocateWorktreeId::default());
            proto::AllocateWorktreeIdResponse::from_envelope(receive(&mut outgoing))
                .expect("response type")
                .worktree_id
        };
        assert_ne!(allocate(11), allocate(12));
    }

    #[test]
    fn test_malformed_message_is_an_error() {
        let (session, _outgoing) = attached_session();
        assert!(session.handle_message(&[0xff, 0xff]).is_err());
        assert!(session.handle_message(&[]).is_err());
    }

    #[test]
    fn test_reattaching_detects_lost_messages() {
        let (session, mut outgoing) = attached_session();
        let interrupted = session.request(proto::Ping {});
        receive(&mut outgoing);
        session.detach();
        let error = block_on(interrupted).expect_err("the connection was lost");
        assert!(error.to_string().contains("connection lost"), "{error}");
        assert!(block_on(session.request(proto::Ping {})).is_err());

        let reattach = |replayed_ids: &[u32], response_id: u32| {
            let (sender, mut outgoing) = mpsc::unbounded();
            let attachment = session.attach(sender);
            let flush = receive(&mut outgoing);
            assert!(matches!(
                flush.payload,
                Some(Payload::FlushBufferedMessages(_))
            ));
            for id in replayed_ids {
                deliver(&session, *id, None, proto::UpdateWorktree::default());
            }
            deliver(&session, response_id, Some(flush.id), proto::Ack {});
            block_on(attachment).expect("reattach")
        };
        assert_eq!(reattach(&[], 11), Attachment::Resumed);
        assert_eq!(reattach(&[12, 13], 14), Attachment::Resumed);
        assert_eq!(reattach(&[16], 17), Attachment::Reset);
        assert_eq!(reattach(&[], 1), Attachment::Reset);
        assert_eq!(reattach(&[], 2), Attachment::Resumed);

        let (sender, mut outgoing) = mpsc::unbounded();
        let attachment = session.attach(sender);
        let flush = receive(&mut outgoing);
        deliver(&session, 0, None, proto::RemoteStarted {});
        deliver(&session, 3, Some(flush.id), proto::Ack {});
        assert_eq!(block_on(attachment).expect("reattach"), Attachment::Reset);
    }
}
