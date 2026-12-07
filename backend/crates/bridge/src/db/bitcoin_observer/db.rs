//! Atomic storage of Bitcoin block observations and their deposit rows.

use std::{collections::BTreeMap, path::Path};

use anyhow::Context;
use bitcoin::OutPoint;
use sled::transaction::{ConflictableTransactionResult, TransactionError, TransactionResult};
use strata_identifiers::{L1BlockCommitment, L1Height};
use typed_sled::{
    error::Error as TypedSledError, transaction::SledTransactional, SledDb, SledTree,
};

use super::{
    deposit_rows::{affected_outpoints, apply_block_observations, revert_block_observations},
    schema::{
        ArchivedDepositSpendSchema, BitcoinObserverStateSchema, BlockObservationsSchema,
        DepositObservationSchema,
    },
};
use crate::{
    db::{
        error::{BitcoinObserverConsistencyError, DbResult},
        traits::BitcoinObserverDb,
        types::BitcoinObserverState,
    },
    l1::observations::{BlockObservations, ObservedDeposit, ObservedDepositSpend},
};

const OBSERVER_STATE_KEY: u8 = 0;

/// Sled-backed observations under datadir/bitcoin_observer.
/// Each manifest, its deposit-row changes and observer state commit in one transaction.
#[derive(Debug)]
pub struct BitcoinObserverDbSled {
    _db: SledDb,
    observer_state: SledTree<BitcoinObserverStateSchema>,
    deposits: SledTree<DepositObservationSchema>,
    archived_spends: SledTree<ArchivedDepositSpendSchema>,
    observations: SledTree<BlockObservationsSchema>,
}

impl BitcoinObserverDbSled {
    /// Open the observer database under datadir/bitcoin_observer.
    pub fn open(datadir: impl AsRef<Path>) -> anyhow::Result<Self> {
        let path = datadir.as_ref().join("bitcoin_observer");
        std::fs::create_dir_all(&path)
            .with_context(|| format!("create Bitcoin observer db dir {}", path.display()))?;
        let sled_db = sled::open(&path)
            .with_context(|| format!("open Bitcoin observer sled db at {}", path.display()))?;
        // typed-sled codec errors are not Send + Sync, so preserve their description at this boundary.
        Self::from_sled_db(sled_db)
            .map_err(|error| anyhow::anyhow!("initialize Bitcoin observer trees: {error}"))
    }

    #[cfg(test)]
    pub(crate) fn open_temporary() -> anyhow::Result<Self> {
        let sled_db = sled::Config::new()
            .temporary(true)
            .open()
            .context("open temporary Bitcoin observer database")?;
        Self::from_sled_db(sled_db).map_err(|error| {
            anyhow::anyhow!("initialize temporary Bitcoin observer trees: {error}")
        })
    }

    fn from_sled_db(sled_db: sled::Db) -> DbResult<Self> {
        let db = SledDb::new(sled_db)?;
        Ok(Self {
            observer_state: db.get_tree::<BitcoinObserverStateSchema>()?,
            deposits: db.get_tree::<DepositObservationSchema>()?,
            archived_spends: db.get_tree::<ArchivedDepositSpendSchema>()?,
            observations: db.get_tree::<BlockObservationsSchema>()?,
            _db: db,
        })
    }

    /// Replaces a deposit row to exercise detection of inconsistent storage.
    #[cfg(test)]
    pub(super) fn set_deposit(&self, outpoint: OutPoint, row: Option<ObservedDeposit>) {
        match row {
            Some(row) => self
                .deposits
                .insert(&outpoint, &row)
                .expect("replace deposit row"),
            None => self.deposits.remove(&outpoint).expect("remove deposit row"),
        }
    }
}

impl BitcoinObserverDb for BitcoinObserverDbSled {
    fn get_observer_state(&self) -> DbResult<Option<BitcoinObserverState>> {
        Ok(self.observer_state.get(&OBSERVER_STATE_KEY)?)
    }

