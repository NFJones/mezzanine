//! One bounded classic Copilot frame. The actor owns the slot and reply while
//! a blocking worker reobserves the native writer and selected destination.

use super::*;
use crate::runtime::{ClassicObservation, ClassicObservationWork};

type PreparedClassic = Result<(ClassicObservation, ClassicObservationWork)>;

impl AsyncRuntimeSessionActor {
    pub(super) fn prepare_copilot_classic_input(
        &mut self,
        input: &[u8],
        max_content_length: usize,
        connection: &ControlConnectionState,
    ) -> Option<(String, usize, PreparedClassic)> {
        let (body, consumed) = decode_control_frame(input, max_content_length).ok()?;
        let request = crate::control::parse_json_rpc_request(&body).ok()?;
        if !crate::runtime::RuntimeSessionService::handles_copilot_paired_observation(
            &request.method,
        ) {
            return None;
        }
        let prepared = if consumed != input.len() || body.len() > 8192 {
            Err(MezError::invalid_args(
                "Copilot classic callback requires one bounded control frame",
            ))
        } else {
            self.service
                .prepare_copilot_classic_observation(&request, connection)
        };
        Some((request.id, consumed, prepared))
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "original control framing and reply custody"
    )]
    pub(super) fn dispatch_copilot_classic(
        &self,
        id: String,
        prepared: PreparedClassic,
        connection: ControlConnectionState,
        output_prefix: Vec<u8>,
        consumed: usize,
        reply: oneshot::Sender<Result<AsyncControlInputResult>>,
    ) {
        let (observation, work) = match prepared {
            Ok(work) => work,
            Err(error) => {
                let body =
                    crate::runtime::runtime_json_rpc_error(&id, error.kind(), error.message());
                reply_classic(body, connection, output_prefix, consumed, reply);
                return;
            }
        };
        let sender = self.sender.clone();
        tokio::spawn(async move {
            // Keep the slot even if the requester's socket closes or the
            // cooperative deadline expires before the native reads return.
            let result = tokio::task::spawn_blocking(move || work.execute())
                .await
                .map_err(|_| MezError::invalid_state("Copilot classic worker failed"))
                .and_then(|result| result);
            let _ = sender
                .send(AsyncRuntimeRequestEnvelope::new(
                    AsyncRuntimeRequest::CompleteCopilotClassicObservation {
                        observation,
                        result,
                        connection,
                        output_prefix,
                        consumed,
                        reply,
                    },
                ))
                .await;
        });
    }
}

pub(super) fn reply_classic(
    body: String,
    connection: ControlConnectionState,
    mut output_prefix: Vec<u8>,
    consumed: usize,
    reply: oneshot::Sender<Result<AsyncControlInputResult>>,
) {
    output_prefix.extend_from_slice(&encode_control_body(&body));
    let _ = reply.send(Ok(AsyncControlInputResult {
        output: output_prefix,
        consumed,
        connection,
        connection_cleanup: None,
        terminal_lifecycle_flush: None,
    }));
}
