//! Persistence for observed Bitcoin deposits and scan progress.

pub(crate) mod db;
mod deposit_rows;
pub(crate) mod schema;

#[cfg(test)]
pub(crate) mod mock;
#[cfg(test)]
pub(crate) mod test_utils;
