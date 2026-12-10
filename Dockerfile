# syntax=docker/dockerfile:1

FROM --platform=$BUILDPLATFORM golang:1.27-bookworm AS base
WORKDIR /src

COPY go.mod go.sum ./
RUN --mount=type=cache,target=/go/pkg/mod \
    go mod download && go mod verify

COPY . .

FROM base AS builder-bot
ARG TARGETOS=linux
ARG TARGETARCH
RUN --mount=type=cache,target=/go/pkg/mod \
    --mount=type=cache,target=/root/.cache/go-build \
    CGO_ENABLED=0 GOOS=${TARGETOS} GOARCH=${TARGETARCH} \
    go build -trimpath -buildvcs=false -ldflags="-s -w" -o /out/rachibot-bot ./cmd/bot

FROM gcr.io/distroless/static-debian12:nonroot AS bot
COPY --from=builder-bot /out/rachibot-bot /rachibot-bot
ENV GOGC=50 GOMEMLIMIT=96MiB
USER nonroot:nonroot
ENTRYPOINT ["/rachibot-bot"]

FROM base AS builder-migrate
ARG TARGETOS=linux
ARG TARGETARCH
RUN --mount=type=cache,target=/go/pkg/mod \
    --mount=type=cache,target=/root/.cache/go-build \
    CGO_ENABLED=0 GOOS=${TARGETOS} GOARCH=${TARGETARCH} \
    go build -trimpath -buildvcs=false -ldflags="-s -w" -o /out/rachibot-migrate ./cmd/migrate

FROM gcr.io/distroless/static-debian12:nonroot AS migrate
COPY --from=builder-migrate /out/rachibot-migrate /rachibot-migrate
ENV GOGC=50 GOMEMLIMIT=96MiB
USER nonroot:nonroot
ENTRYPOINT ["/rachibot-migrate"]

FROM base AS builder-server
ARG TARGETOS=linux
ARG TARGETARCH
RUN --mount=type=cache,target=/go/pkg/mod \
    --mount=type=cache,target=/root/.cache/go-build \
    CGO_ENABLED=0 GOOS=${TARGETOS} GOARCH=${TARGETARCH} \
    go build -trimpath -buildvcs=false -ldflags="-s -w" -o /out/rachibot ./cmd/server

FROM gcr.io/distroless/static-debian12:nonroot AS server
COPY --from=builder-server /out/rachibot /rachibot
ENV GOGC=50 GOMEMLIMIT=96MiB
USER nonroot:nonroot
EXPOSE 3000
ENTRYPOINT ["/rachibot"]
