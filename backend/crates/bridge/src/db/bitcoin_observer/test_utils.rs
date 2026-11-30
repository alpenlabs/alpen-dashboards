//! Storage contract checks shared by the Sled and mock observer implementations.

use bitcoin::{
    blockdata::constants::genesis_block,
    hashes::{sha256, sha256d, Hash},
    BlockHash, Network, OutPoint,
};
use strata_asm_proto_bridge_txs::deposit_request::DRT_OUTPUT_INDEX;
use strata_btc_types::BlockHashExt;
use strata_identifiers::{L1BlockCommitment, L1Height};

use crate::{
    db::{
        error::{BitcoinObserverConsistencyError, DbError},
        traits::BitcoinObserverDb,
        types::{BitcoinObserverDbMetadata, BitcoinObserverState},
    },
    l1::{
        deposits::DepositSpend,
        observations::{
            BlockDepositSpend, BlockObservations, ObservedDeposit, ObservedDepositRequest,
            ObservedDepositSpend, TransactionInclusion,
        },
        test_utils::{
            make_request_spend, TestBridgeOperators, TestUserWallet, TEST_DEPOSIT_INDEX,
            TEST_WALLET_SEED,
        },
    },
};

#[derive(Debug, PartialEq, Eq)]
struct StorageSnapshot {
    state: Option<BitcoinObserverState>,
    deposits: Vec<ObservedDeposit>,
    observations: Vec<Option<BlockObservations>>,
}

pub(super) fn make_metadata() -> BitcoinObserverDbMetadata {
    BitcoinObserverDbMetadata {
        genesis_hash: genesis_block(Network::Regtest).block_hash(),
        params_hash: sha256::Hash::hash(b"observer test parameters"),
    }
}

pub(super) fn make_block(height: L1Height, branch: u8) -> L1BlockCommitment {
    if height == 0 {
        return L1BlockCommitment::new(
            0,
            genesis_block(Network::Regtest)
                .block_hash()
                .to_l1_block_id(),
        );
    }
    let mut bytes = height.to_be_bytes().to_vec();
    bytes.push(branch);
    let hash = BlockHash::from_raw_hash(sha256d::Hash::hash(&bytes));
    L1BlockCommitment::new(height, hash.to_l1_block_id())
}

pub(super) fn make_state(tip: Option<L1BlockCommitment>, revision: u64) -> BitcoinObserverState {
    BitcoinObserverState {
        metadata: make_metadata(),
        last_processed_block: tip,
        revision,
    }
}

/// Initializes scan progress at the genesis anchor before applying block 1.
pub(super) fn initialize_observer_state(db: &impl BitcoinObserverDb) {
    db.put_observer_state(&make_state(Some(make_block(0, 0)), 0))
        .expect("initialize observer state");
}

/// Constructs a manifest with requests at consecutive positions after the coinbase.
pub(super) fn make_block_observations(
    height: L1Height,
    funding_vouts: &[u32],
) -> BlockObservations {
    let bridge = TestBridgeOperators::default();
    let user_wallet = TestUserWallet::new(TEST_WALLET_SEED);
    let block = make_block(height, 0);
    BlockObservations {
        block,
        parent: height.checked_sub(1).map(|height| make_block(height, 0)),
        requests: funding_vouts
            .iter()
            .enumerate()
            .map(|(position, vout)| {
                ObservedDepositRequest::new(
                    user_wallet.make_request(bridge.params(), *vout),
                    TransactionInclusion {
                        block,
                        position: position as u32 + 1,
                    },
                )
            })
            .collect(),
        spends: Vec::new(),
    }
}

pub(super) fn make_deposit_spend(
    request: &ObservedDepositRequest,
    position: u32,
    deposit_idx: u32,
) -> BlockDepositSpend {
    let bridge = TestBridgeOperators::default();
    BlockDepositSpend {
        request_outpoint: request.outpoint(),
        spend: DepositSpend::Deposit {
            txid: bridge
                .make_deposit(request.tx(), deposit_idx)
                .compute_txid(),
            deposit_idx,
        },
        position,
    }
}

