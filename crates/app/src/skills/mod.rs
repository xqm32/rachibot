//! Vertical-slice skills with compile-time dispatch ([`registry`]), unified [`SkillContext`],
//! and co-located `LocaleTable<T>` i18n.
//!
//! ## Adding a new skill (DX guide)
//! 1. Define a typed `Text` struct + `static TEXT: LocaleTable<Text>` in your module (the Rust
//!    compiler enforces every compiled `Locale`).
//! 2. Implement `pub(crate) fn run(ctx: SkillContext<'_>) -> Result<SkillOutcome>` (or `async fn`)
//!    using `ctx.text(&TEXT)`, `ctx.render(...)`, `ctx.ns::<T>(...)`, `ctx.get_json*`, and
//!    `ctx.reply(...)` / `ctx.prompt(...)` / `ctx.usage(...)`.
//! 3. Add one declarative entry to `define_skills!` in [registry](registry) specifying variant,
//!    triggers, optional multi-word phrases, tags, and handler.

pub mod collab;
pub mod context;
pub mod core;
pub mod dev;
pub mod dispatch;
pub mod gaming;
pub mod geek;
pub(crate) mod geo;
pub mod market;
pub(crate) mod net;
pub mod registry;

pub use context::{PostProcessor, PromptPatch, SkillContext, SkillOutcome, TriggerKind};
pub use dispatch::{
    decode_callback_command, dispatch_message, dispatch_resolved, dispatch_tag, is_known_command,
    lookup_trigger_for_message,
};
pub use registry::{SkillCategory, SkillId};
