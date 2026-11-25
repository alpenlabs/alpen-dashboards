//! Deposit display status derived from a caught-up Bitcoin observer snapshot.

use std::{collections::BTreeMap, sync::Arc};

use bitcoin::{blockdata::constants::genesis_block, OutPoint};
use status_config::BitcoinObserverConfig;
use strata_identifiers::L1BlockCommitment;
use tokio::sync::watch;

use crate::{
    db::{error::DbError, traits::BitcoinObserverDb, types::BitcoinObserverDbMetadata},
    l1::{
        deposits::DepositSpend,
        observations::{ObservedDeposit, TransactionInclusion},
        observer::BitcoinObserverStatus,
        params::BitcoinParams,
    },
    types::{DepositInfo, DepositStatus, ObservedDepositStatusRow},
};

const DEPOSIT_PAGE_SIZE: usize = 256;

#[derive(Debug, thiserror::Error)]
pub(crate) enum DepositStatusError {
    #[error(transparent)]
    Db(#[from] DbError),
    #[error("Bitcoin observer has not caught up to the canonical node tip")]
    NotReady,
    #[error("Bitcoin observer changed while reading deposit observations")]
    SnapshotChanged,
    #[error("Bitcoin observer metadata does not match the configured scan")]
    ConfigurationMismatch,
    #[error("Bitcoin deposit inclusion is inconsistent with the observer tip")]
    InvalidInclusion,
}

/// Reads persisted deposit evidence using the observer's published progress.
#[derive(Clone)]
pub struct DepositStatusReader {
    db: Arc<dyn BitcoinObserverDb>,
    metadata: BitcoinObserverDbMetadata,
    status: watch::Receiver<BitcoinObserverStatus>,
    reorg_safe_depth: u64,
    recovery_delay: u64,
    max_tx_confirmations: u64,
}

impl DepositStatusReader {
    pub fn new(
        observer: &BitcoinObserverConfig,
        params: &BitcoinParams,
        max_tx_confirmations: u64,
        db: Arc<impl BitcoinObserverDb>,
        status: watch::Receiver<BitcoinObserverStatus>,
    ) -> Self {
        Self {
            db,
            metadata: BitcoinObserverDbMetadata::new(
                genesis_block(params.network()).block_hash(),
                params.params_hash(),
            ),
            status,
            reorg_safe_depth: u64::from(observer.reorg_safe_depth().get()),
            recovery_delay: u64::from(params.recovery_delay()),
            max_tx_confirmations,
        }
    }

    pub(crate) fn status(&self) -> watch::Receiver<BitcoinObserverStatus> {
        self.status.clone()
    }

    pub(crate) async fn read(
        &self,
        bridge_answers: &BTreeMap<OutPoint, DepositStatus>,
    ) -> Result<Vec<ObservedDepositStatusRow>, DepositStatusError> {
        self.read_pages(bridge_answers, DEPOSIT_PAGE_SIZE).await
    }

    async fn read_pages(
        &self,
        bridge_answers: &BTreeMap<OutPoint, DepositStatus>,
        page_size: usize,
    ) -> Result<Vec<ObservedDepositStatusRow>, DepositStatusError> {
        let progress = self.status.borrow().clone();
        if !progress.caught_up {
            return Err(DepositStatusError::NotReady);
        }
        let tip = progress.tip.ok_or(DepositStatusError::NotReady)?;
        self.check_snapshot(&progress)?;
        let mut rows = Vec::new();
        let mut after = None;
        loop {
            let page = self.db.get_deposits_from(after, page_size)?;
            let last = page.last().map(ObservedDeposit::outpoint);
            let count = page.len();
            for observed in page {
                let answer = bridge_answers.get(&observed.outpoint()).copied();
                if let Some(row) = deposit_status_row(
                    observed,
                    answer,
                    tip,
                    self.reorg_safe_depth,
                    self.recovery_delay,
                    self.max_tx_confirmations,
                )? {
                    rows.push(row);
                }
            }
            self.check_snapshot(&progress)?;
            if count < page_size {
                break;
            }
            after = last;
            tokio::task::yield_now().await;
        }
        Ok(rows)
    }

    fn check_snapshot(&self, progress: &BitcoinObserverStatus) -> Result<(), DepositStatusError> {
        let state = self
            .db
            .get_observer_state()?
            .ok_or(DepositStatusError::NotReady)?;
        if state.metadata != self.metadata {
            return Err(DepositStatusError::ConfigurationMismatch);
        }
        let current = self.status.borrow();
        if state.last_processed_block != progress.tip
            || state.revision != progress.revision
            || !current.caught_up
            || current.tip != progress.tip
            || current.revision != progress.revision
        {
            return Err(DepositStatusError::SnapshotChanged);
        }
        Ok(())
    }
}

fn deposit_status_row(
    observed: ObservedDeposit,
    bridge_answer: Option<DepositStatus>,
    tip: L1BlockCommitment,
    reorg_safe_depth: u64,
    recovery_delay: u64,
    max_tx_confirmations: u64,
) -> Result<Option<ObservedDepositStatusRow>, DepositStatusError> {
    let request_confirmations = confirmations_from_inclusion(observed.inclusion, tip)?;
    let mut confirmations = request_confirmations;
    let mut terminal_depth = None;
    let mut info = DepositInfo {
        deposit_request_txid: observed.request.compute_txid(),
        deposit_txid: None,
        status: DepositStatus::InProgress,
    };
    if let Some(spend) = &observed.spend {
        confirmations = confirmations_from_inclusion(spend.inclusion, tip)?;
        match spend.spend {
            DepositSpend::Deposit { txid, .. } => {
                info.deposit_txid = Some(txid);
                if confirmations >= reorg_safe_depth {
                    info.status = DepositStatus::Complete;
                    terminal_depth = Some(reorg_safe_depth);
                }
            }
            DepositSpend::Reclaim { .. } | DepositSpend::Other { .. } => return Ok(None),
        }
    } else if matches!(bridge_answer, Some(DepositStatus::Failed)) {
        info.status = DepositStatus::Failed;
        terminal_depth = Some(reorg_safe_depth);
    } else if !matches!(bridge_answer, Some(DepositStatus::Complete))
        && request_confirmations >= recovery_delay
    {
        info.status = DepositStatus::Failed;
        terminal_depth = Some(recovery_delay);
    }
    // Subtracting the terminal anchor avoids overflow when retention is configured very large.
    if terminal_depth
        .and_then(|depth| confirmations.checked_sub(depth))
        .is_some_and(|age| age >= max_tx_confirmations)
    {
        return Ok(None);
    }
    Ok(Some(ObservedDepositStatusRow {
        request_outpoint: observed.outpoint(),
        info,
    }))
}

fn confirmations_from_inclusion(
    inclusion: TransactionInclusion,
    tip: L1BlockCommitment,
) -> Result<u64, DepositStatusError> {
    let depth = tip
        .height
        .checked_sub(inclusion.block.height)
        .ok_or(DepositStatusError::InvalidInclusion)?;
    if depth == 0 && inclusion.block.blkid != tip.blkid {
        return Err(DepositStatusError::InvalidInclusion);
    }
    Ok(u64::from(depth) + 1)
}

#[cfg(test)]
mod tests {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    use std::{collections::BTreeMap, fs, num::NonZeroU32};

