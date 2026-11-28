//! Visible frame renderer data types.
//!
//! Byte framing types moved to the `mez-wire` leaf; this module retains only
//! the overflow policy and template context used by product rendering.

use std::collections::BTreeMap;

/// Overflow policy for visible frame template rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameOverflow {
    /// Cut text at the requested width.
    #[allow(
        dead_code,
        reason = "supported frame overflow policy is selected by protocol callers"
    )]
    Truncate,
    /// Replace the last visible characters with an ellipsis.
    Elide,
    /// Insert line breaks at the requested width.
    #[allow(
        dead_code,
        reason = "supported frame overflow policy is selected by protocol callers"
    )]
    Wrap,
}

/// Named values available to visible frame templates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameContext {
    /// Stores the fields value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    fields: BTreeMap<String, String>,
}

impl FrameContext {
    /// Creates an empty render context.
    pub fn new() -> Self {
        Self {
            fields: BTreeMap::new(),
        }
    }

    /// Adds a field to the render context and returns the updated context.
    pub fn with(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.fields.insert(key.into(), value.into());
        self
    }

    /// Runs the field operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn field(&self, key: &str) -> &str {
        self.fields.get(key).map(String::as_str).unwrap_or("")
    }
}

impl Default for FrameContext {
    /// Runs the default operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn default() -> Self {
        Self::new()
    }
}