    fn put_observer_state(&self, state: &BitcoinObserverState) -> DbResult<()> {
        self.observer_state.insert(&OBSERVER_STATE_KEY, state)?;
        Ok(())
    }

    fn get_deposit(&self, outpoint: OutPoint) -> DbResult<Option<ObservedDeposit>> {
        Ok(self.deposits.get(&outpoint)?)
    }

    fn get_archived_spend(&self, outpoint: OutPoint) -> DbResult<Option<ObservedDepositSpend>> {
        Ok(self.archived_spends.get(&outpoint)?)
    }

    fn get_deposits(&self) -> DbResult<Vec<ObservedDeposit>> {
        self.deposits
            .iter()
            .map(|entry| entry.map(|(_, row)| row).map_err(Into::into))
            .collect()
    }

    fn del_deposits(&self, outpoints: &[OutPoint], state: &BitcoinObserverState) -> DbResult<()> {
        map_tx_result(
            (&self.observer_state, &self.deposits, &self.archived_spends).transaction(
                |(observer_state, deposits, archived_spends)| {
                    for outpoint in outpoints {
                        let Some(row) = deposits.take(outpoint)? else {
                            return abort_tx(BitcoinObserverConsistencyError::MissingRequest(
                                *outpoint,
                            ));
                        };
                        if let Some(spend) = row.spend {
                            archived_spends.insert(outpoint, &spend)?;
                        }
                    }
                    observer_state.insert(&OBSERVER_STATE_KEY, state)?;
                    Ok(())
                },
            ),
        )
    }

    fn get_block_observations(&self, height: L1Height) -> DbResult<Option<BlockObservations>> {
        Ok(self.observations.get(&height)?)
    }

    fn put_block_observations(
        &self,
        block: &BlockObservations,
        state: &BitcoinObserverState,
    ) -> DbResult<()> {
        map_tx_result(
            (&self.observer_state, &self.deposits, &self.observations).transaction(
                |(observer_state, deposits, observations)| {
                    if observations.get(&block.block.height)?.is_some() {
                        return abort_tx(BitcoinObserverConsistencyError::BlockAlreadyExists(
                            block.block.height,
                        ));
                    }
                    let mut rows = BTreeMap::new();
                    for outpoint in affected_outpoints(block) {
                        if let Some(row) = deposits.get(&outpoint)? {
                            rows.insert(outpoint, row);
                        }
                    }
                    let updates =
                        apply_block_observations(block, rows).map_err(TypedSledError::abort)?;
                    for (outpoint, row) in updates {
                        deposits.insert(&outpoint, &row)?;
                    }
                    observations.insert(&block.block.height, block)?;
                    observer_state.insert(&OBSERVER_STATE_KEY, state)?;
                    Ok(())
                },
            ),
        )
    }

    fn del_block_observations(
        &self,
        expected: L1BlockCommitment,
        state: &BitcoinObserverState,
    ) -> DbResult<()> {
        let height = expected.height();
        map_tx_result(
            (&self.observer_state, &self.deposits, &self.observations).transaction(
                |(observer_state, deposits, observations)| {
                    let Some(block) = observations.get(&height)? else {
                        return abort_tx(BitcoinObserverConsistencyError::MissingBlock(height));
                    };
                    if block.block != expected {
                        return abort_tx(BitcoinObserverConsistencyError::BlockMismatch(height));
                    }
                    let mut rows = BTreeMap::new();
                    for outpoint in affected_outpoints(&block) {
                        if let Some(row) = deposits.get(&outpoint)? {
                            rows.insert(outpoint, row);
                        }
                    }
                    let updates =
                        revert_block_observations(&block, rows).map_err(TypedSledError::abort)?;
                    for (outpoint, row) in updates {
                        match row {
                            Some(row) => deposits.insert(&outpoint, &row)?,
                            None => deposits.remove(&outpoint)?,
                        }
                    }
                    observations.remove(&height)?;
                    observer_state.insert(&OBSERVER_STATE_KEY, state)?;
                    Ok(())
                },
            ),
        )
    }