/// Sorts retained rows for comparisons that do not depend on storage iteration order.
pub(super) fn sorted_deposits(db: &impl BitcoinObserverDb) -> Vec<ObservedDeposit> {
    let mut rows = db.get_deposits().expect("stored deposits");
    rows.sort_by_key(ObservedDeposit::outpoint);
    rows
}

fn snapshot(db: &impl BitcoinObserverDb, heights: &[L1Height]) -> StorageSnapshot {
    StorageSnapshot {
        state: db.get_observer_state().expect("stored state"),
        deposits: sorted_deposits(db),
        observations: heights
            .iter()
            .map(|height| db.get_block_observations(*height).expect("stored manifest"))
            .collect(),
    }
}

pub(super) fn assert_state_is_stored_as_supplied(db: &impl BitcoinObserverDb) {
    assert_eq!(db.get_observer_state().expect("empty state"), None);
    let mut state = make_state(Some(make_block(8, 0)), 41);
    db.put_observer_state(&state).expect("store state");
    assert_eq!(db.get_observer_state().expect("state"), Some(state.clone()));

    // Replacing state stores the supplied metadata and revision without interpreting them.
    state.metadata.params_hash = sha256::Hash::hash(b"other parameters");
    state.revision = 7;
    db.put_observer_state(&state).expect("replace state");
    assert_eq!(
        db.get_observer_state().expect("replaced state"),
        Some(state)
    );
    assert_eq!(db.get_deposits().expect("no deposits"), vec![]);
}

pub(super) fn assert_all_deposits_are_returned(db: &impl BitcoinObserverDb) {
    initialize_observer_state(db);
    let observations = make_block_observations(1, &[0, 1, 2, 3, 4]);
    let mut expected = observations
        .requests
        .iter()
        .map(|request| ObservedDeposit {
            request: request.clone(),
            spend: None,
        })
        .collect::<Vec<_>>();
    db.put_block_observations(&observations, &make_state(Some(observations.block), 1))
        .expect("request block");

    // All retained requests are returned in one call; their order is not part of the contract.
    let rows = sorted_deposits(db);
    expected.sort_by_key(ObservedDeposit::outpoint);
    assert_eq!(rows, expected);
}

pub(super) fn assert_deleting_deposits_keeps_other_records(db: &impl BitcoinObserverDb) {
    initialize_observer_state(db);
    let first = make_block_observations(1, &[0, 1]);
    db.put_block_observations(&first, &make_state(Some(first.block), 1))
        .expect("first requests");
    let second = make_block_observations(2, &[2]);
    db.put_block_observations(&second, &make_state(Some(second.block), 2))
        .expect("second request");
    let retired = first.requests[0].outpoint();
    let mut kept = vec![first.requests[1].outpoint(), second.requests[0].outpoint()];
    kept.sort();
    let manifests = snapshot(db, &[1, 2]).observations;
    let state = make_state(Some(second.block), 3);

    // Retire one row; the other rows, all manifests and the supplied state are kept.
    db.del_deposits(&[retired], &state).expect("delete deposit");
    assert_eq!(db.get_deposit(retired).expect("retired row"), None);
    assert_eq!(
        sorted_deposits(db)
            .iter()
            .map(ObservedDeposit::outpoint)
            .collect::<Vec<_>>(),
        kept
    );
    assert_eq!(snapshot(db, &[1, 2]).observations, manifests);
    assert_eq!(db.get_observer_state().expect("stored state"), Some(state));
}

pub(super) fn assert_missing_deposit_aborts_deletion(db: &impl BitcoinObserverDb) {
    initialize_observer_state(db);
    let block = make_block_observations(1, &[0]);
    db.put_block_observations(&block, &make_state(Some(block.block), 1))
        .expect("request");
    let existing = block.requests[0].outpoint();
    let missing = OutPoint::new(existing.txid, DRT_OUTPUT_INDEX as u32 + 1);
    let before = snapshot(db, &[1]);

    // A missing row rejects the whole deletion, including rows listed before it.
    assert!(matches!(
        db.del_deposits(&[existing, missing], &make_state(Some(block.block), 2)),
        Err(DbError::BitcoinObserverConsistency(
            BitcoinObserverConsistencyError::MissingRequest(outpoint)
        )) if outpoint == missing
    ));
    assert_eq!(snapshot(db, &[1]), before);
}

