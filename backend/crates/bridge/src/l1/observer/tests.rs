//! Bitcoin observation through scanning, restarts and reorgs.

use std::{fs, num::NonZeroU32, sync::Arc};

use bitcoin::{blockdata::constants::genesis_block, Amount, Network, TxOut};
use bitcoind_async_client::error::ClientError;
use status_config::test_utils::make_bitcoin_observer_config;
use strata_btc_types::BlockHashExt;
use strata_identifiers::L1Height;

use super::{initial_scan_height, BitcoinObserver, BitcoinObserverError, BitcoinObserverStatus};
use crate::{
    db::{bitcoin_observer::db::BitcoinObserverDbSled, traits::BitcoinObserverDb},
    l1::{
        deposits::{deposit_request_outpoint, DepositSpend},
        params::BitcoinParams,
        rpc::BitcoinSource,
        test_utils::{
            make_bitcoin_params, make_observer_bridge, make_params_toml, make_request_spend,
            BitcoinObserverFixture, BlockWriteFailure, MockBitcoinSource, TestBridgeOperators,
            TestUserWallet, OBSERVER_MAX_TX_CONFIRMATIONS, OBSERVER_RECOVERY_DELAY,
            TEST_DEPOSIT_AMOUNT, TEST_DEPOSIT_INDEX, TEST_MAGIC, TEST_WALLET_SEED,
        },
    },
    test_utils::make_unique_db_path,
};

#[tokio::test]
async fn observer_records_request_at_first_confirmation() {
    let mut fixture = make_fixture();
    let request_tx = fixture.user_wallet.make_request(fixture.bridge.params(), 0);
    let outpoint = deposit_request_outpoint(request_tx.compute_txid());
    let block = fixture.bitcoin_source.append(vec![request_tx.clone()]);

    // Neither a DT nor a bridge answer is needed to retain the request.
    let status = fixture.poll().await.expect("observe request");
    let row = fixture.observed(outpoint).expect("request row");
    assert_eq!(*row.request.tx(), request_tx);
    assert_eq!(row.request.inclusion.position, 1);
    assert_eq!(
        row.request.inclusion.block.blkid,
        block.block_hash().to_l1_block_id()
    );
    assert!(row.spend.is_none());
    assert!(status.caught_up);
    assert_eq!(status.tip, Some(row.request.inclusion.block));
}

#[tokio::test]
async fn observer_links_deposit_to_matching_request() {
    let mut fixture = make_fixture();
    // Both requests are tracked; only the second is fulfilled in the following block.
    let first = fixture.user_wallet.make_request(fixture.bridge.params(), 0);
    let second = fixture.user_wallet.make_request(fixture.bridge.params(), 1);
    fixture
        .bitcoin_source
        .append(vec![first.clone(), second.clone()]);
    fixture.poll().await.expect("observe requests");

    let deposit_tx = fixture.bridge.make_deposit(&second, TEST_DEPOSIT_INDEX);
    fixture.bitcoin_source.append(vec![deposit_tx.clone()]);
    fixture
        .poll()
        .await
        .expect("observe second request's deposit");
    // Linking by request outpoint must leave the first request unspent.
    assert_eq!(fixture.observed_all().len(), 2);
    assert!(fixture
        .observed(deposit_request_outpoint(first.compute_txid()))
        .expect("first request")
        .spend
        .is_none());
    let spend = fixture
        .observed(deposit_request_outpoint(second.compute_txid()))
        .expect("second request")
        .spend
        .expect("deposit");
    assert_eq!(
        spend.spend,
        DepositSpend::Deposit {
            txid: deposit_tx.compute_txid(),
            deposit_idx: TEST_DEPOSIT_INDEX
        }
    );
    assert_eq!(spend.inclusion.block.height, 2);
    assert_eq!(spend.inclusion.position, 1);
}

#[tokio::test]
async fn observer_links_request_and_deposit_in_same_block() {
    let mut fixture = make_fixture();
    let request_tx = fixture.user_wallet.make_request(fixture.bridge.params(), 0);
    let deposit_tx = fixture.bridge.make_deposit(&request_tx, TEST_DEPOSIT_INDEX);
    // Recognition must make the request available to the later transaction in this block.
    fixture
        .bitcoin_source
        .append(vec![request_tx.clone(), deposit_tx]);

    fixture.poll().await.expect("observe same-block spend");
    let row = fixture
        .observed(deposit_request_outpoint(request_tx.compute_txid()))
        .expect("deposit");
    assert_eq!(row.request.inclusion.position, 1);
    let spend = row.spend.expect("spend");
    assert_eq!(spend.inclusion.position, 2);
    assert_eq!(spend.inclusion.block, row.request.inclusion.block);
}

#[tokio::test]
async fn observer_classifies_spend_with_request_covenant() {
    let bridge = make_observer_bridge();
    let replacement = TestBridgeOperators::with_operator_seeds(
        TEST_MAGIC,
        TEST_DEPOSIT_AMOUNT,
        OBSERVER_RECOVERY_DELAY,
        &[4],
    );
    let params = make_bitcoin_params(&[(&bridge, 1), (&replacement, 2)]);
    let mut fixture = BitcoinObserverFixture::new(
        bridge,
        TestUserWallet::new(TEST_WALLET_SEED),
        params,
        make_bitcoin_observer_config(),
    );
    let request_tx = fixture.user_wallet.make_request(fixture.bridge.params(), 0);
    fixture.bitcoin_source.append(vec![request_tx.clone()]);
    fixture
        .poll()
        .await
        .expect("observe request under original covenant");

    // The request's locking script still uses the original covenant at the spend's height.
    let deposit_tx = fixture.bridge.make_deposit(&request_tx, TEST_DEPOSIT_INDEX);
    fixture.bitcoin_source.append(vec![deposit_tx.clone()]);
    fixture
        .poll()
        .await
        .expect("classify spend under request covenant");
    assert_eq!(
        fixture
            .observed(deposit_request_outpoint(request_tx.compute_txid()))
            .expect("request")
            .spend
            .expect("deposit")
            .spend,
        DepositSpend::Deposit {
            txid: deposit_tx.compute_txid(),
            deposit_idx: TEST_DEPOSIT_INDEX
        }
    );
}

