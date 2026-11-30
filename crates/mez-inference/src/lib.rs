//! Per-wire provider dialects and the inference driver contract.
//!
//! This crate owns request/response shaping for the OpenAI Chat Completions,
//! DeepSeek and Anthropic Messages dialects plus the traits a driver
//! implements them against. It carries no credential store, no observer or
//! monitor layer, no native claim/budget/settlement and no vendor selection:
//! callers choose the endpoint, the credential and the dialect.

pub mod anthropic;
pub mod chat_dialect;
pub mod custody;
pub mod deepseek;
pub mod driver;
pub mod error;
pub mod errors;
pub mod exchange;
pub mod openai_chat_completions;
pub mod openai_responses;
pub mod progress;

pub use error::{InferenceError, InferenceErrorKind, Result};
