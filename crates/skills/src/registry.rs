//! Declarative compile-time skill registry (`define_skills!`).

use rb_core::i18n::{Locale, LocaleTable};
use rb_core::{Result, locale_text};

use crate::context::{SkillContext, SkillOutcome};
use crate::{collab, core, dev, gaming, geek, market};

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

macro_rules! opt_str {
    () => {
        ""
    };
    ($val:expr) => {
        $val
    };
}

/// Side-effect classification for each skill (used by offline fuzzing and diagnostics).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IoKind {
    Pure,
    Db,
    Network,
}

/// High-level skill category for diagnostics, interactive help, and client command export.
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

locale_text!(CATEGORY_LABELS (CategoryLabels) => {
    basic: { zh: "基础与语言", en: "Basic & Language" },
    storage: { zh: "配置与存储", en: "Storage & Config" },
    session: { zh: "会话与偏好", en: "Session & Prefs" },
    utility: { zh: "链接与笔记", en: "Links & Notes" },
    ops: { zh: "运维与用量", en: "Ops & Usage" },
    collab: { zh: "协作效率", en: "Collaboration" },
    market: { zh: "行情与天气", en: "Market & Weather" },
    geek: { zh: "极客资讯", en: "Geek Feeds" },
    dev: { zh: "开发工具", en: "Developer Tools" },
    gaming: { zh: "游戏与赛事", en: "Gaming & Esports" },
});

impl SkillCategory {
    /// Exhaustive list of all skill categories in display order.
    pub const ALL: &'static [Self] = &[
        Self::Basic,
        Self::Storage,
        Self::Session,
        Self::Utility,
        Self::Ops,
        Self::Collab,
        Self::Market,
        Self::Geek,
        Self::Dev,
        Self::Gaming,
    ];

    /// Canonical lowercase ASCII slug for CLI/help routing (`"basic"`, `"storage"`, ...).
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Basic => "basic",
            Self::Storage => "storage",
            Self::Session => "session",
            Self::Utility => "utility",
            Self::Ops => "ops",
            Self::Collab => "collab",
            Self::Market => "market",
            Self::Geek => "geek",
            Self::Dev => "dev",
            Self::Gaming => "gaming",
        }
    }

    /// Localized display label for `loc`.
    pub const fn label(self, loc: Locale) -> &'static str {
        let labels = CATEGORY_LABELS.get(loc);
        match self {
            Self::Basic => labels.basic,
            Self::Storage => labels.storage,
            Self::Session => labels.session,
            Self::Utility => labels.utility,
            Self::Ops => labels.ops,
            Self::Collab => labels.collab,
            Self::Market => labels.market,
            Self::Geek => labels.geek,
            Self::Dev => labels.dev,
            Self::Gaming => labels.gaming,
        }
    }

    /// Parses a category slug or common localized alias (case-insensitive).
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        for &cat in Self::ALL {
            if trimmed.eq_ignore_ascii_case(cat.slug()) {
                return Some(cat);
            }
        }
        match trimmed.to_ascii_lowercase().as_str() {
            "基础" => Some(Self::Basic),
            "存储" | "配置" | "kv" => Some(Self::Storage),
            "会话" | "偏好" => Some(Self::Session),
            "工具" | "实用" | "笔记" => Some(Self::Utility),
            "运维" | "状态" => Some(Self::Ops),
            "协作" => Some(Self::Collab),
            "行情" | "金融" | "天气" => Some(Self::Market),
            "极客" | "资讯" => Some(Self::Geek),
            "开发" => Some(Self::Dev),
            "游戏" | "赛事" => Some(Self::Gaming),
            _ => None,
        }
    }
}

macro_rules! opt_usize {
    () => {
        None
    };
    ($val:expr) => {
        Some($val)
    };
}

/// Compile-time metadata row backing [`SkillId`] projections.
struct SkillMeta {
    name: &'static str,
    category: SkillCategory,
    io_kind: IoKind,
    usage: &'static str,
    summary: LocaleTable<&'static str>,
    triggers: &'static [&'static str],
    tags: &'static [&'static str],
    flags: &'static [&'static str],
    prefixed: bool,
    conversational: bool,
    max_args: Option<usize>,
}

