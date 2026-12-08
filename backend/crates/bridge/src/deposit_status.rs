//! Deposit status derived from canonical Bitcoin observations.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use anyhow::anyhow;
use bitcoin::{blockdata::constants::genesis_block, OutPoint, Txid};
use strata_identifiers::L1Height;
use strata_retry::Backoff;
use strata_tasks::ShutdownGuard;
use thiserror::Error;
use tokio::{
    sync::watch,
    time::{sleep_until, Instant},
};

use crate::{
    context::BridgeMonitoringContext,
    db::{
        error::DbError,
        types::{BitcoinObserverDbMetadata, BitcoinObserverState},
    },
    l1::{
        deposits::DepositSpend,
        observations::ObservedDeposit,
        observer::{BitcoinObserverError, BitcoinObserverStatus},
        rpc::BitcoinRpcClient,
    },
    types::{DepositInfo, DepositStatus},
};

/// Failure to derive deposit statuses.
#[derive(Debug, Error)]
enum DepositStatusError {
    #[error("Bitcoin observation has not caught up")]
    NotReady,

    #[error("Bitcoin observation changed during the deposit read")]
    SnapshotChanged,

    #[error("stored observation metadata does not match the configured bridge parameters")]
    MetadataMismatch,

    #[error("transaction {txid} is included at {height}, above observer tip {tip}")]
    InvalidInclusion {
        txid: Txid,
        height: L1Height,
        tip: L1Height,
    },

