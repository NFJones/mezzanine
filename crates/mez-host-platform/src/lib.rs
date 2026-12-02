//! Native host operations, independent of product state and supervision.

pub mod native_clock;
#[cfg(unix)]
pub mod ownership;
pub mod power_inhibition;
pub mod process;
pub mod shell;
