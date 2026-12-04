# alpen-dashboards

The dashboard displays bridge status at `/` (and the legacy `/bridge` URL).
The backend serves bridge data at `/api/bridge_status`.

The network status page and `/api/status` endpoint have been removed. When
upgrading an existing deployment, remove the backend `[network]` settings and
the frontend `networkStatusRefetchIntervalS` setting, and migrate any consumers
of `/api/status`.

## Run backend

```bash
cd backend
export CONFIG_PATH=example-config.toml
cargo run -p status-dashboard-backend
```

## Run frontend

```bash
cd frontend
npm install
npm run start
```