    #[error(transparent)]
    FirstSyncHeight(#[from] BitcoinObserverError),

    #[error(transparent)]
    Db(#[from] DbError),
}

impl DepositStatusError {
    /// Whether a later attempt may succeed.
    fn is_retryable(&self) -> bool {
        matches!(self, Self::NotReady | Self::SnapshotChanged)
    }
}

/// Observed deposits and the observer state they were read under.
struct DepositSnapshot {
    state: BitcoinObserverState,
    deposits: Vec<ObservedDeposit>,
}

/// Confirmed request spend relevant to deposit display.
enum DepositSpendEvidence {
    /// Bridge deposit transaction and its confirmations.
    Deposit { txid: Txid, confirmations: u64 },
    /// Reclaim or other spend; the request is no longer displayed.
    Consumed,
}

/// Derives and publishes deposit statuses until shutdown or a fatal failure.
pub async fn deposit_status_monitoring_task(
    context: Arc<BridgeMonitoringContext<BitcoinRpcClient>>,
    bitcoin_observer_status_rx: watch::Receiver<BitcoinObserverStatus>,
    shutdown: ShutdownGuard,
) -> anyhow::Result<()> {
    run_deposit_status_task(&context, bitcoin_observer_status_rx, shutdown).await
}

async fn run_deposit_status_task(
    context: &BridgeMonitoringContext<impl Send + Sync>,
    mut bitcoin_observer_status_rx: watch::Receiver<BitcoinObserverStatus>,
    shutdown: ShutdownGuard,
) -> anyhow::Result<()> {
    let backoff = context.config().retry_policy().backoff();
    let mut delay_ms = backoff.base_delay_ms();

    loop {
        // Process the current watch value at startup; no new block is required.
        let retry_at = tokio::select! {
            biased;
            _ = shutdown.wait_for_shutdown() => return Ok(()),
            result = publish_deposits(context, &mut bitcoin_observer_status_rx) => {
                match result {
                    Ok(()) => {
                        delay_ms = backoff.base_delay_ms();
                        None
                    }
                    Err(error) if error.is_retryable() => {
                        let deadline = Instant::now() + Duration::from_millis(delay_ms);
                        delay_ms = backoff.next_delay_ms(delay_ms);
                        Some(deadline)
                    }
                    // Convert at the task boundary; DB errors may not be Send.
                    Err(error) => return Err(anyhow!("deposit status refresh failed: {error}")),
                }
            }
        };

        tokio::select! {
            biased;
            _ = shutdown.wait_for_shutdown() => return Ok(()),
            changed = bitcoin_observer_status_rx.changed() => {
                changed.map_err(|_| anyhow!("Bitcoin observer status channel closed"))?;
            }
            _ = sleep_until(retry_at.unwrap_or_else(Instant::now)), if retry_at.is_some() => {}
        }
    }
}

/// Derives deposit statuses at the observer's caught-up tip and publishes them if still current.
async fn publish_deposits(
    context: &BridgeMonitoringContext<impl Send + Sync>,
    bitcoin_observer_status_rx: &mut watch::Receiver<BitcoinObserverStatus>,
) -> Result<(), DepositStatusError> {
    let generation = context
        .deposit_generation()
        .ok_or(DepositStatusError::SnapshotChanged)?;
    let bitcoin_observer_status = bitcoin_observer_status_rx.borrow_and_update().clone();
    let (snapshot, deposits) = match (|| {
        let snapshot = read_observer_snapshot(context, &bitcoin_observer_status)?;
        let deposits = observed_deposit_infos(context, &snapshot)?;
        validate_observer_snapshot(context, &snapshot, &bitcoin_observer_status_rx.borrow())?;
        Ok::<_, DepositStatusError>((snapshot, deposits))
    })() {
        Ok(value) => value,
        Err(error) => {
            context.invalidate_deposits();
            return Err(error);
        }
    };
    context.state().replace_deposits(deposits).await;
    if let Err(error) =
        validate_observer_snapshot(context, &snapshot, &bitcoin_observer_status_rx.borrow())
    {
        context.invalidate_deposits();
        return Err(error);
    }
    if !context.mark_deposits_published(generation) {
        return Err(DepositStatusError::SnapshotChanged);
    }
    Ok(())
}

/// Reads observer deposits at the caught-up tip and revision the observer published.
fn read_observer_snapshot<B>(
    context: &BridgeMonitoringContext<B>,
    bitcoin_observer_status: &BitcoinObserverStatus,
) -> Result<DepositSnapshot, DepositStatusError> {
    if !bitcoin_observer_status.caught_up || bitcoin_observer_status.tip.is_none() {
        return Err(DepositStatusError::NotReady);
    }
    let bitcoin_observer_db = context.bitcoin_observer_db();
    let state = bitcoin_observer_db
        .get_observer_state()?
        .ok_or(DepositStatusError::NotReady)?;
    let params = context.params();
    let expected_metadata = BitcoinObserverDbMetadata {
        genesis_hash: genesis_block(params.network()).block_hash(),
        params_hash: params.params_hash(),
    };
    if state.metadata != expected_metadata {
        return Err(DepositStatusError::MetadataMismatch);
    }
    let snapshot = DepositSnapshot {
        state,
        deposits: bitcoin_observer_db.get_deposits()?,
    };
    validate_observer_snapshot(context, &snapshot, bitcoin_observer_status)?;
    Ok(snapshot)
}

/// Rejects a snapshot whose observer state changed since it was read.
fn validate_observer_snapshot<B>(
    context: &BridgeMonitoringContext<B>,
    snapshot: &DepositSnapshot,
    bitcoin_observer_status: &BitcoinObserverStatus,
) -> Result<(), DepositStatusError> {
    if !bitcoin_observer_status.caught_up {
        return Err(DepositStatusError::NotReady);
    }
    if snapshot.state.last_processed_block != bitcoin_observer_status.tip
        || snapshot.state.revision != bitcoin_observer_status.revision
        || context.bitcoin_observer_db().get_observer_state()?.as_ref() != Some(&snapshot.state)
    {
        return Err(DepositStatusError::SnapshotChanged);
    }
    Ok(())
}

/// `DepositInfo` for every observed request at the snapshot tip.
fn observed_deposit_infos<B>(
    context: &BridgeMonitoringContext<B>,
    snapshot: &DepositSnapshot,
) -> Result<BTreeMap<OutPoint, DepositInfo>, DepositStatusError> {
    let tip = snapshot
        .state
        .last_processed_block
        .ok_or(DepositStatusError::NotReady)?
        .height;
    let mut deposits = BTreeMap::new();
    for deposit in &snapshot.deposits {
        let outpoint = deposit.outpoint();
        let request_confirmations = confirmations_from_inclusion(
            outpoint.txid,
            deposit.request.inclusion.block.height,
            tip,
        )?;
        let spend = deposit
            .spend
            .as_ref()
            .map(|spend| match spend.spend {
                DepositSpend::Deposit { txid, .. } => {
                    confirmations_from_inclusion(txid, spend.inclusion.block.height, tip).map(
                        |confirmations| DepositSpendEvidence::Deposit {
                            txid,
                            confirmations,
                        },
                    )
                }
                DepositSpend::Reclaim { .. } | DepositSpend::Other { .. } => {
                    Ok(DepositSpendEvidence::Consumed)
                }
            })
            .transpose()?;
        if let Some(info) = deposit_info(context, outpoint.txid, request_confirmations, spend) {
            deposits.insert(outpoint, info);
        }
    }
    Ok(deposits)
}

/// `DepositInfo` for a request, or `None` when it is unconfirmed, reclaimed or otherwise
/// spent, or past retention.
fn deposit_info<B>(
    context: &BridgeMonitoringContext<B>,
    request_txid: Txid,
    request_confirmations: u64,
    spend: Option<DepositSpendEvidence>,
) -> Option<DepositInfo> {
    if request_confirmations == 0 {
        return None;
    }
    let mut info = DepositInfo {
        deposit_request_txid: request_txid,
        deposit_txid: None,
        status: DepositStatus::InProgress,
    };
    let depth = u64::from(context.bitcoin_observer_config().reorg_safe_depth().get());
    // A terminal deposit's confirmations and the count at which it became terminal.
    let (confirmations, terminal_at) = match spend {
        Some(DepositSpendEvidence::Consumed) => return None,
        Some(DepositSpendEvidence::Deposit {
            txid,
            confirmations,
        }) => {
            if confirmations > 0 {
                info.deposit_txid = Some(txid);
            }
            if confirmations < depth {
                return Some(info);
            }
            info.status = DepositStatus::Complete;
            (confirmations, depth)
        }
        None => {
            let recovery_delay = u64::from(context.params().recovery_delay());
            if request_confirmations < recovery_delay {
                return Some(info);
            }
            info.status = DepositStatus::Reclaimable;
            (request_confirmations, recovery_delay)
        }
    };
    // Subtract rather than add, so a large retention setting cannot overflow.
    let visible = confirmations < terminal_at
        || confirmations - terminal_at < context.config().deposit_max_tx_confirmations();
    visible.then_some(info)
}

/// Confirmations of a transaction included at `height`, counted against the observer tip.
fn confirmations_from_inclusion(
    txid: Txid,
    height: L1Height,
    tip: L1Height,
) -> Result<u64, DepositStatusError> {
    tip.checked_sub(height)
        .map(|distance| u64::from(distance) + 1)
        .ok_or(DepositStatusError::InvalidInclusion { txid, height, tip })
}

#[cfg(test)]
mod tests;