pub(super) fn assert_empty_blocks_are_reversible(db: &impl BitcoinObserverDb) {
    initialize_observer_state(db);
    let block = make_block_observations(1, &[]);
    let state = make_state(Some(block.block), 1);
    db.put_block_observations(&block, &state)
        .expect("store empty block");
    assert_eq!(
        db.get_block_observations(1).expect("empty manifest"),
        Some(block.clone())
    );
    assert_eq!(db.get_observer_state().expect("stored state"), Some(state));
    assert_eq!(db.get_deposits().expect("no rows"), vec![]);

    // An empty block still has scan progress to undo.
    let restored = make_state(Some(make_block(0, 0)), 2);
    db.del_block_observations(block.block, &restored)
        .expect("revert empty block");
    assert_eq!(
        db.get_block_observations(1).expect("deleted manifest"),
        None
    );
    assert_eq!(
        db.get_observer_state().expect("restored state"),
        Some(restored)
    );
}

pub(super) fn assert_reverting_spends_keeps_requests(db: &impl BitcoinObserverDb) {
    initialize_observer_state(db);
    // Track two requests, then spend only the first in the next block.
    let requests = make_block_observations(1, &[0, 1]);
    db.put_block_observations(&requests, &make_state(Some(requests.block), 1))
        .expect("request block");
    let before = sorted_deposits(db);
    let mut spends = make_block_observations(2, &[]);
    spends.spends.push(make_deposit_spend(
        &requests.requests[0],
        1,
        TEST_DEPOSIT_INDEX,
    ));
    db.put_block_observations(&spends, &make_state(Some(spends.block), 2))
        .expect("spend block");
    let outpoint = spends.spends[0].request_outpoint;
    assert_eq!(
        db.get_deposit(outpoint)
            .expect("spent row")
            .expect("request")
            .spend,
        Some(ObservedDepositSpend {
            inclusion: TransactionInclusion {
                block: spends.block,
                position: 1
            },
            spend: spends.spends[0].spend
        })
    );

    // Only the spend is removed; both earlier requests remain unchanged.
    db.del_block_observations(spends.block, &make_state(Some(requests.block), 3))
        .expect("revert spend block");
    assert_eq!(sorted_deposits(db), before);
    assert_eq!(
        db.get_block_observations(1).expect("request manifest"),
        Some(requests)
    );
    assert_eq!(
        db.get_block_observations(2)
            .expect("deleted spend manifest"),
        None
    );
}

pub(super) fn assert_reclaims_are_reversible(db: &impl BitcoinObserverDb) {
    let bridge = TestBridgeOperators::default();
    let user_wallet = TestUserWallet::new(TEST_WALLET_SEED);
    let requests = make_block_observations(1, &[0]);
    let request = &requests.requests[0];
    let reclaim = user_wallet.make_reclaim(request.tx(), bridge.params(), None);

    // Include the reclaim only after the request's relative recovery delay has elapsed.
    let height = request.inclusion.block.height() + u32::from(bridge.params().recovery_delay());
    let mut spends = make_block_observations(height, &[]);
    spends.spends.push(BlockDepositSpend {
        request_outpoint: request.outpoint(),
        spend: DepositSpend::Reclaim {
            txid: reclaim.compute_txid(),
        },
        position: 1,
    });
    assert_spend_round_trip(db, &requests, &spends);
}

pub(super) fn assert_other_spends_are_reversible(db: &impl BitcoinObserverDb) {
    let bridge = TestBridgeOperators::default();
    let requests = make_block_observations(1, &[0]);
    let request = &requests.requests[0];
    let mut tx = make_request_spend(request.tx());
    // A signed covenant spend without a DT tag is classified as `Other`.
    let mut output = request.tx().output[DRT_OUTPUT_INDEX].clone();
    output.value = bridge.params().deposit_amount();
    tx.output.push(output);
    bridge.sign_key_spend(request.tx(), &mut tx, None);
    let mut spends = make_block_observations(2, &[]);
    spends.spends.push(BlockDepositSpend {
        request_outpoint: request.outpoint(),
        spend: DepositSpend::Other {
            txid: tx.compute_txid(),
        },
        position: 1,
    });
    assert_spend_round_trip(db, &requests, &spends);
}

