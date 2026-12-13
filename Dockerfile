# syntax=docker/dockerfile:1

FROM lukemathwalker/cargo-chef:0.1.78-rust-1.100.1-trixie AS chef
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates musl-tools pkg-config cmake \
    && rm -rf /var/lib/apt/lists/* \
    && rustup target add x86_64-unknown-linux-musl
WORKDIR /app

FROM chef AS planner
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS builder
COPY --from=planner /app/recipe.json recipe.json
RUN cargo chef cook --release --target x86_64-unknown-linux-musl --recipe-path recipe.json
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --release --locked --target x86_64-unknown-linux-musl -p rachibot \
    && cp target/x86_64-unknown-linux-musl/release/rachibot /out-rachibot

FROM scratch AS server
COPY --from=builder /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=builder /out-rachibot /rachibot
ENV DB_PATH=/data/rachibot.db \
    PORT=3000 \
    TOKIO_WORKER_THREADS=0 \
    MIMALLOC_PURGE_DELAY=0 \
    MIMALLOC_ARENA_EAGER_COMMIT=0 \
    MIMALLOC_ALLOW_LARGE_OS_PAGES=0
EXPOSE 3000
ENTRYPOINT ["/rachibot"]
CMD ["serve"]
