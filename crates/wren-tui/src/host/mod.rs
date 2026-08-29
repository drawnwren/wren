//! Host box: workspace primitives and the typed contract features call.

pub mod contract;
pub mod workspace;

pub use contract::Host;
pub use workspace::{git_branch_for, git_root_for};