fn assert_spend_round_trip(
    db: &impl BitcoinObserverDb,
    requests: &BlockObservations,
    spends: &BlockObservations,
) {
    initialize_observer_state(db);
    db.put_block_observations(requests, &make_state(Some(requests.block), 1))
        .expect("request block");
    let unspent_rows = sorted_deposits(db);
    // Keep scan progress contiguous while waiting for the spending transaction.
    for height in 2..spends.block.height() {
        let empty = make_block_observations(height, &[]);
        db.put_block_observations(&empty, &make_state(Some(empty.block), u64::from(height)))
            .expect("empty block");
    }
    let revision = u64::from(spends.block.height());
    let state = make_state(Some(spends.block), revision);
    db.put_block_observations(spends, &state)
        .expect("spend block");

    // Reading through the DB must preserve the spend classification, TXID and inclusion.
    assert_eq!(
        db.get_deposits().expect("spent rows"),
        vec![ObservedDeposit {
            request: requests.requests[0].clone(),
            spend: Some(ObservedDepositSpend {
                inclusion: TransactionInclusion {
                    block: spends.block,
                    position: spends.spends[0].position
                },
                spend: spends.spends[0].spend,
            }),
        }]
    );
    assert_eq!(
        db.get_block_observations(spends.block.height())
            .expect("spend manifest"),
        Some(spends.clone())
    );
    assert_eq!(db.get_observer_state().expect("state"), Some(state));

    // Reverting the spending block restores the request while preserving earlier manifests.
    let reverted = make_state(spends.parent, revision + 1);
    db.del_block_observations(spends.block, &reverted)
        .expect("revert spend");
    assert_eq!(sorted_deposits(db), unspent_rows);
    assert_eq!(
        db.get_block_observations(spends.block.height())
            .expect("removed manifest"),
        None
    );
    assert_eq!(
        db.get_block_observations(requests.block.height())
            .expect("request manifest"),
        Some(requests.clone())
    );
    assert_eq!(
        db.get_observer_state().expect("reverted state"),
        Some(reverted)
    );
}

pub(super) fn assert_same_block_requests_and_spends_are_reversible(db: &impl BitcoinObserverDb) {
    initialize_observer_state(db);
    // The DRT precedes its DT within one block; both must be stored together.
    let mut block = make_block_observations(1, &[0]);
    block.spends.push(make_deposit_spend(
        &block.requests[0],
        2,
        TEST_DEPOSIT_INDEX,
    ));
    let outpoint = block.spends[0].request_outpoint;
    db.put_block_observations(&block, &make_state(Some(block.block), 1))
        .expect("DRT and DT block");
    let row = db.get_deposit(outpoint).expect("row").expect("request");
    assert_eq!(row.request.inclusion, block.requests[0].inclusion);
    assert_eq!(
        row.spend.expect("spend").inclusion,
        TransactionInclusion {
            block: block.block,
            position: 2
        }
    );

    // Clearing the spend must precede deleting its request from the same block.
    db.del_block_observations(block.block, &make_state(block.parent, 2))
        .expect("revert DRT and DT");
    assert_eq!(db.get_deposit(outpoint).expect("deleted request"), None);
    assert_eq!(db.get_block_observations(1).expect("deleted block"), None);
}

pub(super) fn assert_existing_manifest_is_rejected(db: &impl BitcoinObserverDb) {
    initialize_observer_state(db);
    let block = make_block_observations(1, &[0]);
    db.put_block_observations(&block, &make_state(Some(block.block), 1))
        .expect("initial manifest");
    let before = snapshot(db, &[1]);

    // Reinserting the same manifest must fail without advancing state or changing its rows.
    assert!(matches!(
        db.put_block_observations(&block, &make_state(Some(block.block), 2)),
        Err(DbError::BitcoinObserverConsistency(
            BitcoinObserverConsistencyError::BlockAlreadyExists(1)
        ))
    ));
    assert_eq!(snapshot(db, &[1]), before);
}

