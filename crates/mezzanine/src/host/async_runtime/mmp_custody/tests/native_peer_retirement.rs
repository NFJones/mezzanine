//! Canonical peer protection follows the actual native ACK/handoff owner.
//!
//! These tests use real acceptance, canonical persistence and exact-slot ACKs.
//! Checkpoint/selection assertions observe their resulting context, not invented
//! completion evidence or an unconditional clearing of pending peer metadata.

use super::*;
use mez_agent::{
    AgentContext, ContextEventSequence, ContextSourceKind, ReplayCompactionPreparation,
    ReplayConversationId, ReplayEpochContext, ReplayHeadPublication, ReplayTailPolicy,
};

/// Install the genuine initial replay owner before accepting any peer source.
pub(super) fn enable_replay(
    actor: &mut crate::host::async_runtime::AsyncRuntimeSessionActor,
    turn: &mez_agent::AgentTurnRecord,
) {
    let context = actor.service.agent_turn_contexts()[&turn.turn_id].clone();
    if !context.has_replay_owner() {
        let owner = ReplayEpochContext::new(
            ReplayConversationId::new(&turn.conversation_id).unwrap(),
            context,
        )
        .unwrap();
        actor
            .service
            .agent_turn_contexts_mut()
            .insert(turn.turn_id.clone(), owner.into_owned_context());
    }
}

/// Borrow only the original delivered occurrence, without inspecting mail text.
fn peer_sequence(
    actor: &crate::host::async_runtime::AsyncRuntimeSessionActor,
    turn: &mez_agent::AgentTurnRecord,
) -> ContextEventSequence {
    actor.service.agent_turn_contexts()[&turn.turn_id]
        .chronology()
        .iter()
        .find(|event| event.block().source == ContextSourceKind::PeerMessage)
        .unwrap()
        .sequence()
}

/// A cold checkpoint preserves eligibility, but supplies no live ACK authority.
fn restored_owner(
    actor: &crate::host::async_runtime::AsyncRuntimeSessionActor,
    turn: &mez_agent::AgentTurnRecord,
) -> ReplayEpochContext {
    let conversation = ReplayConversationId::new(&turn.conversation_id).unwrap();
    let live = ReplayEpochContext::from_owned_context(
        conversation.clone(),
        actor.service.agent_turn_contexts()[&turn.turn_id].clone(),
    )
    .unwrap();
    ReplayEpochContext::from_checkpoint(
        conversation,
        live.checkpoint().unwrap(),
        AgentContext::new(vec![mez_agent::ContextBlock::stable_instruction(
            ContextSourceKind::System,
            "current policy",
            "actual current stable policy",
        )])
        .unwrap(),
    )
    .unwrap()
}

/// An ordinary peer was previously pinned forever after successful delivery.
/// Before ACK its original source must survive a checkpoint; after handoff that
/// same occurrence must become selectable and stay absent after compaction.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_peer_retirement_after_ack_is_compactable_and_survives_checkpoint() {
    let fixture = Fixture::new(true);
    let (_, mut actor, recipient, turn) = native_receive::scene(&fixture).await;
    enable_replay(&mut actor, &turn);
    native_receive::accept(&mut actor, &recipient, &turn, "ordinary-peer-retirement").await;
    for _ in 0..2 {
        actor.poll_message_custody_for_tests();
        assert_eq!(
            actor.observe_message_custody_for_tests().await.unwrap(),
            CustodyWorkerStatus::NativeInputAwaitingAdoption
        );
        let peer = peer_sequence(&actor, &turn);
        assert!(
            restored_owner(&actor, &turn)
                .context()
                .peer_message_is_pending(peer)
        );
    }
    let peer = peer_sequence(&actor, &turn);
    actor.poll_message_custody_for_tests();
    assert_eq!(
        actor.observe_message_custody_for_tests().await.unwrap(),
        CustodyWorkerStatus::AcknowledgementAwaitingAdoption
    );
    assert!(!actor.service.has_pending_native_input());
    let mut restored = restored_owner(&actor, &turn);
    assert!(
        restored
            .context()
            .chronology()
            .iter()
            .any(|event| event.sequence() == peer)
    );
    assert!(
        !restored.context().peer_message_is_pending(peer),
        "successful ordinary native handoff must retire its canonical peer pin"
    );
    let ReplayCompactionPreparation::Ready(plan) = restored
        .prepare_compaction(ReplayTailPolicy::new(500_000, 0).unwrap())
        .unwrap()
    else {
        panic!("delivered peer should supply genuine compaction work");
    };
    assert!(
        plan.summary_input()
            .iter()
            .any(|event| event.sequence() == peer)
    );
    restored
        .publish_compaction(
            plan,
            ReplayHeadPublication::Summary("delivered peer summary".into()),
        )
        .unwrap();
    let reopened = ReplayEpochContext::from_checkpoint(
        ReplayConversationId::new(&turn.conversation_id).unwrap(),
        restored.checkpoint().unwrap(),
        AgentContext::new(vec![mez_agent::ContextBlock::stable_instruction(
            ContextSourceKind::System,
            "current policy",
            "actual current stable policy",
        )])
        .unwrap(),
    )
    .unwrap();
    assert!(
        !reopened
            .context()
            .chronology()
            .iter()
            .any(|event| event.sequence() == peer)
    );
    assert!(!reopened.context().peer_message_is_pending(peer));
}

