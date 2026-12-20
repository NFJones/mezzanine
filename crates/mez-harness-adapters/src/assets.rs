//! Compiled vendor entry bytes owned by the harness catalog.
//!
//! Product crates consume these constants instead of embedding private copies,
//! so one owner controls every installed byte string.

pub const COPILOT_ENTRY: &[u8] = include_bytes!("history/copilot_entry_v7.mjs");
pub const COPILOT_EXTENSION: &[u8] = include_bytes!("history/copilot_extension_v7.mjs");
pub const COPILOT_LIFETIME: &[u8] = include_bytes!("copilot_lifetime.mjs");
pub const COPILOT_USAGE: &[u8] = include_bytes!("copilot_usage.mjs");
pub const OPENCODE_ENTRY: &[u8] = include_bytes!("opencode_entry.mjs");
pub const OPENCODE_OBSERVER: &[u8] = include_bytes!("opencode_observer.mjs");
pub const OPENCODE_TUI: &[u8] = include_bytes!("opencode_tui.mjs");
pub const PERSISTENT_CLIENT: &[u8] = include_bytes!("persistent_client.mjs");
pub const PERSISTENT_CLIENT_PRE_RESUME: &[u8] =
    include_bytes!("history/persistent_client_pre_resume.mjs");
pub const PERSISTENT_CLIENT_V5: &[u8] = include_bytes!("history/persistent_client_v5.mjs");
pub const PI_BINDING: &[u8] = include_bytes!("pi_binding.mjs");
pub const PI_ENTRY: &[u8] = include_bytes!("pi_entry.mjs");
pub const PI_EXTENSION: &[u8] = include_bytes!("pi_extension.mjs");
pub const PI_OBSERVER: &[u8] = include_bytes!("pi_observer.mjs");
pub const PI_OBSERVER_STREAM: &[u8] = include_bytes!("pi_observer_stream.mjs");
pub const PI_PERSISTENT: &[u8] = include_bytes!("pi_persistent.mjs");
pub const PI_USAGE: &[u8] = include_bytes!("pi_usage.mjs");
pub const REQUEST_ACCOUNTING: &[u8] = include_bytes!("request_accounting.mjs");

// Frozen predecessor bytes retained by the compiled history owner.
pub const HISTORY_CLAUDE_REQUEST_STEP_V6: &[u8] =
    include_bytes!("history/claude_request_step_v6.mjs");
pub const HISTORY_CLAUDE_REQUEST_V7: &[u8] = include_bytes!("history/claude_request_v7.mjs");
pub const HISTORY_CLAUDE_REQUEST_V8: &[u8] = include_bytes!("history/claude_request_v8.mjs");
pub const HISTORY_COPILOT_ENTRY_V3: &[u8] = include_bytes!("history/copilot_entry_v3.mjs");
pub const HISTORY_COPILOT_ENTRY_V4: &[u8] = include_bytes!("history/copilot_entry_v4.mjs");
pub const HISTORY_COPILOT_ENTRY_V5: &[u8] = include_bytes!("history/copilot_entry_v5.mjs");
pub const HISTORY_COPILOT_ENTRY_V6: &[u8] = include_bytes!("history/copilot_entry_v6.mjs");
pub const HISTORY_COPILOT_EXTENSION_V3: &[u8] = include_bytes!("history/copilot_extension_v3.mjs");
pub const HISTORY_COPILOT_EXTENSION_V4: &[u8] = include_bytes!("history/copilot_extension_v4.mjs");
pub const HISTORY_COPILOT_EXTENSION_V5: &[u8] = include_bytes!("history/copilot_extension_v5.mjs");
pub const HISTORY_COPILOT_EXTENSION_V6: &[u8] = include_bytes!("history/copilot_extension_v6.mjs");
pub const HISTORY_COPILOT_LIFETIME_V4: &[u8] = include_bytes!("history/copilot_lifetime_v4.mjs");
pub const HISTORY_COPILOT_LIFETIME_V5: &[u8] = include_bytes!("history/copilot_lifetime_v5.mjs");
pub const HISTORY_COPILOT_LIFETIME_V6: &[u8] = include_bytes!("history/copilot_lifetime_v6.mjs");
pub const HISTORY_COPILOT_USAGE_V6: &[u8] = include_bytes!("history/copilot_usage_v6.mjs");
pub const HISTORY_CURATED_MODULE_CLAUDE_V6: &[u8] =
    include_bytes!("history/curated_module_claude_v6.mjs");
pub const HISTORY_PERSISTENT_CLIENT_PRE_END: &[u8] =
    include_bytes!("history/persistent_client_pre_end.mjs");
pub const HISTORY_PERSISTENT_CLIENT_PRE_RESUME: &[u8] =
    include_bytes!("history/persistent_client_pre_resume.mjs");
pub const HISTORY_PERSISTENT_CLIENT_V5: &[u8] = include_bytes!("history/persistent_client_v5.mjs");
pub const HISTORY_PERSISTENT_CLIENT_V6: &[u8] = include_bytes!("history/persistent_client_v6.mjs");
pub const HISTORY_PI_PERSISTENT_V10: &[u8] = include_bytes!("history/pi_persistent_v10.mjs");
pub const HISTORY_PI_PERSISTENT_V12: &[u8] = include_bytes!("history/pi_persistent_v12.mjs");
pub const HISTORY_PI_PERSISTENT_V17: &[u8] = include_bytes!("history/pi_persistent_v17.mjs");
pub const HISTORY_PI_PERSISTENT_V9: &[u8] = include_bytes!("history/pi_persistent_v9.mjs");
pub const HISTORY_PI_USAGE_V10: &[u8] = include_bytes!("history/pi_usage_v10.mjs");
pub const HISTORY_PI_USAGE_V12: &[u8] = include_bytes!("history/pi_usage_v12.mjs");
pub const HISTORY_PI_USAGE_V17: &[u8] = include_bytes!("history/pi_usage_v17.mjs");
pub const HISTORY_PI_USAGE_V18: &[u8] = include_bytes!("history/pi_usage_v18.mjs");
pub const HISTORY_REQUEST_ACCOUNTING_PRE_RECEIPT_BOUND: &[u8] =
    include_bytes!("history/request_accounting_pre_receipt_bound.mjs");
pub const HISTORY_REQUEST_ACCOUNTING_V8: &[u8] =
    include_bytes!("history/request_accounting_v8.mjs");
