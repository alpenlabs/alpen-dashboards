//! Observer task lifecycle and progress tests.

use std::{future::pending, num::NonZeroU32, sync::Arc, time::Duration};

use anyhow::Result;
use bitcoin::{Block, BlockHash};
use bitcoind_async_client::error::ClientError;
use status_config::{
    test_utils::{make_bridge_config, LOCAL_ESPLORA_URL},
    BitcoinObserverConfig,
};
use strata_identifiers::L1Height;
use strata_tasks::TaskManager;
use tokio::{
    runtime::Handle,
    sync::{oneshot, watch, Notify},
    time::{advance, Instant},
};

use super::run_with_context;
use crate::{
    context::BridgeMonitoringContext,
    db::{
        status::mock::MockBridgeStatusDb, traits::BitcoinObserverDb,
        withdrawal_index::mock::MockWithdrawalIndexerDb,
    },
    l1::{
        observer::BitcoinObserverStatus,
        rpc::{BitcoinChainInfo, BitcoinRpcError, BitcoinSource},
        test_utils::{
            make_bitcoin_params, BlockWriteFailure, FailingBitcoinObserverDb, MockBitcoinSource,
            TestBridgeOperators, OBSERVER_RECOVERY_DELAY, TEST_DEPOSIT_AMOUNT, TEST_MAGIC,
        },
    },
};

/// Running observer task with progress and completion receivers.
struct BitcoinObserverTaskFixture {
    manager: TaskManager,
    status_rx: watch::Receiver<BitcoinObserverStatus>,
    completion: oneshot::Receiver<Result<()>>,
}

impl BitcoinObserverTaskFixture {
    fn new(context: BridgeMonitoringContext<impl BitcoinSource + 'static>) -> Self {
        let (status_tx, status_rx) = watch::channel(BitcoinObserverStatus::default());
        let (manager, completion) = spawn_observer_task(context, status_tx);
        Self {
            manager,
            status_rx,
            completion,
        }
    }

    async fn next_status(&mut self) -> BitcoinObserverStatus {
        self.status_rx.changed().await.expect("published progress");
        self.status_rx.borrow_and_update().clone()
    }

    async fn stop(mut self) {
        self.manager.get_shutdown_signal().send();
        (&mut self.completion)
            .await
            .expect("task finished")
            .expect("graceful shutdown");
    }
}

impl Drop for BitcoinObserverTaskFixture {
    fn drop(&mut self) {
        self.manager.get_shutdown_signal().send();
    }
}

/// Spawns the observer loop; its result arrives on the returned receiver.
fn spawn_observer_task(
    context: BridgeMonitoringContext<impl BitcoinSource + 'static>,
    status_tx: watch::Sender<BitcoinObserverStatus>,
) -> (TaskManager, oneshot::Receiver<Result<()>>) {
    let manager = TaskManager::new(Handle::current());
    let (completion_tx, completion) = oneshot::channel();
    manager
        .create_executor()
        .spawn_critical_async_with_shutdown("test-bitcoin-observer", move |shutdown| async move {
            let result = run_with_context(&context, status_tx, shutdown).await;
            // Return the loop's result to the test so fatal exits can be asserted directly.
            let _ = completion_tx.send(result);
            Ok(())
        });
    (manager, completion)
}

/// Bitcoin source whose chain-info query waits until cancelled.
struct WaitingBitcoinSource {
    query_started: Arc<Notify>,
}

impl BitcoinSource for WaitingBitcoinSource {
    async fn get_chain_info(&self) -> Result<BitcoinChainInfo, BitcoinRpcError> {
        self.query_started.notify_one();
        pending().await
    }

    async fn get_block_hash(&self, _height: L1Height) -> Result<BlockHash, BitcoinRpcError> {
        unreachable!("chain-info query never completes")
    }

    async fn get_block_at(&self, _height: L1Height) -> Result<Block, BitcoinRpcError> {
        unreachable!("chain-info query never completes")
    }
}

fn make_context<R>(
    db: Arc<FailingBitcoinObserverDb>,
    source: R,
    config: BitcoinObserverConfig,
) -> BridgeMonitoringContext<R> {
    let bridge = TestBridgeOperators::new(TEST_MAGIC, TEST_DEPOSIT_AMOUNT, OBSERVER_RECOVERY_DELAY);
    BridgeMonitoringContext::new(
        make_bridge_config(LOCAL_ESPLORA_URL, &[], None),
        config,
        Arc::new(make_bitcoin_params(&[(&bridge, 1)])),
        Arc::new(source),
        db,
        Arc::new(MockBridgeStatusDb::default()),
        Arc::new(MockWithdrawalIndexerDb::default()),
    )
    .expect("observer context")
}

