//! Software registry & quick lookup skills (`gh`, `pkg`, `tldr`, HTTP cat fallback).

use rb_core::i18n::LocaleTable;
use rb_core::media::{collapse_whitespace, truncate_chars};
use rb_core::time::{format_shanghai_date, parse_flexible_utc_secs};
use rb_core::ui::compact_metric;
use rb_core::{ErrorKind, Result};
use serde::Deserialize;
use url::Url;

use crate::skills::net::{APP_UA, is_safe_slug, percent_encode_component};
use crate::skills::{SkillContext, SkillOutcome};

const GITHUB_API_BASE: &str = "https://api.github.com";
const NPM_REGISTRY_BASE: &str = "https://registry.npmjs.org";
const PYPI_BASE: &str = "https://pypi.org/pypi";
const CRATES_API_BASE: &str = "https://crates.io/api/v1/crates";
const GO_PROXY_BASE: &str = "https://proxy.golang.org";
const TLDR_PAGES_BASE: &str = "https://raw.githubusercontent.com/tldr-pages/tldr/main/pages";

struct RegistryText {
    gh_syntax: &'static str,
    pkg_syntax: &'static str,
    tldr_syntax: &'static str,
    tldr_not_found: &'static str,
    updated_prefix: &'static str,
}

static REGISTRY_TEXT: LocaleTable<RegistryText> = LocaleTable {
    zh: &RegistryText {
        gh_syntax: "/x gh <owner/repo>（或仓库 URL）",
        pkg_syntax: "/x pkg <npm|pypi|crate|go> <包名>",
        tldr_syntax: "/x tldr [linux|osx|common] <命令名>",
        tldr_not_found: "未找到命令手册：{cmd}",
        updated_prefix: "⏱️ 更新于 ",
    },
    en: &RegistryText {
        gh_syntax: "/x gh <owner/repo> (or repo URL)",
        pkg_syntax: "/x pkg <npm|pypi|crate|go> <package>",
        tldr_syntax: "/x tldr [linux|osx|common] <command>",
        tldr_not_found: "Command manual not found: {cmd}",
        updated_prefix: "⏱️ Updated ",
    },
};

fn parse_github_repo(raw: &str) -> Option<(String, String)> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let (owner, repo) = if s.contains("://") || s.to_ascii_lowercase().contains("github.com/") {
        let raw_url = if s.contains("://") {
            s.to_string()
        } else {
            format!("https://{s}")
        };
        let u = Url::parse(&raw_url).ok()?;
        let host = u.host_str()?.to_ascii_lowercase();
        if host != "github.com" && host != "www.github.com" {
            return None;
        }
        let mut parts = u.path().trim_matches('/').split('/');
        let o = parts.next()?.to_string();
        let r = parts.next()?.trim_end_matches(".git").to_string();
        (o, r)
    } else {
        let (o, r) = s.split_once('/')?;
        if r.contains('/') {
            return None;
        }
        (o.to_string(), r.trim_end_matches(".git").to_string())
    };
    (is_safe_slug(&owner) && is_safe_slug(&repo)).then_some((owner, repo))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct GhRepoResp {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    full_name: String,
    description: Option<String>,
    language: Option<String>,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    stargazers_count: i64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    forks_count: i64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    open_issues_count: i64,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    pushed_at: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    html_url: String,
    license: Option<GhLicense>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct GhLicense {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    spdx_id: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    name: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct GhReleaseResp {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    tag_name: String,
}

pub(crate) async fn run_gh(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&REGISTRY_TEXT);
    let arg = ctx.arg_or_ref().split_whitespace().next().unwrap_or("");
    let Some((owner, repo)) = parse_github_repo(arg) else {
        return Err(ctx.usage(txt.gh_syntax, "/x gh rust-lang/rust"));
    };

    let base = format!(
        "{GITHUB_API_BASE}/repos/{}/{}",
        percent_encode_component(&owner),
        percent_encode_component(&repo)
    );
    let rel_url = format!("{base}/releases/latest");
    let (repo_res, rel_res) = tokio::join!(
        ctx.get_github_json::<GhRepoResp>(&base),
        ctx.get_github_json::<GhReleaseResp>(&rel_url),
    );
    let info = repo_res?;
    let latest_tag = rel_res.map_or(String::new(), |r| r.tag_name);

    let license = info.license.map_or_default(|l| {
        if !l.spdx_id.is_empty() && l.spdx_id != "NOASSERTION" {
            l.spdx_id
        } else {
            l.name
        }
    });

    if ctx.has_tag("raw") {
        return ctx.reply_json(serde_json::json!({
            "fullName": info.full_name,
            "description": info.description,
            "language": info.language,
            "stars": info.stargazers_count,
            "forks": info.forks_count,
            "openIssues": info.open_issues_count,
            "license": license,
            "latestRelease": latest_tag,
            "pushedAt": info.pushed_at,
            "url": info.html_url,
        }));
    }

    let mut lines = vec![format!("🐙 {}", info.full_name)];
    if let Some(desc) = info.description.as_deref().filter(|s| !s.trim().is_empty()) {
        lines.push(truncate_chars(desc.trim(), 180).to_string());
    }
    let stats: Vec<String> = [
        Some(format!("⭐ {}", compact_metric(info.stargazers_count))),
        Some(format!("🍴 {}", compact_metric(info.forks_count))),
        Some(format!("🐛 {}", compact_metric(info.open_issues_count))),
        info.language
            .filter(|s| !s.is_empty())
            .map(|l| format!("💻 {l}")),
        (!license.is_empty()).then(|| format!("⚖️ {license}")),
    ]
    .into_iter()
    .flatten()
    .collect();
    lines.push(stats.join(" · "));

    let mut tail_meta = Vec::new();
    if !latest_tag.is_empty() {
        tail_meta.push(format!("🏷️ {latest_tag}"));
    }
    if let Some(ts) = parse_flexible_utc_secs(&info.pushed_at) {
        let d = format_shanghai_date(ts);
        tail_meta.push(format!("{}{d}", txt.updated_prefix));
    }
    if !tail_meta.is_empty() {
        lines.push(tail_meta.join(" · "));
    }
    if !info.html_url.is_empty() {
        lines.push(format!("🔗 {}", info.html_url));
    }
    ctx.reply(lines.join("\n"))
}

// ---------- Package Registry (`pkg`) ----------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Eco {
    Npm,
    PyPI,
    Crate,
    Go,
}

