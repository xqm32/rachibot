# syntax=docker/dockerfile:1

FROM golang:1.27-bookworm AS builder
WORKDIR /src

COPY go.mod go.sum ./
RUN go mod download

COPY . .
RUN CGO_ENABLED=0 GOOS=linux go build -trimpath -ldflags="-s -w" -o /out/rachibot ./cmd/server

FROM gcr.io/distroless/static-debian12:nonroot
COPY --from=builder /out/rachibot /rachibot
ENV GOGC=50 GOMEMLIMIT=64MiB
USER nonroot:nonroot
EXPOSE 3000
ENTRYPOINT ["/rachibot"]
