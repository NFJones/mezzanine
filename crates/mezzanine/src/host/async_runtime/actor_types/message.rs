//! Async MMP connection, fanout, and listener adapters over the runtime actor.
//!
//! Decoder/content-type rejection and peer socket I/O terminate only the
//! offending connection. Actor ingress, audit, shared fanout/ack state, listener
//! accept and task JoinErrors remain critical. Continuous reaping and final
//! drain share typed outcome handling: no error-kind suppression, replay or
//! stream resynchronization. Raw hello identities own their subscriptions and
//! are released before connection capacity is reused.

use super::{
    AsyncRuntimeMessageConnectionConfig, AsyncRuntimeSessionHandle, AsyncWriteExt, Framed, JoinSet,
    MessageConnection, MezError, ProtocolFrameCodec, Result, RuntimeLifecycleState, StreamExt,
    UnixListener, UnixStream, encode_frame,
};
use crate::protocol::message::encode_mmp_body;
use mez_agent::messaging::{
    MMP_CONTENT_TYPE, MessageError, mmp_acknowledgement_request_sequence,
    mmp_storage_error_response,
};
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Reserve a full logical body per socket, including idle and partial reads.
/// The codec also bounds headers independently. This is not an RSS estimate.
const LISTENER_BODY_BYTES: usize = 64 * 1024 * 1024;
const LISTENER_SLOTS: usize = 128;

/// Socket-local raw hello ownership published before the actor reply.
struct RawMessageConnectionLease {
    /// Actor used to retire only this fresh observational identity.
    handle: AsyncRuntimeSessionHandle,
    /// Latest identity, including replies not yet consumed by the socket task.
    identity: tokio::sync::watch::Receiver<Option<mez_core::ids::AgentId>>,
    /// Whether awaited cleanup completed successfully.
    retired: bool,
}

impl RawMessageConnectionLease {
    /// Normal exit awaits cleanup; actor ingress failures remain critical.
    async fn retire(&mut self) -> Result<()> {
        let identity = self.identity.borrow().clone();
        let result = if let Some(agent_id) = identity {
            self.handle.retire_message_connection(agent_id).await
        } else {
            Ok(())
        };
        self.retired = true;
        result
    }
}

impl Drop for RawMessageConnectionLease {
    /// Cancellation hands exact cleanup to the runtime. Fresh hello ids cannot
    /// be rebound, so duplicate retirement cannot delete a replacement lease.
    fn drop(&mut self) {
        if self.retired {
            return;
        }
        let Some(agent_id) = self.identity.borrow().clone() else {
            return;
        };
        let handle = self.handle.clone();
        tokio::spawn(async move {
            if handle.retire_message_connection(agent_id).await.is_err() {
                eprintln!("mez: cancelled MMP connection cleanup actor unavailable");
            }
        });
    }
}

/// Error provenance assigned at operation boundaries, never by MezError kind.
enum MessageConnectionFailure {
    /// Untrusted framing or socket operation; reason is a fixed private label.
    Peer(&'static str, Box<MezError>),
    /// Actor ingress, shared state, or local configuration failure.
    Critical(MezError),
}

impl From<MezError> for MessageConnectionFailure {
    /// Unmarked errors remain critical by default.
    fn from(error: MezError) -> Self {
        Self::Critical(error)
    }
}

impl MessageConnectionFailure {
    /// Tags a peer-boundary error without growing the common Result layout.
    fn peer(reason: &'static str, error: MezError) -> Self {
        Self::Peer(reason, Box::new(error))
    }

