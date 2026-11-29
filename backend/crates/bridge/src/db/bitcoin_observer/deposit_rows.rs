//! Deposit-row changes from applying or reverting block observations.

use std::collections::{BTreeMap, BTreeSet};

use bitcoin::OutPoint;

use crate::{
    db::error::BitcoinObserverConsistencyError,
    l1::observations::{
        BlockObservations, ObservedDeposit, ObservedDepositSpend, TransactionInclusion,
    },
};

/// Returns the request outpoints read and written when applying or reverting a manifest.
pub(super) fn affected_outpoints(block: &BlockObservations) -> BTreeSet<OutPoint> {
    block
        .requests
        .iter()
        .map(|request| request.outpoint())
        .chain(block.spends.iter().map(|spend| spend.request_outpoint))
        .collect()
}

/// Applies a manifest to the existing rows for its affected outpoints.
/// Missing keys represent requests without a stored deposit row.
pub(super) fn apply_block_observations(
    block: &BlockObservations,
    mut rows: BTreeMap<OutPoint, ObservedDeposit>,
) -> Result<BTreeMap<OutPoint, ObservedDeposit>, BitcoinObserverConsistencyError> {
    // Requests come first so a block can include both a DRT and its spend.
    for request in &block.requests {
        let outpoint = request.outpoint();
        if rows.contains_key(&outpoint) {
            return Err(BitcoinObserverConsistencyError::RequestAlreadyExists(
                outpoint,
            ));
        }
        rows.insert(
            outpoint,
            ObservedDeposit {
                request: request.clone(),
                spend: None,
            },
        );
    }
    for spend in &block.spends {
        let row = rows.get_mut(&spend.request_outpoint).ok_or(
            BitcoinObserverConsistencyError::MissingRequest(spend.request_outpoint),
        )?;
        if row.spend.is_some() {
            return Err(BitcoinObserverConsistencyError::SpendAlreadyExists(
                spend.request_outpoint,
            ));
        }
        row.spend = Some(ObservedDepositSpend {
            inclusion: TransactionInclusion {
                block: block.block,
                position: spend.position,
            },
            spend: spend.spend,
        });
    }
    Ok(rows)
}

/// Reverts a manifest against its affected rows, returning replacements or deletions.
pub(super) fn revert_block_observations(
    block: &BlockObservations,
    mut rows: BTreeMap<OutPoint, ObservedDeposit>,
) -> Result<BTreeMap<OutPoint, Option<ObservedDeposit>>, BitcoinObserverConsistencyError> {
    // Clear spends before deleting requests introduced by this same manifest.
    for spend in &block.spends {
        let row = rows.get_mut(&spend.request_outpoint).ok_or(
            BitcoinObserverConsistencyError::MissingRequest(spend.request_outpoint),
        )?;
        let expected = ObservedDepositSpend {
            inclusion: TransactionInclusion {
                block: block.block,
                position: spend.position,
            },
            spend: spend.spend,
        };
        if row.spend.as_ref() != Some(&expected) {
            return Err(BitcoinObserverConsistencyError::SpendMismatch(
                spend.request_outpoint,
            ));
        }
        row.spend = None;
    }
    for request in &block.requests {
        let outpoint = request.outpoint();
        let row = rows
            .get(&outpoint)
            .ok_or(BitcoinObserverConsistencyError::MissingRequest(outpoint))?;
        if &row.request != request {
            return Err(BitcoinObserverConsistencyError::RequestMismatch(outpoint));
        }
        if row.spend.is_some() {
            return Err(BitcoinObserverConsistencyError::RequestStillSpent(outpoint));
        }
        rows.remove(&outpoint);
    }
    Ok(affected_outpoints(block)
        .into_iter()
        .map(|outpoint| (outpoint, rows.remove(&outpoint)))
        .collect())
}
