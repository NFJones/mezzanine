//! Product re-export of the pure managed-shell handoff lifecycle.
//!
//! The process-incarnation value, phase vocabulary, event/effect reducer and
//! deterministic matrix now live in `mez-managed-handoff`. Native proof
//! capture, PTY writes, process registry ownership, lease retirement and
//! settlement remain in the product.

pub(in crate::runtime) use mez_managed_handoff::*;
