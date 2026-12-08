//! Bitcoin observer task lifecycle and progress publication.

use std::{sync::Arc, time::Duration};

use anyhow::{anyhow, Result};
use strata_tasks::ShutdownGuard;
use tokio::{sync::watch, task::yield_now, time::sleep};
use tracing::{info, warn};

use super::BitcoinObserverStatus;
use crate::{
    context::BridgeMonitoringContext,
    l1::rpc::{BitcoinRpcClient, BitcoinSource},
};

/// Observes Bitcoin deposits and publishes progress until shutdown or a fatal failure.
pub async fn run_bitcoin_observer(
    context: Arc<BridgeMonitoringContext<BitcoinRpcClient>>,
    status_tx: watch::Sender<BitcoinObserverStatus>,
    shutdown: ShutdownGuard,
) -> Result<()> {
    run_with_context(&context, status_tx, shutdown).await
}

async fn run_with_context(
    context: &BridgeMonitoringContext<impl BitcoinSource>,
    status_tx: watch::Sender<BitcoinObserverStatus>,
    shutdown: ShutdownGuard,
) -> Result<()> {
    let mut observer = context.bitcoin_observer();
    let poll_interval = Duration::from_secs(observer.config.poll_interval_s());
    info!("Bitcoin observer starting");

    loop {
        let (poll_generation, was_ready) = context.begin_observer_poll();
        let more_work = tokio::select! {
            biased;
            _ = shutdown.wait_for_shutdown() => break,
            result = observer.poll() => {
                let unchanged = *status_tx.borrow() == *observer.status();
                let restore = result.is_ok() && unchanged && was_ready;
                // Publish progress while publication remains blocked. An unchanged,
                // successful poll can keep the prior snapshot without notifying.
                if !restore {
                    status_tx.send_replace(observer.status().clone());
                }
                let restored = context.finish_observer_poll(poll_generation, restore);
                if restore && !restored {
                    status_tx.send_replace(observer.status().clone());
                }
                match result {
                    Ok(()) => !observer.status().caught_up,
                    Err(error) if error.is_retryable() => {
                        warn!(%error, "Bitcoin observation failed; will retry on the next poll");
                        false
                    }
                    // Convert at the task boundary; DB errors may not be `Send`,
                    // as in the withdrawal indexer.
                    Err(error) => return Err(anyhow!("Bitcoin observation failed: {error}")),
                }
            }
        };

        if more_work {
            // Let other tasks and shutdown run even when source reads are immediately ready.
            yield_now().await;
            continue;
        }

        tokio::select! {
            _ = shutdown.wait_for_shutdown() => break,
            _ = sleep(poll_interval) => {}
        }
    }

    info!("Bitcoin observer shutting down");
    Ok(())
}

#[cfg(test)]
mod tests;
