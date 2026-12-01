//! The existing MMP custody repository. Callers select authorized roots and
//! install qualified results; the store does not operate a live mailbox.

mod error;
mod repository;

pub use error::{CustodyStoreError, Result};
pub use repository::*;