/// A genuine tracked response has a second owner after ordinary native ACK.
/// Native retirement must not consume that owner's source or selection rights.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_peer_retirement_preserves_tracked_reply_protection() {
    let fixture = Fixture::new(true);
    let (_, mut actor, _, turn, _) = native_receive::request_reply_scene(&fixture).await;
    enable_replay(&mut actor, &turn);
    for expected in [
        CustodyWorkerStatus::NativeInputAwaitingAdoption,
        CustodyWorkerStatus::NativeInputAwaitingAdoption,
        CustodyWorkerStatus::AcknowledgementAwaitingAdoption,
    ] {
        actor.poll_message_custody_for_tests();
        assert_eq!(
            actor.observe_message_custody_for_tests().await.unwrap(),
            expected
        );
    }
    assert!(!actor.service.has_pending_native_input());
    let peer = peer_sequence(&actor, &turn);
    assert!(
        restored_owner(&actor, &turn)
            .context()
            .peer_message_is_pending(peer)
    );
    assert_eq!(actor.service.tracked_message_request_usage().0.0, 1);
}

/// Equal sequence, label and bytes do not identify the original occurrence.
/// A substituted live event keeps its pin and the ACKed continuation remains
/// retryable, without rewriting input/ACK or blocking unrelated root ingress.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_peer_retirement_refuses_substituted_occurrence_and_recovers_locally() {
    let fixture = Fixture::new(true);
    let (_, mut actor, recipient, turn) = native_receive::scene(&fixture).await;
    enable_replay(&mut actor, &turn);
    let before = actor.service.agent_turn_contexts()[&turn.turn_id].clone();
    native_receive::accept(&mut actor, &recipient, &turn, "peer-occurrence-fence").await;
    for _ in 0..2 {
        actor.poll_message_custody_for_tests();
        assert_eq!(
            actor.observe_message_custody_for_tests().await.unwrap(),
            CustodyWorkerStatus::NativeInputAwaitingAdoption
        );
    }
    let original = actor.service.agent_turn_contexts()[&turn.turn_id].clone();
    let peer = peer_sequence(&actor, &turn);
    let event = original
        .chronology()
        .iter()
        .find(|e| e.sequence() == peer)
        .unwrap();
    let mut replacement = before;
    let substituted = replacement
        .append_peer_message_event(event.block().label.clone(), event.block().content.clone())
        .unwrap();
    assert_eq!(substituted, peer);
    assert_ne!(
        replacement.chronology().last().unwrap().record(),
        event.record()
    );
    actor
        .service
        .agent_turn_contexts_mut()
        .insert(turn.turn_id.clone(), replacement);
    actor.poll_message_custody_for_tests();
    assert_eq!(
        actor.observe_message_custody_for_tests().await.unwrap(),
        CustodyWorkerStatus::AcknowledgementAwaitingAdoption
    );
    assert!(actor.service.has_pending_native_input());
    assert!(actor.service.agent_turn_contexts()[&turn.turn_id].peer_message_is_pending(peer));
    assert!(actor.service.pending_native_input_ack().is_none());
    let writes = fixture.probe.attempts.load(Ordering::SeqCst);
    actor
        .service
        .agent_turn_contexts_mut()
        .insert(turn.turn_id.clone(), original);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    actor.poll_message_custody_for_tests();
    assert!(!actor.service.has_pending_native_input());
    assert!(
        !restored_owner(&actor, &turn)
            .context()
            .peer_message_is_pending(peer)
    );
    assert_eq!(fixture.probe.attempts.load(Ordering::SeqCst), writes);
}

/// Real native receive and ACK feed ordinary interrupted bookkeeping. A later
/// history reader must receive a qualified release, not merely a manually
/// captured checkpoint of the live body.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_peer_retirement_is_exported_by_real_interrupted_bookkeeping() {
    assert_interrupted_peer_bookkeeping(true).await;
}

/// Imported peers without a qualified origin must keep their replay protection
/// without stopping the actor or preventing the rest of the turn from saving.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_peer_retirement_without_origin_does_not_stop_bookkeeping() {
    assert_interrupted_peer_bookkeeping(false).await;
}

