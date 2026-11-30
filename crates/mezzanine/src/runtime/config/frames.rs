//! Product re-export of the pure frame and keybinding settings readers.
//!
//! Frame templates, pane-status rails and keybinding materialization now live in
//! `mez-config`, which owns the decoded document and its effective projection.
//! Terminal layout, overflow menus, providers and command dispatch stay here.

pub(crate) use mez_config::frames::*;