    use bitcoin::{OutPoint, Transaction};
    use status_config::{
        test_utils::{make_bridge_config, LOCAL_ESPLORA_URL},
        BitcoinObserverConfig,
    };
    use strata_identifiers::L1BlockCommitment;
    use strata_tasks::TaskManager;
    use tokio::{
        runtime::Handle,
        sync::oneshot,
        time::{timeout, Duration},
    };
    use toml::{Table, Value as TomlValue};

    use super::{DepositStatusError, DepositStatusReader};
    use crate::{
        context::BridgeMonitoringContext,
        db::{
            bitcoin_observer::{db::BitcoinObserverDbSled, mock::MockBitcoinObserverDb},
            error::DbResult,
            status::{db::BridgeStatusDbSled, mock::MockBridgeStatusDb},
            traits::{BitcoinObserverDb, BridgeStatusDb},
            types::{BitcoinObserverDbMetadata, BitcoinObserverState},
            withdrawal_index::mock::MockWithdrawalIndexerDb,
        },
        l1::{
            deposits::deposit_request_outpoint,
            observations::ObservedDeposit,
            observer::ScanOutcome,
            test_utils::{
                make_bitcoin_params, make_request_spend, BridgeOperatorsFixture, MockBitcoinSource,
                ObserverFixture, UserWalletFixture, TEST_DEPOSIT_AMOUNT, TEST_DEPOSIT_INDEX,
                TEST_MAGIC, TEST_WALLET_SEED,
            },
        },
        state::{BridgeMonitoringState, DepositInfoUpdate},
        status::{deposit_status_monitoring_task, get_bridge_status},
        test_utils::{make_unique_db_path, make_withdrawal_request_row, BridgeStatusFixture},
        types::{
            DepositInfo, DepositStatus, ObservedDepositStatusRow, WithdrawalPairing,
            WithdrawalPairingCursor,
        },
    };

    const DISPLAY_CONFIRMATION_CUTOFF: u64 = 100;
    const TEST_RECOVERY_DELAY: u16 = 144;

    struct DepositStatusFixture {
        observer: ObserverFixture,
        reader: DepositStatusReader,
        answers: BTreeMap<OutPoint, DepositStatus>,
    }

    impl DepositStatusFixture {
        fn new(bridge: &BridgeOperatorsFixture) -> Self {
            Self::with_config(bridge, toml::from_str("").expect("observer config"))
        }

        fn with_config(bridge: &BridgeOperatorsFixture, config: BitcoinObserverConfig) -> Self {
            let observer =
                ObserverFixture::with_config(make_bitcoin_params(&[(bridge, 1)]), config);
            let reader = DepositStatusReader::new(
                observer.observer.config(),
                &make_bitcoin_params(&[(bridge, 1)]),
                DISPLAY_CONFIRMATION_CUTOFF,
                Arc::clone(&observer.db),
                observer.status.clone(),
            );
            Self {
                observer,
                reader,
                answers: BTreeMap::new(),
            }
        }

        async fn poll(&self) {
            while self.observer.poll().await.expect("observe canonical chain")
                == ScanOutcome::MoreWork
            {}
        }

        async fn mine(&self, transactions: Vec<Transaction>) {
            self.observer.rpc.append(transactions);
            self.poll().await;
        }

        async fn mine_empty_blocks(&self, count: u64) {
            self.observer.rpc.append_empty(count);
            self.poll().await;
        }

        async fn rollback_to(&self, height: u32) {
            self.observer.rpc.fork_after(height as usize);
            self.poll().await;
        }

        fn reader(&self) -> DepositStatusReader {
            self.reader.clone()
        }

        fn reader_with_retention(&self, max_tx_confirmations: u64) -> DepositStatusReader {
            DepositStatusReader {
                max_tx_confirmations,
                ..self.reader()
            }
        }

        async fn read(&self) -> Result<Vec<ObservedDepositStatusRow>, DepositStatusError> {
            self.reader.read_pages(&self.answers, 1).await
        }

        async fn row(&self, outpoint: OutPoint) -> ObservedDepositStatusRow {
            self.read()
                .await
                .expect("canonical snapshot")
                .into_iter()
                .find(|row| row.request_outpoint == outpoint)
                .expect("deposit row")
        }
    }

    struct ReplayingBitcoinObserverDb {
        inner: Arc<MockBitcoinObserverDb>,
        replayed: AtomicBool,
        reorg_safe_depth: NonZeroU32,
    }

    impl BitcoinObserverDb for ReplayingBitcoinObserverDb {
        fn get_observer_state(&self) -> DbResult<Option<BitcoinObserverState>> {
            self.inner.get_observer_state()
        }

        fn initialize(
            &self,
            metadata: &BitcoinObserverDbMetadata,
            anchor: Option<L1BlockCommitment>,
        ) -> DbResult<()> {
            self.inner.initialize(metadata, anchor)
        }

        fn get_deposit(&self, outpoint: OutPoint) -> DbResult<Option<ObservedDeposit>> {
            self.inner.get_deposit(outpoint)
        }

        fn rollback_history(&self, limit: u32) -> DbResult<Vec<Option<L1BlockCommitment>>> {
            self.inner.rollback_history(limit)
        }

        fn apply_block(
            &self,
            parent: Option<L1BlockCommitment>,
            block: L1BlockCommitment,
            rows: &[ObservedDeposit],
            reorg_safe_depth: NonZeroU32,
        ) -> DbResult<()> {
            self.inner
                .apply_block(parent, block, rows, reorg_safe_depth)
        }

        fn rollback_tip(&self, expected: L1BlockCommitment) -> DbResult<()> {
            self.inner.rollback_tip(expected)
        }

