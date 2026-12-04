//! Types shared by DB traits and implementations.

use bitcoin::{hashes::sha256, BlockHash, OutPoint, Txid};
use serde::{Deserialize, Serialize};
use strata_bridge_primitives::types::DepositIdx;
use strata_bridge_rpc::types::RpcDepositStatus;
use strata_identifiers::L1BlockCommitment;
use strata_primitives::buf::Buf32;

use crate::types::{
    ReimbursementStatusCursor, WithdrawalInfo, WithdrawalPairing, WithdrawalPairingCursor,
    WithdrawalStatusCursor,
};

/// Deposit status reported by the bridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BridgeDepositStatus {
    /// The bridge is processing the deposit request.
    InProgress,
    /// The bridge reported that the deposit failed, so the user can reclaim it.
    Reclaimable,
    /// The bridge reported a completed deposit.
    Complete {
        /// Transaction ID of the deposit reported by the bridge.
        deposit_txid: Txid,
    },
}

impl From<&RpcDepositStatus> for BridgeDepositStatus {
    fn from(status: &RpcDepositStatus) -> Self {
        match status {
            RpcDepositStatus::InProgress => Self::InProgress,
            RpcDepositStatus::Failed { .. } => Self::Reclaimable,
            RpcDepositStatus::Complete { deposit_txid } => Self::Complete {
                deposit_txid: *deposit_txid,
            },
        }
    }
}

/// Assembled snapshot of bridge-status cursors.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StatusCursors {
    pub(crate) deposit_info: DepositIdx,
    pub(crate) withdrawal_pairing: WithdrawalPairingCursor,
    pub(crate) withdrawal_status: WithdrawalStatusCursor,
    pub(crate) reimbursement_status: ReimbursementStatusCursor,
}

impl StatusCursors {
    pub fn new(
        deposit_info: DepositIdx,
        withdrawal_pairing: WithdrawalPairingCursor,
        withdrawal_status: WithdrawalStatusCursor,
        reimbursement_status: ReimbursementStatusCursor,
    ) -> Self {
        Self {
            deposit_info,
            withdrawal_pairing,
            withdrawal_status,
            reimbursement_status,
        }
    }
}

/// Snapshot of all persisted bridge-status rows and cursors.
#[derive(Debug, Clone)]
pub struct BridgeStatusDbSnapshot {
    pub(crate) bridge_deposit_statuses: Vec<(OutPoint, BridgeDepositStatus)>,
    pub(crate) withdrawals: Vec<(DepositIdx, WithdrawalInfo)>,
    pub(crate) withdrawal_pairings: Vec<WithdrawalPairing>,
    pub(crate) cursors: StatusCursors,
}

impl BridgeStatusDbSnapshot {
    pub fn new(
        bridge_deposit_statuses: Vec<(OutPoint, BridgeDepositStatus)>,
        withdrawals: Vec<(DepositIdx, WithdrawalInfo)>,
        withdrawal_pairings: Vec<WithdrawalPairing>,
        cursors: StatusCursors,
    ) -> Self {
        Self {
            bridge_deposit_statuses,
            withdrawals,
            withdrawal_pairings,
            cursors,
        }
    }
}

/// Indexer checkpoint. Tracks the highest block number that has been fully
/// processed; the next scan resumes from `last_scanned_block + 1`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbIndexerState {
    pub(crate) last_scanned_block: u64,
}

impl DbIndexerState {
    pub fn new(last_scanned_block: u64) -> Self {
        Self { last_scanned_block }
    }
}

/// Identity of one `WithdrawalIntentEvent` emitted on the EVM chain.
///
/// `(tx_hash, log_index)` is unique per chain — used to deduplicate the same
/// event when re-scanned (e.g. after restart or overlap). `log_index` is the
/// EVM RPC `logIndex` for the block log, not a transaction-local index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct DbWithdrawalEventKey {
    pub(crate) tx_hash: Buf32,
    pub(crate) log_index: u64,
}

impl DbWithdrawalEventKey {
    pub fn new(tx_hash: Buf32, log_index: u64) -> Self {
        Self { tx_hash, log_index }
    }
}

impl From<&DbWithdrawalRequest> for DbWithdrawalEventKey {
    fn from(value: &DbWithdrawalRequest) -> Self {
        Self {
            tx_hash: value.tx_hash,
            log_index: value.log_index,
        }
    }
}

/// Reverse index entry for a fully persisted withdrawal-intent event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbWithdrawalEventIndex {
    pub(crate) first_seq: u64,
    pub(crate) count: u32,
}

impl DbWithdrawalEventIndex {
    pub fn new(first_seq: u64, count: u32) -> Self {
        Self { first_seq, count }
    }
}

/// One single-denom withdrawal request expanded from a withdrawal-intent event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbWithdrawalRequest {
    /// EVM transaction hash that emitted the event.
    pub(crate) tx_hash: Buf32,

    /// EVM RPC `logIndex` for the block log.
    pub(crate) log_index: u64,

    /// Withdrawal sub-index from the event payload (`WithdrawalIntent.idx`).
    pub(crate) sub_idx: u32,

    /// Withdrawal amount in satoshis.
    pub(crate) amount_sats: u64,

    /// Destination descriptor bytes (BOSD).
    pub(crate) destination: Vec<u8>,

    /// Operator selected by the bridge for this withdrawal.
    pub(crate) selected_operator: u32,

    /// EVM block number that contained the event.
    pub(crate) block_number: u64,
}

impl DbWithdrawalRequest {
    pub fn new(
        tx_hash: Buf32,
        log_index: u64,
        sub_idx: u32,
        amount_sats: u64,
        destination: Vec<u8>,
        selected_operator: u32,
        block_number: u64,
    ) -> Self {
        Self {
            tx_hash,
            log_index,
            sub_idx,
            amount_sats,
            destination,
            selected_operator,
            block_number,
        }
    }
}

/// Indexed withdrawal request row returned from the withdrawal-index DB.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbWithdrawalRequestRow {
    pub(crate) seq: u64,
    pub(crate) request: DbWithdrawalRequest,
}

impl DbWithdrawalRequestRow {
    pub fn new(seq: u64, request: DbWithdrawalRequest) -> Self {
        Self { seq, request }
    }
}

/// Network and parsed protocol parameters bound to stored observations.
/// Changing any of these requires an explicit rescan into a new database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BitcoinObserverDbMetadata {
    /// Genesis block hash identifying the Bitcoin network.
    pub(crate) genesis_hash: BlockHash,
    /// Hash of the bridge parameters the stored observations were validated with.
    pub(crate) params_hash: sha256::Hash,
}

/// Persisted observer state; the block advances atomically with its observations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BitcoinObserverState {
    /// Network and parameters the stored observations belong to.
    pub(crate) metadata: BitcoinObserverDbMetadata,
    /// Last processed block or initial scan anchor, if set.
    pub(crate) last_processed_block: Option<L1BlockCommitment>,
    /// Observer-supplied counter, stored atomically with each block application and rollback.
    pub(crate) revision: u64,
}
