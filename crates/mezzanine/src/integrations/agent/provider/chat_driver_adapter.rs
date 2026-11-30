//! Product side of the leaf Chat driver seam.
//!
//! The leaf owns the wire decision path; this module binds each attempt to the
//! product's native observation custody so admission, expense and retirement
//! accounting stay where they belong.

use super::ProviderWireObservationContext;
use super::stream_usage_custody::StreamUsageCustody;
use super::transport_custody::{WireTransport, WireTransportOwner};
use crate::error::MezError;
use mez_agent::{ModelRequest, ModelResponse, ModelTokenUsage, ModelTokenUsagePresence};
use mez_inference::Result as LeafResult;
use mez_inference::custody::{AttemptCustody, AttemptMonitor, ObservedFuture, WireCustody};
use mez_inference::error::InferenceError;
use mez_inference::exchange::ExchangeFuture;
use std::sync::Mutex;

fn leaf_error(error: MezError) -> InferenceError {
    InferenceError::invalid_state(error.to_string())
}

/// One attempt's custody, pre-authorized and owning its transport slot.
struct AttemptAdapter<'r, 'o> {
    usage: Mutex<StreamUsageCustody<'r, 'o>>,
    owner: Mutex<Option<WireTransportOwner>>,
}

fn take_owner(owner: &Mutex<Option<WireTransportOwner>>) -> Option<WireTransportOwner> {
    owner.lock().ok().and_then(|mut slot| slot.take())
}

impl WireCustody for AttemptAdapter<'_, '_> {
    fn authorize<'a>(&'a self) -> ObservedFuture<'a, LeafResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn observe<'a>(&'a self, future: ExchangeFuture<'a>) -> ExchangeFuture<'a> {
        match take_owner(&self.owner) {
            Some(owner) => Box::pin(WireTransport::new(future, Some(owner))),
            None => future,
        }
    }
}

impl AttemptCustody for AttemptAdapter<'_, '_> {
    fn authorize<'a>(&'a self) -> ObservedFuture<'a, LeafResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn observe<'a>(&'a self, future: ExchangeFuture<'a>) -> ExchangeFuture<'a> {
        match take_owner(&self.owner) {
            Some(owner) => Box::pin(WireTransport::new(future, Some(owner))),
            None => future,
        }
    }

    fn update_presence(&self, usage: ModelTokenUsage, presence: ModelTokenUsagePresence) {
        if let Ok(mut custody) = self.usage.lock() {
            custody.update_with_presence(usage, presence);
        }
    }

    fn update_reported(&self, usage: ModelTokenUsage, presence: ModelTokenUsagePresence) {
        if let Ok(mut custody) = self.usage.lock() {
            custody.update_reported_with_presence(usage, presence);
        }
    }

    fn refuse(&self, usage: ModelTokenUsage, presence: ModelTokenUsagePresence) -> LeafResult<()> {
        let custody = self
            .usage
            .lock()
            .map_err(|_| InferenceError::invalid_state("usage custody poisoned"))?;
        custody
            .refuse_stream_usage(usage, presence)
            .map_err(leaf_error)
    }

    fn finalize(
        &self,
        usage: ModelTokenUsage,
        presence: ModelTokenUsagePresence,
        terminal: (ModelTokenUsage, ModelTokenUsagePresence),
    ) -> LeafResult<()> {
        let custody = self
            .usage
            .lock()
            .map_err(|_| InferenceError::invalid_state("usage custody poisoned"))?;
        custody
            .finalize_stream_usage(usage, presence, terminal)
            .map_err(leaf_error)
    }

    fn reported_evidence(&self) -> Option<(ModelTokenUsage, ModelTokenUsagePresence)> {
        self.usage
            .lock()
            .ok()
            .and_then(|custody| custody.reported_evidence())
    }
}

/// Binds the leaf driver's attempt lifecycle to the product observer.
pub(super) struct ObservationMonitor<'a> {
    pub(super) context: &'a ProviderWireObservationContext<'a>,
    product_error: Mutex<Option<MezError>>,
}

impl<'a> ObservationMonitor<'a> {
    pub(super) fn new(context: &'a ProviderWireObservationContext<'a>) -> Self {
        Self {
            context,
            product_error: Mutex::new(None),
        }
    }

    /// Returns the product error retained when attempt setup failed.
    pub(super) fn take_product_error(&self) -> Option<MezError> {
        self.product_error
            .lock()
            .ok()
            .and_then(|mut slot| slot.take())
    }

    fn retain_error(&self, error: MezError) -> InferenceError {
        if let Ok(mut slot) = self.product_error.lock() {
            *slot = Some(error.clone());
        }
        leaf_error(error)
    }
}

impl<'c> AttemptMonitor for ObservationMonitor<'c> {
    fn begin_attempt<'a>(
        &'a self,
        request: &'a ModelRequest,
        attempt: u8,
        reason: Option<&'static str>,
    ) -> ObservedFuture<'a, LeafResult<Option<Box<dyn AttemptCustody + 'a>>>> {
        Box::pin(async move {
            let custody_result = match attempt {
                1 => StreamUsageCustody::new(self.context, request),
                attempt => {
                    StreamUsageCustody::for_attempt(self.context, request, attempt as usize, reason)
                }
            };
            let custody = match custody_result {
                Ok(custody) => custody,
                Err(error) => return Err(self.retain_error(error)),
            };
            custody
                .before_send()
                .await
                .map_err(|error| self.retain_error(error))?;
            let owner = custody
                .transport_owner()
                .map_err(|error| self.retain_error(error))?;
            Ok(Some(Box::new(AttemptAdapter {
                usage: Mutex::new(custody),
                owner: Mutex::new(Some(owner)),
            }) as Box<dyn AttemptCustody + 'a>))
        })
    }

    fn observe_attempt<'a>(
        &'a self,
        request: &'a ModelRequest,
        attempt: u8,
        reason: Option<&'static str>,
        reported_usage: Option<(ModelTokenUsage, ModelTokenUsagePresence)>,
        result: &'a std::result::Result<ModelResponse, InferenceError>,
    ) -> ObservedFuture<'a, ()> {
        Box::pin(async move {
            let converted: std::result::Result<ModelResponse, MezError> = match result {
                Ok(response) => Ok(response.clone()),
                Err(error) => Err(MezError::from(error.clone())),
            };
            self.context
                .observe_with_reported_usage(
                    request,
                    attempt as usize,
                    reason,
                    reported_usage,
                    &converted,
                )
                .await;
        })
    }

    fn required_delivery_failed(&self) -> bool {
        self.context.observer.required_delivery_failed()
    }
}