#[tokio::test]
async fn observer_records_reclaim_after_recovery_delay() {
    let mut fixture = make_fixture();
    let request_tx = fixture.user_wallet.make_request(fixture.bridge.params(), 0);
    fixture.bitcoin_source.append(vec![request_tx.clone()]);
    fixture.poll().await.expect("observe request");
    // Observe the request first, then reach the earliest valid relative-locktime spend.
    fixture
        .bitcoin_source
        .append_empty(u32::from(fixture.bridge.params().recovery_delay()) - 1);
    let reclaim_tx = fixture
        .user_wallet
        .make_reclaim(&request_tx, fixture.bridge.params(), None);
    fixture.bitcoin_source.append(vec![reclaim_tx.clone()]);

    fixture.poll().await.expect("observe mature reclaim");
    let row = fixture
        .observed(deposit_request_outpoint(request_tx.compute_txid()))
        .expect("request");
    assert_eq!(
        row.spend.expect("reclaim").spend,
        DepositSpend::Reclaim {
            txid: reclaim_tx.compute_txid()
        }
    );
}

#[tokio::test]
async fn observer_records_other_request_spends() {
    let mut fixture = make_fixture();
    let request_tx = fixture.user_wallet.make_request(fixture.bridge.params(), 0);
    // The covenant authorizes a spend that carries no bridge deposit header.
    let mut spend = make_request_spend(&request_tx);
    spend.output.push(TxOut {
        value: Amount::from_sat(1),
        script_pubkey: bitcoin::ScriptBuf::new(),
    });
    fixture.bridge.sign_key_spend(&request_tx, &mut spend, None);
    fixture
        .bitcoin_source
        .append(vec![request_tx.clone(), spend.clone()]);

    fixture.poll().await.expect("observe other spend");
    assert_eq!(
        fixture
            .observed(deposit_request_outpoint(request_tx.compute_txid()))
            .expect("request")
            .spend
            .expect("spend")
            .spend,
        DepositSpend::Other {
            txid: spend.compute_txid()
        }
    );
}

#[tokio::test]
async fn observer_ignores_invalid_requests() {
    let mut fixture = make_fixture();
    let mut request_tx = fixture.user_wallet.make_request(fixture.bridge.params(), 0);
    // Consensus permits this output, but its amount is insufficient for a bridge deposit.
    request_tx.output[1].value = Amount::from_sat(1);
    fixture.bitcoin_source.append(vec![request_tx]);
    assert!(
        fixture
            .poll()
            .await
            .expect("scan invalid request")
            .caught_up
    );
    assert!(fixture.observed_all().is_empty());
}

#[tokio::test]
async fn observer_ignores_deposit_for_unscanned_request() {
    let mut fixture = make_fixture();
    let request_tx = fixture.user_wallet.make_request(fixture.bridge.params(), 0);
    fixture.bitcoin_source.append(vec![request_tx.clone()]);
    let params = make_bitcoin_params(&[(&fixture.bridge, 1)]);
    let depth = make_bitcoin_observer_config().reorg_safe_depth();
    // Move the initial scan beyond the request using the production visibility boundary.
    let mut tip = 1;
    while initial_scan_height(&params, depth, OBSERVER_MAX_TX_CONFIRMATIONS, tip)
        .expect("first height")
        <= 1
    {
        fixture.bitcoin_source.append_empty(1);
        tip += 1;
    }
    fixture.bitcoin_source.append(vec![fixture
        .bridge
        .make_deposit(&request_tx, TEST_DEPOSIT_INDEX)]);

    // A later DT cannot create a row when its DRT was outside the initial scan.
    assert!(fixture.poll().await.expect("first sync").caught_up);
    assert!(fixture.observed_all().is_empty());
}

#[tokio::test]
async fn observer_includes_request_at_first_sync_boundary() {
    let mut fixture = make_fixture();
    fixture.bitcoin_source.append_empty(2);
    let request_tx = fixture.user_wallet.make_request(fixture.bridge.params(), 0);
    fixture.bitcoin_source.append(vec![request_tx.clone()]);
    let params = make_bitcoin_params(&[(&fixture.bridge, 1)]);
    let mut tip = 3;
    while initial_scan_height(
        &params,
        make_bitcoin_observer_config().reorg_safe_depth(),
        OBSERVER_MAX_TX_CONFIRMATIONS,
        tip,
    )
    .expect("first height")
        < 3
    {
        fixture.bitcoin_source.append_empty(1);
        tip += 1;
    }

    fixture.poll().await.expect("scan boundary request");
    assert!(fixture
        .observed(deposit_request_outpoint(request_tx.compute_txid()))
        .is_some());
    // The manifest-free anchor is immediately before the visibility boundary here.
    assert!(fixture
        .db
        .get_block_observations(2)
        .expect("anchor lookup")
        .is_none());
}

#[tokio::test]
async fn observer_anchors_safely_when_protocol_genesis_is_ahead() {
    // Even before protocol genesis, shallow Bitcoin blocks need manifests for rollback.
    let bridge = make_observer_bridge();
    let params = make_params_with_genesis(&bridge, 100);
    let config =
        make_bitcoin_observer_config().with_blocks_per_batch(NonZeroU32::new(1).expect("batch"));
    let mut fixture = BitcoinObserverFixture::new(
        bridge,
        TestUserWallet::new(TEST_WALLET_SEED),
        params,
        config,
    );
    fixture.bitcoin_source.append_empty(10);

    let status = fixture.poll().await.expect("first batch");
    // Tip 10 and depth 6 permit anchor 4, even though protocol genesis is 100.
    assert_eq!(status.tip.expect("processed block").height, 5);
    assert_eq!(status.revision, 1);
    assert!(fixture
        .db
        .get_block_observations(4)
        .expect("anchor")
        .is_none());
    assert!(fixture
        .db
        .get_block_observations(5)
        .expect("empty block")
        .expect("manifest")
        .requests
        .is_empty());
}

