# alpen-dashboards

The dashboard displays bridge status at `/` (and the legacy `/bridge` URL).
The backend serves bridge data at `/api/bridge_status`.

The network status page and `/api/status` endpoint have been removed. When
upgrading an existing deployment, remove the backend `[network]` settings and
the frontend `networkStatusRefetchIntervalS` setting, and migrate any consumers
of `/api/status`.

## Run backend

Configure `params_path` to point to the bridge parameters used by the deployment.
The Bitcoin RPC node must serve the full block history from the bridge's configured
genesis height and have a fully synced transaction index (`txindex=1`) for
withdrawal and reimbursement confirmation lookups. A missing or unsynced index
prevents those lookups from treating unknown transactions as absent.
On a new database the observer scans that history before the bridge
status endpoint becomes ready, so initial startup can take time. Unspent requests
remain in observer storage after their display window so later spends are recognized.
Compact records of finalized spends are also retained for withdrawal pairing. Storage
therefore grows with historical requests and spends; initial backfill can temporarily
retain the full scanned history before cleanup. The configured parameters must describe
the historical requests being scanned; changes to deposit amount, recovery delay, or
operator-key history may require additional historical parameter support.

This version requires a fresh Bitcoin observer database if the dashboard previously
ran the bounded-scan observer. With the backend stopped, move the old
`<datadir>/bitcoin_observer` directory aside and let the observer rescan; retain the
other data directories. A parameter mismatch also requires an explicit rescan.

For an existing deployment, rebuilding only the observer does not repair withdrawal
pairings already persisted by the earlier bridge-status-based implementation. An upgrade
that may contain such pairings requires a separately planned pairing-store rebuild;
fresh deployments do not have this legacy state. Do not rely on the observer rescan
alone to correct previously skipped or mismatched pairings.

The deposit status in `/api/bridge_status` uses `Reclaimable` instead of `Failed`.
The `deposit_max_tx_confirmations` setting controls how long terminal deposits stay
visible after reaching their confirmation or recovery threshold.

```bash
cd backend
export CONFIG_PATH=example-config.toml
cargo run -p status-dashboard-backend
```

## Run with Docker Compose

Provide the bridge parameters for your deployment at `docker/bridge-params.toml`,
or set `BRIDGE_PARAMS_PATH` to the file's path on the host. The file is mounted
read-only at the path expected by the bundled backend config. Supply appropriate
Bitcoin and bridge RPC settings for your deployment as well; the bundled example
contains placeholders and localhost addresses. The Bitcoin node also needs a fully
synced transaction index (`txindex=1`).

```bash
docker compose up --build
```

For the staging-v2 configuration and its parameters, see [docker/README.md](docker/README.md).

## Run frontend

```bash
cd frontend
npm install
npm run start
```