        fn get_deposits_from(
            &self,
            after: Option<OutPoint>,
            limit: usize,
        ) -> DbResult<Vec<ObservedDeposit>> {
            let page = self.inner.get_deposits_from(after, limit)?;
            if !self.replayed.swap(true, Ordering::SeqCst) {
                let state = self.inner.get_observer_state()?.expect("initialized");
                let tip = state.last_processed_block.expect("tip");
                let rows = page.clone();
                let history = self.inner.rollback_history(1)?;
                self.inner.rollback_tip(tip)?;
                self.inner
                    .apply_block(history[1], tip, &rows, self.reorg_safe_depth)?;
            }
            Ok(page)
        }
    }

    async fn assert_recovery_boundary(answer: Option<DepositStatus>) {
        let bridge = BridgeOperatorsFixture::new(TEST_MAGIC, TEST_DEPOSIT_AMOUNT, 12);
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let outpoint = deposit_request_outpoint(request_tx.compute_txid());
        let fixture = DepositStatusFixture::new(&bridge);
        fixture.mine(vec![request_tx.clone()]).await;
        let answers = answer
            .map(|status| (outpoint, status))
            .into_iter()
            .collect();
        let reader = fixture.reader_with_retention(12);
        fixture.mine_empty_blocks(10).await;
        let rows = reader.read(&answers).await.expect("before recovery");
        assert!(matches!(rows[0].info.status, DepositStatus::InProgress));
        fixture.mine_empty_blocks(1).await;
        let rows = reader.read(&answers).await.expect("at recovery");
        assert!(matches!(rows[0].info.status, DepositStatus::Failed));
        fixture.mine_empty_blocks(11).await;
        assert_eq!(reader.read(&answers).await.expect("before cutoff").len(), 1);
        fixture.mine_empty_blocks(1).await;
        assert!(reader.read(&answers).await.expect("at cutoff").is_empty());
        // Recovery eligibility does not expire the deposit path.
        fixture
            .mine(vec![bridge.make_deposit(&request_tx, TEST_DEPOSIT_INDEX)])
            .await;
        let rows = reader.read(&answers).await.expect("late deposit");
        assert!(matches!(rows[0].info.status, DepositStatus::InProgress));
        fixture.mine_empty_blocks(5).await;
        let rows = reader.read(&answers).await.expect("buried deposit");
        assert!(matches!(rows[0].info.status, DepositStatus::Complete));
    }

    fn start_status_task(
        reader: DepositStatusReader,
        refresh_seconds: u64,
    ) -> (
        Arc<BridgeMonitoringContext>,
        TaskManager,
        oneshot::Receiver<bool>,
    ) {
        let mut settings = Table::try_from(make_bridge_config(LOCAL_ESPLORA_URL, &[], Some(0)))
            .expect("bridge settings");
        settings.insert(
            "max_tx_confirmations".into(),
            TomlValue::try_from(DISPLAY_CONFIRMATION_CUTOFF).expect("display cutoff"),
        );
        settings.insert(
            "status_refetch_interval_s".into(),
            TomlValue::try_from(refresh_seconds).expect("refresh interval"),
        );
        let context = Arc::new(
            BridgeMonitoringContext::new(
                settings.try_into().expect("bridge config"),
                Arc::new(MockWithdrawalIndexerDb::default()),
                Arc::new(MockBridgeStatusDb::default()),
            )
            .expect("monitoring context"),
        );
        context.mark_initial_status_poll_completed();
        let manager = TaskManager::new(Handle::current());
        let (completed, done) = oneshot::channel();
        let polling_context = Arc::clone(&context);
        manager
            .create_executor()
            .spawn_critical_async_with_shutdown("test-deposit-status", move |guard| async move {
                let result = deposit_status_monitoring_task(polling_context, reader, guard).await;
                completed
                    .send(result.is_ok())
                    .expect("test completion receiver");
                result
            });
        (context, manager, done)
    }

    #[tokio::test]
    async fn deposit_status_excludes_a_request_without_a_canonical_inclusion() {
        // Seed bridge metadata without a mined request; it is not canonical Bitcoin evidence.
        let bridge =
            BridgeOperatorsFixture::new(TEST_MAGIC, TEST_DEPOSIT_AMOUNT, TEST_RECOVERY_DELAY);
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let outpoint = deposit_request_outpoint(request_tx.compute_txid());
        let mut fixture = DepositStatusFixture::new(&bridge);
        fixture.mine_empty_blocks(1).await;
        fixture.answers.insert(outpoint, DepositStatus::InProgress);
        assert!(fixture.read().await.expect("no mined request").is_empty());
    }

    #[tokio::test]
    async fn deposit_status_includes_a_request_at_one_confirmation_before_bridge_indexing() {
        let bridge =
            BridgeOperatorsFixture::new(TEST_MAGIC, TEST_DEPOSIT_AMOUNT, TEST_RECOVERY_DELAY);
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let outpoint = deposit_request_outpoint(request_tx.compute_txid());
        let fixture = DepositStatusFixture::new(&bridge);
        fixture.mine(vec![request_tx.clone()]).await;
        // The observer supplies the row before the bridge has assigned a deposit index.
        let row = fixture.row(outpoint).await;
        assert_eq!(row.request_outpoint, outpoint);
        assert!(matches!(row.info.status, DepositStatus::InProgress));
        assert!(row.info.deposit_txid.is_none());
    }

    #[tokio::test]
    async fn deposit_status_excludes_an_unconfirmed_deposit_transaction_even_when_the_bridge_says_complete(
    ) {
        let bridge =
            BridgeOperatorsFixture::new(TEST_MAGIC, TEST_DEPOSIT_AMOUNT, TEST_RECOVERY_DELAY);
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let outpoint = deposit_request_outpoint(request_tx.compute_txid());
        let mut fixture = DepositStatusFixture::new(&bridge);
        fixture.mine(vec![request_tx.clone()]).await;
        fixture.answers.insert(outpoint, DepositStatus::Complete);
        let row = fixture.row(outpoint).await;
        assert!(row.info.deposit_txid.is_none());
        assert!(matches!(row.info.status, DepositStatus::InProgress));
    }

