//! Persistence for the bridge crate.

// Only tests use this storage until the Bitcoin observer writes to it.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod bitcoin_observer;
pub(crate) mod error;
mod macros;
pub(crate) mod status;
pub(crate) mod traits;
pub(crate) mod types;
pub(crate) mod withdrawal_index;

pub use status::db::BridgeStatusDbSled;
pub use withdrawal_index::db::WithdrawalIndexerDbSled;
