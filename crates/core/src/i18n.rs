//! Zero-allocation, decentralized localization primitives (`zh` default, `en`).
//!
//! Every module across the workspace owns its own co-located `LocaleTable<T>` string table so
//! limited-context agents and maintainers only touch one file per module.
//!
//! - When `loc: Locale` is in scope (edges, engine, skills): call `TEXT.get(loc)` (or `ctx.text(&TEXT)`).
//! - When `loc` is unknown at the error site (`rb-core`, `rb-store`, `infra`): pass a stateless
//!   [`LocaleSelect`] function pointer (`|loc| TEXT.get(loc).field`) to `DomainError::i18n*`;
//!   boundaries stamp `.with_locale(loc)` or call `err.render(loc)`.
//!
//! ## Adding a new language (DX guide)
//! 1. Add the enum variant to [`Locale`], list it in [`Locale::ALL`], and wire its match arms in
//!    [`Locale::as_str`], [`Locale::native_name`], [`Locale::parse`], and [`LocaleTable::get`].
//! 2. `rustc` will immediately flag [`MEMO_PENDING`] and every co-located [`LocaleTable`] across
//!    the entire workspace that needs a translation entry.

/// Supported user-facing locales.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Locale {
    #[default]
    Zh,
    En,
}

impl Locale {
    /// Exhaustive list of all compiled locales (drives DSL tags and pending checks).
    pub const ALL: &[Self] = &[Self::Zh, Self::En];

    /// Parses a short canonical tag code (e.g. `zh`, `en`) used by `#<lang>` DSL tags.
    pub fn from_tag(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        Self::ALL
            .iter()
            .copied()
            .find(|loc| trimmed.eq_ignore_ascii_case(loc.as_str()))
    }

    /// Parses a locale string (`"zh"`, `"zh-cn"`, `"zh-hans"`, `"cn"`, `"中文"`,
    /// `"en"`, `"en-us"`, `"en-gb"`, `"english"`, `"英文"`, case-insensitive).
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if let Some(tag) = Self::from_tag(trimmed) {
            return Some(tag);
        }
        if trimmed.eq_ignore_ascii_case("zh-cn")
            || trimmed.eq_ignore_ascii_case("zh-hans")
            || trimmed.eq_ignore_ascii_case("cn")
            || trimmed == "中文"
        {
            Some(Self::Zh)
        } else if trimmed.eq_ignore_ascii_case("en-us")
            || trimmed.eq_ignore_ascii_case("en-gb")
            || trimmed.eq_ignore_ascii_case("english")
            || trimmed == "英文"
        {
            Some(Self::En)
        } else {
            None
        }
    }

    /// Returns the canonical lowercase locale code (`"zh"`, `"en"`, ...).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Zh => "zh",
            Self::En => "en",
        }
    }

    /// Returns the human-readable native language display name.
    pub const fn native_name(self) -> &'static str {
        match self {
            Self::Zh => "简体中文",
            Self::En => "English",
        }
    }
}

/// Compile-time exhaustive per-locale static string table for decentralized module i18n.
///
/// Adding a new [`Locale`] variant requires adding its field here, so the Rust compiler verifies
/// every localized module across the entire workspace at compile time.
#[derive(Debug, Clone, Copy)]
pub struct LocaleTable<T: 'static> {
    pub zh: &'static T,
    pub en: &'static T,
}

impl<T: 'static> LocaleTable<T> {
    /// Selects the static string bundle for `loc` with zero runtime allocation.
    pub const fn get(&self, loc: Locale) -> &'static T {
        match loc {
            Locale::Zh => self.zh,
            Locale::En => self.en,
        }
    }
}

/// Stateless compile-time selector mapping a [`Locale`] to a localized static template string.
pub type LocaleSelect = fn(Locale) -> &'static str;

/// Detached async Memos placeholder text per compiled locale.
pub static MEMO_PENDING: LocaleTable<&'static str> = LocaleTable {
    zh: &"少女祈祷中...",
    en: &"Thinking... (pending)",
};

/// Returns `true` when `content` matches any compiled locale's pending Memos placeholder.
pub fn is_memo_pending(content: &str) -> bool {
    let trimmed = content.trim();
    Locale::ALL
        .iter()
        .any(|&loc| trimmed == *MEMO_PENDING.get(loc))
}

/// Fast single-pass `{key}` template renderer supporting arbitrary word order across languages.
pub fn render(template: &str, vars: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len() + 16);
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        if let Some(close) = after_open.find('}') {
            if let Some(reopen) = after_open[..close].rfind('{') {
                out.push('{');
                out.push_str(&after_open[..reopen]);
                rest = &after_open[reopen..];
                continue;
            }
            let key = &after_open[..close];
            if let Some((_, val)) = vars.iter().find(|(k, _)| *k == key) {
                out.push_str(val);
            } else {
                out.push('{');
                out.push_str(key);
                out.push('}');
            }
            rest = &after_open[close + 1..];
        } else {
            out.push_str(&rest[open..]);
            return out;
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locale_parse_and_render() {
        assert_eq!(Locale::default(), Locale::Zh);
        assert_eq!(Locale::parse("zh"), Some(Locale::Zh));
        assert_eq!(Locale::parse("zh-CN"), Some(Locale::Zh));
        assert_eq!(Locale::parse("zh-hans"), Some(Locale::Zh));
        assert_eq!(Locale::parse("cn"), Some(Locale::Zh));
        assert_eq!(Locale::parse("中文"), Some(Locale::Zh));
        assert_eq!(Locale::parse(" EN "), Some(Locale::En));
        assert_eq!(Locale::parse("en-US"), Some(Locale::En));
        assert_eq!(Locale::parse("en-gb"), Some(Locale::En));
        assert_eq!(Locale::parse("English"), Some(Locale::En));
        assert_eq!(Locale::parse("英文"), Some(Locale::En));
        assert_eq!(Locale::parse("fr"), None);
        assert_eq!(Locale::from_tag("ZH"), Some(Locale::Zh));
        assert_eq!(Locale::from_tag("en"), Some(Locale::En));
        assert_eq!(Locale::Zh.as_str(), "zh");
        assert_eq!(Locale::En.as_str(), "en");
        assert_eq!(
            render(
                "Hi {name}, {count} left ({unknown})!",
                &[("count", "3"), ("name", "Alice")]
            ),
            "Hi Alice, 3 left ({unknown})!"
        );
        assert_eq!(
            render("syntax `{` in {name}", &[("name", "Alice")]),
            "syntax `{` in Alice"
        );
    }

    #[test]
    fn memo_pending_covers_all_locales() {
        for &loc in Locale::ALL {
            let pending = *MEMO_PENDING.get(loc);
            assert_ne!(pending, "");
            assert!(is_memo_pending(pending));
        }
        assert!(!is_memo_pending("done"));
    }
}
