//! Wire exchange driver for the Chat Completions family.
//!
//! The leaf owns *issuing* the exchange: it chooses the streaming or unary
//! transport call and performs the retry send. The caller keeps admission,
//! observed usage and retirement settlement through [`WireCustody`].

use crate::custody::{ExchangeOutcome, WireCustody};
use crate::error::{InferenceError, Result};
use mez_agent::{ProviderHttpRequest, ProviderHttpResponse, SseEvent};
use mez_http::AsyncProviderHttpTransport;
use std::future::Future;
use std::pin::Pin;

/// Async SSE callback the transport expects for one streaming exchange.
pub type SseCallback<'a> =
    Box<dyn FnMut(SseEvent) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> + Send + 'a>;

/// How one exchange presents itself on the wire.
pub enum ExchangeMode<'a> {
    /// One unary request/response exchange.
    Unary,
    /// One streaming exchange that reports incremental SSE events.
    Streaming(SseCallback<'a>),
}

/// Boxed exchange future handed to custody and back.
pub type ExchangeFuture<'a> = Pin<Box<dyn Future<Output = ExchangeOutcome> + Send + 'a>>;

/// Authorizes, issues and hands off one wire exchange.
///
/// `wrap` receives the concrete send future before it is polled, so the caller
/// can attach retirement ownership synchronously; the leaf never polls the
/// transport without it.
pub fn send_chat_exchange<'a, T, C>(
    transport: &'a T,
    request: &'a ProviderHttpRequest,
    mode: ExchangeMode<'a>,
    custody: &'a C,
) -> Pin<Box<dyn Future<Output = Result<ProviderHttpResponse>> + Send + 'a>>
where
    T: AsyncProviderHttpTransport + 'a,
    C: WireCustody + 'a,
{
    Box::pin(async move {
        custody.authorize().await?;
        let future: ExchangeFuture<'a> = match mode {
            ExchangeMode::Unary => Box::pin(async move { transport.send_async(request).await }),
            ExchangeMode::Streaming(mut on_event) => Box::pin(async move {
                transport
                    .send_async_with_sse_events(request, &mut *on_event)
                    .await
            }),
        };
        let future = custody.observe(future);
        future.await.map_err(InferenceError::from)
    })
}

/// Issues one retry exchange under its own custody generation.
pub fn send_retry_exchange<'a, T, C>(
    transport: &'a T,
    request: &'a ProviderHttpRequest,
    custody: &'a C,
) -> Pin<Box<dyn Future<Output = Result<ProviderHttpResponse>> + Send + 'a>>
where
    T: AsyncProviderHttpTransport + 'a,
    C: WireCustody + 'a,
{
    send_chat_exchange(transport, request, ExchangeMode::Unary, custody)
}

/// Sends one unary exchange under a caller-owned custody reference.
pub async fn send_unary_exchange<T, C>(
    transport: &T,
    request: &ProviderHttpRequest,
    custody: &C,
) -> Result<ProviderHttpResponse>
where
    T: AsyncProviderHttpTransport,
    C: WireCustody + ?Sized,
{
    custody.authorize().await?;
    let future: ExchangeFuture<'_> = transport.send_async(request);
    custody.observe(future).await.map_err(InferenceError::from)
}

/// Sends one streaming exchange under a caller-owned custody reference.
pub async fn send_streaming_exchange<T, C>(
    transport: &T,
    request: &ProviderHttpRequest,
    on_event: &mut SseCallbackRef<'_>,
    custody: &C,
) -> Result<ProviderHttpResponse>
where
    T: AsyncProviderHttpTransport,
    C: WireCustody + ?Sized,
{
    custody.authorize().await?;
    let future: ExchangeFuture<'_> = transport.send_async_with_sse_events(request, on_event);
    custody.observe(future).await.map_err(InferenceError::from)
}

/// Dispatches one chat exchange, choosing streaming or unary itself.
///
/// The caller supplies a decoder callback only when it built a stream decoder;
/// the choice of transport call belongs to the leaf.
pub async fn send_chat_exchange_dispatch<T, C>(
    transport: &T,
    request: &ProviderHttpRequest,
    on_event: Option<&mut SseCallbackRef<'_>>,
    custody: &C,
) -> Result<ProviderHttpResponse>
where
    T: AsyncProviderHttpTransport,
    C: WireCustody + ?Sized,
{
    match on_event {
        Some(on_event) => send_streaming_exchange(transport, request, on_event, custody).await,
        None => send_unary_exchange(transport, request, custody).await,
    }
}

/// Object-safe streaming callback the dispatcher accepts.
pub type SseCallbackRef<'a> =
    dyn FnMut(SseEvent) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> + Send + 'a;
