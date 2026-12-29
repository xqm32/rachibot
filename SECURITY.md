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
- **Authorization**: Admin-gated operations (`set`/`del`/rollback,
  `credits`/`balance`, `logs`/`log`, `status #stats`, `piovision force`,
  cross-user `vote #force`, and Bearer auth on unrecorded `/xm` polling)
  enforce `ADMIN_USER_IDS` when configured (Discord uses `dc_<user_id>`) and
  allow trusted local CLI invocations. Pair `ADMIN_USER_IDS` with `API_TOKEN`
  when exposing HTTP `POST /`. Interactive button callbacks decode into a
  closed `CallbackAction` enum and never accept arbitrary command strings.
- **Outbound Surface Safety**: Discord REST payloads always set
  `"allowed_mentions": { "parse": [] }` to prevent mass-mention abuse.
- **Secret Handling & Error Redaction**: Secrets are wrapped in `Secret` /
  `SecretBytes` (redacted `Debug`, zeroized intermediates). `DomainError`
  separates safe user messages from internal diagnostics (redacting
  `ErrorKind::Internal` by default); webhook tokens and `links` URLs
  (userinfo/query/fragment) are redacted from logs and traces.
- **Memory, HTTP Client & Panic Safety**: `unsafe_code = "forbid"` is enforced
  workspace-wide, `clippy::string_slice = "deny"` eliminates unchecked UTF-8
  slicing panics, `rb-skills` has no direct `reqwest` dependency,
  `Client::builder` / `ClientBuilder::new` are centralized in
  `crates/infra/src/http/mod.rs`, `otel::install_panic_hook_once()` emits
  structured panic logs, and edge/background tasks contain panics via
  `rb_infra::task::catch_unwind_logged`.
