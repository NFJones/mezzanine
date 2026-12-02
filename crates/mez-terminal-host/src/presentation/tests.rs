//! Deterministic short-write coverage for cancellation of a non-idempotent pop.

use super::*;
use std::future::{Future, pending};
use std::task::{Context, Poll, Waker};

#[tokio::test]
async fn cancelled_restore_resumes_after_the_last_accepted_byte() {
    let pop = attached_terminal_enhanced_keyboard_reporting_frame(false);
    let reset = attached_terminal_restore_presentation_frame();
    for limit in [pop.len() - 1, pop.len() + 1] {
        let mut progress = RestoreProgress {
            keyboard_pop: pop,
            presentation_reset: reset,
        };
        let mut accepted = Vec::new();
        let mut budget = limit;
        {
            let mut restore = Box::pin(progress.write(|remaining| {
                let written = budget.min(remaining.len());
                accepted.extend_from_slice(&remaining[..written]);
                budget -= written;
                async move {
                    if written == 0 {
                        pending::<()>().await;
                    }
                    Ok(written)
                }
            }));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(matches!(restore.as_mut().poll(&mut cx), Poll::Pending));
        }
        assert_eq!(accepted.len(), limit);
        assert_eq!(progress.keyboard_pop, &pop[limit.min(pop.len())..]);
        assert_eq!(
            progress.presentation_reset,
            &reset[limit.saturating_sub(pop.len())..]
        );

        progress
            .write(|remaining| {
                accepted.extend_from_slice(remaining);
                std::future::ready(Ok(remaining.len()))
            })
            .await
            .unwrap();
        assert_eq!(accepted, [pop, reset].concat());
    }
}
