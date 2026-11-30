use bitcoin::OutPoint;
use strata_identifiers::L1Height;

use crate::db::types::DbWithdrawalEventKey;

/// Violated withdrawal-index invariant.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum WithdrawalIndexConsistencyError {
    #[error("withdrawal sequence overflow at {0}")]
    SeqOverflow(u64),

    #[error("withdrawal sequence {0} is already occupied")]
    SeqOccupied(u64),

    #[error("withdrawal event index inconsistent for {0:?}: first_seq {1}, count {2}")]
    EventIndexInconsistent(DbWithdrawalEventKey, u64, u32),
}

/// Inconsistent block observations or deposit rows.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum BitcoinObserverConsistencyError {
    #[error("Bitcoin block observations already exist at height {0}")]
    BlockAlreadyExists(L1Height),

    #[error("Bitcoin block observations are missing at height {0}")]
    MissingBlock(L1Height),

    #[error("Bitcoin block observations at height {0} belong to a different block")]
    BlockMismatch(L1Height),

    #[error("deposit request row already exists: {0}")]
    RequestAlreadyExists(OutPoint),

    #[error("deposit request row is missing: {0}")]
    MissingRequest(OutPoint),

    #[error("deposit request already has a spend: {0}")]
    SpendAlreadyExists(OutPoint),

    #[error("request in deposit row does not match the block observations: {0}")]
    RequestMismatch(OutPoint),

    #[error("deposit request still has a spend from a later block: {0}")]
    RequestStillSpent(OutPoint),

    #[error("spend in deposit row does not match the block observations: {0}")]
    SpendMismatch(OutPoint),
}

/// Error returned by bridge database implementations.
#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("withdrawal event contains no requests")]
    EmptyWithdrawalEvent,

    #[error("withdrawal event expands to too many requests: {0}")]
    TooManyWithdrawalEventRequests(usize),

    #[error("withdrawal event key mismatch: expected {expected:?}, got {got:?}")]
    WithdrawalEventKeyMismatch {
        expected: DbWithdrawalEventKey,
        got: DbWithdrawalEventKey,
    },

    #[error(transparent)]
    WithdrawalIndexConsistency(#[from] WithdrawalIndexConsistencyError),

    #[error(transparent)]
    BitcoinObserverConsistency(#[from] BitcoinObserverConsistencyError),

    #[error(transparent)]
    Sled(#[from] typed_sled::error::Error),
}

impl DbError {
    /// Whether the failure was caused by storage I/O.
    pub(crate) fn is_io(&self) -> bool {
        matches!(
            self,
            Self::Sled(typed_sled::error::Error::SledError(sled::Error::Io(_)))
        )
    }
}

impl From<sled::Error> for DbError {
    fn from(value: sled::Error) -> Self {
        Self::Sled(value.into())
    }
}

/// Result of a bridge database operation.
pub type DbResult<T> = Result<T, DbError>;
