//! Bounded streaming say progress forwarding.
//!
//! The provider driver latches the first decoder error while forwarding only
//! source-event MAAP fragments in order, splitting oversized deltas at UTF-8
//! boundaries so lifecycle barriers keep their place.

use std::future::Future;
use std::pin::Pin;

/// Largest text chunk the runtime accepts in one streaming say event.
pub const STREAMING_SAY_TEXT_CHUNK_LIMIT_BYTES: usize = 16 * 1024;

/// Returns one MAAP-bearing text or native-argument fragment from an SSE event.
fn provider_maap_stream_fragment(event: &mez_agent::SseEvent) -> Option<String> {
    let value = serde_json::from_str::<serde_json::Value>(event.data.trim()).ok()?;
    value
        .get("delta")
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            value
                .pointer("/delta/content")
                .and_then(serde_json::Value::as_str)
        })
        .or_else(|| {
            value
                .pointer("/delta/partial_json")
                .and_then(serde_json::Value::as_str)
        })
        .or_else(|| {
            value
                .pointer("/choices/0/delta/content")
                .and_then(serde_json::Value::as_str)
        })
        .or_else(|| {
            value
                .pointer("/choices/0/delta/tool_calls/0/function/arguments")
                .and_then(serde_json::Value::as_str)
        })
        .filter(|fragment| !fragment.is_empty())
        .map(str::to_string)
}

/// Splits oversized text deltas at UTF-8 boundaries while preserving barriers.
fn bounded_streaming_say_events(
    events: Vec<mez_agent::StreamingSayEvent>,
) -> Vec<mez_agent::StreamingSayEvent> {
    let mut bounded = Vec::new();
    for event in events {
        let (text, rebuild): (String, Box<dyn Fn(String) -> mez_agent::StreamingSayEvent>) =
            match event {
                mez_agent::StreamingSayEvent::RationaleTextDelta { text } => (
                    text,
                    Box::new(|text| mez_agent::StreamingSayEvent::RationaleTextDelta { text }),
                ),
                mez_agent::StreamingSayEvent::TextDelta { action_index, text } => (
                    text,
                    Box::new(move |text| mez_agent::StreamingSayEvent::TextDelta {
                        action_index,
                        text,
                    }),
                ),
                mez_agent::StreamingSayEvent::MessagePayloadDelta { action_index, text } => (
                    text,
                    Box::new(
                        move |text| mez_agent::StreamingSayEvent::MessagePayloadDelta {
                            action_index,
                            text,
                        },
                    ),
                ),
                mez_agent::StreamingSayEvent::ShellCommandTextDelta { action_index, text } => (
                    text,
                    Box::new(
                        move |text| mez_agent::StreamingSayEvent::ShellCommandTextDelta {
                            action_index,
                            text,
                        },
                    ),
                ),
                mez_agent::StreamingSayEvent::ShellCommandSummaryTextDelta {
                    action_index,
                    text,
                } => (
                    text,
                    Box::new(move |text| {
                        mez_agent::StreamingSayEvent::ShellCommandSummaryTextDelta {
                            action_index,
                            text,
                        }
                    }),
                ),
                event => {
                    bounded.push(event);
                    continue;
                }
            };
        if text.is_empty() {
            continue;
        };
        let mut start = 0usize;
        while start < text.len() {
            let mut end = start
                .saturating_add(STREAMING_SAY_TEXT_CHUNK_LIMIT_BYTES)
                .min(text.len());
            while end > start && !text.is_char_boundary(end) {
                end -= 1;
            }
            if end == start {
                let Some(character) = text[start..].chars().next() else {
                    break;
                };
                end = start.saturating_add(character.len_utf8());
            }
            bounded.push(rebuild(text[start..end].to_string()));
            start = end;
        }
    }
    bounded
}

/// Latches the first dialect decoder error while forwarding only the source
/// event's MAAP fragments in order. The event that fails decoding can still
/// contain a usable fragment; subsequent progress is suppressed, but received
/// events still reach the decoder so later usage evidence is not discarded.
/// The first error remains authoritative: later output cannot restore success.
/// Completion, HTTP errors and retries remain owned by each adapter.
pub struct SseProgressForwarder<E> {
    error: Option<E>,
    extractor: mez_agent::StreamingSayExtractor,
}