    #[tokio::test]
    async fn deposit_status_includes_the_deposit_transaction_at_one_confirmation_and_completes_at_six(
    ) {
        let bridge =
            BridgeOperatorsFixture::new(TEST_MAGIC, TEST_DEPOSIT_AMOUNT, TEST_RECOVERY_DELAY);
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let outpoint = deposit_request_outpoint(request_tx.compute_txid());
        let mut fixture = DepositStatusFixture::new(&bridge);
        fixture.mine(vec![request_tx.clone()]).await;
        fixture
            .mine(vec![bridge.make_deposit(&request_tx, TEST_DEPOSIT_INDEX)])
            .await;
        // Protocol completion is deliberately absent; the display follows Bitcoin evidence.
        fixture.answers.insert(outpoint, DepositStatus::InProgress);
        // One confirmation exposes the transaction, but does not complete the deposit.
        let first = fixture.row(outpoint).await;
        assert_eq!(
            first.info.deposit_txid,
            Some(
                bridge
                    .make_deposit(&request_tx, TEST_DEPOSIT_INDEX)
                    .compute_txid()
            )
        );
        assert!(matches!(first.info.status, DepositStatus::InProgress));
        // Five confirmations remain In progress; the sixth completes the deposit.
        fixture.mine_empty_blocks(4).await;
        let fifth = fixture.row(outpoint).await;
        assert!(matches!(fifth.info.status, DepositStatus::InProgress));
        fixture.mine_empty_blocks(1).await;
        let sixth = fixture.row(outpoint).await;
        assert!(matches!(sixth.info.status, DepositStatus::Complete));
        assert_eq!(fixture.read().await.expect("merged view").len(), 1);
    }

    #[tokio::test]
    async fn deposit_status_uses_the_configured_completion_depth() {
        let bridge =
            BridgeOperatorsFixture::new(TEST_MAGIC, TEST_DEPOSIT_AMOUNT, TEST_RECOVERY_DELAY);
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let outpoint = deposit_request_outpoint(request_tx.compute_txid());
        let fixture = DepositStatusFixture::with_config(
            &bridge,
            toml::from_str("reorg_safe_depth = 3").expect("observer config"),
        );
        fixture.mine(vec![request_tx.clone()]).await;
        fixture
            .mine(vec![bridge.make_deposit(&request_tx, TEST_DEPOSIT_INDEX)])
            .await;
        fixture.mine_empty_blocks(1).await;
        assert!(matches!(
            fixture.row(outpoint).await.info.status,
            DepositStatus::InProgress
        ));
        fixture.mine_empty_blocks(1).await;
        assert!(matches!(
            fixture.row(outpoint).await.info.status,
            DepositStatus::Complete
        ));
    }

    #[tokio::test]
    async fn deposit_status_reorg_reverses_completion_and_removes_an_orphaned_deposit_transaction()
    {
        let bridge =
            BridgeOperatorsFixture::new(TEST_MAGIC, TEST_DEPOSIT_AMOUNT, TEST_RECOVERY_DELAY);
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let fixture = DepositStatusFixture::new(&bridge);
        fixture.mine(vec![request_tx.clone()]).await;
        fixture
            .mine(vec![bridge.make_deposit(&request_tx, TEST_DEPOSIT_INDEX)])
            .await;
        fixture.mine_empty_blocks(5).await;
        let state = BridgeMonitoringState::default();
        state
            .replace_observed_deposits(fixture.read().await.expect("complete snapshot"))
            .await;
        assert!(matches!(
            state
                .bridge_status(DISPLAY_CONFIRMATION_CUTOFF)
                .await
                .deposits[0]
                .status,
            DepositStatus::Complete
        ));

        // The DT remains canonical at a lower depth, so the row goes back to In progress.
        fixture.rollback_to(3).await;
        state
            .replace_observed_deposits(fixture.read().await.expect("lower depth"))
            .await;
        let status = state.bridge_status(DISPLAY_CONFIRMATION_CUTOFF).await;
        assert!(matches!(
            status.deposits[0].status,
            DepositStatus::InProgress
        ));
        assert!(status.deposits[0].deposit_txid.is_some());
        // Removing the spend removes its TXID as well as its completed status.
        fixture.rollback_to(1).await;
        state
            .replace_observed_deposits(fixture.read().await.expect("orphaned DT"))
            .await;
        assert!(state
            .bridge_status(DISPLAY_CONFIRMATION_CUTOFF)
            .await
            .deposits[0]
            .deposit_txid
            .is_none());
        // Use a fresh chain so removing the request stays within the retained undo history.
        let bridge =
            BridgeOperatorsFixture::new(TEST_MAGIC, TEST_DEPOSIT_AMOUNT, TEST_RECOVERY_DELAY);
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let fixture = DepositStatusFixture::new(&bridge);
        fixture.mine(vec![request_tx.clone()]).await;
        fixture.rollback_to(0).await;
        state
            .replace_observed_deposits(fixture.read().await.expect("orphaned request"))
            .await;
        assert!(state
            .bridge_status(DISPLAY_CONFIRMATION_CUTOFF)
            .await
            .deposits
            .is_empty());
    }

    #[tokio::test]
    async fn deposit_status_waits_until_observer_progress_matches_the_node_tip() {
        let bridge =
            BridgeOperatorsFixture::new(TEST_MAGIC, TEST_DEPOSIT_AMOUNT, TEST_RECOVERY_DELAY);
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let fixture = DepositStatusFixture::new(&bridge);
        fixture.mine(vec![request_tx.clone()]).await;
        let block = fixture.observer.rpc.append(Vec::new());
        fixture
            .observer
            .rpc
            .fail_block_once(u64::from(block.height));
        assert!(fixture.observer.poll().await.is_err());
        fixture.observer.rpc.assert_faults_consumed();
        assert!(matches!(
            fixture.read().await,
            Err(DepositStatusError::NotReady)
        ));
    }

    #[tokio::test]
    async fn deposit_status_rejects_a_snapshot_crossing_rollback_and_replay_of_the_same_tip() {
        let bridge =
            BridgeOperatorsFixture::new(TEST_MAGIC, TEST_DEPOSIT_AMOUNT, TEST_RECOVERY_DELAY);
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let fixture = DepositStatusFixture::new(&bridge);
        fixture.mine(vec![request_tx.clone()]).await;
        let db = ReplayingBitcoinObserverDb {
            inner: Arc::clone(&fixture.observer.db),
            replayed: AtomicBool::new(false),
            reorg_safe_depth: fixture.observer.observer.config().reorg_safe_depth(),
        };
        // Mutate storage between page and revision reads, returning to the same block hash.
        let original = fixture
            .observer
            .db
            .get_observer_state()
            .expect("original state")
            .expect("initialized");
        let reader = DepositStatusReader {
            db: Arc::new(db),
            ..fixture.reader()
        };
        let result = reader.read_pages(&BTreeMap::new(), 1).await;
        assert!(matches!(result, Err(DepositStatusError::SnapshotChanged)));
        assert_eq!(
            fixture
                .observer
                .db
                .get_observer_state()
                .expect("state")
                .expect("initialized")
                .last_processed_block,
            original.last_processed_block
        );
        assert_eq!(
            fixture
                .observer
                .db
                .get_observer_state()
                .expect("state")
                .expect("initialized")
                .revision,
            original.revision + 2
        );
    }

