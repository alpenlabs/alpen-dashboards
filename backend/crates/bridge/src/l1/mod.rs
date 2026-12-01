//! Bitcoin L1 data access and deposit recognition.

// Only tests use these parsers until the Bitcoin observer consumes them.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod deposits;
pub(crate) mod esplora;
// Only tests build observations until the Bitcoin observer records them.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod observations;
#[cfg(test)]
pub(crate) mod test_utils;