    /// Preserves detailed errors for direct test adapters, not diagnostics.
    #[cfg(test)]
    fn into_error(self) -> MezError {
        match self {
            Self::Peer(_, error) => *error,
            Self::Critical(error) => error,
        }
    }
}

/// Reaps one outcome with bounded, payload-free failure diagnostics. JoinErrors
/// retain the existing fatal policy. Counts saturate; only the first and
/// power-of-two failures are logged, never peer identity, body or error text.
fn reap_message_connection(
    joined: std::result::Result<
        std::result::Result<u64, MessageConnectionFailure>,
        tokio::task::JoinError,
    >,
    peer_failures: &mut u64,
) -> Result<()> {
    match joined.map_err(|error| {
        MezError::invalid_state(format!("async message connection task failed: {error}"))
    })? {
        Ok(_) => Ok(()),
        Err(MessageConnectionFailure::Critical(error)) => Err(error),
        Err(MessageConnectionFailure::Peer(reason, _error)) => {
            *peer_failures = peer_failures.saturating_add(1);
            if peer_failures.is_power_of_two() {
                eprintln!("mez: MMP peer closed ({reason}); peer failures={peer_failures}");
            }
            Ok(())
        }
    }
}

/// Bounds a single socket write. After timeout a partial frame may be visible
/// to the peer, so the caller must close the stream rather than retry it.
async fn write_message_frame(
    stream: &mut UnixStream,
    frame: &[u8],
) -> std::result::Result<(), MessageConnectionFailure> {
    const WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
    tokio::time::timeout(WRITE_TIMEOUT, async {
        stream.write_all(frame).await?;
        stream.flush().await
    })
    .await
    .map_err(|_| {
        MessageConnectionFailure::peer(
            "write timeout",
            std::io::Error::new(std::io::ErrorKind::TimedOut, "MMP frame write timed out").into(),
        )
    })?
    .map_err(|error| MessageConnectionFailure::peer("write", error.into()))
}

/// Serves one frame for direct fixture tests, preserving detailed errors and
/// fixture-owned identities. The production listener uses the stateful loop.
#[cfg(test)]
pub async fn serve_async_runtime_message_connection(
    stream: &mut UnixStream,
    handle: &AsyncRuntimeSessionHandle,
    connection: &mut MessageConnection,
    max_content_length: usize,
    now_ms: u64,
    fanout_limit: usize,
) -> Result<usize> {
    if max_content_length == 0 {
        return Err(MezError::invalid_args(
            "async message max content length must be greater than zero",
        ));
    }
    let mut framed = Framed::new(stream, ProtocolFrameCodec::new(max_content_length)?);
    let Some(frame) = framed.next().await else {
        return Ok(0);
    };
    let input = encode_frame(&frame?);
    let result = handle
        .handle_message_input(input, max_content_length, connection.clone(), now_ms)
        .await?;
    *connection = result.connection;
    write_message_frame(framed.get_mut(), &result.output)
        .await
        .map_err(MessageConnectionFailure::into_error)?;
    let mut offered_through = None;
    flush_async_message_fanout_for_connection(
        &mut framed,
        handle,
        connection,
        &mut offered_through,
        now_ms,
        fanout_limit,
    )
    .await
    .map_err(MessageConnectionFailure::into_error)?;
    Ok(result.consumed)
}

/// Writes one offered batch without committing application consumption.
/// Until the recipient acknowledges that prefix, ordinary delivery wakes
/// must not resend it or select work behind it.
async fn flush_async_message_fanout_for_connection(
    framed: &mut Framed<&mut UnixStream, ProtocolFrameCodec>,
    handle: &AsyncRuntimeSessionHandle,
    connection: &MessageConnection,
    offered_through: &mut Option<u64>,
    now_ms: u64,
    fanout_limit: usize,
) -> std::result::Result<usize, MessageConnectionFailure> {
    let Some(agent_id) = connection.agent_id.clone() else {
        return Ok(0);
    };
    let Some(fanout) = handle
        .message_fanout_after_written_prefix(agent_id, *offered_through, now_ms, fanout_limit)
        .await?
    else {
        return Ok(0);
    };
    let last = fanout.batch.batch.messages.last().ok_or_else(|| {
        MezError::invalid_state("nonempty message fanout lost its delivery sequence")
    })?;
    write_message_frame(framed.get_mut(), &fanout.frame).await?;
    *offered_through = Some(last.sequence);
    Ok(fanout.messages)
}

/// Validates content type before actor ingress. The codec already checks UTF-8
/// and bounds frame size. No framing error crosses the actor boundary.
fn validated_message_frame(
    frame: crate::protocol::framing::ProtocolFrame,
) -> std::result::Result<(Vec<u8>, String), MessageConnectionFailure> {
    if frame.content_type != MMP_CONTENT_TYPE {
        return Err(MessageConnectionFailure::peer(
            "framing",
            MezError::invalid_args("unexpected MMP frame content type"),
        ));
    }
    Ok((encode_frame(&frame), frame.body))
}

/// Serves stateful input and idle delivery until EOF or lifecycle stop. Peer
/// errors are tagged where they occur; all actor operations are critical.
async fn run_message_connection_loop<F>(
    stream: &mut UnixStream,
    handle: &AsyncRuntimeSessionHandle,
    connection_owner: (
        &mut MessageConnection,
        Option<&tokio::sync::watch::Sender<Option<mez_core::ids::AgentId>>>,
    ),
    admission: Option<&Arc<OwnedSemaphorePermit>>,
    config: AsyncRuntimeMessageConnectionConfig,
    mut now_ms: impl FnMut(u64) -> u64,
    mut should_stop: F,
) -> std::result::Result<u64, MessageConnectionFailure>
where
    F: FnMut(u64, RuntimeLifecycleState) -> bool,
{
    let (connection, owner) = connection_owner;
    let mut served = 0u64;
    let mut offered_through = None;
    let mut framed = Framed::new(stream, ProtocolFrameCodec::new(config.max_content_length)?);
    let mut lifecycle = handle.lifecycle_state_watcher();
    let mut leased = false;
    let mut select_lease = true;
    // Keep the notification registered across selection and the frame write.
    // A concurrent arrival must survive even if the selection branch wins.
    let mut delivery_wake = std::pin::pin!(handle.wait_for_message_delivery());
    loop {
        let state = *lifecycle.borrow();
        if should_stop(served, state) {
            return Ok(served);
        }
        if !leased && connection.agent_id.is_some() {
            flush_async_message_fanout_for_connection(
                &mut framed,
                handle,
                connection,
                &mut offered_through,
                now_ms(served),
                config.fanout_limit,
            )
            .await?;
        }
        tokio::select! {
            // Race selection only, never a partial frame write. Dropping a
            // cold read's observer cannot transfer its offer to a new owner.
            result = async {
                let Some(socket) = connection.agent_id.clone() else { return Ok(None); };
                handle.message_fanout_after_written_prefix(socket, offered_through, now_ms(served), config.fanout_limit).await
            }, if leased && select_lease => {
                select_lease = false;
                if let Some(fanout) = result? {
                    let last = fanout.batch.batch.messages.last().ok_or_else(|| MezError::invalid_state("empty lease fanout"))?;
                    write_message_frame(framed.get_mut(), &fanout.frame).await?;
                    offered_through = Some(last.sequence);
                }
            }
            frame = framed.next() => {
                select_lease = true;
                let Some(frame) = frame else {
                    return Ok(served);
                };
                let frame = frame.map_err(|error| MessageConnectionFailure::peer("framing/read", error))?;
                let (input, body) = validated_message_frame(frame)?;
                let negotiating = owner.is_some() && connection.agent_id.is_none()
                    && crate::host::async_runtime::actor::delivery_lease::negotiating(&body);
                if negotiating {
                    use std::os::fd::AsRawFd;
                    crate::runtime::authenticated_unix_peer_uid(framed.get_ref().as_raw_fd(), crate::runtime::current_effective_uid())
                        .map_err(|error| MessageConnectionFailure::peer("peer credentials", error))?;
                }
                let acknowledged = connection.delivery_cursor.as_ref().map_or(0, |cursor| cursor.last_sequence);
                if let Ok(Some(sequence)) = mmp_acknowledgement_request_sequence(&body)
                    && connection.agent_id.is_some()
                    && sequence > offered_through.unwrap_or(0).max(acknowledged)
                {
                    let reply = encode_mmp_body(&mmp_storage_error_response(&MessageError::invalid_args(
                        "delivery ACK exceeds this connection's written prefix",
                    )));
                    write_message_frame(framed.get_mut(), &reply).await?;
                    served = served.saturating_add(1);
                    continue;
                }
                let now = now_ms(served);
                let leased_ack = leased && matches!(mmp_acknowledgement_request_sequence(&body), Ok(Some(_)));
                drop(body);
                let request = handle.dispatch_message_frame(input, config.max_content_length, connection.clone(), now, owner.cloned(), admission.cloned());
                let result = if leased_ack {
                    // Leased ACKs are stop-and-wait. Do not hold the socket slot
                    // or keep routing to a closed transport during storage I/O.
                    // Cancellation drops only the observer, not an issued write.
                    tokio::select! {
                        biased;
                        result = request => result?,
                        frame = framed.next() => {
                            if frame.is_none() { return Ok(served); }
                            return Err(MessageConnectionFailure::peer("leased ACK pipelining", MezError::invalid_args("wait for delivery ACK reply")));
                        }
                    }
                } else { request.await? };
                if connection.agent_id != result.connection.agent_id {
                    offered_through = None;
                }
                *connection = result.connection;
                if negotiating && connection.agent_id.is_some() {
                    leased = true;
                }
                write_message_frame(framed.get_mut(), &result.output).await?;
                if leased && connection.agent_id.is_none() {
                    return Ok(served.saturating_add(1));
                }
                if let Some(sequence) = result.last_delivery_sequence {
                    offered_through = Some(offered_through.unwrap_or(0).max(sequence));
                }
                if !leased {
                    flush_async_message_fanout_for_connection(
                        &mut framed, handle, connection, &mut offered_through, now_ms(served), config.fanout_limit,
                    ).await?;
                }
                served = served.saturating_add(1);
            }
            _ = &mut delivery_wake, if connection.agent_id.is_some() => {
                delivery_wake.set(handle.wait_for_message_delivery());
                select_lease = true;
            }
            changed = lifecycle.changed() => {
                if changed.is_err() {
                    return Err(MezError::invalid_state("async message actor lifecycle unavailable").into());
                }
            }
        }
    }
}

/// Direct fixture adapter retaining detailed connection errors and existing
/// fixture registrations. Production listener cleanup is separate.
#[cfg(test)]
pub async fn serve_async_runtime_message_connection_loop<F>(
    stream: &mut UnixStream,
    handle: &AsyncRuntimeSessionHandle,
    connection: &mut MessageConnection,
    config: AsyncRuntimeMessageConnectionConfig,
    now_ms: impl FnMut(u64) -> u64,
    should_stop: F,
) -> Result<u64>
where
    F: FnMut(u64, RuntimeLifecycleState) -> bool,
{
    run_message_connection_loop(
        stream,
        handle,
        (connection, None),
        None,
        config,
        now_ms,
        should_stop,
    )
    .await
    .map_err(MessageConnectionFailure::into_error)
}

/// Sequential fixture listener; production uses bounded concurrent handling.
#[cfg(test)]
pub async fn serve_async_runtime_message_listener<F>(
    listener: &UnixListener,
    handle: &AsyncRuntimeSessionHandle,
    config: AsyncRuntimeMessageConnectionConfig,
    base_now_ms: u64,
    mut should_stop: F,
) -> Result<u64>
where
    F: FnMut(u64, RuntimeLifecycleState) -> bool,
{
    let mut served = 0u64;
    let mut lifecycle = handle.lifecycle_state_watcher();
    loop {
        let state = *lifecycle.borrow();
        if should_stop(served, state) {
            return Ok(served);
        }
        let (mut stream, _addr) = tokio::select! {
            accepted = listener.accept() => accepted?,
            changed = lifecycle.changed() => {
                if changed.is_err() {
                    return Ok(served);
                }
                continue;
            }
        };
        let mut connection = MessageConnection::default();
        serve_async_runtime_message_connection_loop(
            &mut stream,
            handle,
            &mut connection,
            config,
            |request_index| {
                base_now_ms
                    .saturating_add(served)
                    .saturating_add(request_index)
            },
            |_, state| should_stop(served, state),
        )
        .await?;
        served = served.saturating_add(1);
    }
}

/// Runs the bounded concurrent listener with continuous reaping and deterministic
/// final drain. Ordinary peer failures free capacity after identity/subscription
/// cleanup. Actor/cleanup/accept errors and JoinErrors still fail the listener.
pub async fn serve_async_runtime_message_listener_concurrent<F>(
    listener: &UnixListener,
    handle: &AsyncRuntimeSessionHandle,
    config: AsyncRuntimeMessageConnectionConfig,
    base_now_ms: u64,
    max_connections: u64,
    mut should_stop: F,
) -> Result<u64>
where
    F: FnMut(u64, RuntimeLifecycleState) -> bool,
{
    if max_connections == 0 {
        return Err(MezError::invalid_args(
            "async message listener max connections must be greater than zero",
        ));
    }
    let slots = LISTENER_BODY_BYTES
        .checked_div(config.max_content_length)
        .filter(|slots| *slots > 0)
        .ok_or_else(|| MezError::invalid_args("MMP frame limit must fit the listener body budget"))?
        .min(LISTENER_SLOTS);
    let admission = Arc::new(Semaphore::new(slots));
    let max_connections = max_connections.min(slots as u64);
    let mut accepted = 0u64;
    let mut peer_failures = 0u64;
    let mut tasks = JoinSet::new();
    let mut lifecycle = handle.lifecycle_state_watcher();
    // All sockets share the listener's elapsed-time origin. Neither idle time
    // nor a replacement socket may reset the age of an accepted envelope.
    let started_at = tokio::time::Instant::now();
    loop {
        let state = *lifecycle.borrow();
        if should_stop(accepted, state) {
            break;
        }
        let (mut stream, permit) = tokio::select! {
            accepted = async {
                let permit = admission.clone().acquire_owned().await
                    .map_err(|_| MezError::invalid_state("MMP listener admission closed"))?;
                let (stream, _) = listener.accept().await?;
                Ok::<_, MezError>((stream, Arc::new(permit)))
            }, if (tasks.len() as u64) < max_connections => accepted?,
            changed = lifecycle.changed() => {
                if changed.is_err() {
                    return Err(MezError::invalid_state("async message actor lifecycle unavailable"));
                }
                continue;
            }
            joined = tasks.join_next(), if !tasks.is_empty() => {
                let Some(joined) = joined else {
                    continue;
                };
                reap_message_connection(joined, &mut peer_failures)?;
                continue;
            }
        };
        let connection_handle = handle.clone();
        tasks.spawn(async move {
            let mut connection = MessageConnection::default();
            let (owner, identity) = tokio::sync::watch::channel(None);
            let mut lease = RawMessageConnectionLease {
                handle: connection_handle.clone(),
                identity,
                retired: false,
            };
            let result = Box::pin(run_message_connection_loop(
                &mut stream,
                &connection_handle,
                (&mut connection, Some(&owner)),
                Some(&permit),
                config,
                |_| {
                    base_now_ms.saturating_add(
                        u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX),
                    )
                },
                |_, state| {
                    matches!(
                        state,
                        RuntimeLifecycleState::Stopping
                            | RuntimeLifecycleState::Killed
                            | RuntimeLifecycleState::Failed
                    )
                },
            ))
            .await;
            drop(stream);
            // Cleanup ingress failure cannot be hidden by a peer error.
            lease.retire().await?;
            result
        });
        accepted = accepted.saturating_add(1);
    }
    while let Some(joined) = tasks.join_next().await {
        reap_message_connection(joined, &mut peer_failures)?;
    }
    Ok(accepted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn nonreading_socket_does_not_block_an_independent_write() {
        use tokio::io::AsyncReadExt;

        let (mut slow_peer, mut slow_socket) = UnixStream::pair().unwrap();
        let (mut healthy_peer, mut healthy_socket) = UnixStream::pair().unwrap();
        let oversized_fixture = vec![b'x'; 4 * 1024 * 1024];
        let mut slow = std::pin::pin!(write_message_frame(&mut slow_socket, &oversized_fixture));
        // Observe real write progress, then stop reading before the frame is
        // complete. Initial readiness alone is not evidence of a partial write.
        tokio::select! {
            result = &mut slow => panic!("write finished before the peer stalled: {}", result.is_ok()),
            byte = slow_peer.read_u8() => assert_eq!(byte.unwrap(), b'x'),
        }

        let (write, read) = tokio::join!(write_message_frame(&mut healthy_socket, b"ok"), async {
            let mut received = [0; 2];
            healthy_peer.read_exact(&mut received).await.unwrap();
            received
        });
        assert!(write.is_ok());
        assert_eq!(&read, b"ok");
        assert!(matches!(
            slow.await,
            Err(MessageConnectionFailure::Peer("write timeout", _))
        ));
    }

    /// The same Io/InvalidState/InvalidArgs errors can arise at different
    /// boundaries. Only the typed peer origin is contained, including in final
    /// drain; critical errors retain their detail and never increment peer counts.
    #[tokio::test]
    async fn message_reaping_preserves_typed_origin_not_error_kind() {
        let mut failures = 0;
        for error in [
            MezError::invalid_state("shared corruption"),
            MezError::invalid_args("actor admission failed"),
            std::io::Error::other("audit unavailable").into(),
        ] {
            let expected = error.message().to_string();
            let mut tasks = JoinSet::new();
            tasks.spawn(async move { Err(MessageConnectionFailure::Critical(error)) });
            let error = reap_message_connection(tasks.join_next().await.unwrap(), &mut failures)
                .unwrap_err();
            assert_eq!(error.message(), expected);
            assert_eq!(failures, 0);
        }
        let mut tasks = JoinSet::new();
        tasks.spawn(async {
            Err(MessageConnectionFailure::peer(
                "read",
                MezError::invalid_state("untrusted private text"),
            ))
        });
        reap_message_connection(tasks.join_next().await.unwrap(), &mut failures).unwrap();
        assert_eq!(failures, 1);
        failures = u64::MAX;
        reap_message_connection(
            Ok(Err(MessageConnectionFailure::peer(
                "write",
                std::io::Error::other("peer text").into(),
            ))),
            &mut failures,
        )
        .unwrap();
        assert_eq!(failures, u64::MAX);
    }

    /// Task panics remain JoinErrors under the existing listener policy. This
    /// ordinary Result isolation change must not introduce a panic containment
    /// policy or disguise a failed connection task as an ordinary peer closure.
    #[tokio::test]
    async fn message_reaping_keeps_join_errors_critical() {
        let mut tasks = JoinSet::new();
        tasks.spawn(async {
            panic!("intentional message task policy control");
            #[allow(unreachable_code)]
            Ok(0)
        });
        let mut failures = 0;
        let error =
            reap_message_connection(tasks.join_next().await.unwrap(), &mut failures).unwrap_err();
        assert!(error.message().contains("connection task failed"));
        assert_eq!(failures, 0);
    }
}
