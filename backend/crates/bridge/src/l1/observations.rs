//! Bitcoin deposit observations and transaction inclusions.

use bitcoin::{OutPoint, Transaction};
use serde::{Deserialize, Serialize};
use strata_asm_common::L1TxIndex;
use strata_identifiers::L1BlockCommitment;

use super::deposits::{deposit_request_outpoint, DepositSpend};

/// Position of a transaction in its containing block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransactionInclusion {
    /// Block containing the transaction.
    pub(crate) block: L1BlockCommitment,
    /// Index of the transaction within the block.
    pub(crate) position: L1TxIndex,
}

/// An observed deposit request transaction and its Bitcoin inclusion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedDepositRequest {
    /// Deposit request transaction (DRT) without witnesses.
    tx: Transaction,
    /// Where the DRT was included.
    pub(crate) inclusion: TransactionInclusion,
}

impl ObservedDepositRequest {
    /// Drops the DRT's witnesses, which do not affect its txid or request fields.
    pub(crate) fn new(mut tx: Transaction, inclusion: TransactionInclusion) -> Self {
        for input in &mut tx.input {
            input.witness.clear();
        }
        Self { tx, inclusion }
    }

    /// Deposit request transaction (DRT) without witnesses.
    pub(crate) fn tx(&self) -> &Transaction {
        &self.tx
    }

    /// Returns the request output spent by a deposit or reclaim transaction.
    pub fn outpoint(&self) -> OutPoint {
        deposit_request_outpoint(self.tx.compute_txid())
    }
}

/// A classified request spend and its Bitcoin inclusion record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedDepositSpend {
    /// Where the spending transaction was included.
    pub(crate) inclusion: TransactionInclusion,
    /// Spending transaction ID and its classification.
    pub(crate) spend: DepositSpend,
}

/// A request and its optional spend, identified by the request's output rather than a bridge index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedDeposit {
    /// Request whose output identifies this row.
    pub(crate) request: ObservedDepositRequest,
    /// Spend of the request output, once observed.
    pub(crate) spend: Option<ObservedDepositSpend>,
}

impl ObservedDeposit {
    /// Returns the deposit request outpoint identifying this row.
    pub fn outpoint(&self) -> OutPoint {
        self.request.outpoint()
    }
}

/// A request spend included in the enclosing manifest's block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockDepositSpend {
    /// DRT output this transaction spends.
    pub(crate) request_outpoint: OutPoint,
    /// Spending transaction ID and its classification.
    pub(crate) spend: DepositSpend,
    /// Index of the spending transaction within the manifest's block.
    pub(crate) position: L1TxIndex,
}

/// Deposit observations introduced while processing one Bitcoin block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockObservations {
    /// Block containing these observations.
    pub(crate) block: L1BlockCommitment,
    /// Parent block, or `None` for genesis.
    pub(crate) parent: Option<L1BlockCommitment>,
    /// Deposit requests included in this block.
    pub(crate) requests: Vec<ObservedDepositRequest>,
    /// Spends of tracked request outputs included in this block.
    pub(crate) spends: Vec<BlockDepositSpend>,
}