pub(super) fn assert_duplicate_requests_abort_the_block(db: &impl BitcoinObserverDb) {
    initialize_observer_state(db);
    let mut block = make_block_observations(1, &[0]);
    // Simulate an observer bug recording the same DRT twice in one manifest.
    block.requests.push(block.requests[0].clone());
    let before = snapshot(db, &[1]);

    // A duplicate request must reject the whole block without storing any records.
    assert!(matches!(
        db.put_block_observations(&block, &make_state(Some(block.block), 1)),
        Err(DbError::BitcoinObserverConsistency(
            BitcoinObserverConsistencyError::RequestAlreadyExists(_)
        ))
    ));
    assert_eq!(snapshot(db, &[1]), before);
}

pub(super) fn assert_existing_requests_abort_the_block(db: &impl BitcoinObserverDb) {
    initialize_observer_state(db);
    let first = make_block_observations(1, &[0]);
    db.put_block_observations(&first, &make_state(Some(first.block), 1))
        .expect("original request");
    let mut second = make_block_observations(2, &[1]);
    // Simulate an observer bug adding an earlier block's DRT to a later manifest.
    second.requests.push(first.requests[0].clone());
    let before = snapshot(db, &[1, 2]);

    // The valid row before the duplicate must not be stored when the operation fails.
    assert!(matches!(
        db.put_block_observations(&second, &make_state(Some(second.block), 2)),
        Err(DbError::BitcoinObserverConsistency(
            BitcoinObserverConsistencyError::RequestAlreadyExists(_)
        ))
    ));
    assert_eq!(snapshot(db, &[1, 2]), before);
}

pub(super) fn assert_missing_spent_request_aborts_the_block(db: &impl BitcoinObserverDb) {
    initialize_observer_state(db);
    // The manifest adds a valid request, then spends a different request that was never stored.
    let missing = make_block_observations(1, &[0]);
    let mut block = make_block_observations(1, &[1]);
    block.spends.push(make_deposit_spend(
        &missing.requests[0],
        2,
        TEST_DEPOSIT_INDEX,
    ));
    let before = snapshot(db, &[1]);

    // The new request must not be stored when the spend cannot be linked.
    assert!(matches!(
        db.put_block_observations(&block, &make_state(Some(block.block), 1)),
        Err(DbError::BitcoinObserverConsistency(
            BitcoinObserverConsistencyError::MissingRequest(_)
        ))
    ));
    assert_eq!(snapshot(db, &[1]), before);
}

pub(super) fn assert_duplicate_spends_abort_the_block(db: &impl BitcoinObserverDb) {
    initialize_observer_state(db);
    let mut block = make_block_observations(1, &[0]);
    let spend = make_deposit_spend(&block.requests[0], 2, TEST_DEPOSIT_INDEX);
    // Simulate an observer bug recording the same spend twice in one manifest.
    block.spends = vec![spend.clone(), spend];
    let before = snapshot(db, &[1]);

    // A duplicate spend must leave the request, spends and observer state unstored.
    assert!(matches!(
        db.put_block_observations(&block, &make_state(Some(block.block), 1)),
        Err(DbError::BitcoinObserverConsistency(
            BitcoinObserverConsistencyError::SpendAlreadyExists(_)
        ))
    ));
    assert_eq!(snapshot(db, &[1]), before);
}

pub(super) fn assert_existing_spend_aborts_the_block(db: &impl BitcoinObserverDb) {
    initialize_observer_state(db);
    let mut first = make_block_observations(1, &[0]);
    first.spends.push(make_deposit_spend(
        &first.requests[0],
        2,
        TEST_DEPOSIT_INDEX,
    ));
    db.put_block_observations(&first, &make_state(Some(first.block), 1))
        .expect("spent request");
    let mut second = make_block_observations(2, &[1]);
    // Simulate an observer bug reporting another spend of an already-spent request.
    second.spends.push(make_deposit_spend(
        &first.requests[0],
        2,
        TEST_DEPOSIT_INDEX,
    ));
    let before = snapshot(db, &[1, 2]);

    // The second spend must reject the whole manifest, including the new request.
    assert!(matches!(
        db.put_block_observations(&second, &make_state(Some(second.block), 2)),
        Err(DbError::BitcoinObserverConsistency(
            BitcoinObserverConsistencyError::SpendAlreadyExists(_)
        ))
    ));
    assert_eq!(snapshot(db, &[1, 2]), before);
}

