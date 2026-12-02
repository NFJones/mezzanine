//! Codec negotiation before an application stream is opened. The caller owns
//! endpoint binding, address selection, and authentication after connection.

use std::time::Duration;

use crate::{IrohCompressionCodec, compression::IrohCompressionPolicy};

/// Why the configured codec list did not produce a connection.
#[derive(Debug)]
pub enum ConnectFailure {
    /// At least one attempt timed out, and none succeeded.
    TimedOut,
    /// The last transport error, if the attempts all completed.
    Transport(iroh::endpoint::ConnectError),
    /// The caller supplied no codecs.
    NoCodec,
}

/// Tries codecs in negotiated preference order, applying the supplied timeout
/// to each attempt. Returns as soon as transport connects. Never opens an
/// application stream or retries an initialization request.
pub async fn connect_with_codecs(
    endpoint: &iroh::Endpoint,
    address: &iroh::EndpointAddr,
    codecs: &[IrohCompressionCodec],
    timeout: Duration,
) -> std::result::Result<(iroh::endpoint::Connection, IrohCompressionCodec), ConnectFailure> {
    let mut failure = ConnectFailure::NoCodec;
    for codec in IrohCompressionPolicy::negotiation_codecs(codecs) {
        match tokio::time::timeout(timeout, endpoint.connect(address.clone(), codec.alpn())).await {
            Ok(Ok(connection)) => return Ok((connection, codec)),
            Ok(Err(error)) if !matches!(failure, ConnectFailure::TimedOut) => {
                failure = ConnectFailure::Transport(error);
            }
            Ok(Err(_)) => {}
            Err(_) => failure = ConnectFailure::TimedOut,
        }
    }
    Err(failure)
}
