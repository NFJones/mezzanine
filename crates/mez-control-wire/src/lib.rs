//! Inert control wire contracts for Mezzanine.
//!
//! The leaf owns control frame wrapping, strict JSON-RPC request parsing,
//! initialize parameter parsing and inert initialize-result encoding, and
//! visible-event notification encoding together with the wire-facing
//! initialize and event DTOs. It holds no live handles: authorization,
//! idempotency caching, routing, connection state, the retained event log,
//! audience projection, and X11 route reservation stay with the product.
//! Product adapters preserve error kinds, control_client bytes, and frozen
//! wire bytes at their existing boundaries.

mod error;
mod events;
mod framing;
mod helpers;
mod init_types;
mod init_wire;
mod request;
mod x11_seam;

#[cfg(test)]
mod tests;

pub use error::{MezControlWireError, MezControlWireErrorKind, Result};
pub use events::{
    EventKind, VisibleEvent, encode_event_notification, event_method_name, event_type_name,
};
pub use framing::{CONTROL_CONTENT_TYPE, decode_control_frame, encode_control_body};
pub use init_types::{
    AuthenticationMaterial, AuthenticationMechanism, Capabilities, CapabilityFeatures,
    CapabilityLimits, ClientDescriptor, ClientStdioDescriptor, GrantedRole, InitializeContext,
    InitializeParams, InitializeResult, MAX_ATTACHED_PRIMARY_CLIENTS, MAX_EVENT_REPLAY_RETENTION,
    RequestedRole, ServerIdentity, SessionIntent, TerminalDescriptor,
};
pub use init_wire::{initialize_params_from_json, initialize_result_json};
pub use request::{JsonRpcRequest, json_rpc_id_json, parse_json_rpc_request};
pub use x11_seam::{X11WireMode, X11WireOffer, X11WireResult};
