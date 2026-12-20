#!/usr/bin/env bash
# Fresh databases only. No connection string or existing database is accepted.
set -euo pipefail
cd "$(dirname "$0")/.."
case "${1:-}" in
  --compare)
    [[ "$(uname -sm)" == "Linux x86_64" && "${ACCEPT_EULA:-}" == Y ]] || {
      echo "Requires a dedicated Linux x86_64 host and ACCEPT_EULA=Y for SQL Server" >&2
      exit 1
    } ;;
  --smoke|"") ;;
  *) echo "Usage: $0 [--smoke|--compare]" >&2; exit 2 ;;
esac
dir=$(mktemp -d)
cleanup() {
  if [[ -n "${pid:-}" ]]; then kill "$pid" 2>/dev/null || true; wait "$pid" || true; fi
  if [[ -n "${container:-}" ]]; then docker rm -fv "$container" >/dev/null; fi
  rm -rf "$dir"
}
trap cleanup EXIT
server=${POCKETTSQL_SERVER:-target/release/pockettsql-server}
if [[ -z "${POCKETTSQL_SERVER:-}" ]]; then cargo build --locked --release --bin pockettsql-server; fi
(cd tests/go-compat && go build -o "$dir/bench" ./cmd/bench)
export MSSQL_SA_PASSWORD="Aa1!$(openssl rand -hex 16)"
opts=(--mode sustained --rows 1000000 --runs 3 --duration 60s --warmup 10s)
if [[ "${1:-}" == --smoke ]]; then
  opts=(--mode sustained --rows 10000 --runs 1 --duration 1s --warmup 1s)
fi
run() {
  "$dir/bench" --wait-ready --port "$1" --password "$MSSQL_SA_PASSWORD" --timeout 120
  "$dir/bench" "${opts[@]}" --port "$1" --password "$MSSQL_SA_PASSWORD" --label "$2"
}
"$server" --data-dir "$dir/db" --host 127.0.0.1 --port 14398 --sql-version 2022 --synchronous full >"$dir/server.log" 2>&1 &
pid=$!
run 14398 'PocketTSQL native (WAL full, 2022 profile)'
kill "$pid"; wait "$pid" || true
unset pid
if [[ "${1:-}" == --compare ]]; then
  for year in 2022 2025; do
    image="mcr.microsoft.com/mssql/server:$year-latest"
    docker pull "$image"
    docker image inspect "$image" --format '{{index .RepoDigests 0}}'
    container=$(docker run -d --network=host -e ACCEPT_EULA -e MSSQL_SA_PASSWORD \
      -e MSSQL_PID=Developer -e MSSQL_TCP_PORT=14399 "$image")
    run 14399 "SQL Server $year (Docker host network)"
    docker rm -fv "$container" >/dev/null
    unset container
  done
fi
