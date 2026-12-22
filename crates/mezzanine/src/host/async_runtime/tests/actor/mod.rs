//! Actor-owned async-runtime behavior tests.

mod agent_provider;
mod clients;
mod events;
/// Complete initial fork ownership through actual admission and persistence.
mod initial_transcripts;
mod lifecycle;
mod objective_mirror;
mod panes;
mod persistence;
mod primary_config_publication;
mod provider_config_continuation;
mod provider_dispatch;
mod provider_forks;
mod provider_persistence_observers;
mod provider_persistence_panics;
mod provider_persistence_steps;
mod provider_retries;
mod receipt_admission;
mod rendering;
mod saved_fork;