pub(super) fn assert_missing_manifest_leaves_state_unchanged(db: &impl BitcoinObserverDb) {
    initialize_observer_state(db);
    let before = snapshot(db, &[1]);

    // Deleting an absent manifest must not install the supplied replacement state.
    assert!(matches!(
        db.del_block_observations(make_block(1, 0), &make_state(Some(make_block(0, 0)), 1)),
        Err(DbError::BitcoinObserverConsistency(
            BitcoinObserverConsistencyError::MissingBlock(1)
        ))
    ));
    assert_eq!(snapshot(db, &[1]), before);
}

pub(super) fn assert_other_block_manifest_aborts_revert(db: &impl BitcoinObserverDb) {
    initialize_observer_state(db);
    let block = make_block_observations(1, &[0]);
    db.put_block_observations(&block, &make_state(Some(block.block), 1))
        .expect("request block");
    let before = snapshot(db, &[1]);

    // A competing block at the same height must not revert the stored block's rows.
    assert!(matches!(
        db.del_block_observations(make_block(1, 1), &make_state(block.parent, 2)),
        Err(DbError::BitcoinObserverConsistency(
            BitcoinObserverConsistencyError::BlockMismatch(1)
        ))
    ));
    assert_eq!(snapshot(db, &[1]), before);
}

pub(super) fn assert_later_spend_prevents_revert(db: &impl BitcoinObserverDb) {
    initialize_observer_state(db);
    let requests = make_block_observations(1, &[0, 1]);
    db.put_block_observations(&requests, &make_state(Some(requests.block), 1))
        .expect("request block");
    let mut spends = make_block_observations(2, &[]);
    spends.spends.push(make_deposit_spend(
        &requests.requests[1],
        1,
        TEST_DEPOSIT_INDEX,
    ));
    db.put_block_observations(&spends, &make_state(Some(spends.block), 2))
        .expect("spend block");
    let before = snapshot(db, &[1, 2]);

    // Simulate an observer bug reverting block 1 before block 2; normal rollback starts at the tip.
    // The first row is removable, but the second still has a later spend. Neither may be deleted.
    assert!(matches!(
        db.del_block_observations(requests.block, &make_state(requests.parent, 3)),
        Err(DbError::BitcoinObserverConsistency(
            BitcoinObserverConsistencyError::RequestStillSpent(_)
        ))
    ));
    assert_eq!(snapshot(db, &[1, 2]), before);
}

pub(super) fn assert_mismatched_spend_aborts_revert(
    db: &impl BitcoinObserverDb,
    replace_row: impl FnOnce(OutPoint, Option<ObservedDeposit>),
) {
    initialize_observer_state(db);
    let mut block = make_block_observations(1, &[0, 1]);
    block.spends = block
        .requests
        .iter()
        .enumerate()
        .map(|(i, request)| {
            make_deposit_spend(request, i as u32 + 3, TEST_DEPOSIT_INDEX + i as u32)
        })
        .collect();
    db.put_block_observations(&block, &make_state(Some(block.block), 1))
        .expect("two spent requests");
    let outpoint = block.spends[1].request_outpoint;
    let mut row = db.get_deposit(outpoint).expect("row").expect("request");
    // Corrupt the second spend so reversal encounters a matching spend before the mismatch.
    row.spend.as_mut().expect("spend").inclusion.position += 1;
    replace_row(outpoint, Some(row));
    let before = snapshot(db, &[1]);

    // A mismatch on the second spend must leave both spends and all other records unchanged.
    assert!(matches!(
        db.del_block_observations(block.block, &make_state(block.parent, 2)),
        Err(DbError::BitcoinObserverConsistency(
            BitcoinObserverConsistencyError::SpendMismatch(_)
        ))
    ));
    assert_eq!(snapshot(db, &[1]), before);
}