    #[tokio::test]
    async fn deposit_status_publishes_existing_observations_and_http_uses_only_the_cache() {
        let bridge =
            BridgeOperatorsFixture::new(TEST_MAGIC, TEST_DEPOSIT_AMOUNT, TEST_RECOVERY_DELAY);
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let fixture = DepositStatusFixture::new(&bridge);
        fixture.mine(vec![request_tx.clone()]).await;
        fixture
            .mine(vec![bridge.make_deposit(&request_tx, TEST_DEPOSIT_INDEX)])
            .await;
        fixture.mine_empty_blocks(5).await;
        let reader = fixture.reader();
        let (context, manager, done) = start_status_task(reader, 60);
        let shutdown = manager.get_shutdown_signal();
        // A fresh monitoring context publishes from persisted observer evidence.
        let first = timeout(
            Duration::from_secs(2),
            get_bridge_status(Arc::clone(&context)),
        )
        .await
        .expect("initial status publication")
        .expect("initial HTTP status");
        assert!(matches!(
            first.0.deposits[0].status,
            DepositStatus::Complete
        ));
        shutdown.send();
        assert!(timeout(Duration::from_secs(2), done)
            .await
            .expect("status task shutdown")
            .expect("completed status task"));
        // Once polling stops, the HTTP handler still serves the cache without Bitcoin RPC.
        let response = get_bridge_status(context)
            .await
            .expect("cached HTTP status");
        assert_eq!(response.0.deposits.len(), 1);
        assert!(matches!(
            response.0.deposits[0].status,
            DepositStatus::Complete
        ));
    }

    #[tokio::test]
    async fn deposit_status_hides_completed_deposits_at_the_retention_boundary() {
        let bridge =
            BridgeOperatorsFixture::new(TEST_MAGIC, TEST_DEPOSIT_AMOUNT, TEST_RECOVERY_DELAY);
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let fixture = DepositStatusFixture::new(&bridge);
        fixture.mine(vec![request_tx.clone()]).await;
        fixture
            .mine(vec![bridge.make_deposit(&request_tx, TEST_DEPOSIT_INDEX)])
            .await;
        // Complete at six confirmations; retain for twelve additional confirmations.
        fixture.mine_empty_blocks(16).await;
        let reader = fixture.reader_with_retention(12);
        let rows = reader.read(&BTreeMap::new()).await.expect("before cutoff");
        assert_eq!(rows.len(), 1);
        assert!(matches!(rows[0].info.status, DepositStatus::Complete));
        fixture.mine_empty_blocks(1).await;
        assert!(reader
            .read(&BTreeMap::new())
            .await
            .expect("at cutoff")
            .is_empty());
    }

    #[tokio::test]
    async fn deposit_status_uses_recovery_delay_without_a_bridge_answer() {
        assert_recovery_boundary(None).await;
    }

    #[tokio::test]
    async fn deposit_status_uses_recovery_delay_after_an_in_progress_answer() {
        assert_recovery_boundary(Some(DepositStatus::InProgress)).await;
    }

    #[tokio::test]
    async fn deposit_status_does_not_override_a_bridge_complete_answer() {
        let bridge = BridgeOperatorsFixture::new(TEST_MAGIC, TEST_DEPOSIT_AMOUNT, 12);
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let outpoint = deposit_request_outpoint(request_tx.compute_txid());
        let fixture = DepositStatusFixture::new(&bridge);
        fixture.mine(vec![request_tx.clone()]).await;
        fixture.mine_empty_blocks(30).await;
        let answers = BTreeMap::from([(outpoint, DepositStatus::Complete)]);
        let rows = fixture
            .reader_with_retention(12)
            .read(&answers)
            .await
            .expect("bridge complete");
        assert_eq!(rows.len(), 1);
        assert!(matches!(rows[0].info.status, DepositStatus::InProgress));
        assert!(rows[0].info.deposit_txid.is_none());
    }

    #[tokio::test]
    async fn deposit_status_retains_bridge_failure_after_polling_cache_purge() {
        let bridge =
            BridgeOperatorsFixture::new(TEST_MAGIC, TEST_DEPOSIT_AMOUNT, TEST_RECOVERY_DELAY);
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let fixture = DepositStatusFixture::new(&bridge);
        fixture.mine(vec![request_tx.clone()]).await;
        fixture.mine_empty_blocks(5).await;
        let state = BridgeMonitoringState::default();
        let info = DepositInfo {
            deposit_request_txid: request_tx.compute_txid(),
            deposit_txid: None,
            status: DepositStatus::Failed,
        };
        let status_db = MockBridgeStatusDb::default();
        state
            .record_bridge_deposit_answers(&status_db, &[info])
            .await
            .expect("record bridge answer");
        // The legacy polling cursor advances at six confirmations, before the display expires.
        state
            .apply_deposit_info_updates(
                &status_db,
                vec![DepositInfoUpdate {
                    deposit_idx: TEST_DEPOSIT_INDEX,
                    info,
                    confirmations: Some(6),
                }],
                6,
            )
            .await
            .expect("purge polling row");
        let reader = fixture.reader_with_retention(12);
        let rows = reader
            .read(&state.bridge_deposit_answers().await)
            .await
            .expect("retained answer");
        assert!(matches!(rows[0].info.status, DepositStatus::Failed));
        // Failed RPCs contribute no successful answers and cannot erase the last answer.
        state
            .record_bridge_deposit_answers(&status_db, &[])
            .await
            .expect("retain bridge answer");
        let rows = reader
            .read(&state.bridge_deposit_answers().await)
            .await
            .expect("failed poll");
        assert!(matches!(rows[0].info.status, DepositStatus::Failed));
        fixture.mine_empty_blocks(11).await;
        assert_eq!(
            reader
                .read(&state.bridge_deposit_answers().await)
                .await
                .expect("before cutoff")
                .len(),
            1
        );
        fixture.mine_empty_blocks(1).await;
        state
            .record_bridge_deposit_answers(&status_db, &[])
            .await
            .expect("retain bridge answer");
        assert!(reader
            .read(&state.bridge_deposit_answers().await)
            .await
            .expect("expired row")
            .is_empty());
        // Canonical deposit evidence takes priority over the retained bridge failure.
        fixture
            .mine(vec![bridge.make_deposit(&request_tx, TEST_DEPOSIT_INDEX)])
            .await;
        let rows = reader
            .read(&state.bridge_deposit_answers().await)
            .await
            .expect("late deposit");
        assert!(matches!(rows[0].info.status, DepositStatus::InProgress));
    }