    fn prune_block_observations_to_height(&self, height: L1Height) -> DbResult<()> {
        // The observer serializes writes; pruning only removes manifests, never deposit rows.
        let heights = self
            .observations
            .range(..=height)?
            .map(|entry| entry.map(|(height, _)| height))
            .collect::<Result<Vec<_>, _>>()?;
        map_tx_result((&self.observations,).transaction(|(observations,)| {
            for height in &heights {
                observations.remove(height)?;
            }
            Ok(())
        }))
    }
}

/// Returns a transaction result that makes Sled discard the transaction's writes and
/// report `error` to the caller.
fn abort_tx<T>(
    error: BitcoinObserverConsistencyError,
) -> ConflictableTransactionResult<T, TypedSledError> {
    Err(TypedSledError::abort(error).into())
}

/// Converts a Sled transaction result, recovering aborted consistency errors as `DbError`.
fn map_tx_result<T>(result: TransactionResult<T, TypedSledError>) -> DbResult<T> {
    match result {
        Ok(value) => Ok(value),
        Err(TransactionError::Storage(error)) => Err(error.into()),
        Err(TransactionError::Abort(error)) => {
            match error.downcast_abort::<BitcoinObserverConsistencyError>() {
                Ok(error) => Err(error.into()),
                Err(error) => Err(error.into()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        db::bitcoin_observer::{
            mock::MockBitcoinObserverDb,
            test_utils::{
                assert_all_deposits_are_returned, assert_deleting_deposits_keeps_other_records,
                assert_duplicate_requests_abort_the_block, assert_duplicate_spends_abort_the_block,
                assert_empty_blocks_are_reversible, assert_existing_manifest_is_rejected,
                assert_existing_requests_abort_the_block, assert_existing_spend_aborts_the_block,
                assert_later_spend_prevents_revert, assert_mismatched_request_aborts_revert,
                assert_mismatched_spend_aborts_revert, assert_missing_deposit_aborts_deletion,
                assert_missing_manifest_leaves_state_unchanged,
                assert_missing_request_aborts_revert,
                assert_missing_spent_request_aborts_the_block,
                assert_other_block_manifest_aborts_revert, assert_other_spends_are_reversible,
                assert_pruning_includes_height_zero, assert_pruning_keeps_deposit_rows_and_state,
                assert_reclaims_are_reversible, assert_reverting_spends_keeps_requests,
                assert_same_block_requests_and_spends_are_reversible,
                assert_state_is_stored_as_supplied, initialize_observer_state,
                make_block_observations, make_deposit_spend, make_state, sorted_deposits,
            },
        },
        l1::{
            observations::{ObservedDepositSpend, TransactionInclusion},
            test_utils::TEST_DEPOSIT_INDEX,
        },
        test_utils::make_unique_db_path,
    };

    // Generates the shared storage tests for one backend.
    macro_rules! observer_db_tests {
        ($setup:expr) => {
            #[test]
            fn observer_db_stores_state_as_supplied() {
                let db = $setup;
                assert_state_is_stored_as_supplied(&db);
            }

            #[test]
            fn observer_db_returns_all_deposits() {
                let db = $setup;
                assert_all_deposits_are_returned(&db);
            }

            #[test]
            fn observer_db_deletes_deposits_and_keeps_other_records() {
                let db = $setup;
                assert_deleting_deposits_keeps_other_records(&db);
            }

            #[test]
            fn observer_db_rejects_deleting_missing_deposit() {
                let db = $setup;
                assert_missing_deposit_aborts_deletion(&db);
            }

            #[test]
            fn observer_db_applies_and_reverts_empty_blocks() {
                let db = $setup;
                assert_empty_blocks_are_reversible(&db);
            }

            #[test]
            fn observer_db_reverts_spends_and_keeps_requests() {
                let db = $setup;
                assert_reverting_spends_keeps_requests(&db);
            }

            #[test]
            fn observer_db_reverts_reclaims() {
                let db = $setup;
                assert_reclaims_are_reversible(&db);
            }

            #[test]
            fn observer_db_reverts_other_spends() {
                let db = $setup;
                assert_other_spends_are_reversible(&db);
            }

            #[test]
            fn observer_db_reverts_same_block_requests_and_spends() {
                let db = $setup;
                assert_same_block_requests_and_spends_are_reversible(&db);
            }

            #[test]
            fn observer_db_rejects_an_existing_manifest() {
                let db = $setup;
                assert_existing_manifest_is_rejected(&db);
            }

            #[test]
            fn observer_db_rejects_duplicate_requests() {
                let db = $setup;
                assert_duplicate_requests_abort_the_block(&db);
            }

            #[test]
            fn observer_db_rejects_existing_requests() {
                let db = $setup;
                assert_existing_requests_abort_the_block(&db);
            }

            #[test]
            fn observer_db_rejects_spends_without_requests() {
                let db = $setup;
                assert_missing_spent_request_aborts_the_block(&db);
            }

            #[test]
            fn observer_db_rejects_duplicate_spends() {
                let db = $setup;
                assert_duplicate_spends_abort_the_block(&db);
            }

            #[test]
            fn observer_db_rejects_existing_spends() {
                let db = $setup;
                assert_existing_spend_aborts_the_block(&db);
            }

            #[test]
            fn observer_db_rejects_revert_of_missing_manifest() {
                let db = $setup;
                assert_missing_manifest_leaves_state_unchanged(&db);
            }

            #[test]
            fn observer_db_rejects_revert_of_other_block() {
                let db = $setup;
                assert_other_block_manifest_aborts_revert(&db);
            }

            #[test]
            fn observer_db_rejects_revert_with_later_spends() {
                let db = $setup;
                assert_later_spend_prevents_revert(&db);
            }

            #[test]
            fn observer_db_rejects_mismatched_spend_on_revert() {
                let db = $setup;
                assert_mismatched_spend_aborts_revert(&db, |outpoint, row| {
                    db.set_deposit(outpoint, row)
                });
            }

            #[test]
            fn observer_db_rejects_mismatched_request_on_revert() {
                let db = $setup;
                assert_mismatched_request_aborts_revert(&db, |outpoint, row| {
                    db.set_deposit(outpoint, row)
                });
            }

            #[test]
            fn observer_db_rejects_missing_request_on_revert() {
                let db = $setup;
                assert_missing_request_aborts_revert(&db, |outpoint, row| {
                    db.set_deposit(outpoint, row)
                });
            }

            #[test]
            fn observer_db_prunes_manifests_without_deleting_deposits() {
                let db = $setup;
                assert_pruning_keeps_deposit_rows_and_state(&db);
            }

            #[test]
            fn observer_db_prunes_height_zero() {
                let db = $setup;
                assert_pruning_includes_height_zero(&db);
            }
        };
    }

    mod sled_db {
        use super::*;

        observer_db_tests!(BitcoinObserverDbSled::open_temporary().expect("open DB"));
    }

    mod mock_db {
        use super::*;

        observer_db_tests!(MockBitcoinObserverDb::default());
    }

    /// Opens the observer DB with its Sled handle, which writers flush before a reopen.
    fn open_at(path: &Path) -> (sled::Db, BitcoinObserverDbSled) {
        let sled_db = sled::open(path).expect("open Sled");
        let db = BitcoinObserverDbSled::from_sled_db(sled_db.clone()).expect("open observer DB");
        (sled_db, db)
    }

    #[test]
    fn observer_db_persists_apply_and_revert() {
        let path = make_unique_db_path("bitcoin_observer_manifest_reopen");
        let mut block = make_block_observations(1, &[0]);
        block.spends.push(make_deposit_spend(
            &block.requests[0],
            2,
            TEST_DEPOSIT_INDEX,
        ));
        let state = make_state(Some(block.block), 1);
        let outpoint = block.spends[0].request_outpoint;
        // Persist a request, its spend and their observer state before closing the database.
        {
            let (sled_db, db) = open_at(&path);
            initialize_observer_state(&db);
            db.put_block_observations(&block, &state)
                .expect("store manifest");
            sled_db.flush().expect("flush Sled");
        }
        {
            // Reopened rows must retain both the original request and its confirmed spend.
            let (sled_db, db) = open_at(&path);
            assert_eq!(
                db.get_block_observations(1).expect("manifest"),
                Some(block.clone())
            );
            assert_eq!(db.get_observer_state().expect("state"), Some(state));
            assert_eq!(
                db.get_deposit(outpoint).expect("deposit"),
                Some(ObservedDeposit {
                    request: block.requests[0].clone(),
                    spend: Some(ObservedDepositSpend {
                        inclusion: TransactionInclusion {
                            block: block.block,
                            position: 2
                        },
                        spend: block.spends[0].spend
                    }),
                })
            );

            // Revert using the persisted manifest, then close again to verify that the revert persists.
            db.del_block_observations(block.block, &make_state(block.parent, 2))
                .expect("revert after restart");
            sled_db.flush().expect("flush Sled");
        }
        // The second reopen must expose the reverted observer state without the removed records.
        {
            let (_sled_db, db) = open_at(&path);
            assert_eq!(
                db.get_block_observations(1).expect("deleted manifest"),
                None
            );
            assert_eq!(db.get_deposit(outpoint).expect("deleted row"), None);
            assert_eq!(
                db.get_observer_state().expect("reverted state"),
                Some(make_state(block.parent, 2))
            );
        }
        std::fs::remove_dir_all(path).expect("remove temporary DB");
    }

    #[test]
    fn archived_spend_survives_reopen() {
        let path = make_unique_db_path("bitcoin_observer_archive_reopen");
        let mut block = make_block_observations(1, &[0]);
        block.spends.push(make_deposit_spend(
            &block.requests[0],
            2,
            TEST_DEPOSIT_INDEX,
        ));
        let outpoint = block.requests[0].outpoint();
        let archived = {
            let (sled_db, db) = open_at(&path);
            initialize_observer_state(&db);
            db.put_block_observations(&block, &make_state(Some(block.block), 1))
                .unwrap();
            let spend = db.get_deposit(outpoint).unwrap().unwrap().spend.unwrap();
            db.del_deposits(&[outpoint], &make_state(Some(block.block), 2))
                .unwrap();
            sled_db.flush().unwrap();
            spend
        };
        {
            let (_sled_db, db) = open_at(&path);
            assert_eq!(db.get_deposit(outpoint).unwrap(), None);
            assert_eq!(db.get_archived_spend(outpoint).unwrap(), Some(archived));
        }
        std::fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn observer_db_pruning_survives_reopen() {
        let path = make_unique_db_path("bitcoin_observer_pruned_reopen");
        // Prune old manifests, then save the retained rows and observer state for comparison.
        let (rows, state, retained_manifest) = {
            let (sled_db, db) = open_at(&path);
            assert_pruning_keeps_deposit_rows_and_state(&db);
            let rows = sorted_deposits(&db);
            let state = db.get_observer_state().expect("state before closing");
            let retained_manifest = db.get_block_observations(5).expect("retained manifest");
            sled_db.flush().expect("flush Sled");
            (rows, state, retained_manifest)
        };
        // Reopening must preserve all rows and observer state, while the pruned keys stay absent.
        {
            let (_sled_db, db) = open_at(&path);
            let heights = db
                .observations
                .iter()
                .map(|entry| entry.expect("manifest").0)
                .collect::<Vec<_>>();
            assert_eq!(heights, vec![3, 4, 5]);
            assert_eq!(
                db.get_block_observations(5).expect("retained manifest"),
                retained_manifest
            );
            assert_eq!(sorted_deposits(&db), rows);
            assert_eq!(db.get_observer_state().expect("state"), state);
        }
        std::fs::remove_dir_all(path).expect("remove temporary DB");
    }
}
