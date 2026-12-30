# Engineering & Product Methodology

Practical playbook distilled from `rachibot`'s refactoring history (Go v2 → Rust v3 → 7-crate DAG → multi-wave audits and red-team reviews). Every guideline below exists to keep agent-led development fast, honest, and easy to maintain.

## 1. Product & Requirement Triage Gate

Before writing code for any new request (human- or agent-proposed), evaluate four gates. If a request harms technical elegance or adds speculative complexity, push back with concrete trade-offs and offer an 80/20 alternative.

1. **Core Fit**: Does this strengthen a Tier-1 pillar, or is it speculative sprawl?
2. **Upstream Leverage**: Do Gemini Search/URL/CodeExec, OpenRouter `agent/`, DeepSeek `flash`, `OpenCode`, or native Telegram/Discord platform features already solve 80% of it?
3. **Blast Radius**: Does it cross multiple crates in the 7-crate DAG, require a new SQLite schema version, or threaten the immutable Memos / QQ `POST /` wire contracts?
4. **80/20 Alternative**: Can a stateless or locally cached design deliver 80% of the user value with 10% of the state and coupling?

### Current 3-Tier Product Matrix

| Tier | Scope | Decision Rule |
| --- | --- | --- |
| **Tier 1 — Core Pillars** | Multi-provider AI routing (`/alias`, `#prompt`, `#vs`/`#judge`, streaming, multimodal, `#links`, `context`/`clear`/`usage`/`pref`/`lang`); async long-task offload (`OpenCode` + 90s Memos detach + `/xm`); community TCG suite (`/card`, `/7s`, `rooms`, `decks`, `logs`/`log`, `piovision`, `guyu`); core ops & group collab (`help`, `ping`, `status`, `set`/`get`/`ls`/`history`/`del`, `models`, `credits`, `todo`, `vote`, `memo`). | Protect stability, latency, and native platform UX. |
| **Tier 2 — Verify With Data** | `quote`, `watch`/`$TICKER`, `fx`, `weather`, `news`, `arxiv`, `wiki`, `hoyo`, `steam`, `free`, `esports`, `balance`, `calc`, `time`, `pick`/`roll`/`jrrp`. | Keep while actively used or healthy; fix high-impact breakage only. |
| **Tier 3 — Prune Candidates** | CLI-in-chat dev tools (`cidr`, `cron`, `jwt`, `b64*`, `hash`, `uuid`, `ip`, `resolve`, `tls`), fragile/redundant scrapers (`gh`, `pkg`, `tldr`, `bv`/`bilibili`, `bgm`, `xkcd`), overlapping debug/alias commands (`echo`, `tags`/`labels` vs `snapshot`; `lolm`/`csm`/`valm` vs `match`). | Validate over 14–30 days with aggregate usage counts + egress probes before deleting. |

### Privacy-Safe Telemetry Principle

- Collect **zero PII**: never persist user IDs, chat IDs, message bodies, or prompts for analytics.
- Track only aggregate counters (`skill`, `surface`, `provider`, `outcome`) to turn product pruning and UX investments into evidence-backed decisions.

## 2. Multi-Agent + Red-Team Collaboration Protocol

Use adversarial review to counteract the additive bias of single-pass audits.

1. **Wave 1 — Focused Specialists (2–4 read-only agents)**: Split investigation cleanly across orthogonal lenses (e.g. git archaeology, runtime/reliability risks, architecture/complexity, platform UX).
2. **Wave 2 — Adversarial Red Team (2–3 challengers)**: Have separate agents read `HEAD` source directly and classify every Wave 1 claim as `CONFIRMED-SEVERE`, `CONFIRMED-MINOR`, or `DEBUNKED`, while also checking for missed bugs, breaking collisions (e.g. route-prefix clashes), and over-engineered proposals.
3. **Coordinator Synthesis**: Act only on evidence-backed findings. Record explicit non-goals so rejected ideas do not get re-proposed next session.
4. **Mandatory Deletion / Simplification Quota**: Every audit or refactor wave must explicitly ask what dead code, redundant abstraction, or unused surface can be removed or simplified — never only add defensive branches.
5. **Anti-Loop Stopping Rule**: Do not run back-to-back code-only audit sweeps without real runtime soak or E2E feedback between them. Once structural fixes land, pause speculative hardening and require a concrete failure, metric, or new test before changing code again.

## 3. Change Discipline & Testing Seam Parity

- **Small, Single-Concern Commits**: Target ~1–15 files and one clear theme per commit so `git bisect` and surgical `git revert` remain straightforward. Avoid bundling unrelated 40–120 file sweeps.
- **Seam-Parity Testing Rule**: Unit tests over `router.oneshot`, `MockHttpServer`, or in-memory SQLite validate logic, never runtime wiring. Whenever changing TCP/Hyper builders, `http.public` timeouts, dual-WAL SQLite, `TOKIO_WORKER_THREADS`, signal handlers, or `Dockerfile`, test the real boundary (ephemeral TCP, compiled `rachibot serve` + `SIGTERM`, or container smoke).
- **Black-Box Contract Freeze First**: Pin external wire contracts (Memos, QQ `POST /`, Telegram/Discord payloads) with black-box tests *before* refactoring internals.
- **Invariant Over Whack-a-Mole**: On the second bug in the same class, fix the structural invariant (`clippy::string_slice = "deny"`, `json_struct!`, closed `CallbackAction`, default-explicit skill dispatch (`conversational: true` opt-in)) rather than patching a third site — and prefer Rust type/visibility boundaries over fragile source-text regex scanners.

## 4. Zero-Dep vs Lean-Crate Decision Rule

Keep the binary slim and fast to build without turning zero-dep minimalism into dogma.

- **Hand-roll** when avoiding massive transitive SDK trees (50–100+ crates such as `serenity`, `teloxide`, or `aws-sdk-s3`) or when implementing small bespoke syntax (`dsl.rs`).
- **Use a lean crate** when hand-rolling invites algorithmic, security, or spec-drift bugs — for example `syn` (adopted in `architecture.rs` dev-dependencies for AST verification) and `html5gum` (for HTML5 tokenization in `rb-skills`).

## 5. Public Repository & Issue Hygiene

`xqm32/rachibot` is a public repository.

- Never include tokens, secrets, private domains, internal IPs, non-public service URLs, user IDs, or personal operational data in GitHub Issues, PRs, commits, or docs.
- Track roadmap work in focused, sanitized GitHub Issues containing: **Goal**, **Scope**, **Acceptance Criteria**, and **Non-Goals**.