#[tokio::test]
async fn observer_clamps_anchor_when_genesis_is_in_reorg_window() {
    let bridge = make_observer_bridge();
    let config =
        make_bitcoin_observer_config().with_blocks_per_batch(NonZeroU32::new(1).expect("batch"));
    let params = make_params_with_genesis(&bridge, 9);
    let mut fixture = BitcoinObserverFixture::new(
        bridge,
        TestUserWallet::new(TEST_WALLET_SEED),
        params,
        config,
    );
    fixture.bitcoin_source.append_empty(10);
    // Genesis 9 would suggest anchor 8, but tip 10 only permits a safe anchor at 4.
    let status = fixture.poll().await.expect("clamped anchor");
    assert_eq!(status.tip.expect("processed block").height, 5);
    assert_eq!(status.revision, 1);
}

#[tokio::test]
async fn observer_scans_from_genesis_on_young_chain() {
    let bridge = make_observer_bridge();
    let params = make_params_with_genesis(&bridge, 100);
    let mut fixture = BitcoinObserverFixture::new(
        bridge,
        TestUserWallet::new(TEST_WALLET_SEED),
        params,
        make_bitcoin_observer_config(),
    );
    fixture.bitcoin_source.append_empty(3);
    // No block is deep enough to anchor; all four blocks, including genesis, are scanned.
    let status = fixture.poll().await.expect("young chain");
    assert_eq!(status.revision, 4);
    assert!(fixture
        .db
        .get_block_observations(0)
        .expect("genesis lookup")
        .is_some());
    assert!(fixture.observed_all().is_empty());
}

#[tokio::test]
async fn observer_reorgs_shallow_blocks_before_protocol_genesis() {
    let bridge = make_observer_bridge();
    let params = make_params_with_genesis(&bridge, 100);
    let mut fixture = BitcoinObserverFixture::new(
        bridge,
        TestUserWallet::new(TEST_WALLET_SEED),
        params,
        make_bitcoin_observer_config(),
    );
    fixture.bitcoin_source.append_empty(3);
    let first = fixture.poll().await.expect("initial chain");
    // Replace every non-genesis block while the observer is still waiting for the protocol.
    fixture.bitcoin_source.truncate(0);
    fixture.bitcoin_source.append_empty(3);
    let replaced = fixture.poll().await.expect("replace shallow blocks");
    assert!(replaced.caught_up);
    assert_ne!(first.tip, replaced.tip);
    // Each of the three reversions and three replacement applies advances the revision.
    assert_eq!(replaced.revision, first.revision + 6);
}

#[tokio::test]
async fn observer_catches_up_in_bounded_batches() {
    let bridge = make_observer_bridge();
    let config =
        make_bitcoin_observer_config().with_blocks_per_batch(NonZeroU32::new(2).expect("batch"));
    let params = make_bitcoin_params(&[(&bridge, 1)]);
    let mut fixture = BitcoinObserverFixture::new(
        bridge,
        TestUserWallet::new(TEST_WALLET_SEED),
        params,
        config,
    );
    fixture.bitcoin_source.append_empty(3);
    let first = fixture.poll().await.expect("first batch");
    assert!(!first.caught_up);
    // The first batch includes Bitcoin genesis and block 1.
    assert_eq!(first.tip.expect("tip").height, 1);
    let caught_up = fixture.poll().await.expect("second batch");
    assert!(caught_up.caught_up);
    assert_eq!(caught_up.tip.expect("tip").height, 3);
    // An unchanged node tip does not duplicate manifests or advance the revision.
    assert_eq!(fixture.poll().await.expect("idle poll"), caught_up);
}

#[tokio::test]
async fn observer_resumes_after_block_query_failure() {
    let mut fixture = make_fixture();
    fixture.bitcoin_source.append_empty(3);
    // Block 2 fails once, after genesis and block 1 have already committed.
    fixture
        .bitcoin_source
        .reply_once(2, Err(ClientError::Server(-28, "warming up".into()).into()));
    let error = fixture.poll().await.expect_err("query failure");
    assert!(error.is_retryable());
    assert_eq!(
        fixture
            .observer
            .status()
            .tip
            .expect("saved progress")
            .height,
        1
    );
    assert!(!fixture.observer.status().caught_up);
    fixture.bitcoin_source.assert_faults_consumed();
    // The next poll resumes at block 2; earlier commits are not written again.
    let resumed = fixture.poll().await.expect("retry");
    assert!(resumed.caught_up);
    assert_eq!(resumed.revision, 4);
}

#[tokio::test]
async fn observer_rejects_changed_block_parent() {
    let mut fixture = make_fixture();
    fixture.bitcoin_source.append_empty(1);
    fixture.poll().await.expect("initial chain");
    fixture.bitcoin_source.append_empty(1);
    let before = fixture.db.get_observer_state().expect("state");
    let mut response = fixture.bitcoin_source.block(2);
    // A node reorg between reads can return a block on a different parent.
    response.header.prev_blockhash = genesis_block(Network::Regtest).block_hash();
    fixture.bitcoin_source.reply_once(2, Ok(response));
    assert!(matches!(
        fixture.poll().await,
        Err(BitcoinObserverError::ChainChanged)
    ));
    assert_eq!(fixture.db.get_observer_state().expect("state"), before);
    fixture.bitcoin_source.assert_faults_consumed();
}