macro_rules! define_skills {
    ($(
        $variant:ident => $name:literal, $cat:ident, $io:ident, $mode:ident, $handler:path,
        [$($trig:literal),* $(,)?]
        $(tags [$($tag:literal),* $(,)?])?
        $(flags [$($flag:literal),* $(,)?])?
        $(prefixed: $prefixed:literal)?
        $(conversational: $conversational:literal)?
        $(max_args: $max_args:literal)?
        $(usage: $usage:literal)?
        , $zh:literal, $en:literal
        ;
    )*) => {
        /// Compile-time closed set of vertical-slice skills dispatched without dynamic boxing or vtables.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum SkillId {
            $($variant,)*
        }

        const SKILL_META: &[SkillMeta] = &[
            $(SkillMeta {
                name: $name,
                category: SkillCategory::$cat,
                io_kind: IoKind::$io,
                usage: opt_str!($($usage)?),
                summary: LocaleTable { zh: &$zh, en: &$en },
                triggers: &[$($trig,)*],
                tags: &[$($($tag,)*)?],
                flags: &[$($($flag,)*)?],
                prefixed: opt_bool!($($prefixed)?),
                conversational: opt_bool!($($conversational)?),
                max_args: opt_usize!($($max_args)?),
            },)*
        ];

        impl SkillId {
            /// Exhaustive list of every registered skill variant.
            pub const ALL: &'static [Self] = &[$(Self::$variant,)*];

            const fn meta(self) -> &'static SkillMeta {
                &SKILL_META[self as usize]
            }

            /// Canonical identifier for diagnostics and testing.
            pub const fn name(self) -> &'static str {
                self.meta().name
            }

            /// Functional category to which this skill belongs.
            pub const fn category(self) -> SkillCategory {
                self.meta().category
            }

            /// Declared I/O side-effect class (`Pure`, `Db`, or `Network`).
            pub const fn io_kind(self) -> IoKind {
                self.meta().io_kind
            }

            /// Optional compact argument hint for generated manuals (e.g. `"<expr>"`).
            pub const fn usage_hint(self) -> &'static str {
                self.meta().usage
            }

            /// Concise localized one-line description for `/x help` and external command manifests.
            pub const fn summary(self, loc: Locale) -> &'static str {
                *self.meta().summary.get(loc)
            }

            /// Stage-1 lowercase command triggers routed to this skill.
            pub const fn triggers(self) -> &'static [&'static str] {
                self.meta().triggers
            }

            /// Stage-2 lowercase enricher tags routed to this skill.
            pub const fn tags(self) -> &'static [&'static str] {
                self.meta().tags
            }

            /// Lowercase `#flag` tokens accepted inline inside this skill's argument list.
            pub const fn flags(self) -> &'static [&'static str] {
                self.meta().flags
            }

            /// Whether this command can still enrich/intercept when `/model` is prefixed.
            pub const fn supports_prefixed_model(self) -> bool {
                self.meta().prefixed
            }

            /// Whether this skill requires explicit invocation instead of bare conversational text.
            pub const fn explicit_only(self) -> bool {
                !self.meta().conversational
            }

            /// Optional maximum post-flag whitespace argument count; excess arguments return `Pass`.
            pub const fn max_args(self) -> Option<usize> {
                self.meta().max_args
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
    if raw.is_empty() || raw.len() > 32 {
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
    // --- Core / Basic / Storage / Session / Utility / Ops ---
    Help     => "help",     Basic,   Db,      async, core::help::run,         ["help", "?"] flags ["full", "en", "zh", "raw"] prefixed: true conversational: true usage: "[cat|cmd|full|question]",
        "查看使用指南、分类命令或向 AI 提问用法", "Show quick guide, category commands, or ask AI";
    Ping     => "ping",     Basic,   Pure,    sync,  core::basic::run_ping,   ["ping"] conversational: true max_args: 0,
        "连通性健康检查（回复 pong）", "Health check (replies pong)";
    Echo     => "echo",     Basic,   Pure,    sync,  core::basic::run_echo,   ["echo"] flags ["image", "ref"] usage: "<text>",
        "原样回显消息、引用文本或图片", "Echo text, replied message, or image";
    Tags     => "tags",     Basic,   Pure,    sync,  core::basic::run_tags,   ["tags"] max_args: 0,
        "查看当前消息携带的标签键名", "List tag keys parsed from this message";
    Labels   => "labels",   Basic,   Pure,    sync,  core::basic::run_labels, ["labels"] max_args: 0,
        "查看当前消息解析出的全部标签及取值", "List all parsed tags and values";
    Snapshot => "snapshot", Basic,   Pure,    sync,  core::basic::run_snapshot, ["snapshot"] max_args: 0,
        "输出调试用的请求快照 JSON", "Print sanitized request snapshot JSON";
    Lang     => "lang",     Basic,   Db,      async, core::basic::run_lang,   ["lang"] max_args: 1 usage: "[zh|en|reset]",
        "查看或切换会话显示语言（zh / en）", "Show or switch session language (zh / en)";

    Set      => "set",      Storage, Db,      async, core::kv::run_set,       ["set"] usage: "<key> <val>",
        "保存模型别名（/g）、预设标签（#tag）或配置", "Save model alias (/g), preset (#tag), or KV";
    Get      => "get",      Storage, Db,      async, core::kv::run_get,       ["get"] usage: "<key>",
        "读取已保存的别名、标签或键值", "Read a saved alias, preset, or KV entry";
    Ls       => "ls",       Storage, Db,      async, core::kv::run_ls,        ["ls"] flags ["raw", "all"] usage: "[/|#|$|kv]",
        "浏览配置条目（/ 别名、# 标签、$ 脱敏配置、kv）", "Browse stored entries (/, #, $, kv)";
    History  => "history",  Storage, Db,      async, core::history::run_history, ["history"] flags ["raw", "all"] usage: "[key] [ver|rollback <ver>]",
        "查看最近变更、配置版本历史、单版全文或一键回滚", "View recent config changes, revision history, full versions, or rollback";
    Del      => "del",      Storage, Db,      async, core::kv::run_del,       ["del"] usage: "<key>",
        "删除指定的配置条目", "Delete a stored entry";

    Clear    => "clear",    Session, Db,      async, core::pref::run_clear,   ["clear"] conversational: true max_args: 0,
        "清空当前会话的多轮对话记忆", "Clear multi-turn conversation memory";
    Context  => "context",  Session, Db,      async, core::pref::run_context, ["context"] flags ["raw"] max_args: 1 usage: "[on|off|<N>|clear]",
        "查看、开关或设置会话对话上下文", "Inspect, toggle, or size session memory";
    Pref     => "pref",     Session, Db,      async, core::pref::run,         ["pref"] flags ["raw", "reset"] usage: "[context|cheerio|length|lang|reset] [val]",
        "查看或切换个人偏好（context / cheerio / length / lang）", "View or toggle session prefs (context, cheerio, length, lang)";
    Usage    => "usage",    Session, Db,      async, core::ops::run_usage,    ["usage"] flags ["raw"] conversational: true max_args: 0,
        "查看当前会话 Token 与费用累计统计", "Show cumulative session token & cost stats";

    Status   => "status",   Ops,     Db,      async, core::ops::run_status,   ["status"] flags ["raw", "stats"] conversational: true max_args: 0 usage: "[#stats|#raw]",
        "查看运行时长、SQLite 状态、能力与汇总统计（#stats / #raw）", "Show uptime, SQLite stats, capabilities & rollup stats (#stats / #raw)";
    Models   => "models",   Ops,     Network, async, core::ops::run_models,   ["models"] flags ["gemini", "deepseek", "price", "raw", "all"] max_args: 1 usage: "[#gemini|#deepseek|#price|#raw]",
        "列出可用上游模型列表（支持 #gemini / #deepseek / #price / #raw）", "List available models (#gemini / #deepseek / #price / #raw)";
    Credits  => "credits",  Ops,     Network, async, core::ops::run_credits,  ["credits"] flags ["deepseek", "raw"] max_args: 0 usage: "[#deepseek|#raw]",
        "查看 OpenRouter 额度或 DeepSeek 余额（#deepseek / #raw）", "Check OpenRouter credits or DeepSeek balance (#deepseek / #raw)";
    Balance  => "balance",  Ops,     Network, async, core::ops::run_balance,  ["balance", "ly", "yy", "💰💰"] max_args: 0,
        "查询阿里云账户可用余额", "Query Aliyun account balance";
    Logs     => "logs",     Ops,     Network, async, gaming::logs::run_logs,     ["logs"] flags ["all", "when", "deck", "d"] usage: "<env>",
        "检索日志 S3 中的对局日志列表（支持 #all / #when:<日期> / #deck）", "Search match logs in Logs S3 (#all / #when:<date> / #deck)";
    LogItem  => "log_item", Ops,     Network, async, gaming::logs::run_log_item, ["log"] usage: "<index>",
        "获取缓存日志列表第 N 项的预签名下载链接", "Generate presigned URL for cached log item N";

    Memo     => "memo",     Utility, Network, async, core::memo::run,         ["memo"] usage: "<text>",
        "创建 Memos 笔记或查看回复中 Memos 的内容状态", "Create a Memos note or inspect a replied Memos link";
    MemoPoll => "memo_poll", Utility, Network, async, core::memo::run_poll,   ["m"] flags ["now"] usage: "[memo_url]",
        "轮询异步生成的 Memos 状态（支持 /xm、#now）", "Poll pending async Memos status (supports /xm, #now)";
    Links    => "links",    Utility, Network, async, core::links::run,        ["links"] tags ["links"] flags ["cheerio", "raw"] prefixed: true usage: "[url]",
        "提取并抓取消息中网页/PDF 正文（支持 #links / #cheerio）", "Extract & fetch web/PDF links (#links / #cheerio)";

    // --- Collaboration ---
    Todo  => "todo",  Collab, Db, async, collab::todo::run,  ["todo", "td", "待办"] flags ["group", "all", "done", "preview", "raw"] prefixed: true conversational: true usage: "[#group] [prompt]",
        "个人/群待办清单与 LLM 原生智能助手", "Personal/group Todo board & LLM-first assistant";
    Vote  => "vote",  Collab, Db, async, collab::vote::run,  ["vote"] flags ["anon", "multi", "force", "detail", "raw"] usage: "<topic|opt1|opt2> | <idx> | close",
        "发起、参与或结束群投票（#anon / #multi）", "Create, cast, or close group polls (#anon / #multi)";
    Quote => "quote", Collab, Db, async, collab::quote::run, ["quote"] flags ["raw"] usage: "[add|rm|list|keyword]",
        "群语录库随机抽签、收录与搜索", "Group quote bank: draw, save, and search";

    // --- Market & Weather ---
    Watch   => "watch",   Market, Network, async, market::quotes::run_watch,   ["watch", "w"] flags ["raw"] usage: "[add|rm|list|clear]",
        "管理行情自选并批量刷新报价（也支持直接发 $代码）", "Manage market watchlist & quotes (or $TICKER inline)";
    Fx      => "fx",      Market, Network, async, market::fx::run_fx_command,  ["fx"] flags ["raw"] conversational: true usage: "[amount] <from> [to <to>]",
        "实时汇率换算（也支持直接发 100 usd to jpy）", "Live currency conversion (or 100 usd to jpy)";
    Weather => "weather", Market, Network, async, market::weather::run_weather, ["weather", "天气"] flags ["raw"] conversational: true usage: "<city>",
        "查询城市实时天气与未来 3 天预报", "Current weather and 3-day city forecast";

    // --- Geek / Knowledge / Academic ---
    News     => "news",  Geek, Network, async, geek::news::run,     ["news", "热榜"]             prefixed: true usage: "[v2ex|hn|gh] [question]",
        "V2EX / Hacker News / GitHub 热榜速览或 AI 摘要", "V2EX / HN / GitHub trending feeds or AI digest";
    Arxiv    => "arxiv", Geek, Network, async, geek::arxiv::run,    ["arxiv", "paper", "论文"]   flags ["pdf", "card"] prefixed: true usage: "<id|url> [question]",
        "获取 arXiv 论文摘要卡或交由 AI 精读", "Fetch arXiv paper card or AI breakdown";
    Bilibili => "bv",    Geek, Network, async, geek::bilibili::run, ["bv", "bili", "b站"]        flags ["card"] prefixed: true usage: "<bvid|url> [question]",
        "提取 B 站视频信息或由 AI 结合简介总结", "Inspect Bilibili video details or AI summary";
    Wiki     => "wiki",  Geek, Network, async, geek::wiki::run,     ["wiki", "维基"]             flags ["card", "en", "zh"] prefixed: true usage: "<topic> [| question]",
        "检索维基百科摘要或结合提问回答", "Lookup Wikipedia summary or ask AI with context";
    Xkcd     => "xkcd",  Geek, Network, async, geek::xkcd::run,     ["xkcd"]                     flags ["random", "image", "card"] prefixed: true usage: "[num]",
        "查看最新/指定/随机 xkcd 漫画", "Fetch latest, specific, or random xkcd comic";

    // --- Developer Tools ---
    Calc    => "calc",    Dev, Pure,    sync,  dev::calc::run_calc,        ["calc"] usage: "<expr>",
        "安全数学与进制/单位表达式计算", "Safe math, radix, and unit expression evaluator";
    Cidr    => "cidr",    Dev, Pure,    sync,  dev::cidr::run_cidr,        ["cidr"] usage: "<ip/prefix>",
        "IPv4/IPv6 CIDR 子网地址范围计算", "IPv4/IPv6 CIDR subnet range calculator";
    Cron    => "cron",    Dev, Pure,    sync,  dev::cron::run_cron,        ["cron"] usage: "<5-field>",
        "预览 5 段式 Cron 未来触发时间（北京时间）", "Preview next 5-field Cron runs (Shanghai time)";
    Jwt     => "jwt",     Dev, Pure,    sync,  dev::codec::run_jwt,        ["jwt"] usage: "<token>",
        "解码 JWT Header 与 Payload（不校验签名）", "Decode JWT header & payload offline";
    B64     => "b64",     Dev, Pure,    sync,  dev::codec::run_b64,        ["b64"] usage: "<e|d> <text>",
        "Base64 统一编解码（/x b64 e|d <文本>）", "Base64 encode/decode (/x b64 e|d <text>)";
    B64e    => "b64e",    Dev, Pure,    sync,  dev::codec::run_b64e,       ["b64e"] usage: "<text>",
        "Base64 编码文本", "Base64 encode text";
    B64d    => "b64d",    Dev, Pure,    sync,  dev::codec::run_b64d,       ["b64d"] usage: "<text>",
        "Base64 解码文本", "Base64 decode text";
    Hash    => "hash",    Dev, Pure,    sync,  dev::codec::run_hash,       ["hash"] flags ["sha256", "sha384", "sha512", "crc32"] usage: "[sha256|sha384|sha512|crc32] <text>",
        "计算 SHA256 / SHA384 / SHA512 / CRC32 摘要", "Compute SHA256 / SHA384 / SHA512 / CRC32 digests";
    Uuid    => "uuid",    Dev, Pure,    sync,  dev::codec::run_uuid,       ["uuid"] flags ["v4", "v7"] usage: "[v4|v7] [n]",
        "生成批量 UUID v4 或有序 v7", "Generate batch UUID v4 or time-ordered v7";
    Pick    => "pick",    Dev, Db,      async, dev::random::run_pick,      ["pick"] usage: "<a b ...>",
        "从候选项中随机抽取一个结果", "Pick one random option";
    Roll    => "roll",    Dev, Pure,    sync,  dev::random::run_roll,      ["roll"] max_args: 1 usage: "[XdY+Z]",
        "掷骰子（支持 XdY+Z 表达式）", "Roll dice (supports XdY+Z)";
    Jrrp    => "jrrp",    Dev, Pure,    sync,  dev::random::run_jrrp,      ["jrrp", "今日人品"] max_args: 0,
        "按日期与用户生成每日运势分数", "Deterministic daily luck score";
    Time    => "time",    Dev, Network, async, dev::time::run_time,        ["time"] usage: "[city|tz|epoch|now]",
        "世界时钟、城市时区查找与时间戳转换", "World clock, city timezone, and epoch converter";
    Ip      => "ip",      Dev, Network, async, dev::network::run_ip,       ["ip"] flags ["z"] usage: "<ip>",
        "查询 IP 归属地与 ASN 信息（支持 #z 摘要）", "Lookup IP geolocation & ASN info (#z compact)";
    Resolve => "resolve", Dev, Network, async, dev::network::run_resolve,  ["resolve", "dns"] flags ["raw"] usage: "<domain>",
        "执行 DNS 记录解析（Google DoH）", "Resolve DNS records (Google DoH)";
    Tls     => "tls",     Dev, Network, async, dev::tls::run_tls,          ["tls", "cert"] usage: "<host[:port]>",
        "检测域名 TLS 证书链、SAN 与过期时间", "Inspect remote TLS certificate chain & expiry";
    Gh      => "gh",      Dev, Network, async, dev::registry::run_gh,      ["gh"] flags ["raw"] usage: "<owner/repo>",
        "查看 GitHub 仓库 Star / Release / 简介", "Inspect GitHub repository stats & latest release";
    Pkg     => "pkg",     Dev, Network, async, dev::registry::run_pkg,     ["pkg"] flags ["raw"] usage: "<npm|pypi|crate|go> <name>",
        "查询 npm / PyPI / crates.io / Go 包版本信息", "Lookup npm / PyPI / crates.io / Go package info";
    Tldr    => "tldr",    Dev, Network, async, dev::registry::run_tldr,    ["tldr"] usage: "[platform] <cmd>",
        "查询常用命令行工具 TLDR 速查页", "Lookup concise tldr command examples";

    // --- Gaming / Esports / ACG ---
    Hoyo         => "hoyo",  Gaming, Network, async, gaming::hoyo::run,         ["hoyo", "mhy", "米哈游日历", "米游日历"] flags ["raw", "all", "bp", "banner", "days"] conversational: true usage: "[game] [cat] [days]",
        "米哈游全系游戏活动、大月卡与卡池倒计时日历", "HoYoverse event, BP, and banner countdowns";
    Rooms        => "rooms", Gaming, Network, async, gaming::tcg::run_rooms,     ["rooms", "r"] flags ["deck", "d", "raw"] conversational: true max_args: 0,
        "查询七圣召唤在线对战房间（支持 #deck / #raw）", "List active Genius Invokation TCG rooms (#deck / #raw)";
    Decks        => "decks", Gaming, Network, async, gaming::tcg::run_decks,     ["decks", "d", "牌组", "来点牌组", "来点儿牌组"] conversational: true max_args: 0,
        "查询七圣召唤热门/推荐卡组", "Browse recommended Genius Invokation TCG decks";
    Guyu         => "guyu",  Gaming, Network, async, gaming::tcg::run_guyu,      ["guyu", "gy"] max_args: 0,
        "查询谷雨最新 PR 更新状态", "Inspect latest Guyu repository PRs";
    Piovision    => "piovision", Gaming, Network, async, gaming::piovision::run, ["piovision", "pv"] flags ["raw", "force"] usage: "[force|info]",
        "刷新或查看 PioVision 七圣召唤识别资源（支持 force / info / #raw）", "Refresh or inspect PioVision TCG recognition assets (force / info / #raw)";
    Steam        => "steam", Gaming, Network, async, gaming::store::run_steam,   ["steam"] flags ["raw"] usage: "<game|AppID|url>",
        "查询 Steam 游戏价格、评分与实时在线人数", "Lookup Steam game pricing, reviews, and players";
    Free         => "free",  Gaming, Network, async, gaming::store::run_free,    ["free", "喜加一"] flags ["raw"],
        "查看本周与即将上线的 Epic 免费游戏", "List current and upcoming Epic free games";
    Bgm          => "bgm",   Gaming, Network, async, gaming::store::run_bgm,     ["bgm"] flags ["raw"] usage: "<keyword>",
        "搜索 Bangumi 番剧/游戏/书籍条目", "Search Bangumi anime/game/book entries";
    EsportsMatch => "match", Gaming, Network, async, gaming::esports::run_match, ["match"] flags ["grade", "gaming", "last", "news", "detail"] usage: "[lol|cs|val] [date]",
        "查询 LOL / CS / VALORANT 近期赛事赛程", "Query LOL / CS / VALORANT match schedules";
    Lol          => "lol",   Gaming, Network, async, gaming::esports::run_lol,   ["lol"]   flags ["grade", "gaming", "last", "news", "detail"] prefixed: true usage: "[filter] [date]",
        "查询英雄联盟赛事数据或结合 AI 战报分析", "Inspect LOL esports data or AI match analysis";
    Lolm         => "lolm",  Gaming, Network, async, gaming::esports::run_lolm,  ["lolm"]  flags ["grade"],
        "查询 LOL 赛事赛程与评分（/x match lol 快捷命令）", "Show LOL esports schedule & grades (shorthand for /x match lol)";
    Csm          => "csm",   Gaming, Network, async, gaming::esports::run_csm,   ["csm"]   flags ["grade"],
        "查询 CS 赛事赛程与评分（/x match cs 快捷命令）", "Show CS esports schedule & grades (shorthand for /x match cs)";
    Valm         => "valm",  Gaming, Network, async, gaming::esports::run_valm,  ["valm"]  flags ["grade"],
        "查询 VALORANT 赛事赛程与评分（/x match val 快捷命令）", "Show VALORANT esports schedule & grades (shorthand for /x match val)";
}

fn rank_autocomplete_candidates(
    candidates: Vec<(String, String, &'static [&'static str])>,
    query: &str,
    limit: usize,
) -> Vec<(String, String)> {
    let cap = limit.min(25);
    if cap == 0 {
        return Vec::new();
    }
    let needle = query.trim().to_ascii_lowercase();
    let mut prefix = Vec::new();
    let mut contains = Vec::new();
    for (label, value, triggers) in candidates {
        if needle.is_empty() {
            prefix.push((label, value));
            continue;
        }
        let val_lower = value.to_ascii_lowercase();
        let lbl_lower = label.to_ascii_lowercase();
        if val_lower.starts_with(&needle)
            || triggers
                .iter()
                .any(|t| t.to_ascii_lowercase().starts_with(&needle))
        {
            prefix.push((label, value));
        } else if val_lower.contains(&needle)
            || lbl_lower.contains(&needle)
            || triggers
                .iter()
                .any(|t| t.to_ascii_lowercase().contains(&needle))
        {
            contains.push((label, value));
        }
    }
    prefix.extend(contains);
    prefix.truncate(cap);
    prefix
}

