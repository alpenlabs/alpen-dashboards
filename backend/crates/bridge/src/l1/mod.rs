//! Bitcoin L1 data access and deposit recognition.

pub(crate) mod deposits;
pub(crate) mod esplora;
// Only tests build observations until the Bitcoin observer records them.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod observations;
// Only tests drive observation until the background task is wired.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod observer;
// Only tests load protocol parameters until the background task is wired.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod params;
// Only tests construct the Bitcoin RPC client until the background task is wired.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod rpc;
#[cfg(test)]
pub(crate) mod test_utils;
