//! Local attached-terminal mechanisms. Callers select the terminal, decide
//! which effects are authorized, and retain client lifecycle and receipts.

#[cfg(unix)]
pub mod async_fd;
pub mod cadence;
pub mod clipboard_worker;
#[cfg(unix)]
pub mod fd;
mod host_clipboard;
#[cfg(unix)]
pub mod presentation;

pub use host_clipboard::{
    DEFAULT_HOST_CLIPBOARD_READ_MAX_BYTES, DEFAULT_HOST_CLIPBOARD_READ_TIMEOUT, HostClipboard,
    HostClipboardCommand, HostClipboardReadPlan, read_host_clipboard_plan_async,
};

#[cfg(all(test, unix))]
mod tests;