/// Returns up to `limit.min(25)` `(label, value)` choices for `/help` autocomplete.
#[must_use]
pub fn autocomplete_help_topics(
    query: &str,
    locale: Locale,
    limit: usize,
) -> Vec<(String, String)> {
    if limit == 0 {
        return Vec::new();
    }
    let mut candidates = Vec::with_capacity(1 + SkillCategory::ALL.len() + SkillId::ALL.len());
    let full_label = match locale {
        Locale::Zh => "full — 完整手册",
        Locale::En => "full — Full manual",
    };
    candidates.push((full_label.to_string(), "full".to_string(), &[][..]));
    for &cat in SkillCategory::ALL {
        let slug = cat.slug();
        candidates.push((
            format!("{slug} — {}", cat.label(locale)),
            slug.to_string(),
            &[][..],
        ));
    }
    for &skill in SkillId::ALL {
        let triggers = skill.triggers();
        let Some(&trigger) = triggers.first() else {
            continue;
        };
        candidates.push((
            format!("{trigger} — {}", skill.summary(locale)),
            trigger.to_string(),
            triggers,
        ));
    }
    rank_autocomplete_candidates(candidates, query, limit)
}

/// Returns up to `limit.min(25)` `(label, value)` choices for `/x` skill command autocomplete.
#[must_use]
pub fn autocomplete_skill_commands(
    query: &str,
    locale: Locale,
    limit: usize,
) -> Vec<(String, String)> {
    if limit == 0 {
        return Vec::new();
    }
    let mut candidates = Vec::with_capacity(SkillId::ALL.len());
    for &skill in SkillId::ALL {
        let triggers = skill.triggers();
        let Some(&trigger) = triggers.first() else {
            continue;
        };
        candidates.push((
            format!("{trigger} — {}", skill.summary(locale)),
            trigger.to_string(),
            triggers,
        ));
    }
    rank_autocomplete_candidates(candidates, query, limit)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::Path;

    use super::{SkillId, autocomplete_help_topics, autocomplete_skill_commands};
    use rb_core::i18n::Locale;

    fn collect_has_tags(dir: &Path, out: &mut BTreeSet<String>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_has_tags(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                let Ok(src) = fs::read_to_string(&path) else {
                    continue;
                };
                let mut rem = src.as_str();
                while let Some(pos) = rem.find("has_tag(\"") {
                    let Some(after) = rem.get(pos + "has_tag(\"".len()..) else {
                        break;
                    };
                    if let Some(end) = after.find('"') {
                        if let Some(flag) = after.get(..end)
                            && !flag.is_empty()
                            && flag.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                        {
                            out.insert(flag.to_ascii_lowercase());
                        }
                        rem = after.get(end + 1..).unwrap_or("");
                    } else {
                        break;
                    }
                }
            }
        }
    }

    #[test]
    fn declared_flags_cover_all_has_tag_checks() {
        let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut used_flags = BTreeSet::new();
        collect_has_tags(&src_dir, &mut used_flags);

        let mut declared = BTreeSet::new();
        for &skill in SkillId::ALL {
            for &flag in skill.flags() {
                declared.insert(flag.to_ascii_lowercase());
            }
        }

        let missing: Vec<_> = used_flags.difference(&declared).cloned().collect();
        assert!(
            missing.is_empty(),
            "ctx.has_tag flags missing from define_skills! registry: {missing:?}"
        );

        assert!(SkillId::Help.flags().contains(&"raw"));
        assert!(SkillId::Ls.flags().contains(&"all"));
        assert!(SkillId::History.flags().contains(&"all"));
        assert!(SkillId::MemoPoll.flags().contains(&"now"));
        assert!(!SkillId::Memo.flags().contains(&"now"));
        assert!(SkillId::Links.flags().contains(&"raw"));
        assert!(SkillId::Hoyo.flags().contains(&"bp"));
        assert!(SkillId::Hoyo.flags().contains(&"banner"));
        assert!(SkillId::Hoyo.flags().contains(&"days"));
        assert!(SkillId::Piovision.flags().contains(&"force"));
    }

    #[test]
    fn autocomplete_helpers_rank_prefix_first_and_cap_at_25() {
        assert_eq!(autocomplete_help_topics("st", Locale::En, 0), []);
        assert_eq!(autocomplete_skill_commands("to", Locale::Zh, 0), []);

        let all_help = autocomplete_help_topics("", Locale::En, 100);
        assert_eq!(all_help.len(), 25);
        assert_eq!(all_help[0].1, "full");

        let help_st = autocomplete_help_topics("st", Locale::En, 10);
        assert!(help_st.iter().any(|(_, v)| v == "status"));
        assert!(help_st[0].1.to_ascii_lowercase().starts_with("st"));

        let cmds_to = autocomplete_skill_commands("to", Locale::Zh, 10);
        assert_eq!(cmds_to[0].1, "todo");
        assert!(cmds_to.len() <= 10);

        // Secondary trigger resolves to the canonical primary trigger once.
        let cmds_cert = autocomplete_skill_commands("cert", Locale::En, 10);
        assert_eq!(cmds_cert.iter().filter(|(_, v)| v == "tls").count(), 1);
        let cmds_dns = autocomplete_help_topics("dns", Locale::En, 10);
        assert_eq!(cmds_dns.iter().filter(|(_, v)| v == "resolve").count(), 1);
    }
}