impl<E> Default for SseProgressForwarder<E> {
    fn default() -> Self {
        Self {
            error: None,
            extractor: mez_agent::StreamingSayExtractor::default(),
        }
    }
}

impl<E> SseProgressForwarder<E> {
    /// Returns the first latched decoder error, taking it out of the forwarder.
    pub fn take_error(&mut self) -> Option<E> {
        self.error.take()
    }

    /// Applies one dialect event and returns its ordered, bounded progress
    /// delivery future without holding a decoder borrow across the send.
    pub fn on_event(
        &mut self,
        event: &mez_agent::SseEvent,
        decode: impl FnOnce(&mez_agent::SseEvent) -> std::result::Result<Option<String>, E>,
        progress: Option<tokio::sync::mpsc::Sender<mez_agent::StreamingSayEvent>>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        let mut events = Vec::new();
        let forward_progress = self.error.is_none();
        if let Err(error) = decode(event)
            && self.error.is_none()
        {
            self.error = Some(error);
        }
        if forward_progress && let Some(fragment) = provider_maap_stream_fragment(event) {
            events = bounded_streaming_say_events(self.extractor.push_delta(&fragment));
        }
        Box::pin(async move {
            let Some(progress) = progress else {
                return;
            };
            for event in events {
                if progress.send(event).await.is_err() {
                    break;
                }
            }
        })
    }
}

#[cfg(test)]
mod streaming_say_progress_tests {
    use super::*;

    /// Verifies oversized deltas are split losslessly without cutting a
    /// multi-byte scalar or moving lifecycle barriers around the text.
    #[test]
    fn bounded_streaming_say_events_preserve_utf8_and_order() {
        let source = format!(
            "{}😀{}",
            "a".repeat(STREAMING_SAY_TEXT_CHUNK_LIMIT_BYTES - 1),
            "b".repeat(STREAMING_SAY_TEXT_CHUNK_LIMIT_BYTES)
        );
        let events = bounded_streaming_say_events(vec![
            mez_agent::StreamingSayEvent::TextDelta {
                action_index: 3,
                text: source.clone(),
            },
            mez_agent::StreamingSayEvent::TextComplete { action_index: 3 },
            mez_agent::StreamingSayEvent::ActionComplete { action_index: 3 },
        ]);

        assert!(events.len() >= 3, "events={events:?}");
        assert!(events[..events.len() - 2].iter().all(|event| matches!(
            event,
            mez_agent::StreamingSayEvent::TextDelta { text, .. }
                if text.len() <= STREAMING_SAY_TEXT_CHUNK_LIMIT_BYTES
        )));
        assert!(matches!(
            &events[events.len() - 2..],
            [
                mez_agent::StreamingSayEvent::TextComplete { action_index: 3 },
                mez_agent::StreamingSayEvent::ActionComplete { action_index: 3 }
            ]
        ));
        let reconstructed = events
            .iter()
            .filter_map(|event| match event {
                mez_agent::StreamingSayEvent::TextDelta { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert_eq!(reconstructed, source);
    }

    /// The first decoder failure still forwards its own parseable fragment,
    /// while later events update decoder evidence but emit no more progress.
    #[tokio::test]
    async fn sse_forwarder_latches_first_error_after_forwarding_its_event() {
        let mut forwarder = SseProgressForwarder::<&str>::default();
        let (sender, mut receiver) = tokio::sync::mpsc::channel(32);
        let event = mez_agent::SseEvent {
            name: None,
            data: serde_json::json!({"delta": "{\"rationale\":\"first\",\"actions\":[]}"})
                .to_string(),
        };
        forwarder
            .on_event(&event, |_| Err("first failure"), Some(sender.clone()))
            .await;
        let first_events = std::iter::from_fn(|| receiver.try_recv().ok()).collect::<Vec<_>>();
        assert!(
            !first_events.is_empty(),
            "failing event still forwards progress"
        );
        let mut decoded_later = false;
        forwarder
            .on_event(
                &event,
                |_| {
                    decoded_later = true;
                    Err("later failure")
                },
                Some(sender.clone()),
            )
            .await;
        assert!(decoded_later);
        assert_eq!(forwarder.take_error(), Some("first failure"));
        assert!(receiver.try_recv().is_err());
        drop(receiver);
        let mut fresh = SseProgressForwarder::<&str>::default();
        fresh.on_event(&event, |_| Ok(None), Some(sender)).await;
        assert!(fresh.take_error().is_none());
    }
}