#[tokio::test]
async fn observer_rechecks_block_canonicality_before_writing() {
    let mut fixture = make_fixture();
    fixture.bitcoin_source.append_empty(1);
    fixture.poll().await.expect("initial chain");
    fixture.bitcoin_source.append_empty(1);
    let before = fixture.db.get_observer_state().expect("state");
    let mut response = fixture.bitcoin_source.block(2);
    // Return a competing block at the same height; its parent still matches.
    response.header.nonce += 1;
    fixture.bitcoin_source.reply_once(2, Ok(response));
    assert!(matches!(
        fixture.poll().await,
        Err(BitcoinObserverError::ChainChanged)
    ));
    assert_eq!(fixture.db.get_observer_state().expect("state"), before);
    fixture.bitcoin_source.assert_faults_consumed();
}

#[tokio::test]
async fn observer_rolls_back_spend_and_rescans_replacement() {
    let mut fixture = make_fixture();
    let request_tx = fixture.user_wallet.make_request(fixture.bridge.params(), 0);
    fixture.bitcoin_source.append(vec![request_tx.clone()]);
    fixture.bitcoin_source.append(vec![fixture
        .bridge
        .make_deposit(&request_tx, TEST_DEPOSIT_INDEX)]);
    let original = fixture.poll().await.expect("deposit branch");
    let outpoint = deposit_request_outpoint(request_tx.compute_txid());
    assert!(fixture.observed(outpoint).expect("deposit").spend.is_some());

    // Replace only the DT block. Its request remains on the canonical chain.
    fixture.bitcoin_source.truncate(1);
    fixture.bitcoin_source.append_empty(1);
    let replaced = fixture.poll().await.expect("replacement branch");
    // Reverting the spend restores the original unspent row.
    assert!(fixture
        .observed(outpoint)
        .expect("retained request")
        .spend
        .is_none());
    assert_eq!(replaced.revision, original.revision + 2);
    assert_ne!(replaced.tip, original.tip);
}

#[tokio::test]
async fn observer_removes_orphaned_request() {
    let mut fixture = make_fixture();
    let request_tx = fixture.user_wallet.make_request(fixture.bridge.params(), 0);
    fixture.bitcoin_source.append(vec![request_tx]);
    fixture.poll().await.expect("request branch");
    fixture.bitcoin_source.truncate(0);
    fixture.bitcoin_source.append_empty(1);
    fixture.poll().await.expect("replacement branch");
    assert!(fixture.observed_all().is_empty());
}

#[tokio::test]
async fn observer_reverts_exactly_the_retained_depth() {
    let mut fixture = make_fixture();
    fixture.bitcoin_source.append_empty(10);
    let original = fixture.poll().await.expect("original chain");
    let depth = make_bitcoin_observer_config().reorg_safe_depth().get();
    fixture.bitcoin_source.truncate(10 - depth);
    fixture.bitcoin_source.append_empty(depth);

    let replacement = fixture.poll().await.expect("reorg at supported boundary");
    assert!(replacement.caught_up);
    assert_eq!(
        replacement.revision,
        original.revision + 2 * u64::from(depth)
    );
    assert_ne!(replacement.tip, original.tip);
}

#[tokio::test]
async fn observer_rejects_deep_reorg_before_mutation() {
    let mut fixture = make_fixture();
    fixture.bitcoin_source.append_empty(10);
    fixture.poll().await.expect("original chain");
    let before = fixture.db.get_observer_state().expect("state");
    // Seven orphaned blocks exceed the six-block window; no partial rollback is allowed.
    fixture.bitcoin_source.truncate(3);
    fixture.bitcoin_source.append_empty(7);
    assert!(matches!(
        fixture.poll().await,
        Err(BitcoinObserverError::DeepReorg {
            tip_height: 10,
            stop_height: 4
        })
    ));
    assert_eq!(fixture.db.get_observer_state().expect("state"), before);
    assert!(fixture
        .db
        .get_block_observations(10)
        .expect("last manifest")
        .is_some());
}

#[tokio::test]
async fn observer_prunes_lower_depth_without_new_blocks() {
    let mut fixture = make_fixture();
    fixture.bitcoin_source.append_empty(10);
    let before = fixture.poll().await.expect("initial chain");
    // Changing only the retention depth must prune on the first idle poll after restart.
    fixture.restart(
        make_bitcoin_params(&[(&fixture.bridge, 1)]),
        make_bitcoin_observer_config().with_reorg_safe_depth(NonZeroU32::new(2).expect("depth")),
    );
    assert_eq!(fixture.poll().await.expect("prune on restart"), before);
    assert!(fixture
        .db
        .get_block_observations(8)
        .expect("expired manifest")
        .is_none());
    assert!(fixture
        .db
        .get_block_observations(9)
        .expect("retained manifest")
        .is_some());
}

#[tokio::test]
async fn observer_depth_increase_retains_new_history() {
    let mut fixture = make_fixture();
    let short_config =
        make_bitcoin_observer_config().with_reorg_safe_depth(NonZeroU32::new(2).expect("depth"));
    fixture.restart(make_bitcoin_params(&[(&fixture.bridge, 1)]), short_config);
    fixture.bitcoin_source.append_empty(10);
    fixture.poll().await.expect("short history");

    // A larger window grows forward from the surviving history; old deletions stay deleted.
    fixture.restart(
        make_bitcoin_params(&[(&fixture.bridge, 1)]),
        make_bitcoin_observer_config(),
    );
    fixture.bitcoin_source.append_empty(2);
    fixture.poll().await.expect("grow history");
    assert!(fixture
        .db
        .get_block_observations(8)
        .expect("previously pruned")
        .is_none());
    for height in 9..=12 {
        assert!(
            fixture
                .db
                .get_block_observations(height)
                .expect("retained history")
                .is_some(),
            "height {height}"
        );
    }
}

