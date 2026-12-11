# syntax=docker/dockerfile:1

FROM rust:1.100-bookworm AS chef
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates musl-tools pkg-config cmake \
    && rm -rf /var/lib/apt/lists/* \
    && rustup target add x86_64-unknown-linux-musl
RUN cargo install --locked cargo-chef
WORKDIR /app

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
COPY --from=planner /app/recipe.json recipe.json
RUN cargo chef cook --release --target x86_64-unknown-linux-musl --recipe-path recipe.json
COPY . .
RUN cargo build --release --locked --target x86_64-unknown-linux-musl -p rachibot -p rachibot-migrate \
    && cp target/x86_64-unknown-linux-musl/release/rachibot /out-rachibot \
    && cp target/x86_64-unknown-linux-musl/release/rachibot-migrate /out-rachibot-migrate

FROM scratch AS migrate
COPY --from=builder /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=builder /out-rachibot-migrate /rachibot-migrate
ENTRYPOINT ["/rachibot-migrate"]

FROM scratch AS server
COPY --from=builder /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=builder /out-rachibot /rachibot
COPY --from=builder /out-rachibot-migrate /rachibot-migrate
ENV DB_PATH=/data/rachibot.db \
    PORT=3000 \
    TOKIO_WORKER_THREADS=0
VOLUME ["/data"]
EXPOSE 3000
ENTRYPOINT ["/rachibot"]
CMD ["serve"]
