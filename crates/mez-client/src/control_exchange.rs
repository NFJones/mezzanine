//! Ordered control exchanges over caller-selected streams. A failed exchange
//! after writing may have taken effect; these helpers never retry it.

use std::io::{Read, Write};

use mez_control_wire::{decode_control_frame, encode_control_body};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::{ClientError, Result};

const READ_CHUNK_BYTES: usize = 8192;

struct ResponseFrames {
    bytes: Vec<u8>,
    limit: usize,
    expected: usize,
}

impl ResponseFrames {
    fn new(limit: usize, expected: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
            expected,
        }
    }

    fn append(&mut self, chunk: &[u8]) -> Result<bool> {
        if chunk.len() > self.limit.saturating_sub(self.bytes.len()) {
            return Err(ClientError::invalid_state("control response exceeds limit"));
        }
        self.bytes.extend_from_slice(chunk);
        Ok(count_complete_frames(&self.bytes, self.limit) >= self.expected)
    }

    fn eof(&self) -> ClientError {
        incomplete_control_response_error(&self.bytes, self.limit, self.expected)
    }
}

fn count_complete_frames(mut bytes: &[u8], limit: usize) -> usize {
    let mut complete = 0;
    while let Ok((_, consumed)) = decode_control_frame(bytes, limit) {
        if consumed == 0 {
            break;
        }
        complete += 1;
        bytes = &bytes[consumed..];
    }
    complete
}

/// Classifies EOF before the minimum number of complete responses arrived.
fn incomplete_control_response_error(bytes: &[u8], limit: usize, expected: usize) -> ClientError {
    let complete = count_complete_frames(bytes, limit);
    ClientError::invalid_state(format!(
        "control socket closed before complete response frame ({complete}/{expected})"
    ))
}

/// Reads at least `expected` control frames under the original aggregate byte
/// limit. Returns the full final chunk, including any surplus bytes read.
pub fn read_control_response_frames<R: Read>(
    stream: &mut R,
    limit: usize,
    expected: usize,
) -> Result<Vec<u8>> {
    let mut response = ResponseFrames::new(limit, expected);
    let mut buffer = [0; READ_CHUNK_BYTES];
    loop {
        let read = stream.read(&mut buffer)?;
        if read == 0 {
            return Err(response.eof());
        }
        if response.append(&buffer[..read])? {
            return Ok(response.bytes);
        }
    }
}

/// Async counterpart of [`read_control_response_frames`]; the caller owns the deadline.
pub async fn read_async_control_response_frames<S: AsyncRead + Unpin>(
    stream: &mut S,
    limit: usize,
    expected: usize,
) -> Result<Vec<u8>> {
    let mut response = ResponseFrames::new(limit, expected);
    let mut buffer = vec![0; READ_CHUNK_BYTES];
    loop {
        let read = stream.read(&mut buffer).await?;
        if read == 0 {
            return Err(response.eof());
        }
        if response.append(&buffer[..read])? {
            return Ok(response.bytes);
        }
    }
}

/// Writes caller-authored frames in order, flushes once, and reads one reply
/// per body under the existing aggregate limit. This does not interpret replies.
pub fn exchange_control_frames<S: Read + Write>(
    stream: &mut S,
    bodies: &[&str],
    limit: usize,
) -> Result<Vec<u8>> {
    if bodies.is_empty() {
        return Err(ClientError::invalid_args(
            "control exchange requires a request",
        ));
    }
    for body in bodies {
        stream.write_all(&encode_control_body(body))?;
    }
    stream.flush()?;
    read_control_response_frames(stream, limit, bodies.len())
}

/// Exchanges two caller-authored bodies on a blocking control stream. A rejected
/// initialize terminates the exchange before the follow-up is sent.
pub fn exchange_initialized_request<S: Read + Write>(
    stream: &mut S,
    initialize: &str,
    request: &str,
    limit: usize,
) -> Result<String> {
    fn exchange<S: Read + Write>(stream: &mut S, body: &str, limit: usize) -> Result<String> {
        let bytes = exchange_control_frames(stream, &[body], limit)?;
        decode_control_frame(&bytes, limit)
            .map(|(body, _)| body)
            .map_err(|error| ClientError::invalid_args(error.message()))
    }

    let initialize_response = exchange(stream, initialize, limit)?;
    let value: serde_json::Value = serde_json::from_str(&initialize_response)
        .map_err(|_| ClientError::invalid_state("control initialize response is not valid JSON"))?;
    if let Some(error) = value.get("error") {
        let message = error
            .get("message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("control initialization was rejected");
        return Err(ClientError::invalid_state(format!(
            "control initialize failed: {message}"
        )));
    }
    exchange(stream, request, limit)
}

/// Writes and flushes one framed control body without replaying a partial write.
pub async fn write_async_control_body<S: AsyncWrite + Unpin>(
    stream: &mut S,
    body: &str,
) -> Result<()> {
    stream.write_all(&encode_control_body(body)).await?;
    stream.flush().await?;
    Ok(())
}

/// The phase in which an ordered attachment exchange failed. A timeout does
/// not establish whether the peer acted on the request.
#[derive(Debug)]
pub enum AttachmentExchangeFailure {
    /// Request write or flush failed before the response read began.
    Write(ClientError),
    /// The request was written and flushed, but the response was not complete.
    Read(ClientError),
    /// The single deadline spanning write, flush, and read elapsed.
    TimedOut,
}

/// Exchanges one attachment request on an already selected stream. `None`
/// preserves an unbounded time policy, not an unbounded response size. On
/// timeout or cancellation, retire the stream rather than retrying this RPC.
pub async fn exchange_attachment_request<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    request: &str,
    timeout: Option<std::time::Duration>,
    limit: usize,
) -> std::result::Result<Vec<u8>, AttachmentExchangeFailure> {
    let exchange = async {
        write_async_control_body(stream, request)
            .await
            .map_err(AttachmentExchangeFailure::Write)?;
        read_async_control_response_frames(stream, limit, 1)
            .await
            .map_err(AttachmentExchangeFailure::Read)
    };
    match timeout {
        Some(timeout) => tokio::time::timeout(timeout, exchange)
            .await
            .map_err(|_| AttachmentExchangeFailure::TimedOut)?,
        None => exchange.await,
    }
}

/// Reads one Iroh control response with framing headroom above the body limit.
/// Extra bytes in the final read are rejected, unlike on the aggregate reader.
pub async fn read_iroh_control_frame<S: AsyncRead + Unpin>(
    stream: &mut S,
    timeout: std::time::Duration,
    limit: usize,
) -> Result<String> {
    tokio::time::timeout(timeout, async {
        let mut response = Vec::new();
        let mut buffer = [0; READ_CHUNK_BYTES];
        loop {
            let read = stream
                .read(&mut buffer)
                .await
                .map_err(|_| ClientError::invalid_state("Iroh control read failed"))?;
            if read == 0 {
                return Err(incomplete_control_response_error(&response, limit, 1));
            }
            response.extend_from_slice(&buffer[..read]);
            if response.len() > limit.saturating_add(READ_CHUNK_BYTES) {
                return Err(ClientError::invalid_state("control response exceeds limit"));
            }
            if let Ok((body, consumed)) = decode_control_frame(&response, limit) {
                if consumed != response.len() {
                    return Err(ClientError::invalid_state(
                        "Iroh server sent more than one response frame at once",
                    ));
                }
                return Ok(body);
            }
        }
    })
    .await
    .map_err(|_| ClientError::invalid_state("Iroh control read timed out"))?
}
