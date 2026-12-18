//! Same-daemon MMP delivery leases. The actor holds only attachment metadata;
//! the existing MessageService owns every recipient slot, offer and ACK.
//! A socket is a fresh, receive-only observation, never the stable recipient.

use super::{
    AgentId, AsyncRuntimeSessionActor, MezError, Result, message_custody::RawMessageContinuation,
};
use crate::protocol::message::{decode_mmp_frame, encode_mmp_body};
use mez_agent::messaging::{
    AgentPresenceStatus, MessageError, MessageErrorKind, MessageSenderRegistration,
    mmp_acknowledgement_request_sequence, mmp_storage_error_response,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::Duration;
use tokio::time::Instant;

const DETACH: Duration = Duration::from_secs(30);
const MAX_LEASES: usize = 128;

struct Lease {
    registration: MessageSenderRegistration,
    socket: Option<AgentId>,
    capability_hash: [u8; 32],
    // A lost welcome must not strand the client. Only the credential actually
    // used to attach remains usable, only until its original detach deadline.
    handoff: Option<([u8; 32], Instant)>,
    generation: u64,
    detached_until: Option<Instant>,
}

#[derive(Default)]
pub(in crate::host::async_runtime) struct DeliveryLeases(Vec<Lease>, Option<(Instant, u8)>);

impl std::fmt::Debug for DeliveryLeases {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeliveryLeases")
            .field("count", &self.0.len())
            .finish()
    }
}

impl DeliveryLeases {
    fn attached(&self, socket: &AgentId) -> Option<usize> {
        self.0
            .iter()
            .position(|lease| lease.socket.as_ref() == Some(socket))
    }

    pub(super) fn recipient(&self, socket: &AgentId) -> AgentId {
        self.attached(socket).map_or_else(
            || socket.clone(),
            |i| self.0[i].registration.agent_id().clone(),
        )
    }

    /// Registration survives a handoff, but an in-flight socket read must not.
    pub(super) fn generation(&self, recipient: &AgentId) -> Option<u64> {
        self.0
            .iter()
            .find(|lease| lease.socket.is_some() && lease.registration.agent_id() == recipient)
            .map(|lease| lease.generation)
    }
}

pub(super) enum Route {
    Ordinary,
    Ledger(Vec<u8>),
    Reply(Vec<u8>),
}

fn reject(error: MessageError) -> Route {
    Route::Reply(encode_mmp_body(&mmp_storage_error_response(&error)))
}

fn unavailable() -> Route {
    reject(MessageError::forbidden("delivery lease unavailable"))
}

fn invalid() -> Route {
    reject(MessageError::invalid_args("invalid delivery lease request"))
}

/// Deserialize from the original body, not a flattened JSON map: duplicate
/// keys must fail before either principal verification or attachment.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct LeaseHello {
    protocol: String,
    #[serde(rename = "type")]
    kind: String,
    delivery_lease: LeaseOptions,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct LeaseOptions {
    version: u64,
    #[serde(default)]
    resume: Option<String>,
}

fn parse_hello(body: &str) -> Option<LeaseOptions> {
    let hello: LeaseHello = serde_json::from_str(body).ok()?;
    (hello.protocol == "mmp/1" && hello.kind == "hello" && hello.delivery_lease.version == 1)
        .then_some(hello.delivery_lease)
}

pub(in crate::host::async_runtime) fn negotiating(body: &str) -> bool {
    parse_hello(body).is_some()
}

