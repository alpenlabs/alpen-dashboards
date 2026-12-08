//! In-memory storage for Bitcoin block observations and their deposit rows.

use std::{collections::BTreeMap, sync::RwLock};

use bitcoin::OutPoint;
use strata_identifiers::{L1BlockCommitment, L1Height};

use super::deposit_rows::{
    affected_outpoints, apply_block_observations, revert_block_observations,
};
use crate::{
    db::{
        error::{BitcoinObserverConsistencyError, DbResult},
        traits::BitcoinObserverDb,
        types::BitcoinObserverState,
    },
    l1::observations::{BlockObservations, ObservedDeposit, ObservedDepositSpend},
};

#[derive(Debug, Default)]
struct BitcoinObserverStore {
    state: Option<BitcoinObserverState>,
    rows: BTreeMap<OutPoint, ObservedDeposit>,
    archived_spends: BTreeMap<OutPoint, ObservedDepositSpend>,
    observations: BTreeMap<L1Height, BlockObservations>,
}

/// In-memory Bitcoin observer database for tests.
#[derive(Debug, Default)]
pub(crate) struct MockBitcoinObserverDb {
    store: RwLock<BitcoinObserverStore>,
}

impl MockBitcoinObserverDb {
    /// Replaces a deposit row to exercise detection of inconsistent storage.
    pub(super) fn set_deposit(&self, outpoint: OutPoint, row: Option<ObservedDeposit>) {
        let mut store = self.store.write().expect("mock store");
        match row {
            Some(row) => {
                store.rows.insert(outpoint, row);
            }
            None => {
                store.rows.remove(&outpoint);
            }
        }
    }
}

impl BitcoinObserverDb for MockBitcoinObserverDb {
    fn get_observer_state(&self) -> DbResult<Option<BitcoinObserverState>> {
        Ok(self.store.read().expect("mock store").state.clone())
    }

    fn put_observer_state(&self, state: &BitcoinObserverState) -> DbResult<()> {
        self.store.write().expect("mock store").state = Some(state.clone());
        Ok(())
    }

    fn get_deposit(&self, outpoint: OutPoint) -> DbResult<Option<ObservedDeposit>> {
        Ok(self
            .store
            .read()
            .expect("mock store")
            .rows
            .get(&outpoint)
            .cloned())
    }

    fn get_deposits(&self) -> DbResult<Vec<ObservedDeposit>> {
        Ok(self
            .store
            .read()
            .expect("mock store")
            .rows
            .values()
            .cloned()
            .collect())
    }

    fn get_archived_spend(&self, outpoint: OutPoint) -> DbResult<Option<ObservedDepositSpend>> {
        Ok(self
            .store
            .read()
            .expect("mock store")
            .archived_spends
            .get(&outpoint)
            .cloned())
    }

    fn del_deposits(&self, outpoints: &[OutPoint], state: &BitcoinObserverState) -> DbResult<()> {
        let mut store = self.store.write().expect("mock store");
        // Validate every row before deleting any, so a rejection leaves the store unchanged.
        if let Some(missing) = outpoints
            .iter()
            .find(|outpoint| !store.rows.contains_key(outpoint))
        {
            return Err(BitcoinObserverConsistencyError::MissingRequest(*missing).into());
        }
        for outpoint in outpoints {
            if let Some(spend) = store.rows.remove(outpoint).and_then(|row| row.spend) {
                store.archived_spends.insert(*outpoint, spend);
            }
        }
        store.state = Some(state.clone());
        Ok(())
    }

    fn get_block_observations(&self, height: L1Height) -> DbResult<Option<BlockObservations>> {
        Ok(self
            .store
            .read()
            .expect("mock store")
            .observations
            .get(&height)
            .cloned())
    }

    fn put_block_observations(
        &self,
        block: &BlockObservations,
        state: &BitcoinObserverState,
    ) -> DbResult<()> {
        let mut store = self.store.write().expect("mock store");
        if store.observations.contains_key(&block.block.height) {
            return Err(
                BitcoinObserverConsistencyError::BlockAlreadyExists(block.block.height).into(),
            );
        }
        let rows = affected_outpoints(block)
            .into_iter()
            .filter_map(|outpoint| {
                store
                    .rows
                    .get(&outpoint)
                    .cloned()
                    .map(|row| (outpoint, row))
            })
            .collect();
        let updates = apply_block_observations(block, rows)?;
        store.rows.extend(updates);
        store.observations.insert(block.block.height, block.clone());
        store.state = Some(state.clone());
        Ok(())
    }

    fn del_block_observations(
        &self,
        expected: L1BlockCommitment,
        state: &BitcoinObserverState,
    ) -> DbResult<()> {
        let height = expected.height();
        let mut store = self.store.write().expect("mock store");
        let block = store
            .observations
            .get(&height)
            .ok_or(BitcoinObserverConsistencyError::MissingBlock(height))?;
        if block.block != expected {
            return Err(BitcoinObserverConsistencyError::BlockMismatch(height).into());
        }
        let rows = affected_outpoints(block)
            .into_iter()
            .filter_map(|outpoint| {
                store
                    .rows
                    .get(&outpoint)
                    .cloned()
                    .map(|row| (outpoint, row))
            })
            .collect();
        let updates = revert_block_observations(block, rows)?;
        for (outpoint, row) in updates {
            match row {
                Some(row) => {
                    store.rows.insert(outpoint, row);
                }
                None => {
                    store.rows.remove(&outpoint);
                }
            }
        }
        store.observations.remove(&height);
        store.state = Some(state.clone());
        Ok(())
    }

    fn prune_block_observations_to_height(&self, height: L1Height) -> DbResult<()> {
        self.store
            .write()
            .expect("mock store")
            .observations
            .retain(|stored_height, _| *stored_height > height);
        Ok(())
    }
}