pub(super) fn assert_mismatched_request_aborts_revert(
    db: &impl BitcoinObserverDb,
    replace_row: impl FnOnce(OutPoint, Option<ObservedDeposit>),
) {
    initialize_observer_state(db);
    let block = make_block_observations(1, &[0, 1]);
    db.put_block_observations(&block, &make_state(Some(block.block), 1))
        .expect("two requests");
    let outpoint = block.requests[1].outpoint();
    let mut row = db.get_deposit(outpoint).expect("row").expect("request");
    // Change the second request's stored position without changing its manifest.
    row.request.inclusion.position += 1;
    replace_row(outpoint, Some(row));
    let before = snapshot(db, &[1]);

    // The mismatch must leave both the earlier row and the manifest unchanged.
    assert!(matches!(
        db.del_block_observations(block.block, &make_state(block.parent, 2)),
        Err(DbError::BitcoinObserverConsistency(
            BitcoinObserverConsistencyError::RequestMismatch(_)
        ))
    ));
    assert_eq!(snapshot(db, &[1]), before);
}

pub(super) fn assert_missing_request_aborts_revert(
    db: &impl BitcoinObserverDb,
    replace_row: impl FnOnce(OutPoint, Option<ObservedDeposit>),
) {
    initialize_observer_state(db);
    let block = make_block_observations(1, &[0, 1]);
    db.put_block_observations(&block, &make_state(Some(block.block), 1))
        .expect("two requests");
    let outpoint = block.requests[1].outpoint();
    // Remove the second row outside the normal API to simulate inconsistent storage.
    replace_row(outpoint, None);
    let before = snapshot(db, &[1]);

    // The missing row must leave the remaining row, manifest and observer state unchanged.
    assert!(matches!(
        db.del_block_observations(block.block, &make_state(block.parent, 2)),
        Err(DbError::BitcoinObserverConsistency(
            BitcoinObserverConsistencyError::MissingRequest(_)
        ))
    ));
    assert_eq!(snapshot(db, &[1]), before);
}

pub(super) fn assert_pruning_keeps_deposit_rows_and_state(db: &impl BitcoinObserverDb) {
    initialize_observer_state(db);
    // Scan every block, including empty blocks between deposit requests.
    for height in 1..=5 {
        let requests = if height % 2 == 1 {
            vec![height]
        } else {
            Vec::new()
        };
        let block = make_block_observations(height, &requests);
        db.put_block_observations(&block, &make_state(Some(block.block), u64::from(height)))
            .expect("store manifest");
    }
    let state = db.get_observer_state().expect("state before pruning");
    let rows = sorted_deposits(db);
    let retained = snapshot(db, &[3, 4, 5]);

    // Remove manifests through the cutoff, leaving the later manifest and all rows intact.
    db.prune_block_observations_to_height(2)
        .expect("prune through cutoff");

    for height in 1..=2 {
        assert_eq!(
            db.get_block_observations(height).expect("pruned manifest"),
            None
        );
    }
    assert_eq!(snapshot(db, &[3, 4, 5]), retained);
    assert_eq!(db.get_observer_state().expect("unchanged state"), state);
    assert_eq!(sorted_deposits(db), rows);

    // Retrying cleanup at the same cutoff must leave the remaining records unchanged.
    let after = snapshot(db, &[1, 2, 3, 4, 5]);
    db.prune_block_observations_to_height(2)
        .expect("repeat pruning");
    assert_eq!(snapshot(db, &[1, 2, 3, 4, 5]), after);
}

pub(super) fn assert_pruning_includes_height_zero(db: &impl BitcoinObserverDb) {
    // Start before genesis so the empty genesis manifest itself can be pruned.
    db.put_observer_state(&make_state(None, 0))
        .expect("initialize observer state");
    let genesis = make_block_observations(0, &[]);
    db.put_block_observations(&genesis, &make_state(Some(genesis.block), 1))
        .expect("genesis observations");
    let requests = make_block_observations(1, &[0]);
    let state = make_state(Some(requests.block), 2);
    db.put_block_observations(&requests, &state)
        .expect("request block");
    let rows = sorted_deposits(db);

    db.prune_block_observations_to_height(0)
        .expect("prune zero");
    assert_eq!(db.get_block_observations(0).expect("pruned genesis"), None);
    assert_eq!(
        db.get_block_observations(1).expect("retained manifest"),
        Some(requests)
    );
    assert_eq!(sorted_deposits(db), rows);
    assert_eq!(
        db.get_observer_state().expect("retained state"),
        Some(state)
    );
}
