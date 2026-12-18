# syntax=docker/dockerfile:1

FROM lukemathwalker/cargo-chef:0.1.78-rust-1.100.1-trixie AS chef
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates musl-tools pkg-config \
    && rm -rf /var/lib/apt/lists/* \
    && rustup target add x86_64-unknown-linux-musl
ENV AWS_LC_SYS_CMAKE_BUILDER=0 \
    CARGO_INCREMENTAL=0
WORKDIR /app

FROM chef AS planner
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo chef prepare --recipe-path recipe.json --bin rachibot

FROM chef AS builder
ARG CARGO_PROFILE=release
COPY --from=planner /app/recipe.json recipe.json
RUN cargo chef cook --profile "${CARGO_PROFILE}" --locked --target x86_64-unknown-linux-musl --bin rachibot --recipe-path recipe.json
COPY .cargo ./.cargo
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --profile "${CARGO_PROFILE}" --locked --target x86_64-unknown-linux-musl --bin rachibot \
    && cp "target/x86_64-unknown-linux-musl/${CARGO_PROFILE}/rachibot" /out-rachibot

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