    #[tokio::test]
    async fn deposit_status_retains_bridge_failure_across_restart_after_cursor_advance() {
        let bridge =
            BridgeOperatorsFixture::new(TEST_MAGIC, TEST_DEPOSIT_AMOUNT, TEST_RECOVERY_DELAY);
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let outpoint = deposit_request_outpoint(request_tx.compute_txid());
        let fixture = DepositStatusFixture::new(&bridge);
        fixture.mine(vec![request_tx.clone()]).await;
        fixture.mine_empty_blocks(5).await;
        let path = make_unique_db_path("deposit_answer_restart");
        let info = DepositInfo {
            deposit_request_txid: request_tx.compute_txid(),
            deposit_txid: None,
            status: DepositStatus::Failed,
        };
        {
            let db = BridgeStatusDbSled::open(&path).expect("open status db");
            let state = BridgeMonitoringState::default();
            // Save the successful answer before the legacy cursor retires this deposit at c=6.
            state
                .record_bridge_deposit_answers(&db, &[info])
                .await
                .expect("record failure");
            state
                .apply_deposit_info_updates(
                    &db,
                    vec![DepositInfoUpdate {
                        deposit_idx: 0,
                        info,
                        confirmations: Some(6),
                    }],
                    6,
                )
                .await
                .expect("advance cursor");
        }
        // Reopen at c=6 and again at c=12, with no further bridge responses.
        for (extra_blocks, visible) in [(0, true), (6, false)] {
            fixture.mine_empty_blocks(extra_blocks).await;
            let db = Arc::new(BridgeStatusDbSled::open(&path).expect("reopen status db"));
            let context = BridgeMonitoringContext::new(
                make_bridge_config(LOCAL_ESPLORA_URL, &[], None),
                Arc::new(MockWithdrawalIndexerDb::default()),
                db,
            )
            .expect("restore monitoring context");
            assert!(context
                .state()
                .select_deposit_info_candidates(&[0])
                .await
                .is_empty());
            let answers = context.state().bridge_deposit_answers().await;
            assert!(matches!(
                answers.get(&outpoint),
                Some(DepositStatus::Failed)
            ));
            let reader = fixture.reader_with_retention(6);
            let rows = reader.read(&answers).await.expect("restored status");
            assert_eq!(rows.len(), usize::from(visible));
            if visible {
                assert!(matches!(rows[0].info.status, DepositStatus::Failed));
            }
            context.state().replace_observed_deposits(rows).await;
            assert_eq!(
                context.bridge_status().await.deposits.len(),
                usize::from(visible)
            );
        }
        // Twelve confirmations are still far short of this request's recovery delay (144).
        fs::remove_dir_all(path).expect("remove status db");
    }

    #[tokio::test]
    async fn deposit_status_hides_a_reclaimed_request() {
        let bridge = BridgeOperatorsFixture::new(TEST_MAGIC, TEST_DEPOSIT_AMOUNT, 12);
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let fixture = DepositStatusFixture::new(&bridge);
        fixture.mine(vec![request_tx.clone()]).await;
        fixture.mine_empty_blocks(11).await;
        assert_eq!(fixture.read().await.expect("unspent request").len(), 1);
        // Reclaim after the recovery delay; one confirmation removes the row.
        let reclaim = user_wallet.make_reclaim(&request_tx, bridge.params(), None);
        fixture.mine(vec![reclaim]).await;
        assert!(fixture.read().await.expect("reclaimed request").is_empty());
    }

