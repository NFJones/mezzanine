//! Re-export of the leaf event notification encoder.
//!
//! Field order, omitted-versus-null members, and payload wrapping bytes are
//! owned by the `mez-control-wire` leaf; product callers keep this module
//! path and the retained `VisibleEvent` re-export.

pub use mez_control_wire::{encode_event_notification, event_type_name};
