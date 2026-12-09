# syntax=docker/dockerfile:1

FROM golang:1.27-bookworm AS base
WORKDIR /src

COPY go.mod go.sum ./
RUN go mod download

COPY . .

FROM base AS builder-bot
RUN CGO_ENABLED=0 GOOS=linux go build -trimpath -ldflags="-s -w" -o /out/rachibot-bot ./cmd/bot

FROM gcr.io/distroless/static-debian12:nonroot AS bot
COPY --from=builder-bot /out/rachibot-bot /rachibot-bot
ENV GOGC=50 GOMEMLIMIT=96MiB
USER nonroot:nonroot
ENTRYPOINT ["/rachibot-bot"]

FROM base AS builder-server
RUN CGO_ENABLED=0 GOOS=linux go build -trimpath -ldflags="-s -w" -o /out/rachibot ./cmd/server

FROM gcr.io/distroless/static-debian12:nonroot AS server
COPY --from=builder-server /out/rachibot /rachibot
ENV GOGC=50 GOMEMLIMIT=96MiB
USER nonroot:nonroot
EXPOSE 3000
ENTRYPOINT ["/rachibot"]