#[tokio::test]
async fn observer_depth_increase_cannot_restore_pruned_history() {
    let bridge = make_observer_bridge();
    let params = make_bitcoin_params(&[(&bridge, 1)]);
    let mut fixture = BitcoinObserverFixture::new(
        bridge,
        TestUserWallet::new(TEST_WALLET_SEED),
        params,
        make_bitcoin_observer_config().with_reorg_safe_depth(NonZeroU32::new(2).expect("depth")),
    );
    fixture.bitcoin_source.append_empty(10);
    fixture.poll().await.expect("short history");
    fixture.restart(
        make_bitcoin_params(&[(&fixture.bridge, 1)]),
        make_bitcoin_observer_config(),
    );
    // Three reversions fit the new depth, but the oldest required manifest was already pruned.
    fixture.bitcoin_source.truncate(7);
    fixture.bitcoin_source.append_empty(3);
    let before = fixture.db.get_observer_state().expect("state");
    assert!(matches!(
        fixture.poll().await,
        Err(BitcoinObserverError::DeepReorg {
            tip_height: 10,
            stop_height: 8
        })
    ));
    assert_eq!(fixture.db.get_observer_state().expect("state"), before);
}

#[tokio::test]
async fn observer_retries_pruning_without_losing_progress() {
    let mut fixture = make_fixture();
    fixture.bitcoin_source.append_empty(10);
    // Observation commits successfully; only the subsequent cleanup write fails.
    fixture.db.fail_prune();
    let status = fixture
        .poll()
        .await
        .expect("observation succeeds despite cleanup failure");
    assert!(status.caught_up);
    assert!(fixture
        .db
        .get_block_observations(4)
        .expect("unpruned history")
        .is_some());
    fixture.db.assert_faults_consumed();

    // With no new block, cleanup still retries without changing progress or the caught-up status.
    assert_eq!(fixture.poll().await.expect("idle cleanup retry"), status);
    assert!(fixture
        .db
        .get_block_observations(4)
        .expect("expired history")
        .is_none());
    assert!(fixture
        .db
        .get_block_observations(5)
        .expect("retained history")
        .is_some());
}

#[tokio::test]
async fn observer_extra_manifests_do_not_extend_reorg_limit() {
    let mut fixture = make_fixture();
    fixture.bitcoin_source.append_empty(10);
    // Failed cleanup leaves extra manifests, but those must not enlarge the configured window.
    fixture.db.fail_prune();
    fixture.poll().await.expect("observe with extra history");
    fixture.db.assert_faults_consumed();
    let before = fixture.db.get_observer_state().expect("state");
    fixture.bitcoin_source.truncate(3);
    fixture.bitcoin_source.append_empty(7);
    assert!(matches!(
        fixture.poll().await,
        Err(BitcoinObserverError::DeepReorg {
            tip_height: 10,
            stop_height: 4
        })
    ));
    assert_eq!(fixture.db.get_observer_state().expect("state"), before);
}

#[tokio::test]
async fn observer_recomputes_pruning_cutoff_after_rollback() {
    let mut fixture = make_fixture();
    fixture.bitcoin_source.append_empty(10);
    fixture.db.fail_prune();
    fixture.poll().await.expect("unpruned original chain");
    fixture.db.assert_faults_consumed();
    // The node has a shorter chain. Cleanup must use tip 8, not the former tip 10.
    fixture.bitcoin_source.truncate(8);
    let status = fixture.poll().await.expect("shorter chain");
    assert_eq!(status.tip.expect("tip").height, 8);
    assert!(fixture
        .db
        .get_block_observations(2)
        .expect("expired")
        .is_none());
    assert!(fixture
        .db
        .get_block_observations(3)
        .expect("still in window")
        .is_some());
}

#[tokio::test]
async fn observer_restart_rescans_uncommitted_block() {
    let mut fixture = make_fixture();
    fixture.bitcoin_source.append_empty(1);
    fixture.poll().await.expect("initial chain");
    fixture.bitcoin_source.append_empty(1);
    // The write fails before block 2 reaches storage, so block 1 remains the saved tip.
    fixture.db.fail_block_write(BlockWriteFailure::BeforeCommit);
    let error = fixture.poll().await.expect_err("fatal write failure");
    assert!(matches!(error, BitcoinObserverError::Db(_)));
    assert!(!error.is_retryable());
    fixture.db.assert_faults_consumed();
    let saved = fixture
        .db
        .get_observer_state()
        .expect("state")
        .expect("initialized");
    assert_eq!(saved.last_processed_block.expect("tip").height, 1);

    // A new observer must process block 2 exactly once.
    fixture.restart(
        make_bitcoin_params(&[(&fixture.bridge, 1)]),
        make_bitcoin_observer_config(),
    );
    let status = fixture
        .poll()
        .await
        .expect("restart scans uncommitted block");
    assert_eq!(status.tip.expect("tip").height, 2);
    assert_eq!(status.revision, saved.revision + 1);
}

#[tokio::test]
async fn observer_restart_resumes_after_committed_write_error() {
    let mut fixture = make_fixture();
    fixture.bitcoin_source.append_empty(1);
    fixture.poll().await.expect("initial chain");
    fixture.bitcoin_source.append_empty(2);
    // Block 2 commits, but its write reports an error; block 3 has not been processed.
    fixture.db.fail_block_write(BlockWriteFailure::AfterCommit);
    assert!(matches!(
        fixture.poll().await,
        Err(BitcoinObserverError::Db(_))
    ));
    fixture.db.assert_faults_consumed();
    let saved = fixture
        .db
        .get_observer_state()
        .expect("state")
        .expect("initialized");
    assert_eq!(saved.last_processed_block.expect("committed tip").height, 2);

    // A fatal storage error stops the old observer; a restart uses the surviving commit.
    fixture.restart(
        make_bitcoin_params(&[(&fixture.bridge, 1)]),
        make_bitcoin_observer_config(),
    );
    let status = fixture
        .poll()
        .await
        .expect("continue after committed block");
    assert_eq!(status.tip.expect("tip").height, 3);
    assert_eq!(status.revision, saved.revision + 1);
}