impl AsyncRuntimeSessionActor {
    /// Resolve only authenticated listener requests. V1 is scoped to this
    /// actor, the listener's verified daemon UID and unscoped raw recipients.
    /// Neither a supplied AgentId nor an ordinary hello can claim a lease.
    pub(super) fn route_delivery_lease(
        &mut self,
        input: &[u8],
        limit: usize,
        raw: &mut RawMessageContinuation,
    ) -> Result<Route> {
        let socket = raw.connection.agent_id.as_ref();
        let attached = socket.and_then(|id| self.message_state.leases.attached(id));
        let (body, _) = decode_mmp_frame(input, limit)?;
        let Ok(value) = serde_json::from_str::<Value>(&body) else {
            return Ok(if attached.is_some() {
                invalid()
            } else {
                Route::Ordinary
            });
        };
        let kind = value
            .get("type")
            .or_else(|| value.get("message_type"))
            .and_then(Value::as_str);
        if attached.is_none() && (kind != Some("hello") || value.get("delivery_lease").is_none()) {
            return Ok(Route::Ordinary);
        }
        self.service.require_live()?;
        if raw.owner.is_none()
            || value["protocol"] != "mmp/1"
            || value.get("message_type").is_some()
        {
            return Ok(invalid());
        }
        if let Some(i) = attached {
            if raw.reply.is_closed() {
                return Ok(unavailable());
            }
            let lease = &self.message_state.leases.0[i];
            let recipient = lease.registration.agent_id();
            if !self
                .service
                .message_service()
                .sender_registration_is_current(&lease.registration)
                || raw
                    .connection
                    .delivery_cursor
                    .as_ref()
                    .is_none_or(|cursor| &cursor.recipient != recipient)
                || value.get("delivery_lease").is_some()
            {
                return Ok(unavailable());
            }
            let frame = match kind {
                Some("delivery/confirm")
                    if value.as_object().is_some_and(|o| o.len() == 3)
                        && value["generation"].as_u64() == Some(lease.generation) =>
                {
                    self.message_state.leases.0[i].handoff = None;
                    return Ok(Route::Reply(encode_mmp_body(
                        r#"{"protocol":"mmp/1","type":"confirmed"}"#,
                    )));
                }
                Some("delivery/release") if value.as_object().is_some_and(|o| o.len() == 2) => {
                    if self
                        .service
                        .message_service()
                        .delivery_ack_pending(recipient)
                    {
                        return Ok(unavailable());
                    }
                    self.end_delivery_lease(i)?;
                    raw.connection = Default::default();
                    return Ok(Route::Reply(encode_mmp_body(
                        r#"{"protocol":"mmp/1","type":"released"}"#,
                    )));
                }
                Some("ack") => {
                    // The socket checked the written prefix with the same parser.
                    // Do not widen it by accepting a different JSON interpretation.
                    let Ok(Some(seq)) = mmp_acknowledgement_request_sequence(&body) else {
                        return Ok(invalid());
                    };
                    if value.as_object().is_none_or(|o| o.len() != 3)
                        || value
                            .get("sequence")
                            .or_else(|| value.get("last_sequence"))
                            .and_then(Value::as_u64)
                            != Some(seq)
                    {
                        return Ok(invalid());
                    }
                    json!({"protocol":"mmp/1","type":"ack","sequence":seq})
                }
                Some("transport/receive" | "mmp.receive") => {
                    let n = match value.get("limit") {
                        None => 100,
                        Some(n) => match n.as_u64() {
                            Some(n) => n.min(100),
                            None => return Ok(invalid()),
                        },
                    };
                    json!({"protocol":"mmp/1","type":"transport/receive","limit":n})
                }
                _ => return Ok(invalid()),
            };
            raw.delivery_socket = raw.connection.agent_id.replace(recipient.clone());
            return Ok(Route::Ledger(encode_mmp_body(&frame.to_string())));
        }
        let Some(options) = parse_hello(&body) else {
            return Ok(invalid());
        };
        if socket.is_some()
            || value["delivery_lease"]
                .get("resume")
                .is_some_and(Value::is_null)
        {
            return Ok(invalid());
        }
        let mut handoff = None;
        let prior = if let Some(token) = options.resume {
            if token.len() != 64 {
                return Ok(unavailable());
            }
            let digest: [u8; 32] = Sha256::digest(token.as_bytes()).into();
            let now = Instant::now();
            let Some((i, deadline)) =
                self.message_state
                    .leases
                    .0
                    .iter()
                    .enumerate()
                    .find_map(|(i, lease)| {
                        let until = lease.detached_until.filter(|until| *until > now)?;
                        if lease.capability_hash == digest {
                            return Some((i, until));
                        }
                        let (old, deadline) = lease.handoff?;
                        (old == digest && deadline > now).then_some((i, deadline.min(until)))
                    })
            else {
                return Ok(unavailable());
            };
            handoff = Some((digest, deadline));
            let lease = &self.message_state.leases.0[i];
            let service = self.service.message_service();
            if !service.sender_registration_is_current(&lease.registration)
                || service.delivery_ack_pending(lease.registration.agent_id())
                || lease.generation == u64::MAX
            {
                return Ok(unavailable());
            }
            Some(i)
        } else {
            // At most one expired endpoint may remain solely for an issued
            // ledger ACK. It no longer consumes an admission slot.
            let now = Instant::now();
            let live = self
                .message_state
                .leases
                .0
                .iter()
                .filter(|lease| lease.detached_until.is_none_or(|until| until > now))
                .count();
            if live >= MAX_LEASES || self.message_state.leases.0.len() > MAX_LEASES {
                return Ok(reject(MessageError::new(
                    MessageErrorKind::Capacity,
                    "delivery lease capacity exhausted",
                )));
            }
            None
        };
        // Keep ordinary registration validation and audit, never pass the
        // capability to dispatch. The entire attachment is one actor turn.
        let hello = encode_mmp_body(r#"{"protocol":"mmp/1","type":"hello"}"#);
        let (output, _, _) =
            self.service
                .handle_message_input(&hello, limit, &mut raw.connection, raw.now_ms)?;
        let Some(socket) = raw.connection.agent_id.clone() else {
            return Ok(Route::Reply(output));
        };
        let (body, _) = decode_mmp_frame(&output, output.len())?;
        let mut welcome: Value = serde_json::from_str(&body)
            .map_err(|_| MezError::invalid_state("invalid internal MMP welcome"))?;
        let registry = &mut self.message_state.leases.0;
        let (registration, cursor) = self
            .service
            .message_service_mut()
            .attach_delivery_transport(
                &socket,
                prior.map(|i| &registry[i].registration),
                raw.now_ms,
            )?;
        let generation = prior.map_or(1, |i| registry[i].generation + 1);
        let token = format!(
            "{:032x}{:032x}",
            rand::random::<u128>(),
            rand::random::<u128>()
        );
        welcome["delivery_lease"] = json!({"version":1,"recipient":registration.agent_id().as_str(),"generation":generation,"capability":token,"timeout_ms":DETACH.as_millis(),"last_sequence":cursor.last_sequence});
        raw.connection.delivery_cursor = Some(cursor);
        let lease = Lease {
            registration,
            socket: Some(socket),
            capability_hash: Sha256::digest(token.as_bytes()).into(),
            handoff,
            generation,
            detached_until: None,
        };
        if let Some(i) = prior {
            registry[i] = lease;
        } else {
            registry.push(lease);
        }
        Ok(Route::Reply(encode_mmp_body(&welcome.to_string())))
    }

    pub(super) fn detach_delivery_lease(&mut self, socket: &AgentId) -> Result<()> {
        let Some(i) = self.message_state.leases.attached(socket) else {
            return Ok(());
        };
        let lease = &mut self.message_state.leases.0[i];
        let service = self.service.message_service_mut();
        if !service.sender_registration_is_current(&lease.registration) {
            return Err(MezError::invalid_state("delivery lease owner changed"));
        }
        service.update_presence(
            lease.registration.agent_id(),
            AgentPresenceStatus::Offline,
            super::coalesce::async_runtime_current_unix_millis(),
        )?;
        lease.socket = None;
        lease.detached_until = Some(Instant::now() + DETACH);
        Ok(())
    }

    fn end_delivery_lease(&mut self, i: usize) -> Result<()> {
        let lease = &self.message_state.leases.0[i];
        let service = self.service.message_service_mut();
        if !service.sender_registration_is_current(&lease.registration)
            || service.delivery_ack_pending(lease.registration.agent_id())
        {
            return Err(MezError::invalid_state(
                "delivery lease retirement not settled",
            ));
        }
        service.retire_fresh_observational_identity(lease.registration.agent_id())?;
        self.message_state.leases.0.swap_remove(i);
        Ok(())
    }

    pub(super) fn end_delivery_leases(&mut self) -> Result<()> {
        let mut result = Ok(());
        for i in (0..self.message_state.leases.0.len()).rev() {
            result = result.and(self.end_delivery_lease(i));
        }
        result
    }

    /// One monotonic deadline for the bounded registry. Pending storage ACKs
    /// already have their own wake; do not poll them on a zero-delay timer.
    pub(super) fn poll_delivery_leases(&mut self) -> Option<Instant> {
        let now = Instant::now();
        let mut next = None;
        let mut retired = false;
        for i in (0..self.message_state.leases.0.len()).rev() {
            let lease = &self.message_state.leases.0[i];
            let Some(until) = lease.detached_until else {
                continue;
            };
            if until > now {
                next = Some(until.min(next.unwrap_or(until)));
                continue;
            }
            if self
                .service
                .message_service()
                .delivery_ack_pending(lease.registration.agent_id())
            {
                continue;
            }
            // An ownership violation cannot be repaired by retrying retirement
            // against another registration. Keep it fenced for shutdown reporting.
            if self.end_delivery_lease(i).is_ok() {
                retired = true;
            }
        }
        if retired {
            self.notify_message_delivery();
            self.message_state.leases.1 = Some((now, 0));
        }
        if let Some((at, attempt)) = self.message_state.leases.1
            && at <= now
        {
            self.message_state.leases.1 = None;
            if self
                .queue_peer_message_delivery_timer_if_needed(
                    super::coalesce::async_runtime_current_unix_millis(),
                )
                .is_err()
            {
                if attempt < 3 {
                    self.message_state.leases.1 =
                        Some((now + Duration::from_millis(100 << attempt), attempt + 1));
                } else {
                    eprintln!("mez: MMP retirement maintenance deferred until next delivery wake");
                }
            }
        }
        if let Some((retry, _)) = self.message_state.leases.1 {
            next = Some(retry.min(next.unwrap_or(retry)));
        }
        next
    }
}
