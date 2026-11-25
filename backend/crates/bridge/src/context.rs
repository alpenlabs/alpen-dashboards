use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use tokio::sync::Notify;
use tokio::time::Duration;

use super::{
    bridge_rpc::RpcClientManager,
    db::traits::{BridgeStatusDb, WithdrawalIndexerDb},
    l1::esplora::EsploraClient,
    state::BridgeMonitoringState,
    types::BridgeStatus,
};
use status_config::BridgeMonitoringConfig;

/// Bridge monitoring task context.
pub struct BridgeMonitoringContext {
    config: BridgeMonitoringConfig,
    bridge_rpc: RpcClientManager,
    esplora_client: EsploraClient,
    withdrawal_index_db: Arc<dyn WithdrawalIndexerDb>,
    status_db: Arc<dyn BridgeStatusDb>,
    state: BridgeMonitoringState,
    initial_status_poll_completed: AtomicBool,
    initial_deposit_status_published: AtomicBool,
    initial_status_ready: Notify,
}

impl BridgeMonitoringContext {
    pub fn new(
        config: BridgeMonitoringConfig,
        withdrawal_index_db: Arc<impl WithdrawalIndexerDb>,
        status_db: Arc<impl BridgeStatusDb>,
    ) -> anyhow::Result<Self> {
        let bridge_rpc = RpcClientManager::new(&config);
        let esplora_client = EsploraClient::new(
            config.esplora_url(),
            config.esplora_request_timeout_s(),
            config.retry_policy(),
        );
        let snapshot = status_db
            .get_status_snapshot()
            .map_err(|e| anyhow::anyhow!("hydrate bridge status state: {e}"))?;
        let state = BridgeMonitoringState::from_snapshot(snapshot);

        Ok(Self {
            config,
            bridge_rpc,
            esplora_client,
            withdrawal_index_db,
            status_db,
            state,
            initial_status_poll_completed: AtomicBool::new(false),
            initial_deposit_status_published: AtomicBool::new(false),
            initial_status_ready: Notify::new(),
        })
    }

    pub(crate) fn config(&self) -> &BridgeMonitoringConfig {
        &self.config
    }

    pub(crate) fn bridge_rpc(&self) -> &RpcClientManager {
        &self.bridge_rpc
    }

    pub(crate) fn esplora(&self) -> &EsploraClient {
        &self.esplora_client
    }

    pub(crate) fn withdrawal_index_db(&self) -> &dyn WithdrawalIndexerDb {
        self.withdrawal_index_db.as_ref()
    }

    pub(crate) fn status_db(&self) -> &dyn BridgeStatusDb {
        self.status_db.as_ref()
    }

    pub(crate) fn state(&self) -> &BridgeMonitoringState {
        &self.state
    }

    /// Marks the first status poll as complete.
    pub(crate) fn mark_initial_status_poll_completed(&self) {
        if self
            .initial_status_poll_completed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.initial_status_ready.notify_waiters();
        }
    }

    /// Marks publication of the first deposit snapshot from the caught-up observer.
    pub(crate) fn mark_initial_deposit_status_published(&self) {
        if self
            .initial_deposit_status_published
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.initial_status_ready.notify_waiters();
        }
    }

    pub(crate) fn initial_status_wait_timeout(&self) -> Duration {
        Duration::from_secs(self.config.initial_status_wait_timeout_s().max(1))
    }

    fn is_status_available(&self) -> bool {
        self.initial_status_poll_completed.load(Ordering::Acquire)
            && self
                .initial_deposit_status_published
                .load(Ordering::Acquire)
    }

    pub(crate) async fn wait_until_initial_status(&self) {
        loop {
            let notified = self.initial_status_ready.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_status_available() {
                return;
            }
            notified.await;
        }
    }

    pub(crate) async fn bridge_status(&self) -> BridgeStatus {
        self.state
            .bridge_status(self.config.max_tx_confirmations())
            .await
    }
}

#[cfg(test)]
mod tests {
    use status_config::test_utils::{make_bridge_config, LOCAL_ESPLORA_URL};

    use super::*;
    use crate::{
        db::{status::mock::MockBridgeStatusDb, withdrawal_index::mock::MockWithdrawalIndexerDb},
        test_utils::{make_deposit_info, make_observed_deposit_status},
        types::DepositStatus,
    };

    fn make_context() -> BridgeMonitoringContext {
        BridgeMonitoringContext::new(
            make_bridge_config(LOCAL_ESPLORA_URL, &[], None),
            Arc::new(MockWithdrawalIndexerDb::default()),
            Arc::new(MockBridgeStatusDb::default()),
        )
        .expect("create bridge monitoring context")
    }

    #[tokio::test]
    async fn bridge_status_includes_observed_deposits() {
        // Publish the reader snapshot, then query it through the context used by HTTP.
        let context = make_context();
        let info = make_deposit_info(DepositStatus::Complete);

        context
            .state()
            .replace_observed_deposits(vec![make_observed_deposit_status(info)])
            .await;

        let status = context.bridge_status().await;

        assert_eq!(status.deposits.len(), 1);
        assert_eq!(
            status.deposits[0].deposit_request_txid,
            info.deposit_request_txid
        );
        assert_eq!(status.deposits[0].deposit_txid, info.deposit_txid);
    }

    #[tokio::test]
    async fn initial_status_wait_times_out_when_unavailable() {
        let context = make_context();

        assert!(tokio::time::timeout(
            Duration::from_millis(1),
            context.wait_until_initial_status()
        )
        .await
        .is_err());
    }

    #[tokio::test]
    async fn initial_status_wait_returns_when_available() {
        let context = make_context();

        context.mark_initial_status_poll_completed();
        context.mark_initial_deposit_status_published();

        assert!(tokio::time::timeout(
            Duration::from_millis(1),
            context.wait_until_initial_status()
        )
        .await
        .is_ok());
    }
    #[tokio::test(start_paused = true)]
    async fn initial_status_waits_for_deposit_publication_after_the_poll() {
        let context = make_context();
        context.mark_initial_status_poll_completed();
        assert!(tokio::time::timeout(
            Duration::from_millis(1),
            context.wait_until_initial_status()
        )
        .await
        .is_err());
        context.mark_initial_deposit_status_published();
        context.wait_until_initial_status().await;
    }

    #[tokio::test(start_paused = true)]
    async fn initial_status_waits_for_the_poll_after_deposit_publication() {
        let context = make_context();
        context.mark_initial_deposit_status_published();
        assert!(tokio::time::timeout(
            Duration::from_millis(1),
            context.wait_until_initial_status()
        )
        .await
        .is_err());
        context.mark_initial_status_poll_completed();
        context.wait_until_initial_status().await;
    }
}
