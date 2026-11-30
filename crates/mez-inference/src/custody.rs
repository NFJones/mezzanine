//! Product-owned custody seam for one wire attempt.
//!
//! The leaf drives the wire; the product owns admission, budget, observed
//! expense and retirement accounting. A driver therefore never constructs a
//! custody object itself: it receives one and asks it to authorize the attempt
//! at the transport boundary and to take ownership of the concrete send future.
//!
//! Without this seam the driver cannot leave product without dragging native
//! claim/budget/settlement with it, which the decomposition explicitly
//! forbids.

use crate::Result;
use std::future::Future;
use std::pin::Pin;

/// One owned send future as the custody implementation sees it.
pub type ObservedFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Opaque handle a custody implementation attaches to one wire attempt.
///
/// The leaf only carries it from `owner()` to `observe()`; only the product
/// implementation knows what it means.
pub type OwnerToken = Box<dyn std::any::Any + Send + 'static>;

/// Outcome of one wire exchange as custody sees it.
///
/// The transport error is carried as text so the leaf contract does not expose
/// transport-private types; implementations that need structure keep it in
/// their own owner token.
pub type ExchangeOutcome =
    std::result::Result<mez_agent::ProviderHttpResponse, mez_agent::ProviderHttpError>;

/// Product-owned custody for a single wire attempt.
///
/// Implementations live in the product. The leaf calls [`Self::authorize`]
/// before polling the transport and [`Self::observe`] to hand the send future
/// over, so cancellation and retirement stay inside the product's accounting
/// rather than becoming a hidden exchange inside the leaf.
pub trait WireCustody: Send + Sync {
    /// Authorizes this attempt at the concrete transport boundary.
    fn authorize<'a>(&'a self) -> ObservedFuture<'a, Result<()>>;

    /// Takes ownership of one concrete send future through retirement.
    ///
    /// An implementation must return the same output the wrapped future
    /// produces and must not spawn independent work that outlives it.
    fn observe<'a>(
        &'a self,
        future: ObservedFuture<'a, ExchangeOutcome>,
    ) -> ObservedFuture<'a, ExchangeOutcome>;
}

/// Custody used by a driver that has no product accounting attached.
///
/// This is not a policy bypass: callers that need admission or settlement
/// supply their own implementation. It exists so tests and non-native drivers
/// do not have to fabricate accounting.
pub struct NoCustody;

impl WireCustody for NoCustody {
    fn authorize<'a>(&'a self) -> ObservedFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn observe<'a>(
        &'a self,
        future: ObservedFuture<'a, ExchangeOutcome>,
    ) -> ObservedFuture<'a, ExchangeOutcome> {
        future
    }
}

/// Attempt-scoped custody the leaf driver asks to authorize, own and update.
///
/// The product creates one value per wire attempt; the leaf only drives it. All
/// durable accounting stays in the implementation, so the driver carries no
/// admission, budget or settlement policy.
pub trait AttemptCustody: Send + Sync {
    /// Authorizes the attempt at the transport boundary.
    fn authorize<'a>(&'a self) -> ObservedFuture<'a, Result<()>>;

    /// Takes ownership of one concrete send future through retirement.
    fn observe<'a>(
        &'a self,
        future: ObservedFuture<'a, ExchangeOutcome>,
    ) -> ObservedFuture<'a, ExchangeOutcome>;

    /// Records cumulative decoder usage before any fallible suffix.
    fn update_presence(
        &self,
        usage: mez_agent::ModelTokenUsage,
        presence: mez_agent::ModelTokenUsagePresence,
    );

    /// Replaces the reported counters from a unary body.
    fn update_reported(
        &self,
        usage: mez_agent::ModelTokenUsage,
        presence: mez_agent::ModelTokenUsagePresence,
    );

    /// Refuses one terminal usage regression.
    fn refuse(
        &self,
        usage: mez_agent::ModelTokenUsage,
        presence: mez_agent::ModelTokenUsagePresence,
    ) -> Result<()>;

    /// Retains terminal usage evidence for this attempt.
    fn finalize(
        &self,
        usage: mez_agent::ModelTokenUsage,
        presence: mez_agent::ModelTokenUsagePresence,
        terminal: (
            mez_agent::ModelTokenUsage,
            mez_agent::ModelTokenUsagePresence,
        ),
    ) -> Result<()>;

    /// Returns the retained reported evidence, if the attempt recorded any.
    fn reported_evidence(
        &self,
    ) -> Option<(
        mez_agent::ModelTokenUsage,
        mez_agent::ModelTokenUsagePresence,
    )>;
}

/// Attempt-level monitor: durable observation delivery for one wire attempt.
///
/// The product owns the journal; the leaf only reports what happened so an
/// observed turn keeps its exact attempt accounting.
pub trait AttemptMonitor: Send + Sync {
    /// Creates the custody value for one attempt, if the caller accounts for it.
    fn begin_attempt<'a>(
        &'a self,
        request: &'a mez_agent::ModelRequest,
        attempt: u8,
        reason: Option<&'static str>,
    ) -> ObservedFuture<'a, Result<Option<Box<dyn AttemptCustody + 'a>>>>;

    /// Reports one completed attempt to the product observer.
    fn observe_attempt<'a>(
        &'a self,
        request: &'a mez_agent::ModelRequest,
        attempt: u8,
        reason: Option<&'static str>,
        reported_usage: Option<(
            mez_agent::ModelTokenUsage,
            mez_agent::ModelTokenUsagePresence,
        )>,
        result: &'a std::result::Result<mez_agent::ModelResponse, crate::InferenceError>,
    ) -> ObservedFuture<'a, ()>;

    /// Returns true when a required observation delivery was not acknowledged.
    fn required_delivery_failed(&self) -> bool;
}