    #[tokio::test]
    async fn deposit_status_hides_an_unrecognized_request_spend() {
        let bridge = BridgeOperatorsFixture::new(TEST_MAGIC, TEST_DEPOSIT_AMOUNT, 12);
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let fixture = DepositStatusFixture::new(&bridge);
        fixture.mine(vec![request_tx.clone()]).await;
        fixture.mine_empty_blocks(11).await;
        assert_eq!(fixture.read().await.expect("unspent request").len(), 1);
        // A valid covenant spend without a DT header also consumes the request.
        let mut spend = make_request_spend(&request_tx);
        spend.output.push(bitcoin::TxOut {
            value: bridge.params().deposit_amount(),
            script_pubkey: bitcoin::ScriptBuf::new(),
        });
        bridge.sign_key_spend(&request_tx, &mut spend, None);
        fixture.mine(vec![spend]).await;
        assert!(fixture.read().await.expect("spent request").is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn deposit_status_refreshes_bridge_answers_without_a_new_block() {
        let bridge =
            BridgeOperatorsFixture::new(TEST_MAGIC, TEST_DEPOSIT_AMOUNT, TEST_RECOVERY_DELAY);
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let fixture = DepositStatusFixture::new(&bridge);
        fixture.mine(vec![request_tx.clone()]).await;
        fixture.mine_empty_blocks(5).await;
        let (context, manager, done) = start_status_task(fixture.reader(), 1);
        let initial = get_bridge_status(Arc::clone(&context))
            .await
            .expect("initial publication");
        assert!(matches!(
            initial.0.deposits[0].status,
            DepositStatus::InProgress
        ));
        let mut info = initial.0.deposits[0];
        info.status = DepositStatus::Failed;
        context
            .state()
            .record_bridge_deposit_answers(context.status_db(), &[info])
            .await
            .expect("record bridge answer");
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert!(matches!(
            context.bridge_status().await.deposits[0].status,
            DepositStatus::Failed
        ));
        // While catch-up is incomplete, serve the last published snapshot.
        let block = fixture
            .observer
            .rpc
            .append(vec![bridge.make_deposit(&request_tx, TEST_DEPOSIT_INDEX)]);
        fixture
            .observer
            .rpc
            .fail_block_once(u64::from(block.height));
        assert!(fixture.observer.poll().await.is_err());
        fixture.observer.rpc.assert_faults_consumed();
        tokio::task::yield_now().await;
        assert!(context.bridge_status().await.deposits[0]
            .deposit_txid
            .is_none());
        fixture.poll().await;
        tokio::task::yield_now().await;
        assert!(context.bridge_status().await.deposits[0]
            .deposit_txid
            .is_some());
        manager.get_shutdown_signal().send();
        assert!(done.await.expect("task completed"));
    }

    #[tokio::test(start_paused = true)]
    async fn deposit_status_retries_a_failed_read_without_a_watch_update() {
        let bridge =
            BridgeOperatorsFixture::new(TEST_MAGIC, TEST_DEPOSIT_AMOUNT, TEST_RECOVERY_DELAY);
        let fixture = DepositStatusFixture::new(&bridge);
        fixture.poll().await;
        // Read a temporarily unavailable database under the real observer watch, then restore it without a notification.
        let db = Arc::new(MockBitcoinObserverDb::default());
        let reader = DepositStatusReader {
            db: db.clone(),
            ..fixture.reader()
        };
        let (context, manager, done) = start_status_task(reader, 60);
        tokio::task::yield_now().await;
        let state = fixture
            .observer
            .db
            .get_observer_state()
            .expect("state")
            .expect("initialized");
        db.initialize(&state.metadata, state.last_processed_block)
            .expect("restore storage");
        // This deadline is much shorter than the periodic refresh; only the retry can publish.
        let rows = timeout(Duration::from_secs(1), get_bridge_status(context))
            .await
            .expect("retry before periodic refresh")
            .expect("published snapshot");
        assert!(rows.0.deposits.is_empty());
        manager.get_shutdown_signal().send();
        assert!(done.await.expect("task completed"));
    }

    #[tokio::test]
    async fn deposit_status_completion_does_not_advance_protocol_pairing() {
        let bridge = BridgeOperatorsFixture::default();
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request_tx = user_wallet.make_request(bridge.params(), 0);
        let outpoint = deposit_request_outpoint(request_tx.compute_txid());
        let deposit_tx = bridge.make_deposit(&request_tx, TEST_DEPOSIT_INDEX);
        let fixture = DepositStatusFixture::new(&bridge);
        fixture.mine(vec![request_tx.clone()]).await;
        fixture.mine(vec![deposit_tx.clone()]).await;
        fixture
            .mine_empty_blocks(fixture.reader.reorg_safe_depth - 1)
            .await;
        let protocol_info = DepositInfo {
            deposit_request_txid: request_tx.compute_txid(),
            deposit_txid: None,
            status: DepositStatus::InProgress,
        };

        // Earlier deposit indices have been processed. A withdrawal is waiting
        // for this deposit, whose DT is complete only from the observer's view.
        let status_db = MockBridgeStatusDb::default();
        let cursor = WithdrawalPairingCursor::new(TEST_DEPOSIT_INDEX, 0);
        status_db
            .put_withdrawal_pairing_cursor(cursor)
            .expect("seed pairing cursor");
        status_db
            .put_deposit_info_cursor(TEST_DEPOSIT_INDEX)
            .expect("seed deposit cursor");
        let monitoring = BridgeStatusFixture::new(status_db);
        monitoring
            .state()
            .record_bridge_deposit_answers(monitoring.status_db(), &[protocol_info])
            .await
            .expect("record bridge answer");
        monitoring
            .apply_deposit_update(TEST_DEPOSIT_INDEX, protocol_info, None)
            .await;
        let rows = fixture
            .reader()
            .read(&monitoring.state().bridge_deposit_answers().await)
            .await
            .expect("observed completion");
        monitoring.state().replace_observed_deposits(rows).await;

        let displayed = monitoring
            .state()
            .bridge_status(DISPLAY_CONFIRMATION_CUTOFF)
            .await
            .deposits;
        assert_eq!(displayed.len(), 1);
        assert!(matches!(displayed[0].status, DepositStatus::Complete));
        assert_eq!(displayed[0].deposit_txid, Some(deposit_tx.compute_txid()));
        let answers = monitoring.state().bridge_deposit_answers().await;
        assert_eq!(answers.len(), 1);
        assert!(matches!(
            answers.get(&outpoint),
            Some(DepositStatus::InProgress)
        ));

        let requests = [make_withdrawal_request_row(0, 1)];
        assert!(monitoring
            .advance_withdrawal_pairings(
                &[TEST_DEPOSIT_INDEX],
                &[(TEST_DEPOSIT_INDEX, protocol_info)],
                &requests,
            )
            .await
            .is_empty());
        assert_eq!(monitoring.state().withdrawal_pairing_cursor().await, cursor);
        let snapshot = monitoring.snapshot();
        assert!(snapshot.withdrawal_pairings.is_empty());
        assert_eq!(snapshot.cursors.withdrawal_pairing, cursor);
        assert_eq!(snapshot.cursors.deposit_info, TEST_DEPOSIT_INDEX);
        assert_eq!(
            monitoring
                .state()
                .select_deposit_info_candidates(&[TEST_DEPOSIT_INDEX])
                .await,
            vec![TEST_DEPOSIT_INDEX]
        );

        // Bridge completion, rather than display completion, releases the pairing.
        let protocol_complete = DepositInfo {
            deposit_txid: Some(deposit_tx.compute_txid()),
            status: DepositStatus::Complete,
            ..protocol_info
        };
        monitoring
            .state()
            .record_bridge_deposit_answers(monitoring.status_db(), &[protocol_complete])
            .await
            .expect("record bridge completion");
        monitoring
            .apply_deposit_update(TEST_DEPOSIT_INDEX, protocol_complete, None)
            .await;
        let expected = vec![WithdrawalPairing::new(TEST_DEPOSIT_INDEX, 0)];
        assert_eq!(
            monitoring
                .advance_withdrawal_pairings(
                    &[TEST_DEPOSIT_INDEX],
                    &[(TEST_DEPOSIT_INDEX, protocol_complete)],
                    &requests,
                )
                .await,
            expected
        );
        let next_cursor = WithdrawalPairingCursor::new(TEST_DEPOSIT_INDEX + 1, 1);
        assert_eq!(
            monitoring.state().withdrawal_pairing_cursor().await,
            next_cursor
        );
        let snapshot = monitoring.snapshot();
        assert_eq!(snapshot.withdrawal_pairings, expected);
        assert_eq!(snapshot.cursors.withdrawal_pairing, next_cursor);
    }

    #[tokio::test]
    async fn deposit_status_expiry_preserves_other_requests_and_completed_deposits() {
        let bridge = BridgeOperatorsFixture::new(TEST_MAGIC, TEST_DEPOSIT_AMOUNT, 12);
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let failed_request = user_wallet.make_request(bridge.params(), 0);
        let completed_request = user_wallet.make_request(bridge.params(), 1);
        let pending_request = user_wallet.make_request(bridge.params(), 2);
        let failed = deposit_request_outpoint(failed_request.compute_txid());
        let completed = deposit_request_outpoint(completed_request.compute_txid());
        let pending = deposit_request_outpoint(pending_request.compute_txid());
        let mut fixture = DepositStatusFixture::new(&bridge);
        fixture.reader.max_tx_confirmations = 12;
        fixture.answers.insert(failed, DepositStatus::Failed);

        // Three different ages and outcomes share one scan and one paged reader snapshot.
        fixture.mine(vec![failed_request]).await; // height 1
        fixture.mine_empty_blocks(5).await;
        fixture.mine(vec![completed_request.clone()]).await; // height 7
        fixture
            .mine(vec![
                bridge.make_deposit(&completed_request, TEST_DEPOSIT_INDEX)
            ])
            .await;
        fixture.mine_empty_blocks(4).await;
        fixture.mine(vec![pending_request]).await; // height 13: DT has six confirmations
        assert_eq!(fixture.read().await.expect("mixed rows").len(), 3);
        assert!(matches!(
            fixture.row(failed).await.info.status,
            DepositStatus::Failed
        ));
        let completed_before = fixture.row(completed).await;
        let pending_before = fixture.row(pending).await;
        assert!(matches!(
            completed_before.info.status,
            DepositStatus::Complete
        ));
        assert!(matches!(
            pending_before.info.status,
            DepositStatus::InProgress
        ));

        // Only the failed request reaches its retention cutoff at height 18.
        fixture.mine_empty_blocks(5).await;
        let rows = fixture.read().await.expect("expired request");
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.request_outpoint != failed));
        assert_eq!(
            fixture.row(completed).await.info.deposit_txid,
            completed_before.info.deposit_txid
        );
        assert!(matches!(
            fixture.row(completed).await.info.status,
            DepositStatus::Complete
        ));
        assert_eq!(
            fixture.row(pending).await.info.deposit_txid,
            pending_before.info.deposit_txid
        );
        assert!(matches!(
            fixture.row(pending).await.info.status,
            DepositStatus::InProgress
        ));
    }