async fn assert_interrupted_peer_bookkeeping(retain_origin: bool) {
    let fixture = Fixture::new(true);
    let (handle, mut actor, recipient, turn) = native_receive::scene(&fixture).await;
    enable_replay(&mut actor, &turn);
    // Real turns hold their admitted history across later native deliveries.
    actor.service.set_checked_turn_history_for_tests(&turn);
    let admitted_history = actor
        .service
        .agent_turn_history_source(&turn.turn_id)
        .unwrap()
        .clone();
    native_receive::accept(&mut actor, &recipient, &turn, "peer-bookkeeping-retirement").await;
    for expected in [
        CustodyWorkerStatus::NativeInputAwaitingAdoption,
        CustodyWorkerStatus::NativeInputAwaitingAdoption,
        CustodyWorkerStatus::AcknowledgementAwaitingAdoption,
    ] {
        actor.poll_message_custody_for_tests();
        assert_eq!(
            actor.observe_message_custody_for_tests().await.unwrap(),
            expected
        );
    }
    let peer = peer_sequence(&actor, &turn);
    let primary = actor.service.session().clients()[0].id.clone();
    let store = actor.service.agent_transcript_store().unwrap().clone();
    let original = store
        .inspect(&turn.conversation_id)
        .unwrap()
        .into_iter()
        .find(|row| {
            matches!(
                mez_agent::transcript::TranscriptContextEvent::from_transcript_content(
                    &row.content
                ),
                Some(mez_agent::transcript::TranscriptContextEvent::NativePeerMessage { .. })
            )
        })
        .unwrap();
    let occurrence =
        mez_agent::transcript::TranscriptContextRecord::from_transcript_content(&original.content)
            .unwrap()
            .unwrap()
            .record()
            .occurrence_id();
    if !retain_origin {
        // Simulate an inherited occurrence whose original row was outside the
        // captured source window. It must not be re-authored by this turn.
        actor
            .service
            .set_agent_turn_history_source(turn.turn_id.clone(), Some(admitted_history));
        actor
            .service
            .set_agent_turn_imported_history_sequence_high_water(&turn.turn_id, peer.get());
    }
    // Both cases have independent execution evidence to save. An inherited
    // prompt is not authority to write a new prompt-derived stop marker.
    let context = actor
        .service
        .agent_turn_contexts_mut()
        .get_mut(&turn.turn_id)
        .unwrap();
    context
        .append_assistant_event(
            "retirement observation",
            "original stopped-turn evidence",
            mez_agent::ContextExecutionGroupId::new("peer-retirement-observation").unwrap(),
        )
        .unwrap();
    let evidence = context.chronology().last().unwrap().record();
    actor
        .service
        .execute_agent_shell_command(&primary, "/stop")
        .unwrap();
    let runner = tokio::spawn(actor.run());
    let (stop, persistence) = native_receive::writer(&handle);
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            handle.lifecycle_state().await.unwrap();
            if let Ok(rows) = store.inspect(&turn.conversation_id)
                && rows.iter().any(|row| {
                    row.turn_id == turn.turn_id
                        && mez_agent::transcript::TranscriptContextRecord::from_transcript_content(
                            &row.content,
                        )
                        .unwrap()
                        .is_some_and(|record| record.record() == evidence)
                })
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    // The evidence row can become visible before later rows in this append.
    // Assert against a fresh snapshot once the writer has finished the batch.
    stop.store(true, Ordering::Release);
    persistence.await.unwrap();
    let rows = store.inspect(&turn.conversation_id).unwrap();
    let states = crate::storage::transcript::replay_epoch::qualify_peer_controls(
        None,
        &turn.conversation_id,
        &rows,
    )
    .unwrap();
    assert_eq!(
        states.iter().any(|state| state.occurrence() == occurrence
            && state.sequence() == peer.get()
            && !state.is_pending()),
        retain_origin,
        "only a release backed by the original source may qualify on replay"
    );
    if !retain_origin {
        assert!(!rows.iter().any(|row| row.turn_id == turn.turn_id
            && matches!(
                mez_agent::transcript::TranscriptContextEvent::from_transcript_content(
                    &row.content
                ),
                Some(mez_agent::transcript::TranscriptContextEvent::InterruptedTurn { .. })
            )));
    }
    assert_eq!(
        rows.iter()
            .filter(|row| {
                mez_agent::transcript::TranscriptContextRecord::from_transcript_content(
                    &row.content,
                )
                .unwrap()
                .is_some_and(|record| record.record().occurrence_id() == occurrence)
            })
            .count(),
        1,
        "the release must refer to the committed native row, not a second copy"
    );
    handle.shutdown().await.unwrap();
    runner.await.unwrap();
}
