use bitcoin::OutPoint;
use strata_bridge_primitives::types::DepositIdx;
use strata_identifiers::{L1BlockCommitment, L1Height};

use crate::{
    db::{
        error::DbResult,
        types::{
            BitcoinObserverState, BridgeDepositStatus, BridgeStatusDbSnapshot, DbIndexerState,
            DbWithdrawalEventIndex, DbWithdrawalRequest, DbWithdrawalRequestRow,
        },
    },
    l1::observations::{BlockObservations, ObservedDeposit},
    types::{
        ReimbursementStatusCursor, WithdrawalInfo, WithdrawalPairing, WithdrawalPairingCursor,
        WithdrawalStatusCursor,
    },
};

/// Storage contract for indexed EVM withdrawal-intent events.
///
/// This trait owns the FIFO sequence of expanded `WithdrawalIntentEvent`
/// requests, idempotent insertion via the event-key reverse index, and the
/// indexer's [`DbIndexerState`].
pub trait WithdrawalIndexerDb: Send + Sync + 'static {
    /// Returns the stored state for an indexer task.
    fn get_indexer_state(&self, task: &str) -> DbResult<Option<DbIndexerState>>;

    /// Stores the state for an indexer task.
    fn put_indexer_state(&self, task: &str, state: &DbIndexerState) -> DbResult<()>;

    /// Inserts one EVM withdrawal-intent event expanded into FIFO requests.
    ///
    /// Replaying the same event is idempotent and returns the existing
    /// persisted sequence range.
    fn insert_withdrawal_event(
        &self,
        requests: &[DbWithdrawalRequest],
    ) -> DbResult<DbWithdrawalEventIndex>;

    /// Fetches indexed withdrawal requests in ascending FIFO order.
    ///
    /// The result starts at `start_seq` and contains at most `limit` rows.
    fn fetch_withdrawal_requests_from(
        &self,
        start_seq: u64,
        limit: usize,
    ) -> DbResult<Vec<DbWithdrawalRequestRow>>;

    /// Returns the largest indexed withdrawal sequence number.
    fn max_withdrawal_seq(&self) -> DbResult<Option<u64>>;
}

/// Storage contract for bridge status rows, pairings, and cursors.
pub trait BridgeStatusDb: Send + Sync + 'static {
    /// Loads all persisted status rows, pairings, and cursors.
    fn get_status_snapshot(&self) -> DbResult<BridgeStatusDbSnapshot>;

    /// Atomically stores deposit statuses and flushes them before returning success.
    ///
    /// A flush error may occur after the batch has been applied.
    fn put_bridge_deposit_statuses(
        &self,
        statuses: &[(OutPoint, BridgeDepositStatus)],
    ) -> DbResult<()>;

    /// Atomically deletes deposit statuses and flushes before returning success.
    ///
    /// Missing statuses are ignored. A flush error may occur after the batch has been applied.
    fn del_bridge_deposit_statuses(&self, outpoints: &[OutPoint]) -> DbResult<()>;

    /// Inserts or replaces one withdrawal status row.
    fn put_withdrawal_info(&self, deposit_idx: DepositIdx, info: &WithdrawalInfo) -> DbResult<()>;

    /// Deletes one withdrawal status row.
    fn del_withdrawal_info(&self, deposit_idx: DepositIdx) -> DbResult<bool>;

    /// Inserts or replaces withdrawal-to-deposit pairings.
    fn put_withdrawal_pairings(&self, pairings: &[WithdrawalPairing]) -> DbResult<()>;

    /// Deletes withdrawal-to-deposit pairing rows in `start..end`.
    fn del_withdrawal_pairings_range(&self, start: DepositIdx, end: DepositIdx) -> DbResult<()>;

    /// Stores the deposit-info polling cursor.
    fn put_deposit_info_cursor(&self, cursor: DepositIdx) -> DbResult<()>;

    /// Stores the withdrawal-pairing cursor.
    fn put_withdrawal_pairing_cursor(&self, cursor: WithdrawalPairingCursor) -> DbResult<()>;

    /// Stores the withdrawal-status polling cursor.
    fn put_withdrawal_status_cursor(&self, cursor: WithdrawalStatusCursor) -> DbResult<()>;

    /// Stores the reimbursement-status polling cursor.
    fn put_reimbursement_status_cursor(&self, cursor: ReimbursementStatusCursor) -> DbResult<()>;
}

/// Storage for observer state, deposit rows and the block observations they derive from.
///
/// Does not validate chain progression and assumes writes are issued sequentially.
/// Reading deposit rows is not atomic with reading observer state; each deposit-row
/// write stores the supplied observer state in the same transaction.
pub trait BitcoinObserverDb: Send + Sync + 'static {
    /// Returns the stored scan metadata, tip and revision.
    fn get_observer_state(&self) -> DbResult<Option<BitcoinObserverState>>;

    /// Stores caller-supplied observer state without changing observations.
    fn put_observer_state(&self, state: &BitcoinObserverState) -> DbResult<()>;

    /// Returns a deposit row by its request outpoint.
    fn get_deposit(&self, outpoint: OutPoint) -> DbResult<Option<ObservedDeposit>>;

    /// Returns all stored deposit rows in unspecified order.
    fn get_deposits(&self) -> DbResult<Vec<ObservedDeposit>>;

    /// Atomically deletes the given deposit rows and stores state.
    ///
    /// A missing row returns an error and leaves all records unchanged.
    fn del_deposits(&self, outpoints: &[OutPoint], state: &BitcoinObserverState) -> DbResult<()>;

    /// Returns the observations stored at a Bitcoin block height.
    fn get_block_observations(&self, height: L1Height) -> DbResult<Option<BlockObservations>>;

    /// Atomically inserts observations, applies their requests and spends, and stores state.
    ///
    /// Rejects an occupied height, existing request, missing spent request or existing spend.
    /// Requests are inserted before spends. Integrity failures leave all records unchanged.
    fn put_block_observations(
        &self,
        block: &BlockObservations,
        state: &BitcoinObserverState,
    ) -> DbResult<()>;

    /// Atomically reverts `block`'s deposit-row changes, deletes its manifest and stores state.
    ///
    /// Clears matching spends before deleting matching requests. A missing manifest, a
    /// manifest for another block, or mismatched rows return an error and leave all
    /// records unchanged.
    fn del_block_observations(
        &self,
        block: L1BlockCommitment,
        state: &BitcoinObserverState,
    ) -> DbResult<()>;

    /// Deletes manifests at or below `height`, preserving deposit rows and observer state.
    fn prune_block_observations_to_height(&self, height: L1Height) -> DbResult<()>;
}