    #[tokio::test]
    async fn deposit_status_reorg_preserves_an_unrelated_pending_request() {
        let bridge = BridgeOperatorsFixture::default();
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request = user_wallet.make_request(bridge.params(), 0);
        let pending_request = user_wallet.make_request(bridge.params(), 1);
        let outpoint = deposit_request_outpoint(request.compute_txid());
        let pending = deposit_request_outpoint(pending_request.compute_txid());
        let fixture = DepositStatusFixture::new(&bridge);
        fixture.mine(vec![request.clone(), pending_request]).await;
        fixture
            .mine(vec![bridge.make_deposit(&request, TEST_DEPOSIT_INDEX)])
            .await;
        fixture.mine_empty_blocks(5).await;
        assert!(matches!(
            fixture.row(outpoint).await.info.status,
            DepositStatus::Complete
        ));

        // The six-block rollback removes the DT while retaining both original requests.
        fixture.rollback_to(1).await;
        assert_eq!(fixture.read().await.expect("both requests").len(), 2);
        assert!(fixture.row(outpoint).await.info.deposit_txid.is_none());
        assert!(matches!(
            fixture.row(outpoint).await.info.status,
            DepositStatus::InProgress
        ));
        assert!(fixture.row(pending).await.info.deposit_txid.is_none());
        assert!(matches!(
            fixture.row(pending).await.info.status,
            DepositStatus::InProgress
        ));
    }

    #[tokio::test]
    async fn deposit_status_restores_completion_after_reopening_observer_storage() {
        let bridge = BridgeOperatorsFixture::default();
        let user_wallet = UserWalletFixture::new(TEST_WALLET_SEED);
        let request = user_wallet.make_request(bridge.params(), 0);
        let deposit = bridge.make_deposit(&request, TEST_DEPOSIT_INDEX);
        let outpoint = deposit_request_outpoint(request.compute_txid());
        let path = make_unique_db_path("deposit_status_restart");
        let source = Arc::new(MockBitcoinSource::new());
        source.append(vec![request]);
        source.append(vec![deposit.clone()]);
        source.append_empty(5);

        {
            let observer = ObserverFixture::with_db(
                BitcoinObserverDbSled::open(&path).expect("open DB"),
                Arc::clone(&source),
                toml::from_str("").expect("observer config"),
                make_bitcoin_params(&[(&bridge, 1)]),
            );
            assert_eq!(
                observer.poll().await.expect("initial scan"),
                ScanOutcome::CaughtUp
            );
        }
        // Reopen both the observer and its reader with a fresh watch and no cached rows.
        {
            let observer = ObserverFixture::with_db(
                BitcoinObserverDbSled::open(&path).expect("reopen DB"),
                source,
                toml::from_str("").expect("observer config"),
                make_bitcoin_params(&[(&bridge, 1)]),
            );
            let reader = DepositStatusReader::new(
                observer.observer.config(),
                &make_bitcoin_params(&[(&bridge, 1)]),
                DISPLAY_CONFIRMATION_CUTOFF,
                Arc::clone(&observer.db),
                observer.status.clone(),
            );
            assert!(matches!(
                reader.read(&BTreeMap::new()).await,
                Err(DepositStatusError::NotReady)
            ));
            observer.poll().await.expect("confirm persisted tip");
            let rows = reader.read(&BTreeMap::new()).await.expect("restored rows");
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].request_outpoint, outpoint);
            assert_eq!(rows[0].info.deposit_txid, Some(deposit.compute_txid()));
            assert!(matches!(rows[0].info.status, DepositStatus::Complete));
        }
        fs::remove_dir_all(path).expect("remove observer DB");
    }

    #[tokio::test]
    async fn deposit_status_rejects_observations_from_different_parameters() {
        let bridge = BridgeOperatorsFixture::default();
        let fixture = DepositStatusFixture::new(&bridge);
        fixture.poll().await;
        let replacement = BridgeOperatorsFixture::with_operator_seeds(
            TEST_MAGIC,
            TEST_DEPOSIT_AMOUNT,
            TEST_RECOVERY_DELAY,
            &[4],
        );
        let reader = DepositStatusReader::new(
            fixture.observer.observer.config(),
            &make_bitcoin_params(&[(&replacement, 1)]),
            DISPLAY_CONFIRMATION_CUTOFF,
            Arc::clone(&fixture.observer.db),
            fixture.observer.status.clone(),
        );
        assert!(matches!(
            reader.read(&BTreeMap::new()).await,
            Err(DepositStatusError::ConfigurationMismatch)
        ));
    }
}
