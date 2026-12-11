//! Declarative compile-time skill registry (`define_skills!`).

use rb_core::Result;

use crate::skills::context::{SkillContext, SkillOutcome};
use crate::skills::{collab, core, dev, gaming, geek, market};

macro_rules! dispatch_arm {
    (sync $handler:path, $ctx:expr) => {
        $handler($ctx)
    };
    (async $handler:path, $ctx:expr) => {
        $handler($ctx).await
    };
}

macro_rules! opt_bool {
    () => {
        false
    };
    ($val:expr) => {
        $val
    };
}

/// High-level skill category for diagnostics and grouping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SkillCategory {
    Basic,
    Storage,
    Session,
    Utility,
    Ops,
    Collab,
    Market,
    Geek,
    Dev,
    Gaming,
}

macro_rules! define_skills {
    ($(
        $variant:ident {
            name: $name:literal,
            category: $cat:expr,
            triggers: [$($trig:literal),* $(,)?],
            $(phrases: [$($phrase:literal),* $(,)?],)?
            $(tags: [$($tag:literal),* $(,)?],)?
            $(prefixed: $prefixed:expr,)?
            mode: $mode:ident,
            handler: $handler:path,
        }
    ),* $(,)?) => {
        /// Compile-time closed set of vertical-slice skills dispatched without dynamic boxing or vtables.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum SkillId {
            $($variant,)*
        }

        impl SkillId {
            /// Exhaustive list of every registered skill variant.
            pub const ALL: &'static [Self] = &[$(Self::$variant,)*];

            /// Auto-generated multi-word command phrase table checked before single-word triggers.
            pub const PHRASES: &'static [(&'static str, Self)] = &[
                $($($(($phrase, Self::$variant),)*)?)*
            ];

            /// Canonical identifier for diagnostics and testing.
            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)*
                }
            }

            /// Functional category to which this skill belongs.
            pub const fn category(self) -> SkillCategory {
                match self {
                    $(Self::$variant => $cat,)*
                }
            }

            /// Stage-1 lowercase command triggers routed to this skill.
            pub const fn triggers(self) -> &'static [&'static str] {
                match self {
                    $(Self::$variant => &[$($trig,)*],)*
                }
            }

            /// Stage-1 multi-word lowercase phrase triggers routed to this skill.
            pub const fn phrases(self) -> &'static [&'static str] {
                match self {
                    $(Self::$variant => &[$($($phrase,)*)?],)*
                }
            }

            /// Stage-2 lowercase enricher tags routed to this skill.
            pub const fn tags(self) -> &'static [&'static str] {
                match self {
                    $(Self::$variant => &[$($($tag,)*)?],)*
                }
            }

            /// Whether this command can still enrich/intercept when `/model` is prefixed.
            pub const fn supports_prefixed_model(self) -> bool {
                match self {
                    $(Self::$variant => opt_bool!($($prefixed)?),)*
                }
            }

            /// Zero-allocation case-insensitive Stage-1 command trigger lookup.
            pub fn from_trigger(raw: &str) -> Option<Self> {
                match_ascii_or_utf8(raw, |lower| match lower {
                    $($($trig => Some(Self::$variant),)*)*
                    _ => None,
                })
            }

            /// Zero-allocation case-insensitive Stage-2 enricher tag lookup.
            pub fn from_tag(raw: &str) -> Option<Self> {
                match_ascii_or_utf8(raw, |lower| match lower {
                    $($($($tag => Some(Self::$variant),)*)?)*
                    _ => None,
                })
            }

            /// Executes the skill against `ctx` using monomorphized static dispatch.
            pub async fn run(self, ctx: SkillContext<'_>) -> Result<SkillOutcome> {
                match self {
                    $(Self::$variant => dispatch_arm!($mode $handler, ctx),)*
                }
            }
        }
    };
}

