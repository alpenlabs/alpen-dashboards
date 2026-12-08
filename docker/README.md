# Local testing against staging-v2

Runs the backend in Docker against staging-v2's Bitcoin node and bridge operators.

## Setup

1. Port-forward the staging-v2 Bitcoin node (RPC on `38332`) and the `client-v2` bridge
   operators (`55936`, `56062`, `56135`) with
   `kubectl port-forward`. On Linux, add `--address 0.0.0.0` so the container can
   reach them. The Bitcoin node must have `txindex=1` enabled and fully synced.
2. Copy the config template and fill in the Bitcoin RPC credentials:

   ```sh
   cp docker/config.staging-v2.example.toml docker/config.staging-v2.toml
   ```

## Run

From the repository root:

```sh
docker compose -f docker-compose.yml -f docker/docker-compose.staging-v2.yml up --build backend
```

Observations persist in `docker/data-staging-v2`; delete it to sync from scratch.

## Check

- The backend logs show the observer catching up to the node's tip.
- `curl localhost:3000/api/bridge_status` returns deposits once the observer has caught up.
- Restarting the container resumes from the stored observations.
