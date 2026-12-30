//! Vertical-slice skills with compile-time dispatch ([`registry`]), unified [`SkillContext`],
//! and co-located `LocaleTable<T>` i18n.
//!
//! ## Adding a new skill (DX guide)
//! 1. Define co-located copy with `locale_text!` (or `LocaleTable<T>`) in your module (the Rust
//!    compiler enforces every compiled `Locale`).
//! 2. Implement `pub(crate) fn run(ctx: SkillContext<'_>) -> Result<SkillOutcome>` (or `async fn`)
//!    using `ctx.text(&TEXT)`, `ctx.render_fmt(...)`, `ctx.db().read(...)` / `ctx.db().write(...)`,
//!    `ctx.get_json*`, and `ctx.reply(...)` / `ctx.prompt(...)` / `ctx.usage(...)`.
//! 3. Add one declarative entry to `define_skills!` in [`registry`] specifying variant,
//!    triggers, optional tags/`flags [...]`/`max_args: N`/`conversational: true`, and handler.

mod collab;
pub mod context;
mod core;
mod dev;
pub mod dispatch;
mod gaming;
mod geek;
pub(crate) mod geo;
pub(crate) mod html;
mod market;
pub(crate) mod net;
pub mod registry;

pub use context::{
    PostProcessor, PostProcessorFuture, PromptPatch, SkillContext, SkillOutcome, TriggerKind,
};
pub use dispatch::{
    CallbackAction, complete_todo_callback, decode_callback_action, dispatch_message,
    enrich_inline_context, inspect_bare_context, intercept_turn, is_known_command,
    lookup_trigger_for_message,
};
pub use registry::{
    IoKind, SkillCategory, SkillId, autocomplete_help_topics, autocomplete_skill_commands,
};