#[tokio::test]
async fn observer_rejects_missing_state_after_initialization() {
    let mut fixture = make_fixture();
    fixture.poll().await.expect("initialize");
    fixture.db.hide_state_once();
    assert!(matches!(
        fixture.poll().await,
        Err(BitcoinObserverError::MissingObserverState)
    ));
    fixture.db.assert_faults_consumed();
}

#[tokio::test]
async fn observer_rejects_revision_overflow_before_apply() {
    let mut fixture = make_fixture();
    fixture.poll().await.expect("initialize");
    let mut state = fixture
        .db
        .get_observer_state()
        .expect("state")
        .expect("initialized");
    // Storage accepts observer-supplied revisions; simulate exhaustion of that counter.
    state.revision = u64::MAX;
    fixture
        .db
        .put_observer_state(&state)
        .expect("set exhausted revision");
    fixture.bitcoin_source.append_empty(1);
    assert!(matches!(
        fixture.poll().await,
        Err(BitcoinObserverError::RevisionOverflow {
            revision: u64::MAX,
            increments: 1
        })
    ));
    assert_eq!(fixture.db.get_observer_state().expect("state"), Some(state));
    assert!(fixture
        .db
        .get_block_observations(1)
        .expect("unwritten block")
        .is_none());
}

#[tokio::test]
async fn observer_rejects_revision_overflow_before_any_rollback() {
    let mut fixture = make_fixture();
    fixture.bitcoin_source.append_empty(2);
    fixture.poll().await.expect("initial branch");
    let mut state = fixture
        .db
        .get_observer_state()
        .expect("state")
        .expect("initialized");
    // One increment remains, but this branch replacement needs two rollback writes.
    state.revision = u64::MAX - 1;
    fixture
        .db
        .put_observer_state(&state)
        .expect("nearly exhausted revision");
    fixture.bitcoin_source.truncate(0);
    fixture.bitcoin_source.append_empty(2);
    assert!(matches!(
        fixture.poll().await,
        Err(BitcoinObserverError::RevisionOverflow { revision, increments: 2 })
            if revision == u64::MAX - 1
    ));
    // Check the whole rollback budget first: even the newest manifest must remain.
    assert_eq!(fixture.db.get_observer_state().expect("state"), Some(state));
    assert!(fixture
        .db
        .get_block_observations(2)
        .expect("original tip")
        .is_some());
}

#[tokio::test]
async fn observer_rejects_inconsistent_manifest_links() {
    let mut fixture = make_fixture();
    fixture.bitcoin_source.append_empty(2);
    fixture.poll().await.expect("initial branch");
    let state = fixture
        .db
        .get_observer_state()
        .expect("state")
        .expect("initialized");
    let mut manifest = fixture
        .db
        .get_block_observations(2)
        .expect("tip")
        .expect("manifest");
    // Simulate an observer bug writing the wrong parent height into otherwise valid storage.
    fixture
        .db
        .del_block_observations(manifest.block, &state)
        .expect("remove original manifest");
    manifest.parent.as_mut().expect("parent").height = 0;
    fixture
        .db
        .put_block_observations(&manifest, &state)
        .expect("corrupt parent link");
    fixture.bitcoin_source.truncate(1);
    fixture.bitcoin_source.append_empty(1);
    assert!(matches!(
        fixture.poll().await,
        Err(BitcoinObserverError::InvalidStoredChain { height: 2 })
    ));
    assert_eq!(fixture.db.get_observer_state().expect("state"), Some(state));
}

#[tokio::test]
async fn observer_rejects_invalid_stored_request() {
    let mut fixture = make_fixture();
    let request_tx = fixture.user_wallet.make_request(fixture.bridge.params(), 0);
    fixture.bitcoin_source.append(vec![request_tx.clone()]);
    fixture.poll().await.expect("observe request");
    let saved = fixture
        .db
        .get_observer_state()
        .expect("state")
        .expect("initialized");
    let mut manifest = fixture
        .db
        .get_block_observations(1)
        .expect("lookup")
        .expect("manifest");
    // Simulate inconsistent storage: the request's inclusion predates the active covenant.
    fixture
        .db
        .del_block_observations(manifest.block, &saved)
        .expect("remove original row");
    manifest.requests[0].inclusion.block.height = 0;
    fixture
        .db
        .put_block_observations(&manifest, &saved)
        .expect("store corrupt inclusion");
    fixture.bitcoin_source.append(vec![fixture
        .bridge
        .make_deposit(&request_tx, TEST_DEPOSIT_INDEX)]);

    let error = fixture.poll().await.expect_err("invalid stored request");
    let expected = deposit_request_outpoint(request_tx.compute_txid());
    assert!(matches!(
        error,
        BitcoinObserverError::InvalidStoredRequest { outpoint } if outpoint == expected
    ));
    assert!(!error.is_retryable());
    assert_eq!(
        fixture.db.get_observer_state().expect("unchanged progress"),
        Some(saved)
    );
    assert!(fixture
        .db
        .get_block_observations(2)
        .expect("uncommitted spend block")
        .is_none());
}

#[tokio::test]
async fn observer_rejects_stored_network_mismatch() {
    let mut fixture = make_fixture();
    fixture.poll().await.expect("initialize");
    let mut state = fixture
        .db
        .get_observer_state()
        .expect("state")
        .expect("initialized");
    state.metadata.genesis_hash = genesis_block(Network::Bitcoin).block_hash();
    fixture
        .db
        .put_observer_state(&state)
        .expect("simulate different network metadata");
    fixture.restart(
        make_bitcoin_params(&[(&fixture.bridge, 1)]),
        make_bitcoin_observer_config(),
    );
    assert!(matches!(
        fixture.poll().await,
        Err(BitcoinObserverError::StoredGenesisMismatch)
    ));
    assert_eq!(fixture.db.get_observer_state().expect("state"), Some(state));
}

