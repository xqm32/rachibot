# Security Policy

## Supported Versions

Only the latest `main` branch (`3.0.x`) receives security fixes.

## Reporting a Vulnerability

Please report security issues privately through GitHub Security Advisories on
`https://github.com/xqm32/rachibot/security/advisories/new` instead of opening
a public issue. Include reproduction steps, affected endpoint/command, and any
relevant configuration flags (with secrets redacted).

## Security Model

`rachibot` follows a pragmatic boundary focused on protecting secrets and
internal network infrastructure while keeping overhead minimal:

- **SSRF & Internal-Network Protection**: All user-influenced outbound requests
  (including skills and attachment downloads) go through `HttpClients::public`
  in `crates/infra/src/http/`, which enforces DNS resolution checks, blocks
  loopback/private/link-local/metadata IP ranges, and re-validates redirects.
  `architecture.rs` forbids `http.trusted` anywhere inside `crates/skills/src/`.
- **Links Skill Boundary**: The `links` command/tag intentionally does not
  fetch internal services or Memos instances.
- **Authorization**: Admin mutations (`set`/`del`/rollback, `balance`/`logs`,
  cross-user `vote #force`) enforce `ADMIN_USER_IDS` when configured and allow
  trusted local CLI invocations. Interactive button callbacks decode into a
  closed `CallbackAction` enum and never accept arbitrary command strings.
- **Outbound Surface Safety**: Discord REST payloads always set
  `"allowed_mentions": { "parse": [] }` to prevent mass-mention abuse.
- **Secret Handling**: Secrets are wrapped in `Secret` (redacted `Debug`) and
  zeroized where applicable. Webhook tokens are redacted from HTTP trace URIs.
- **Memory & Panic Safety**: `unsafe_code = "forbid"` is enforced workspace-wide,
  `clippy::string_slice = "deny"` eliminates unchecked UTF-8 slicing panics, and
  HTTP/bot edge tasks contain panics with `AssertUnwindSafe(...).catch_unwind()`.