fn make_config() -> BitcoinObserverConfig {
    toml::from_str("").expect("observer defaults")
}

#[tokio::test(start_paused = true)]
async fn observer_task_drains_batches_without_waiting() {
    let db = Arc::new(FailingBitcoinObserverDb::default());
    let source = MockBitcoinSource::default();
    source.append_empty(3);
    let config = make_config().with_blocks_per_batch(NonZeroU32::new(1).expect("one block"));
    let mut task = BitcoinObserverTaskFixture::new(make_context(Arc::clone(&db), source, config));
    let started = Instant::now();

    // A fixed node tip still requires several bounded batches. The first starts immediately.
    let first = task.next_status().await;
    assert!(!first.caught_up);
    let mut status = first;
    while !status.caught_up {
        status = task.next_status().await;
    }

    assert_eq!(Instant::now(), started);
    task.stop().await;
}

#[tokio::test(start_paused = true)]
async fn observer_task_retries_from_published_progress() {
    let db = Arc::new(FailingBitcoinObserverDb::default());
    let source = MockBitcoinSource::default();
    source.append_empty(2);
    source.reply_once(2, Err(ClientError::Server(-28, "warming up".into()).into()));
    let config = make_config();
    let interval = Duration::from_secs(config.poll_interval_s());
    let mut task =
        BitcoinObserverTaskFixture::new(make_context(Arc::clone(&db), source.clone(), config));

    // A recoverable failure still publishes progress, without readiness.
    assert!(!task.next_status().await.caught_up);
    source.assert_faults_consumed();

    // The retry waits one poll interval.
    advance(interval - Duration::from_secs(1)).await;
    assert!(!task.status_rx.has_changed().expect("watch open"));
    advance(Duration::from_secs(1)).await;
    assert!(task.next_status().await.caught_up);
    task.stop().await;
}

#[tokio::test(start_paused = true)]
async fn observer_task_publishes_progress_before_fatal_write_exit() {
    let db = Arc::new(FailingBitcoinObserverDb::default());
    db.fail_block_write(BlockWriteFailure::BeforeCommit);
    let mut task = BitcoinObserverTaskFixture::new(make_context(
        Arc::clone(&db),
        MockBitcoinSource::default(),
        make_config(),
    ));

    // Progress is published before the fatal write error stops the task.
    assert_eq!(task.next_status().await, BitcoinObserverStatus::default());
    assert!(task.completion.try_recv().expect("task exited").is_err());
    db.assert_faults_consumed();
}

#[tokio::test(start_paused = true)]
async fn observer_task_retains_progress_without_receivers() {
    let context = make_context(
        Arc::new(FailingBitcoinObserverDb::default()),
        MockBitcoinSource::default(),
        make_config(),
    );
    // Close the only receiver before the task runs, as when the reader starts later.
    let (status_tx, status_rx) = watch::channel(BitcoinObserverStatus::default());
    drop(status_rx);
    let (manager, completion) = spawn_observer_task(context, status_tx.clone());
    tokio::task::yield_now().await;

    assert!(status_tx.borrow().caught_up);
    manager.get_shutdown_signal().send();
    completion
        .await
        .expect("task finished")
        .expect("graceful shutdown");
}

#[tokio::test(start_paused = true)]
async fn observer_task_stops_during_idle_wait() {
    let mut task = BitcoinObserverTaskFixture::new(make_context(
        Arc::new(FailingBitcoinObserverDb::default()),
        MockBitcoinSource::default(),
        make_config(),
    ));
    assert!(task.next_status().await.caught_up);
    let stopped = Instant::now();
    task.stop().await;
    assert_eq!(Instant::now(), stopped);
}

#[tokio::test(start_paused = true)]
async fn observer_task_cancels_in_flight_query() {
    let query_started = Arc::new(Notify::new());
    let source = WaitingBitcoinSource {
        query_started: Arc::clone(&query_started),
    };
    let db = Arc::new(FailingBitcoinObserverDb::default());
    let task =
        BitcoinObserverTaskFixture::new(make_context(Arc::clone(&db), source, make_config()));

    query_started.notified().await;
    let stopped = Instant::now();
    task.stop().await;
    assert_eq!(Instant::now(), stopped);
    assert!(db.get_observer_state().expect("state").is_none());
}
