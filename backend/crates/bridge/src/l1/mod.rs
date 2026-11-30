//! Bitcoin L1 data access and deposit recognition.

// Only tests use these parsers until the Bitcoin observer consumes them.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod deposits;
pub(crate) mod esplora;
// Only tests build observations until the Bitcoin observer records them.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod observations;
// Only tests use parameter loading until the Bitcoin observer consumes it.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod params;
// Only tests use the Bitcoin source until the observer consumes it.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod rpc;
#[cfg(test)]
pub(crate) mod test_utils;
