//! Persisted user-owned context documents and deterministic inclusion policy.
//!
//! Document shape, validation, deterministic selection and the transactional
//! repository now live in `mez-context-store`. This module keeps the
//! installation layout and maps leaf failures onto product errors.

use std::path::{Path, PathBuf};

use crate::error::{MezError, Result};

pub(crate) use mez_context_store::CompareAndSwapContextDocumentResult;
pub(crate) use mez_context_store::ContextDocument;
pub(crate) use mez_context_store::ContextDocumentScope;
pub(crate) use mez_context_store::ContextDocumentSelection;

/// Private product-scoped handle to the persisted context-document store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ContextDocumentStore(mez_context_store::ContextDocumentStore);

impl ContextDocumentStore {
    pub(crate) fn under_config_root(config_root: impl AsRef<Path>) -> Self {
        Self(mez_context_store::ContextDocumentStore::new(
            default_context_document_database_path(config_root),
        ))
    }

    #[cfg(test)]
    pub(crate) fn new(path: impl Into<PathBuf>) -> Self {
        Self(mez_context_store::ContextDocumentStore::new(path))
    }

    pub(crate) fn create(
        &self,
        scope: ContextDocumentScope,
        title: String,
        content: String,
        enabled: bool,
        now_unix_seconds: u64,
    ) -> Result<ContextDocument> {
        self.0
            .create(scope, title, content, enabled, now_unix_seconds)
            .map_err(MezError::from)
    }

    pub(crate) fn inspect(&self, id: &str) -> Result<Option<ContextDocument>> {
        self.0.inspect(id).map_err(MezError::from)
    }

    pub(crate) fn list(&self) -> Result<Vec<ContextDocument>> {
        self.0.list().map_err(MezError::from)
    }

    pub(crate) fn select_enabled_for_project(
        &self,
        project: &str,
    ) -> Result<ContextDocumentSelection> {
        self.0
            .select_enabled_for_project(project)
            .map_err(MezError::from)
    }

    pub(crate) fn revision(&self, document: &ContextDocument) -> Result<String> {
        self.0.revision(document).map_err(MezError::from)
    }

    pub(crate) fn set_enabled(
        &self,
        id: &str,
        enabled: bool,
        now_unix_seconds: u64,
    ) -> Result<Option<ContextDocument>> {
        self.0
            .set_enabled(id, enabled, now_unix_seconds)
            .map_err(MezError::from)
    }

    pub(crate) fn compare_and_swap_content(
        &self,
        id: &str,
        expected_revision: &str,
        content: String,
        now_unix_seconds: u64,
    ) -> Result<CompareAndSwapContextDocumentResult> {
        self.0
            .compare_and_swap_content(id, expected_revision, content, now_unix_seconds)
            .map_err(MezError::from)
    }

    pub(crate) fn delete(&self, id: &str) -> Result<bool> {
        self.0.delete(id).map_err(MezError::from)
    }
}

pub(super) fn default_context_document_database_path(config_root: impl AsRef<Path>) -> PathBuf {
    config_root.as_ref().join("context-documents.sqlite")
}

#[cfg(test)]
mod tests;
