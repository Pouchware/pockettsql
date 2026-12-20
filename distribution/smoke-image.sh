#!/usr/bin/env bash
set -euo pipefail

image=${1:?expected a local image}
version=${2:?expected a release version}
id=$(docker run -d -e MSSQL_SA_PASSWORD="$(openssl rand -hex 16)Aa1!" "$image")
trap 'docker rm -fv "$id" >/dev/null' EXIT
for attempt in {1..30}; do
  status=$(docker inspect --format '{{.State.Status}}:{{.State.Health.Status}}' "$id")
  case "$status" in
    running:healthy)
      test "$(docker exec "$id" pockettsql-server --version)" = "pockettsql-server $version"
      echo "$image is healthy ($version)"
      exit 0 ;;
    running:starting) sleep 1 ;;
    *) break ;;
  esac
done
docker logs "$id"
exit 1
