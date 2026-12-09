use std::{net::SocketAddr, sync::Arc, time::Duration};

use anyhow::Result;
use axum::{routing::get, Router};
use status_bridge::{
    bridge_monitoring_task, deposit_status_monitoring_task, get_bridge_status,
    run_bitcoin_observer, run_withdrawal_indexer, BitcoinObserverDbSled, BitcoinObserverStatus,
    BitcoinParams, BitcoinRpcClient, BridgeMonitoringContext, BridgeStatusDbSled,
    WithdrawalIndexerDbSled,
};
use status_config::Config;
use strata_tasks::TaskManager;
use tokio::{net::TcpListener, runtime, sync::watch};
use tower_http::cors::{Any, CorsLayer};
use tracing::{info, warn};

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

fn main() -> Result<()> {
    tracing_subscriber::fmt::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let runtime = runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("status-dashboard-rt")
        .build()?;

    let config_path = std::env::var("CONFIG_PATH").unwrap_or_else(|_| "config.toml".to_string());
    let config = Arc::new(Config::load_from_path(&config_path));

    let bitcoin_params = Arc::new(BitcoinParams::from_path(config.params_path())?);

    let btc_client = Arc::new(BitcoinRpcClient::new(config.bitcoin())?);
    match runtime.block_on(btc_client.transaction_index_status()) {
        Ok(Some(true)) => info!("Bitcoin transaction index is synced"),
        Ok(Some(false)) => warn!("Bitcoin transaction index is still syncing; withdrawal and reimbursement confirmations may be unavailable"),
        Ok(None) => anyhow::bail!("Bitcoin transaction index is disabled; enable txindex=1 and wait for it to sync"),
        Err(error) => warn!(%error, "could not check Bitcoin transaction index at startup; transaction lookups will retry"),
    }

    let task_manager = TaskManager::new(runtime.handle().clone());
    let executor = task_manager.create_executor();

    let withdrawal_index_db = Arc::new(WithdrawalIndexerDbSled::open(config.datadir())?);
    let (bitcoin_observer_status_tx, bitcoin_observer_status_rx) =
        watch::channel(BitcoinObserverStatus::default());
    let bridge_context = Arc::new(BridgeMonitoringContext::new(
        config.bridge().clone(),
        config.bitcoin_observer().clone(),
        bitcoin_params,
        btc_client,
        Arc::new(BitcoinObserverDbSled::open(config.datadir())?),
        Arc::new(BridgeStatusDbSled::open(config.datadir())?),
        Arc::clone(&withdrawal_index_db),
    )?);

    let cors = CorsLayer::new().allow_origin(Any);
    let app = Router::new()
        .route(
            "/api/bridge_status",
            get({
                let bridge_context = Arc::clone(&bridge_context);
                move || get_bridge_status(Arc::clone(&bridge_context))
            }),
        )
        .layer(cors);

    let addr = SocketAddr::from((
        config.server().host().parse::<std::net::IpAddr>()?,
        config.server().port(),
    ));

    executor.spawn_critical_async_with_shutdown("withdrawal-indexer", {
        let withdrawal_index_db = Arc::clone(&withdrawal_index_db);
        let cfg = config.withdrawal_indexer().clone();
        move |shutdown| async move { run_withdrawal_indexer(withdrawal_index_db, cfg, shutdown).await }
    });

    executor.spawn_critical_async_with_shutdown("bitcoin-observer", {
        let bridge_context = Arc::clone(&bridge_context);
        move |shutdown| async move {
            run_bitcoin_observer(bridge_context, bitcoin_observer_status_tx, shutdown).await
        }
    });

    executor.spawn_critical_async_with_shutdown("deposit-status", {
        let bridge_context = Arc::clone(&bridge_context);
        move |shutdown| async move {
            deposit_status_monitoring_task(bridge_context, bitcoin_observer_status_rx, shutdown)
                .await
        }
    });

    executor.spawn_critical_async_with_shutdown("bridge-monitoring", {
        let bridge_context = Arc::clone(&bridge_context);
        move |shutdown| async move { bridge_monitoring_task(bridge_context, shutdown).await }
    });

    executor.spawn_critical_async_with_shutdown("http-server", {
        move |shutdown| async move {
            let listener = TcpListener::bind(addr).await?;
            info!(%addr, "Server running at http://{}", addr);
            let shutdown_future = async move {
                shutdown.wait_for_shutdown().await;
            };

            axum::serve(listener, app)
                .with_graceful_shutdown(shutdown_future)
                .await?;

            Ok(())
        }
    });

    task_manager.start_signal_listeners();
    task_manager.monitor(Some(SHUTDOWN_TIMEOUT))?;

    info!("Exiting status dashboard backend");
    Ok(())
}
