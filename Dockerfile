FROM rust:1.100-bookworm AS builder
WORKDIR /app
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --locked --release --bin pockettsql-server --bin pockettsql-migrate

FROM debian:bookworm-slim
LABEL org.opencontainers.image.source="https://github.com/Pouchware/pockettsql" \
      org.opencontainers.image.url="https://pockettsql.com/docs/docker/" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0"
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 10001 --create-home --home-dir /home/pockettsql pockettsql \
    && mkdir -p /data /backups /bulk \
    && chown -R pockettsql:pockettsql /data /backups /bulk
COPY --from=builder /app/target/release/pockettsql-server /usr/local/bin/pockettsql-server
COPY --from=builder /app/target/release/pockettsql-migrate /usr/local/bin/pockettsql-migrate
COPY LICENSE-MIT LICENSE-APACHE /usr/share/doc/pockettsql/
USER pockettsql
EXPOSE 1433 8080
HEALTHCHECK --interval=10s --timeout=3s --retries=3 CMD ["pockettsql-server", "--healthcheck", "http://127.0.0.1:8080/healthz"]
ENTRYPOINT ["pockettsql-server"]
CMD ["--host", "0.0.0.0", "--port", "1433", "--data-dir", "/data", "--backup-dir", "/backups", "--bulk-dir", "/bulk", "--health-port", "8080"]