fn parse_pkg_query(raw: &str) -> Option<(Eco, String)> {
    let mut parts = raw.split_whitespace();
    let eco_s = parts.next()?.to_ascii_lowercase();
    let name = parts.next()?.to_string();
    if name.contains(['?', '#', '\\']) {
        return None;
    }
    let eco = match eco_s.as_str() {
        "npm" => Eco::Npm,
        "pypi" | "pip" | "py" => Eco::PyPI,
        "crate" | "crates" | "cargo" => Eco::Crate,
        "go" | "golang" => Eco::Go,
        _ => return None,
    };
    let valid = if eco == Eco::Go {
        !name.starts_with('/') && !name.ends_with('/') && name.split('/').all(is_safe_slug)
    } else if name.contains("..") {
        false
    } else if let Some(rest) = name.strip_prefix('@') {
        rest.split_once('/')
            .is_some_and(|(s, p)| !s.is_empty() && !p.is_empty() && !p.contains('/'))
    } else {
        !name.contains('/')
    };
    valid.then_some((eco, name))
}

#[derive(Default)]
struct PkgCard {
    ecosystem: &'static str,
    name: String,
    version: String,
    license: String,
    description: String,
    published_at: String,
    homepage: String,
}

#[derive(Deserialize, Default)]
#[serde(untagged)]
enum NpmLicense {
    Str(String),
    Obj {
        #[serde(
            rename = "type",
            default,
            deserialize_with = "rb_core::deserialize_null_default"
        )]
        kind: String,
    },
    #[default]
    None,
}

