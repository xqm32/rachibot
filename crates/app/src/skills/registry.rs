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
        $variant:ident => $name:literal, $cat:ident, $mode:ident, $handler:path,
        [$($trig:literal),* $(,)?]
        $(phrases [$($phrase:literal),* $(,)?])?
        $(tags [$($tag:literal),* $(,)?])?
        $(prefixed: $prefixed:expr)?
        ;
    )*) => {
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
                    $(Self::$variant => SkillCategory::$cat,)*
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
    Help     => "help",     Basic,   sync,  core::help::run,         ["help", "?"] prefixed: true;
    Ping     => "ping",     Basic,   sync,  core::basic::run_ping,   ["ping"];
    Echo     => "echo",     Basic,   sync,  core::basic::run_echo,   ["echo"];
    Tags     => "tags",     Basic,   sync,  core::basic::run_tags,   ["tags"];
    Labels   => "labels",   Basic,   sync,  core::basic::run_labels, ["labels"];
    Snapshot => "snapshot", Basic,   sync,  core::basic::run_snapshot, ["snapshot"];
    Lang     => "lang",     Basic,   sync,  core::basic::run_lang,   ["lang"];
    Set      => "set",      Storage, sync,  core::kv::run_set,       ["set"];
    Get      => "get",      Storage, sync,  core::kv::run_get,       ["get"];
    History  => "history",  Storage, sync,  core::kv::run_history,   ["history"] phrases ["get history"];
    Del      => "del",      Storage, sync,  core::kv::run_del,       ["del"];
    Pref     => "pref",     Session, sync,  core::pref::run,         ["pref", "features", "enable", "disable"];
    Usage    => "usage",    Session, sync,  core::ops::run_usage,    ["usage"];
    Models   => "models",   Ops,     async, core::ops::run_models,   ["models"] phrases ["list models"];
    Credits  => "credits",  Ops,     async, core::ops::run_credits,  ["credits"];
    Balance  => "balance",  Ops,     async, core::ops::run_balance,  ["balance", "ly", "yy", "💰💰"];
    Logs     => "logs",     Ops,     async, core::ops::run_logs,     ["logs"];
    LogItem  => "log_item", Ops,     async, core::ops::run_log_item, ["log"];
    Memo     => "memo",     Utility, async, core::memo::run,         ["memo"];
    MemoPoll => "memo_poll", Utility, async, core::memo::run_poll,   ["m"];
    Links    => "links",    Utility, async, core::links::run,        ["links"] tags ["links"] prefixed: true;

    // --- Collaboration ---
    Todo  => "todo",  Collab, sync, collab::todo::run,  ["todo", "td", "待办"] prefixed: true;
    Vote  => "vote",  Collab, sync, collab::vote::run,  ["vote"];
    Quote => "quote", Collab, sync, collab::quote::run, ["quote"];

    // --- Market & Weather ---
    Watch   => "watch",   Market, async, market::quotes::run_watch,   ["watch", "w"];
    Weather => "weather", Market, async, market::weather::run_weather, ["weather", "天气"];

    // --- Geek / Knowledge / Academic ---
    News     => "news",  Geek, async, geek::news::run,     ["news", "热榜"]             prefixed: true;
    Arxiv    => "arxiv", Geek, async, geek::arxiv::run,    ["arxiv", "paper", "论文"]   prefixed: true;
    Bilibili => "bv",    Geek, async, geek::bilibili::run, ["bv", "bili", "b站"]        prefixed: true;
    Wiki     => "wiki",  Geek, async, geek::wiki::run,     ["wiki", "维基"]             prefixed: true;
    Xkcd     => "xkcd",  Geek, async, geek::xkcd::run,     ["xkcd"]                     prefixed: true;

    // --- Developer Tools ---
    Calc    => "calc",    Dev, sync,  dev::calc::run_calc,        ["calc"];
    Cidr    => "cidr",    Dev, sync,  dev::cidr::run_cidr,        ["cidr"];
    Cron    => "cron",    Dev, sync,  dev::cron::run_cron,        ["cron"];
    Jwt     => "jwt",     Dev, sync,  dev::codec::run_jwt,        ["jwt"];
    B64e    => "b64e",    Dev, sync,  dev::codec::run_b64e,       ["b64e"];
    B64d    => "b64d",    Dev, sync,  dev::codec::run_b64d,       ["b64d"];
    Hash    => "hash",    Dev, sync,  dev::codec::run_hash,       ["hash"];
    Uuid    => "uuid",    Dev, sync,  dev::codec::run_uuid,       ["uuid"];
    Pick    => "pick",    Dev, sync,  dev::random::run_pick,      ["pick"];
    Roll    => "roll",    Dev, sync,  dev::random::run_roll,      ["roll"];
    Jrrp    => "jrrp",    Dev, sync,  dev::random::run_jrrp,      ["jrrp", "今日人品"];
    Time    => "time",    Dev, async, dev::time::run_time,        ["time"];
    Ip      => "ip",      Dev, async, dev::network::run_ip,       ["ip"];
    Resolve => "resolve", Dev, async, dev::network::run_resolve,  ["resolve", "dns"];
    Tls     => "tls",     Dev, async, dev::network::run_tls,      ["tls", "cert"];
    Gh      => "gh",      Dev, async, dev::registry::run_gh,      ["gh"];
    Pkg     => "pkg",     Dev, async, dev::registry::run_pkg,     ["pkg"];
    Tldr    => "tldr",    Dev, async, dev::registry::run_tldr,    ["tldr"];

    // --- Gaming / Esports / ACG ---
    Hoyo         => "hoyo",  Gaming, async, gaming::hoyo::run,         ["hoyo", "mhy", "米哈游日历", "米游日历"];
    Rooms        => "rooms", Gaming, async, gaming::tcg::run_rooms,     ["rooms", "r"];
    Decks        => "decks", Gaming, async, gaming::tcg::run_decks,     ["decks", "d", "牌组", "来点牌组", "来点儿牌组"];
    Guyu         => "guyu",  Gaming, async, gaming::tcg::run_guyu,      ["guyu", "gy"];
    Steam        => "steam", Gaming, async, gaming::store::run_steam,   ["steam"];
    Free         => "free",  Gaming, async, gaming::store::run_free,    ["free", "喜加一"];
    Bgm          => "bgm",   Gaming, async, gaming::store::run_bgm,     ["bgm"];
    EsportsMatch => "match", Gaming, async, gaming::esports::run_match, ["match"] prefixed: true;
    Lol          => "lol",   Gaming, async, gaming::esports::run_lol,   ["lol"]   prefixed: true;
    Lolm         => "lolm",  Gaming, async, gaming::esports::run_lolm,  ["lolm"];
    Csm          => "csm",   Gaming, async, gaming::esports::run_csm,   ["csm"];
    Valm         => "valm",  Gaming, async, gaming::esports::run_valm,  ["valm"];
}
