#!/usr/bin/env bash
set -euo pipefail

IMAGE="${1:-rachibot:smoke}"
PORT="${SMOKE_PORT:-13000}"
SMOKE_DIR="$(mktemp -d)"
CID=""
USER_SPEC="$(id -u):$(id -g)"

cleanup() {
  local rc=$?
  if [ "${rc}" -ne 0 ] && [ -n "${CID}" ]; then
    echo "--- container logs (${CID}) ---" >&2
    docker logs "${CID}" >&2 || true
  fi
  if [ -n "${CID}" ]; then
    docker rm -f "${CID}" >/dev/null 2>&1 || true
  fi
  rm -rf "${SMOKE_DIR}"
}
trap cleanup EXIT

docker run --rm --user "${USER_SPEC}" --read-only -v "${SMOKE_DIR}:/data" "${IMAGE}" migrate
docker run --rm --user "${USER_SPEC}" --read-only -v "${SMOKE_DIR}:/data" "${IMAGE}" doctor --strict --integrity

CID="$(docker run -d --user "${USER_SPEC}" --read-only \
  -p "127.0.0.1:${PORT}:3000" -v "${SMOKE_DIR}:/data" "${IMAGE}" serve)"

BASE="http://127.0.0.1:${PORT}"
for _ in $(seq 1 30); do
  if curl -fsS --connect-timeout 2 --max-time 5 "${BASE}/healthz" >/dev/null \
    && curl -fsS --connect-timeout 2 --max-time 5 "${BASE}/readyz" >/dev/null; then
    break
  fi
  sleep 0.5
done

curl -fsS --connect-timeout 2 --max-time 5 "${BASE}/healthz" >/dev/null
curl -fsS --connect-timeout 2 --max-time 5 "${BASE}/readyz" >/dev/null

PING_BODY="$(curl -fsS --connect-timeout 2 --max-time 10 \
  -H "Content-Type: application/json" \
  -d '{"msg":"ping","qq":"canary"}' "${BASE}/")"
case "${PING_BODY}" in
  *[Pp][Oo][Nn][Gg]*) ;;
  *) echo "unexpected ping response: ${PING_BODY}" >&2; exit 1 ;;
esac

SSE_BODY="$(curl -fsSN --connect-timeout 2 --max-time 10 \
  -H "Accept: text/event-stream" \
  -H "Content-Type: application/json" \
  -d '{"msg":"ping","qq":"canary"}' "${BASE}/")"
case "${SSE_BODY}" in
  *"event: done"*) ;;
  *) echo "missing event: done in SSE response: ${SSE_BODY}" >&2; exit 1 ;;
esac

docker stop -t 10 "${CID}" >/dev/null
EXIT_CODE="$(docker inspect -f '{{.State.ExitCode}}' "${CID}")"
test "${EXIT_CODE}" = "0"

docker run --rm --user "${USER_SPEC}" --read-only -v "${SMOKE_DIR}:/data" "${IMAGE}" doctor --strict --integrity