#[tokio::test]
async fn observer_rejects_node_network_mismatch() {
    let bridge = make_observer_bridge();
    let params =
        BitcoinParams::from_toml(&make_params_toml(&[(&bridge, 1)]).replace("regtest", "signet"))
            .expect("signet params");
    let mut fixture = BitcoinObserverFixture::new(
        bridge,
        TestUserWallet::new(TEST_WALLET_SEED),
        params,
        make_bitcoin_observer_config(),
    );
    assert!(matches!(
        fixture.poll().await,
        Err(BitcoinObserverError::NetworkMismatch {
            node: Network::Regtest,
            params: Network::Signet,
        })
    ));
    assert!(fixture.db.get_observer_state().expect("state").is_none());
}

#[tokio::test]
async fn observer_rejects_changed_params_after_sled_reopen() {
    let bridge = make_observer_bridge();
    let bitcoin_source = MockBitcoinSource::default();
    bitcoin_source.append_empty(2);
    let path = make_unique_db_path("observer_changed_params");
    // Persist progress and close every handle before testing the new configuration.
    {
        let db = BitcoinObserverDbSled::open(&path).expect("open DB");
        let mut observer = BitcoinObserver::new(
            Arc::new(db),
            Arc::new(bitcoin_source.clone()),
            Arc::new(make_bitcoin_params(&[(&bridge, 1)])),
            make_bitcoin_observer_config(),
            OBSERVER_MAX_TX_CONFIRMATIONS,
        );
        observer.poll().await.expect("initial scan");
    }
    let db = BitcoinObserverDbSled::open(&path).expect("reopen DB");
    let saved = db.get_observer_state().expect("state");
    // Recovery delay affects observation, so reopening with a different value must fail.
    let changed =
        TestBridgeOperators::new(TEST_MAGIC, TEST_DEPOSIT_AMOUNT, OBSERVER_RECOVERY_DELAY + 1);
    let mut observer = BitcoinObserver::new(
        Arc::new(db),
        Arc::new(bitcoin_source),
        Arc::new(make_bitcoin_params(&[(&changed, 1)])),
        make_bitcoin_observer_config(),
        OBSERVER_MAX_TX_CONFIRMATIONS,
    );
    assert!(matches!(
        observer.poll().await,
        Err(BitcoinObserverError::ParamsMismatch)
    ));
    // Rejection must leave the original metadata and scan progress intact.
    assert_eq!(
        observer
            .db
            .get_observer_state()
            .expect("unchanged metadata"),
        saved
    );
    drop(observer);
    fs::remove_dir_all(path).expect("remove test DB");
}

#[tokio::test]
async fn observer_restores_requests_and_progress_after_sled_reopen() {
    let bridge = make_observer_bridge();
    let user_wallet = TestUserWallet::new(TEST_WALLET_SEED);
    let request_tx = user_wallet.make_request(bridge.params(), 0);
    let bitcoin_source = MockBitcoinSource::default();
    bitcoin_source.append(vec![request_tx.clone()]);
    let path = make_unique_db_path("observer_resume");
    // Commit the DRT, then drop the observer and its Sled handle as on shutdown.
    let saved = {
        let db = BitcoinObserverDbSled::open(&path).expect("open DB");
        let mut observer = BitcoinObserver::new(
            Arc::new(db),
            Arc::new(bitcoin_source.clone()),
            Arc::new(make_bitcoin_params(&[(&bridge, 1)])),
            make_bitcoin_observer_config(),
            OBSERVER_MAX_TX_CONFIRMATIONS,
        );
        observer.poll().await.expect("observe request");
        observer.status().clone()
    };
    // The DT arrives while the backend is stopped. Resume from the saved DRT block.
    bitcoin_source.append(vec![bridge.make_deposit(&request_tx, TEST_DEPOSIT_INDEX)]);
    let db = BitcoinObserverDbSled::open(&path).expect("reopen DB");
    let mut observer = BitcoinObserver::new(
        Arc::new(db),
        Arc::new(bitcoin_source),
        Arc::new(make_bitcoin_params(&[(&bridge, 1)])),
        make_bitcoin_observer_config(),
        OBSERVER_MAX_TX_CONFIRMATIONS,
    );
    observer.poll().await.expect("resume at deposit block");
    // Only the new block advances progress, and it links to the request restored from disk.
    assert_eq!(observer.status().revision, saved.revision + 1);
    assert!(observer
        .db
        .get_deposit(deposit_request_outpoint(request_tx.compute_txid()))
        .expect("deposit row")
        .expect("request")
        .spend
        .is_some());
    drop(observer);
    fs::remove_dir_all(path).expect("remove test DB");
}

#[test]
fn observer_checks_first_sync_lookback_overflow() {
    let bridge = make_observer_bridge();
    assert!(matches!(
        initial_scan_height(
            &make_bitcoin_params(&[(&bridge, 1)]),
            make_bitcoin_observer_config().reorg_safe_depth(),
            u64::MAX,
            100
        ),
        Err(BitcoinObserverError::LookbackOverflow(u64::MAX))
    ));
}

#[tokio::test]
async fn observer_retires_rows_leaving_first_sync_window() {
    let mut fixture = make_fixture();
    let unspent = fixture.user_wallet.make_request(fixture.bridge.params(), 0);
    let deposited = fixture.user_wallet.make_request(fixture.bridge.params(), 1);
    let deposit = fixture.bridge.make_deposit(&deposited, TEST_DEPOSIT_INDEX);
    fixture.bitcoin_source.append(vec![unspent, deposited]);
    fixture.bitcoin_source.append(vec![deposit]);
    observe_last_tracked_tip(&mut fixture, 1).await;
    // A fresh first sync at this tip would still scan height 1, so both rows remain.
    assert_eq!(fixture.observed_all().len(), 2);
    let before = fixture.observer.status().clone();

    // One more block moves height 1 below the window; spent and unspent rows are retired.
    fixture.bitcoin_source.append_empty(1);
    let after = poll_to_tip(&mut fixture).await;
    assert!(fixture.observed_all().is_empty());
    // Applying the block and retiring the rows are separate revisions.
    assert_eq!(after.revision, before.revision + 2);
    assert_eq!(
        fixture
            .db
            .get_observer_state()
            .expect("state")
            .expect("initialized")
            .revision,
        after.revision
    );
}

