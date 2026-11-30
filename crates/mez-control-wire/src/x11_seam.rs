//! Wire-shaped X11 forwarding values crossing the initialize seam.
//!
//! The leaf validates and stores inert bytes only. Route reservation, real X
//! credential custody, and stream supervision stay with the product.

use std::fmt;

use zeroize::Zeroize;

/// Negotiated X11 forwarding mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum X11WireMode {
    /// Untrusted forwarding with a rewritten fake credential.
    Untrusted,
    /// Trusted forwarding.
    Trusted,
}

impl X11WireMode {
    /// Returns the stable wire spelling for this mode.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Untrusted => "untrusted",
            Self::Trusted => "trusted",
        }
    }
}

/// Validated X11 forwarding offer with inert wire bytes.
pub struct X11WireOffer {
    /// Offered contract version.
    pub version: u8,
    /// Offered forwarding mode.
    pub mode: X11WireMode,
    /// Fake MIT-MAGIC-COOKIE-1 credential bytes; redacted and zeroized.
    pub fake_cookie: [u8; 16],
    /// Whether the offer asks to take over an existing route.
    pub takeover: bool,
}

impl Clone for X11WireOffer {
    fn clone(&self) -> Self {
        Self {
            version: self.version,
            mode: self.mode,
            fake_cookie: self.fake_cookie,
            takeover: self.takeover,
        }
    }
}

impl Drop for X11WireOffer {
    fn drop(&mut self) {
        self.fake_cookie.zeroize();
    }
}

impl fmt::Debug for X11WireOffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("X11WireOffer")
            .field("version", &self.version)
            .field("mode", &self.mode.as_str())
            .field("fake_cookie", &"[REDACTED]")
            .field("takeover", &self.takeover)
            .finish()
    }
}

/// Negotiated X11 route metadata carrying a live route token.
///
/// The token authenticates X11 stream attachments, so it is never rendered by
/// `Debug` and is zeroized when the negotiated result is dropped. Product
/// route custody still owns the authoritative token; this value only carries
/// the bytes to the encoder.
pub struct X11WireResult {
    /// Negotiated contract version.
    pub version: u8,
    /// Negotiated forwarding mode.
    pub mode: X11WireMode,
    /// Server route generation.
    pub generation: u64,
    /// Route token bytes delivered to the client; redacted and zeroized.
    pub route_token: Vec<u8>,
}

impl Clone for X11WireResult {
    fn clone(&self) -> Self {
        Self {
            version: self.version,
            mode: self.mode,
            generation: self.generation,
            route_token: self.route_token.clone(),
        }
    }
}

impl Drop for X11WireResult {
    fn drop(&mut self) {
        self.route_token.zeroize();
    }
}

impl fmt::Debug for X11WireResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("X11WireResult")
            .field("version", &self.version)
            .field("mode", &self.mode.as_str())
            .field("generation", &self.generation)
            .field("route_token", &"[REDACTED]")
            .finish()
    }
}

impl PartialEq for X11WireResult {
    fn eq(&self, other: &Self) -> bool {
        self.version == other.version
            && self.mode == other.mode
            && self.generation == other.generation
            && constant_time_eq(&self.route_token, &other.route_token)
    }
}

impl Eq for X11WireResult {}

impl PartialEq for X11WireOffer {
    fn eq(&self, other: &Self) -> bool {
        self.version == other.version
            && self.mode == other.mode
            && constant_time_eq(&self.fake_cookie, &other.fake_cookie)
            && self.takeover == other.takeover
    }
}

impl Eq for X11WireOffer {}

/// Compares credential bytes without short-circuiting on the first mismatch.
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (left_byte, right_byte) in left.iter().zip(right.iter()) {
        diff |= left_byte ^ right_byte;
    }
    diff == 0
}