impl NpmLicense {
    fn as_str(&self) -> &str {
        match self {
            Self::Str(s) => s,
            Self::Obj { kind } => kind,
            Self::None => "",
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct NpmLatestResp {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    name: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    version: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    description: String,
    license: NpmLicense,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    homepage: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct PyPiResp {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    info: PyPiInfo,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct PyPiInfo {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    name: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    version: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    summary: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    license: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    home_page: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    package_url: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CrateResp {
    #[serde(
        rename = "crate",
        deserialize_with = "rb_core::deserialize_null_default"
    )]
    krate: CrateInfo,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CrateInfo {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    name: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    max_stable_version: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    newest_version: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    description: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    updated_at: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    homepage: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    repository: String,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct GoProxyResp {
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    version: String,
    #[serde(deserialize_with = "rb_core::deserialize_null_default")]
    time: String,
}

fn go_module_escape(m: &str) -> String {
    let mut out = String::with_capacity(m.len());
    for c in m.chars() {
        if c.is_ascii_uppercase() {
            out.push('!');
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

fn npm_latest_url(name: &str) -> String {
    if let Some((scope, pkg)) = name.split_once('/')
        && scope.starts_with('@')
        && !pkg.is_empty()
        && !pkg.contains('/')
    {
        let scope_body = scope.trim_start_matches('@');
        format!(
            "{NPM_REGISTRY_BASE}/@{}/{}/latest",
            percent_encode_component(scope_body),
            percent_encode_component(pkg)
        )
    } else {
        format!(
            "{NPM_REGISTRY_BASE}/{}/latest",
            percent_encode_component(name)
        )
    }
}

pub(crate) async fn run_pkg(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&REGISTRY_TEXT);
    let Some((eco, name)) = parse_pkg_query(ctx.arg_or_ref()) else {
        return Err(ctx.usage(txt.pkg_syntax, "/x pkg npm react"));
    };
    let hdrs = [("User-Agent", "rachibot"), ("Accept", "application/json")];

    let card = match eco {
        Eco::Npm => {
            let url = npm_latest_url(&name);
            let res: NpmLatestResp = ctx.get_json_with(&url, &hdrs).await?;
            let pkg_name = if res.name.is_empty() { name } else { res.name };
            let homepage = if res.homepage.is_empty() {
                format!("https://www.npmjs.com/package/{pkg_name}")
            } else {
                res.homepage
            };
            PkgCard {
                ecosystem: "npm",
                name: pkg_name,
                version: res.version,
                license: res.license.as_str().to_string(),
                description: res.description,
                homepage,
                ..Default::default()
            }
        }
        Eco::PyPI => {
            let url = format!("{PYPI_BASE}/{}/json", percent_encode_component(&name));
            let res: PyPiResp = ctx.get_json_with(&url, &hdrs).await?;
            let info = res.info;
            let pkg_name = if info.name.is_empty() {
                name
            } else {
                info.name
            };
            let homepage = if info.home_page.is_empty() {
                info.package_url
            } else {
                info.home_page
            };
            PkgCard {
                ecosystem: "PyPI",
                name: pkg_name,
                version: info.version,
                license: info.license,
                description: info.summary,
                homepage,
                ..Default::default()
            }
        }
        Eco::Crate => {
            let url = format!("{CRATES_API_BASE}/{}", percent_encode_component(&name));
            let res: CrateResp = ctx.get_json_with(&url, &hdrs).await?;
            let c = res.krate;
            let ver = if c.max_stable_version.is_empty() {
                c.newest_version
            } else {
                c.max_stable_version
            };
            let homepage = if c.repository.is_empty() {
                c.homepage
            } else {
                c.repository
            };
            PkgCard {
                ecosystem: "crates.io",
                name: if c.name.is_empty() { name } else { c.name },
                version: ver,
                description: c.description,
                published_at: c.updated_at,
                homepage,
                ..Default::default()
            }
        }
        Eco::Go => {
            let url = format!("{GO_PROXY_BASE}/{}/@latest", go_module_escape(&name));
            let res: GoProxyResp = ctx.get_json_with(&url, &hdrs).await?;
            let homepage = format!("https://pkg.go.dev/{name}");
            PkgCard {
                ecosystem: "Go",
                name,
                version: res.version,
                published_at: res.time,
                homepage,
                ..Default::default()
            }
        }
    };

    if ctx.has_tag("raw") {
        return ctx.reply_json(serde_json::json!({
            "ecosystem": card.ecosystem,
            "name": card.name,
            "version": card.version,
            "license": card.license,
            "publishedAt": card.published_at,
            "description": card.description,
            "homepage": card.homepage,
        }));
    }

    let ver = if card.version.is_empty() {
        "—"
    } else {
        &card.version
    };
    let mut lines = vec![format!("📦 [{}] {} @ {ver}", card.ecosystem, card.name)];
    let mut meta = Vec::new();
    if !card.license.is_empty() {
        meta.push(format!("⚖️ {}", card.license));
    }
    if let Some(ts) = parse_flexible_utc_secs(&card.published_at) {
        meta.push(format!("⏱️ {}", format_shanghai_date(ts)));
    } else if let Some(date) = card.published_at.get(..10) {
        meta.push(format!("⏱️ {date}"));
    }
    if !meta.is_empty() {
        lines.push(meta.join(" · "));
    }
    let desc = collapse_whitespace(&card.description);
    if !desc.is_empty() {
        lines.push(truncate_chars(&desc, 180).to_string());
    }
    if !card.homepage.is_empty() {
        lines.push(format!("🔗 {}", card.homepage));
    }
    ctx.reply(lines.join("\n"))
}

// ---------- tldr-pages CLI Cheat Sheets ----------

fn parse_tldr_cmd(raw: &str) -> Option<(Option<&'static str>, String)> {
    const PLATFORMS: [&str; 9] = [
        "common", "linux", "osx", "windows", "android", "sunos", "freebsd", "openbsd", "netbsd",
    ];
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return None;
    }
    if let Some((p, c)) = s.split_once('/') {
        let matched = PLATFORMS.into_iter().find(|&pl| pl == p)?;
        let cmd = c.split_whitespace().collect::<Vec<_>>().join("-");
        return is_safe_slug(&cmd).then_some((Some(matched), cmd));
    }
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.is_empty() {
        return None;
    }
    let (plat, rest) = if parts.len() >= 2
        && let Some(p) = PLATFORMS.into_iter().find(|&pl| pl == parts[0])
    {
        (Some(p), &parts[1..])
    } else {
        (None, &parts[..])
    };
    let cmd = rest.join("-");
    is_safe_slug(&cmd).then_some((plat, cmd))
}

pub(crate) async fn run_tldr(ctx: SkillContext<'_>) -> Result<SkillOutcome> {
    let txt = ctx.text(&REGISTRY_TEXT);
    let Some((plat, cmd)) = parse_tldr_cmd(ctx.arg_or_ref()) else {
        return Err(ctx.usage(txt.tldr_syntax, "/x tldr tar"));
    };
    let single_plat;
    let candidates: &[&str] = match plat {
        Some(p) => {
            single_plat = [p];
            &single_plat
        }
        None => &["common", "linux", "osx"],
    };
    let encoded_cmd = percent_encode_component(&cmd);
    let futs = candidates.iter().map(|&p| {
        let url = format!("{TLDR_PAGES_BASE}/{p}/{encoded_cmd}.md");
        async move { ctx.get_bytes(&url, &[("User-Agent", APP_UA)]).await }
    });
    let results = futures_util::future::join_all(futs).await;
    let mut first_err = None;
    for res in results {
        match res {
            Ok(bytes) => return ctx.reply(String::from_utf8_lossy(&bytes).trim().to_string()),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
    }
    if let Some(err) = first_err {
        return Err(err);
    }
    Err(ctx.not_found(txt.tldr_not_found, &[("cmd", &cmd)]))
}

// ---------- HTTP Cat Fallback ----------

pub(crate) fn is_http_cat_code(msg: &str) -> bool {
    if msg.len() != 3 || !msg.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    matches!(
        msg.parse::<u16>(),
        Ok(
            100..=103
            | 200..=208
            | 214
            | 226
            | 300..=305
            | 307
            | 308
            | 400..=418
            | 420..=426
            | 428
            | 429
            | 431
            | 444
            | 450
            | 451
            | 497..=499
            | 500..=511
            | 521..=523
            | 525
            | 530
            | 599,
        )
    )
}

pub(crate) fn http_cat_url(code: &str) -> String {
    format!("https://http.cat/{code}.jpg")
}

#[cfg(test)]
mod tests {
    use super::{is_http_cat_code, npm_latest_url, parse_pkg_query, parse_tldr_cmd};

    #[test]
    fn http_cat_code_matches_valid_http_codes_only() {
        assert!(is_http_cat_code("200"));
        assert!(is_http_cat_code("404"));
        assert!(is_http_cat_code("418"));
        assert!(is_http_cat_code("503"));
        assert!(!is_http_cat_code("123"));
        assert!(!is_http_cat_code("666"));
        assert!(!is_http_cat_code("888"));
        assert!(!is_http_cat_code("999"));
        assert!(!is_http_cat_code("000"));
    }

    #[test]
    fn npm_scoped_package_url_keeps_slash_and_at() {
        assert_eq!(
            npm_latest_url("@types/node"),
            "https://registry.npmjs.org/@types/node/latest"
        );
        assert_eq!(
            npm_latest_url("react"),
            "https://registry.npmjs.org/react/latest"
        );
        assert!(parse_pkg_query("npm @types/node").is_some());
    }

    #[test]
    fn tldr_parses_multi_word_subcommands_and_platforms() {
        assert_eq!(
            parse_tldr_cmd("git commit"),
            Some((None, "git-commit".to_string()))
        );
        assert_eq!(
            parse_tldr_cmd("linux git commit"),
            Some((Some("linux"), "git-commit".to_string()))
        );
        assert_eq!(
            parse_tldr_cmd("osx/pbcopy"),
            Some((Some("osx"), "pbcopy".to_string()))
        );
        assert_eq!(parse_tldr_cmd("../etc"), None);
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn decodes_nullable_pypi_and_crates_metadata() {
        let pypi: super::PyPiResp = serde_json::from_str(
            r#"{"info":{"name":"demo","version":"1.0.0","summary":null,"license":null,"home_page":null,"package_url":"https://pypi.org/project/demo/"}}"#,
        )
        .unwrap();
        assert_eq!(pypi.info.name, "demo");
        assert_eq!(pypi.info.summary, "");
        assert_eq!(pypi.info.home_page, "");

        let krate: super::CrateResp = serde_json::from_str(
            r#"{"crate":{"name":"demo","max_stable_version":null,"newest_version":"0.1.0-alpha.1","description":null,"updated_at":"2026-12-01","homepage":null,"repository":null}}"#,
        )
        .unwrap();
        assert_eq!(krate.krate.name, "demo");
        assert_eq!(krate.krate.max_stable_version, "");
        assert_eq!(krate.krate.newest_version, "0.1.0-alpha.1");
    }
}