fn match_ascii_or_utf8(raw: &str, f: fn(&str) -> Option<SkillId>) -> Option<SkillId> {
    if raw.is_empty() {
        return None;
    }
    if !raw.is_ascii() {
        return f(raw);
    }
    if raw.len() > 32 {
        return None;
    }
    let mut buf = [0u8; 32];
    for (dst, &src) in buf.iter_mut().zip(raw.as_bytes()) {
        *dst = src.to_ascii_lowercase();
    }
    let lower = std::str::from_utf8(&buf[..raw.len()]).ok()?;
    f(lower)
}

define_skills! {
    // --- Core / Basic / Storage / Ops ---
    Help {
        name: "help",
        category: SkillCategory::Basic,
        triggers: ["help", "?"],
        prefixed: true,
        mode: sync,
        handler: core::help::run,
    },
    Ping {
        name: "ping",
        category: SkillCategory::Basic,
        triggers: ["ping"],
        mode: sync,
        handler: core::basic::run_ping,
    },
    Echo {
        name: "echo",
        category: SkillCategory::Basic,
        triggers: ["echo"],
        mode: sync,
        handler: core::basic::run_echo,
    },
    Tags {
        name: "tags",
        category: SkillCategory::Basic,
        triggers: ["tags"],
        mode: sync,
        handler: core::basic::run_tags,
    },
    Labels {
        name: "labels",
        category: SkillCategory::Basic,
        triggers: ["labels"],
        mode: sync,
        handler: core::basic::run_labels,
    },
    Snapshot {
        name: "snapshot",
        category: SkillCategory::Basic,
        triggers: ["snapshot"],
        mode: sync,
        handler: core::basic::run_snapshot,
    },
    Lang {
        name: "lang",
        category: SkillCategory::Basic,
        triggers: ["lang"],
        mode: sync,
        handler: core::basic::run_lang,
    },
    Set {
        name: "set",
        category: SkillCategory::Storage,
        triggers: ["set"],
        mode: sync,
        handler: core::kv::run_set,
    },
    Get {
        name: "get",
        category: SkillCategory::Storage,
        triggers: ["get"],
        mode: sync,
        handler: core::kv::run_get,
    },
    History {
        name: "history",
        category: SkillCategory::Storage,
        triggers: ["history"],
        phrases: ["get history"],
        mode: sync,
        handler: core::kv::run_history,
    },
    Del {
        name: "del",
        category: SkillCategory::Storage,
        triggers: ["del"],
        mode: sync,
        handler: core::kv::run_del,
    },
    Pref {
        name: "pref",
        category: SkillCategory::Session,
        triggers: ["pref", "features", "enable", "disable"],
        mode: sync,
        handler: core::pref::run,
    },
    Usage {
        name: "usage",
        category: SkillCategory::Session,
        triggers: ["usage"],
        mode: sync,
        handler: core::ops::run_usage,
    },
    Models {
        name: "models",
        category: SkillCategory::Ops,
        triggers: ["models"],
        phrases: ["list models"],
        mode: async,
        handler: core::ops::run_models,
    },
    Credits {
        name: "credits",
        category: SkillCategory::Ops,
        triggers: ["credits"],
        mode: async,
        handler: core::ops::run_credits,
    },
    Balance {
        name: "balance",
        category: SkillCategory::Ops,
        triggers: ["balance", "ly", "yy", "💰💰"],
        mode: async,
        handler: core::ops::run_balance,
    },
    Logs {
        name: "logs",
        category: SkillCategory::Ops,
        triggers: ["logs"],
        mode: async,
        handler: core::ops::run_logs,
    },
    LogItem {
        name: "log_item",
        category: SkillCategory::Ops,
        triggers: ["log"],
        mode: async,
        handler: core::ops::run_log_item,
    },
    Memo {
        name: "memo",
        category: SkillCategory::Utility,
        triggers: ["memo"],
        mode: async,
        handler: core::memo::run,
    },
    MemoPoll {
        name: "memo_poll",
        category: SkillCategory::Utility,
        triggers: ["m"],
        mode: async,
        handler: core::memo::run_poll,
    },
    Links {
        name: "links",
        category: SkillCategory::Utility,
        triggers: ["links"],
        tags: ["links"],
        prefixed: true,
        mode: async,
        handler: core::links::run,
    },

    // --- Collaboration ---
    Todo {
        name: "todo",
        category: SkillCategory::Collab,
        triggers: ["todo", "td", "待办"],
        prefixed: true,
        mode: sync,
        handler: collab::todo::run,
    },
    Vote {
        name: "vote",
        category: SkillCategory::Collab,
        triggers: ["vote"],
        mode: sync,
        handler: collab::vote::run,
    },
    Quote {
        name: "quote",
        category: SkillCategory::Collab,
        triggers: ["quote"],
        mode: sync,
        handler: collab::quote::run,
    },

    // --- Market & Weather ---
    Watch {
        name: "watch",
        category: SkillCategory::Market,
        triggers: ["watch", "w"],
        mode: async,
        handler: market::quotes::run_watch,
    },
    Weather {
        name: "weather",
        category: SkillCategory::Market,
        triggers: ["weather", "天气"],
        mode: async,
        handler: market::weather::run_weather,
    },

    // --- Geek / Knowledge / Academic ---
    News {
        name: "news",
        category: SkillCategory::Geek,
        triggers: ["news", "热榜"],
        prefixed: true,
        mode: async,
        handler: geek::news::run,
    },
    Arxiv {
        name: "arxiv",
        category: SkillCategory::Geek,
        triggers: ["arxiv", "paper", "论文"],
        prefixed: true,
        mode: async,
        handler: geek::arxiv::run,
    },
    Bilibili {
        name: "bv",
        category: SkillCategory::Geek,
        triggers: ["bv", "bili", "b站"],
        prefixed: true,
        mode: async,
        handler: geek::bilibili::run,
    },
    Wiki {
        name: "wiki",
        category: SkillCategory::Geek,
        triggers: ["wiki", "维基"],
        prefixed: true,
        mode: async,
        handler: geek::wiki::run,
    },
    Xkcd {
        name: "xkcd",
        category: SkillCategory::Geek,
        triggers: ["xkcd"],
        prefixed: true,
        mode: async,
        handler: geek::xkcd::run,
    },

    // --- Developer Tools ---
    Calc {
        name: "calc",
        category: SkillCategory::Dev,
        triggers: ["calc"],
        mode: sync,
        handler: dev::calc::run_calc,
    },
    Cidr {
        name: "cidr",
        category: SkillCategory::Dev,
        triggers: ["cidr"],
        mode: sync,
        handler: dev::cidr::run_cidr,
    },
    Cron {
        name: "cron",
        category: SkillCategory::Dev,
        triggers: ["cron"],
        mode: sync,
        handler: dev::cron::run_cron,
    },
    Jwt {
        name: "jwt",
        category: SkillCategory::Dev,
        triggers: ["jwt"],
        mode: sync,
        handler: dev::codec::run_jwt,
    },
    B64e {
        name: "b64e",
        category: SkillCategory::Dev,
        triggers: ["b64e"],
        mode: sync,
        handler: dev::codec::run_b64e,
    },
    B64d {
        name: "b64d",
        category: SkillCategory::Dev,
        triggers: ["b64d"],
        mode: sync,
        handler: dev::codec::run_b64d,
    },
    Hash {
        name: "hash",
        category: SkillCategory::Dev,
        triggers: ["hash"],
        mode: sync,
        handler: dev::codec::run_hash,
    },
    Uuid {
        name: "uuid",
        category: SkillCategory::Dev,
        triggers: ["uuid"],
        mode: sync,
        handler: dev::codec::run_uuid,
    },
    Pick {
        name: "pick",
        category: SkillCategory::Dev,
        triggers: ["pick"],
        mode: sync,
        handler: dev::random::run_pick,
    },
    Roll {
        name: "roll",
        category: SkillCategory::Dev,
        triggers: ["roll"],
        mode: sync,
        handler: dev::random::run_roll,
    },
    Jrrp {
        name: "jrrp",
        category: SkillCategory::Dev,
        triggers: ["jrrp", "今日人品"],
        mode: sync,
        handler: dev::random::run_jrrp,
    },
    Time {
        name: "time",
        category: SkillCategory::Dev,
        triggers: ["time"],
        mode: async,
        handler: dev::time::run_time,
    },
    Ip {
        name: "ip",
        category: SkillCategory::Dev,
        triggers: ["ip"],
        mode: async,
        handler: dev::network::run_ip,
    },
    Resolve {
        name: "resolve",
        category: SkillCategory::Dev,
        triggers: ["resolve", "dns"],
        mode: async,
        handler: dev::network::run_resolve,
    },
    Tls {
        name: "tls",
        category: SkillCategory::Dev,
        triggers: ["tls", "cert"],
        mode: async,
        handler: dev::network::run_tls,
    },
    Gh {
        name: "gh",
        category: SkillCategory::Dev,
        triggers: ["gh"],
        mode: async,
        handler: dev::registry::run_gh,
    },
    Pkg {
        name: "pkg",
        category: SkillCategory::Dev,
        triggers: ["pkg"],
        mode: async,
        handler: dev::registry::run_pkg,
    },
    Tldr {
        name: "tldr",
        category: SkillCategory::Dev,
        triggers: ["tldr"],
        mode: async,
        handler: dev::registry::run_tldr,
    },

    // --- Gaming / Esports / ACG ---
    Hoyo {
        name: "hoyo",
        category: SkillCategory::Gaming,
        triggers: ["hoyo", "mhy", "米哈游日历", "米游日历"],
        mode: async,
        handler: gaming::hoyo::run,
    },
    Rooms {
        name: "rooms",
        category: SkillCategory::Gaming,
        triggers: ["rooms", "r"],
        mode: async,
        handler: gaming::tcg::run_rooms,
    },
    Decks {
        name: "decks",
        category: SkillCategory::Gaming,
        triggers: ["decks", "d", "牌组", "来点牌组", "来点儿牌组"],
        mode: async,
        handler: gaming::tcg::run_decks,
    },
    Guyu {
        name: "guyu",
        category: SkillCategory::Gaming,
        triggers: ["guyu", "gy"],
        mode: async,
        handler: gaming::tcg::run_guyu,
    },
    Steam {
        name: "steam",
        category: SkillCategory::Gaming,
        triggers: ["steam"],
        mode: async,
        handler: gaming::store::run_steam,
    },
    Free {
        name: "free",
        category: SkillCategory::Gaming,
        triggers: ["free", "喜加一"],
        mode: async,
        handler: gaming::store::run_free,
    },
    Bgm {
        name: "bgm",
        category: SkillCategory::Gaming,
        triggers: ["bgm"],
        mode: async,
        handler: gaming::store::run_bgm,
    },
    EsportsMatch {
        name: "match",
        category: SkillCategory::Gaming,
        triggers: ["match"],
        prefixed: true,
        mode: async,
        handler: gaming::esports::run_match,
    },
    Lol {
        name: "lol",
        category: SkillCategory::Gaming,
        triggers: ["lol"],
        prefixed: true,
        mode: async,
        handler: gaming::esports::run_lol,
    },
    Lolm {
        name: "lolm",
        category: SkillCategory::Gaming,
        triggers: ["lolm"],
        mode: async,
        handler: gaming::esports::run_lolm,
    },
    Csm {
        name: "csm",
        category: SkillCategory::Gaming,
        triggers: ["csm"],
        mode: async,
        handler: gaming::esports::run_csm,
    },
    Valm {
        name: "valm",
        category: SkillCategory::Gaming,
        triggers: ["valm"],
        mode: async,
        handler: gaming::esports::run_valm,
    },
}