#[tokio::test]
async fn observer_keeps_old_rows_until_manifests_are_pruned() {
    let mut fixture = make_fixture();
    let request_tx = fixture.user_wallet.make_request(fixture.bridge.params(), 0);
    let outpoint = deposit_request_outpoint(request_tx.compute_txid());
    fixture.bitcoin_source.append(vec![request_tx.clone()]);
    observe_last_tracked_tip(&mut fixture, 1).await;

    // The request leaves the window in the same block that spends it, so that block's
    // manifest can still revert the spend.
    fixture.bitcoin_source.append(vec![fixture
        .bridge
        .make_deposit(&request_tx, TEST_DEPOSIT_INDEX)]);
    let spend_height = poll_to_tip(&mut fixture)
        .await
        .tip
        .expect("spend block")
        .height;
    assert!(fixture
        .observed(outpoint)
        .expect("retained row")
        .spend
        .is_some());

    // The spend manifest is pruned once the tip is `reorg_safe_depth` blocks past it.
    let depth = make_bitcoin_observer_config().reorg_safe_depth().get();
    fixture.bitcoin_source.append_empty(depth - 1);
    poll_to_tip(&mut fixture).await;
    assert!(fixture.observed(outpoint).is_some());

    // A failed manifest prune leaves the spend manifest, which postpones retirement.
    fixture.db.fail_prune();
    fixture.bitcoin_source.append_empty(1);
    poll_to_tip(&mut fixture).await;
    assert!(fixture
        .db
        .get_block_observations(spend_height)
        .expect("spend manifest")
        .is_some());
    assert!(fixture.observed(outpoint).is_some());

    // The next poll prunes the manifest and retires the row without a new block.
    poll_to_tip(&mut fixture).await;
    assert!(fixture.observed(outpoint).is_none());
    fixture.db.assert_faults_consumed();
}

#[tokio::test]
async fn retired_request_stays_retired_after_restart_and_later_deposit() {
    let mut fixture = make_fixture();
    let request_tx = fixture.user_wallet.make_request(fixture.bridge.params(), 0);
    fixture.bitcoin_source.append(vec![request_tx.clone()]);
    observe_last_tracked_tip(&mut fixture, 1).await;
    fixture.bitcoin_source.append_empty(1);
    poll_to_tip(&mut fixture).await;
    assert!(fixture.observed_all().is_empty());

    // A restarted observer keeps the retirement, and a later DT is an untracked spend.
    fixture.restart(
        make_bitcoin_params(&[(&fixture.bridge, 1)]),
        make_bitcoin_observer_config(),
    );
    fixture.bitcoin_source.append(vec![fixture
        .bridge
        .make_deposit(&request_tx, TEST_DEPOSIT_INDEX)]);
    poll_to_tip(&mut fixture).await;
    assert!(fixture.observed_all().is_empty());
}

#[tokio::test]
async fn observer_retries_failed_deposit_retirement() {
    let mut fixture = make_fixture();
    fixture.bitcoin_source.append(vec![fixture
        .user_wallet
        .make_request(fixture.bridge.params(), 0)]);
    observe_last_tracked_tip(&mut fixture, 1).await;
    let before = fixture.observer.status().clone();

    // Storage I/O failure keeps the row and the revision; observation itself succeeds.
    fixture.db.fail_deposit_deletion();
    fixture.bitcoin_source.append_empty(1);
    let failed = poll_to_tip(&mut fixture).await;
    assert_eq!(fixture.observed_all().len(), 1);
    assert_eq!(failed.revision, before.revision + 1);

    // The next poll retries without a new block.
    let retried = poll_to_tip(&mut fixture).await;
    assert!(fixture.observed_all().is_empty());
    assert_eq!(retried.revision, failed.revision + 1);
    fixture.db.assert_faults_consumed();
}

fn make_fixture() -> BitcoinObserverFixture {
    let bridge = make_observer_bridge();
    let params = make_bitcoin_params(&[(&bridge, 1)]);
    BitcoinObserverFixture::new(
        bridge,
        TestUserWallet::new(TEST_WALLET_SEED),
        params,
        make_bitcoin_observer_config(),
    )
}

fn make_params_with_genesis(bridge: &TestBridgeOperators, height: u32) -> BitcoinParams {
    BitcoinParams::from_toml(
        &make_params_toml(&[(bridge, 1)])
            .replace("genesis_height = 1", &format!("genesis_height = {height}")),
    )
    .expect("test genesis height")
}

async fn poll_to_tip(fixture: &mut BitcoinObserverFixture) -> BitcoinObserverStatus {
    loop {
        let status = fixture.poll().await.expect("observe chain");
        if status.caught_up {
            return status;
        }
    }
}

/// Observes empty blocks up to the last tip whose first sync would still scan `height`.
async fn observe_last_tracked_tip(fixture: &mut BitcoinObserverFixture, height: L1Height) {
    let params = make_bitcoin_params(&[(&fixture.bridge, 1)]);
    let depth = make_bitcoin_observer_config().reorg_safe_depth();
    loop {
        let tip = fixture
            .bitcoin_source
            .get_chain_info()
            .await
            .expect("chain tip")
            .tip
            .height;
        let next_first =
            initial_scan_height(&params, depth, OBSERVER_MAX_TX_CONFIRMATIONS, tip + 1)
                .expect("first-sync height");
        if next_first > height {
            break;
        }
        fixture.bitcoin_source.append_empty(1);
    }
    poll_to_tip(fixture).await;
}
