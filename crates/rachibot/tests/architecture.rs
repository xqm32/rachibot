//! AST-based workspace architectural invariants enforced via `syn` (`[dev-dependencies]` only).
//!
//! Enforces non-DAG rules that Cargo crate boundaries alone cannot guarantee:
//! 1. No `allow`/`expect` (including `cfg_attr`) suppression of `clippy::string_slice` anywhere in `src/` or `tests/`.
//! 2. No `allow`/`expect` (including `cfg_attr`) suppression of `clippy::disallowed_methods` outside `infra/src/config.rs`.
//! 3. No `.trusted` field access or `trusted` struct destructuring inside `crates/skills/src/` (including inside macros).
//! 4. No untyped `"cmd:` / `"fcmd:` callback strings in `skills/src/` or `edge/src/` (including inside macros).
//! 5. No raw `.catch_unwind(...)` / `catch_unwind(...)` outside `infra/src/task.rs` (including single-segment calls and macros).
//! 6. No `Client::builder` / `ClientBuilder::new` outside `infra/src/http/mod.rs` (including inside macros).
//! 7. No hardcoded `"rachibot/1."` / `"rachibot/3."` User-Agent strings (including inside macros).
//! 8. `.env.example` parity for every `UPPER_SNAKE_CASE` env var (len >= 3, e.g. `CER`) queried in `infra/src/config.rs`.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use syn::ext::IdentExt;
use syn::parse::{ParseStream, Parser};
use syn::punctuated::Punctuated;
use syn::token::{Brace, Bracket, Paren};
use syn::visit::{self, Visit};
use syn::{
    Attribute, ExprField, ExprMethodCall, ExprPath, ImplItem, Item, Lit, LitStr, Macro, Member,
    Meta, PatStruct, Token, TraitItem, braced, bracketed, parenthesized,
};

const FORBIDDEN_SLICE_LINT: &str = "clippy::string_slice";
const FORBIDDEN_ENV_LINT: &str = "clippy::disallowed_methods";

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

fn is_test_only_cfg_meta(meta: &Meta) -> bool {
    match meta {
        Meta::Path(p) => p.is_ident("test"),
        Meta::NameValue(nv) if nv.path.is_ident("feature") => {
            matches!(&nv.value, syn::Expr::Lit(expr_lit) if matches!(&expr_lit.lit, Lit::Str(s) if s.value() == "test-support"))
        }
        Meta::List(list) if list.path.is_ident("all") => {
            let Ok(items) = list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            else {
                return false;
            };
            items.iter().any(is_test_only_cfg_meta)
        }
        Meta::List(list) if list.path.is_ident("any") => {
            let Ok(items) = list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            else {
                return false;
            };
            !items.is_empty() && items.iter().all(is_test_only_cfg_meta)
        }
        _ => false,
    }
}

fn is_cfg_test_attr(attr: &Attribute) -> bool {
    if !attr.path().is_ident("cfg") {
        return false;
    }
    attr.parse_args::<Meta>()
        .is_ok_and(|meta| is_test_only_cfg_meta(&meta))
}

fn has_cfg_test(attrs: &[Attribute]) -> bool {
    attrs.iter().any(is_cfg_test_attr)
}

fn meta_path_string(path: &syn::Path) -> String {
    path.segments
        .iter()
        .map(|s| s.ident.to_string())
        .collect::<Vec<_>>()
        .join("::")
}

fn meta_suppresses_lint(meta: &Meta, target_lint: &str) -> bool {
    let Meta::List(list) = meta else {
        return false;
    };
    if list.path.is_ident("allow") || list.path.is_ident("expect") {
        let Ok(items) = list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
        else {
            return false;
        };
        return items.iter().any(|item| match item {
            Meta::Path(p) => meta_path_string(p) == target_lint,
            _ => false,
        });
    }
    if list.path.is_ident("cfg_attr") {
        let Ok(items) = list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
        else {
            return false;
        };
        return items
            .iter()
            .skip(1)
            .any(|inner| meta_suppresses_lint(inner, target_lint));
    }
    false
}

fn attr_suppresses_lint(attr: &Attribute, target_lint: &str) -> bool {
    meta_suppresses_lint(&attr.meta, target_lint)
}

fn discover_test_only_files(all_files: &[PathBuf]) -> BTreeSet<PathBuf> {
    let mut test_only = BTreeSet::new();
    for file in all_files {
        let name = file.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if matches!(name, "testing.rs" | "test_support.rs" | "fuzz_tests.rs") {
            test_only.insert(file.clone());
            continue;
        }
        let Ok(text) = fs::read_to_string(file) else {
            continue;
        };
        let Ok(ast) = syn::parse_file(&text) else {
            continue;
        };
        let parent = file.parent().unwrap_or_else(|| Path::new("."));
        let stem = file.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let is_mod_root = matches!(name, "lib.rs" | "main.rs" | "mod.rs");
        let sub_dir = if is_mod_root {
            parent.to_path_buf()
        } else {
            parent.join(stem)
        };
        for item in &ast.items {
            if let Item::Mod(m) = item
                && m.content.is_none()
                && has_cfg_test(&m.attrs)
            {
                let mod_name = m.ident.to_string();
                let direct = sub_dir.join(format!("{mod_name}.rs"));
                let nested = sub_dir.join(&mod_name).join("mod.rs");
                if direct.is_file() {
                    test_only.insert(direct);
                }
                if nested.is_file() {
                    test_only.insert(nested);
                }
            }
        }
    }
    test_only
}

struct LintSuppressionChecker<'a> {
    rel: &'a str,
    violations: Vec<String>,
}

impl LintSuppressionChecker<'_> {
    fn check_attr(&mut self, attr: &Attribute) {
        if attr_suppresses_lint(attr, FORBIDDEN_SLICE_LINT) {
            self.violations.push(format!(
                "forbidden suppression of `{FORBIDDEN_SLICE_LINT}` in {}",
                self.rel
            ));
        }
        if self.rel != "infra/src/config.rs" && attr_suppresses_lint(attr, FORBIDDEN_ENV_LINT) {
            self.violations.push(format!(
                "forbidden suppression of `{FORBIDDEN_ENV_LINT}` outside infra/src/config.rs in {}",
                self.rel
            ));
        }
    }

    fn walk_macro_tokens(&mut self, input: ParseStream<'_>) -> syn::Result<()> {
        while !input.is_empty() {
            if input.peek(Token![#]) {
                let outer_fork = input.fork();
                if let Ok(attrs) = outer_fork.call(Attribute::parse_outer)
                    && !attrs.is_empty()
                {
                    for attr in &attrs {
                        self.check_attr(attr);
                    }
                    let _ = input.call(Attribute::parse_outer);
                    continue;
                }
                let inner_fork = input.fork();
                if let Ok(attrs) = inner_fork.call(Attribute::parse_inner)
                    && !attrs.is_empty()
                {
                    for attr in &attrs {
                        self.check_attr(attr);
                    }
                    let _ = input.call(Attribute::parse_inner);
                    continue;
                }
            }
            if input.peek(Paren) {
                let content;
                parenthesized!(content in input);
                self.walk_macro_tokens(&content)?;
            } else if input.peek(Bracket) {
                let content;
                bracketed!(content in input);
                self.walk_macro_tokens(&content)?;
            } else if input.peek(Brace) {
                let content;
                braced!(content in input);
                self.walk_macro_tokens(&content)?;
            } else {
                input.step(|cursor| {
                    cursor
                        .token_tree()
                        .map(|(_, next)| ((), next))
                        .ok_or_else(|| cursor.error("eof"))
                })?;
            }
        }
        Ok(())
    }
}

impl<'ast> Visit<'ast> for LintSuppressionChecker<'_> {
    fn visit_attribute(&mut self, attr: &'ast Attribute) {
        self.check_attr(attr);
        visit::visit_attribute(self, attr);
    }

    fn visit_macro(&mut self, node: &'ast Macro) {
        let _ = Parser::parse2(
            |input: ParseStream<'_>| self.walk_macro_tokens(input),
            node.tokens.clone(),
        );
        visit::visit_macro(self, node);
    }
}

struct ProdInvariantChecker<'a> {
    rel: &'a str,
    check_trusted: bool,
    check_untyped_callbacks: bool,
    check_catch_unwind: bool,
    check_client_builder: bool,
    collect_env_vars: bool,
    violations: Vec<String>,
    env_vars: BTreeSet<String>,
}

impl ProdInvariantChecker<'_> {
    fn push_violation(&mut self, msg: impl Into<String>) {
        self.violations
            .push(format!("{}: {}", self.rel, msg.into()));
    }

    fn check_str_lit(&mut self, val: &str) {
        if self.check_untyped_callbacks && (val.starts_with("cmd:") || val.starts_with("fcmd:")) {
            self.push_violation(format!("untyped callback command string `{val}`"));
        }
        if val.starts_with("rachibot/1.") || val.starts_with("rachibot/3.") {
            self.push_violation(format!("hardcoded User-Agent version `{val}`"));
        }
        if self.collect_env_vars && is_env_var_name(val) {
            self.env_vars.insert(val.to_string());
        }
    }

    fn walk_macro_tokens(&mut self, input: ParseStream<'_>) -> syn::Result<()> {
        let mut prev_ident: Option<String> = None;
        let mut prev_dot = false;
        let mut prev_colon2 = false;

        while !input.is_empty() {
            if input.peek(Paren) {
                let content;
                parenthesized!(content in input);
                self.walk_macro_tokens(&content)?;
                prev_ident = None;
                prev_dot = false;
                prev_colon2 = false;
            } else if input.peek(Bracket) {
                let content;
                bracketed!(content in input);
                self.walk_macro_tokens(&content)?;
                prev_ident = None;
                prev_dot = false;
                prev_colon2 = false;
            } else if input.peek(Brace) {
                let content;
                braced!(content in input);
                self.walk_macro_tokens(&content)?;
                prev_ident = None;
                prev_dot = false;
                prev_colon2 = false;
            } else if input.peek(LitStr) {
                let lit: LitStr = input.parse()?;
                self.check_str_lit(&lit.value());
                prev_ident = None;
                prev_dot = false;
                prev_colon2 = false;
            } else if input.peek(Token![::]) {
                let _: Token![::] = input.parse()?;
                prev_colon2 = true;
                prev_dot = false;
            } else if input.peek(Token![.]) && !input.peek(Token![..]) {
                let _: Token![.] = input.parse()?;
                prev_dot = true;
                prev_colon2 = false;
            } else if input.peek(syn::Ident::peek_any) {
                let ident = syn::Ident::parse_any(input)?;
                let raw = ident.to_string();
                let name = raw.strip_prefix("r#").unwrap_or(&raw);
                if self.check_trusted && prev_dot && name == "trusted" {
                    self.push_violation(
                        "trusted HTTP client `.trusted` access forbidden in skills (macro)",
                    );
                }
                if self.check_catch_unwind && name == "catch_unwind" {
                    if prev_dot {
                        self.push_violation(
                            "raw `.catch_unwind(...)` outside infra/src/task.rs (macro)",
                        );
                    } else if prev_colon2 && prev_ident.as_deref() != Some("task") {
                        self.push_violation(format!(
                            "raw `{}::catch_unwind` call outside infra/src/task.rs (macro)",
                            prev_ident.as_deref().unwrap_or("")
                        ));
                    } else if !prev_dot
                        && !prev_colon2
                        && (input.peek(Paren) || input.peek(Token![::]))
                    {
                        self.push_violation(
                            "raw `catch_unwind` call outside infra/src/task.rs (macro)",
                        );
                    }
                }
                if self.check_client_builder
                    && prev_colon2
                    && matches!(
                        (prev_ident.as_deref(), name),
                        (Some("Client"), "builder") | (Some("ClientBuilder"), "new")
                    )
                {
                    self.push_violation(format!(
                        "`{}::{name}` outside infra/src/http/mod.rs (macro)",
                        prev_ident.as_deref().unwrap_or("")
                    ));
                }
                prev_ident = Some(name.to_string());
                prev_dot = false;
                prev_colon2 = false;
            } else {
                input.step(|cursor| {
                    cursor
                        .token_tree()
                        .map(|(_, next)| ((), next))
                        .ok_or_else(|| cursor.error("eof"))
                })?;
                prev_ident = None;
                prev_dot = false;
                prev_colon2 = false;
            }
        }
        Ok(())
    }
}

fn item_attrs(item: &Item) -> &[Attribute] {
    match item {
        Item::Const(i) => &i.attrs,
        Item::Enum(i) => &i.attrs,
        Item::ExternCrate(i) => &i.attrs,
        Item::Fn(i) => &i.attrs,
        Item::ForeignMod(i) => &i.attrs,
        Item::Impl(i) => &i.attrs,
        Item::Macro(i) => &i.attrs,
        Item::Mod(i) => &i.attrs,
        Item::Static(i) => &i.attrs,
        Item::Struct(i) => &i.attrs,
        Item::Trait(i) => &i.attrs,
        Item::TraitAlias(i) => &i.attrs,
        Item::Type(i) => &i.attrs,
        Item::Union(i) => &i.attrs,
        Item::Use(i) => &i.attrs,
        _ => &[],
    }
}

fn impl_item_attrs(item: &ImplItem) -> &[Attribute] {
    match item {
        ImplItem::Const(i) => &i.attrs,
        ImplItem::Fn(i) => &i.attrs,
        ImplItem::Type(i) => &i.attrs,
        ImplItem::Macro(i) => &i.attrs,
        _ => &[],
    }
}

fn trait_item_attrs(item: &TraitItem) -> &[Attribute] {
    match item {
        TraitItem::Const(i) => &i.attrs,
        TraitItem::Fn(i) => &i.attrs,
        TraitItem::Type(i) => &i.attrs,
        TraitItem::Macro(i) => &i.attrs,
        _ => &[],
    }
}

impl<'ast> Visit<'ast> for ProdInvariantChecker<'_> {
    fn visit_item(&mut self, node: &'ast Item) {
        if has_cfg_test(item_attrs(node)) {
            return;
        }
        visit::visit_item(self, node);
    }

    fn visit_impl_item(&mut self, node: &'ast ImplItem) {
        if has_cfg_test(impl_item_attrs(node)) {
            return;
        }
        visit::visit_impl_item(self, node);
    }

    fn visit_trait_item(&mut self, node: &'ast TraitItem) {
        if has_cfg_test(trait_item_attrs(node)) {
            return;
        }
        visit::visit_trait_item(self, node);
    }

    fn visit_expr_field(&mut self, node: &'ast ExprField) {
        if self.check_trusted
            && let Member::Named(ident) = &node.member
            && ident == "trusted"
        {
            self.push_violation("trusted HTTP client `.trusted` access forbidden in skills");
        }
        visit::visit_expr_field(self, node);
    }

    fn visit_pat_struct(&mut self, node: &'ast PatStruct) {
        if self.check_trusted
            && node
                .fields
                .iter()
                .any(|f| matches!(&f.member, Member::Named(ident) if ident == "trusted"))
        {
            self.push_violation("trusted HTTP client `trusted` destructuring forbidden in skills");
        }
        visit::visit_pat_struct(self, node);
    }

    fn visit_expr_method_call(&mut self, node: &'ast ExprMethodCall) {
        if self.check_catch_unwind && node.method == "catch_unwind" {
            self.push_violation("raw `.catch_unwind(...)` outside infra/src/task.rs");
        }
        visit::visit_expr_method_call(self, node);
    }

    fn visit_expr_path(&mut self, node: &'ast ExprPath) {
        let segs: Vec<String> = node
            .path
            .segments
            .iter()
            .map(|s| s.ident.to_string())
            .collect();
        if self.check_catch_unwind
            && segs.last().is_some_and(|s| s == "catch_unwind")
            && (segs.len() == 1 || segs[segs.len() - 2] != "task")
        {
            self.push_violation(format!(
                "raw `{}` call outside infra/src/task.rs",
                segs.join("::")
            ));
        }
        if self.check_client_builder && segs.len() >= 2 {
            let pair = (segs[segs.len() - 2].as_str(), segs[segs.len() - 1].as_str());
            if matches!(pair, ("Client", "builder") | ("ClientBuilder", "new")) {
                self.push_violation(format!(
                    "`{}` outside infra/src/http/mod.rs",
                    segs.join("::")
                ));
            }
        }
        visit::visit_expr_path(self, node);
    }

    fn visit_lit(&mut self, node: &'ast Lit) {
        if let Lit::Str(lit) = node {
            self.check_str_lit(&lit.value());
        }
        visit::visit_lit(self, node);
    }

    fn visit_macro(&mut self, node: &'ast Macro) {
        let _ = Parser::parse2(
            |input: ParseStream<'_>| self.walk_macro_tokens(input),
            node.tokens.clone(),
        );
        visit::visit_macro(self, node);
    }
}

fn is_env_var_name(lit: &str) -> bool {
    lit.len() >= 3
        && !lit.ends_with('_')
        && lit.bytes().next().is_some_and(|b| b.is_ascii_uppercase())
        && lit
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        && !matches!(lit, "CARGO_PKG_VERSION" | "TRUE")
}

fn check_source(rel: &str, src: &str, skip_prod: bool) -> (Vec<String>, BTreeSet<String>) {
    let ast = syn::parse_file(src).unwrap_or_else(|e| panic!("failed to parse {rel}: {e}"));
    let mut lint_checker = LintSuppressionChecker {
        rel,
        violations: Vec::new(),
    };
    lint_checker.visit_file(&ast);

    let mut violations = lint_checker.violations;
    if skip_prod {
        return (violations, BTreeSet::new());
    }
    let mut prod_checker = ProdInvariantChecker {
        rel,
        check_trusted: rel.starts_with("skills/src/"),
        check_untyped_callbacks: rel.starts_with("skills/src/") || rel.starts_with("edge/src/"),
        check_catch_unwind: rel != "infra/src/task.rs",
        check_client_builder: rel != "infra/src/http/mod.rs",
        collect_env_vars: rel == "infra/src/config.rs",
        violations: Vec::new(),
        env_vars: BTreeSet::new(),
    };
    prod_checker.visit_file(&ast);
    violations.extend(prod_checker.violations);
    (violations, prod_checker.env_vars)
}

#[test]
fn workspace_non_dag_invariants_hold() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let crates_dir = manifest_dir.parent().unwrap();
    let repo_root = crates_dir.parent().unwrap();

    let mut src_files = Vec::new();
    let mut test_files = Vec::new();
    for entry in fs::read_dir(crates_dir).unwrap().flatten() {
        let src_dir = entry.path().join("src");
        if src_dir.is_dir() {
            collect_rs_files(&src_dir, &mut src_files);
        }
        let tests_dir = entry.path().join("tests");
        if tests_dir.is_dir() {
            collect_rs_files(&tests_dir, &mut test_files);
        }
    }
    let test_only_files = discover_test_only_files(&src_files);

    let mut all_violations = Vec::new();
    let mut env_vars = BTreeSet::new();

    for file in &src_files {
        let text = fs::read_to_string(file).unwrap();
        let rel = file
            .strip_prefix(crates_dir)
            .unwrap_or(file)
            .to_string_lossy()
            .replace('\\', "/");
        let (v, vars) = check_source(&rel, &text, test_only_files.contains(file));
        all_violations.extend(v);
        env_vars.extend(vars);
    }
    for file in &test_files {
        let text = fs::read_to_string(file).unwrap();
        let rel = file
            .strip_prefix(crates_dir)
            .unwrap_or(file)
            .to_string_lossy()
            .replace('\\', "/");
        let (v, _) = check_source(&rel, &text, true);
        all_violations.extend(v);
    }

    assert!(
        all_violations.is_empty(),
        "architecture invariant violations:\n{}",
        all_violations.join("\n")
    );
    assert!(
        env_vars.contains("CER"),
        "expected 3-char env var CER to be discovered in config.rs"
    );

    let env_example = fs::read_to_string(repo_root.join(".env.example")).unwrap();
    for prefix in ["S3_", "LOGS_S3_"] {
        for suffix in [
            "ACCESS_KEY_ID",
            "SECRET_ACCESS_KEY",
            "BUCKET",
            "ENDPOINT",
            "REGION",
            "FORCE_PATH_STYLE",
        ] {
            env_vars.insert(format!("{prefix}{suffix}"));
        }
    }
    for var in env_vars {
        let needle = format!("{var}=");
        assert!(
            env_example.contains(&needle),
            "env var `{var}` queried in crates/infra/src/config.rs is missing `{needle}` in .env.example"
        );
    }
}

#[test]
fn syn_checker_catches_macros_cfg_attr_cer_and_respects_cfg_test_boolean_logic() {
    let multiline_trusted = r"
pub fn bad(ctx: &Ctx) {
    let _c = &ctx
        .rt
        .http
        .trusted;
    let HttpClients { trusted, .. } = &ctx.rt.http;
    let _ = trusted;
}
";
    let (v, _) = check_source("skills/src/bad.rs", multiline_trusted, false);
    assert_eq!(v.len(), 2, "expected .trusted + destructure, got: {v:?}");

    let macro_bypasses = r#"
pub async fn bad(ctx: &Ctx, x: &str) {
    let _a = format!("cmd:{x}");
    let _b = vec![ActionButton { data: "fcmd:1".into() }];
    tokio::select! {
        r = ctx.rt.http.trusted.get(x).send() => { let _ = r; }
    }
}
"#;
    let (vm, _) = check_source("skills/src/mac.rs", macro_bypasses, false);
    assert!(
        vm.iter().any(|m| m.contains("cmd:")),
        "expected format! cmd: violation, got: {vm:?}"
    );
    assert!(
        vm.iter().any(|m| m.contains("fcmd:")),
        "expected vec! fcmd: violation, got: {vm:?}"
    );
    assert!(
        vm.iter().any(|m| m.contains(".trusted")),
        "expected select! .trusted violation, got: {vm:?}"
    );

    let safe_with_tests = r#"
pub struct S;
impl S {
    pub fn ok() -> &'static str { "safe" }

    #[cfg(test)]
    pub fn test_helper(ctx: &Ctx) {
        let _c = &ctx.rt.http.trusted;
        let _s = "cmd:legacy";
    }
}

#[cfg(test)]
mod tests {
    pub fn helper(ctx: &Ctx) {
        let _c = &ctx.rt.http.trusted;
        let _s = "cmd:legacy";
    }
}
"#;
    let (v2, _) = check_source("skills/src/ok.rs", safe_with_tests, false);
    assert!(v2.is_empty(), "expected #[cfg(test)] skipped, got: {v2:?}");

    let cfg_bool = r#"
#[cfg(any(unix, test))]
pub fn compiled_on_unix(ctx: &Ctx) {
    let _ = &ctx.rt.http.trusted;
}

#[cfg(all(target_os = "linux", test))]
pub fn test_only_linux(ctx: &Ctx) {
    let _ = &ctx.rt.http.trusted;
}
"#;
    let (vb, _) = check_source("skills/src/bool.rs", cfg_bool, false);
    assert_eq!(
        vb.len(),
        1,
        "only any(unix, test) should be flagged, got: {vb:?}"
    );

    let bad_lint = r#"
#[allow(clippy::string_slice, reason = "nope")]
pub fn bad_slice(s: &str) -> &str { s }

#[cfg_attr(all(), expect(clippy::string_slice, reason = "nope"))]
pub fn bad_cfg_attr(s: &str) -> &str { s }

#[cfg(test)]
#[expect(clippy::disallowed_methods, reason = "nope")]
fn bad_env() {}
"#;
    let (v3, _) = check_source("core/src/x.rs", bad_lint, false);
    assert_eq!(v3.len(), 3, "expected 3 lint violations, got: {v3:?}");

    let single_seg_catch = r"
use std::panic::catch_unwind;
pub fn bad() {
    let _ = catch_unwind(|| 1);
}
";
    let (vc, _) = check_source("core/src/c.rs", single_seg_catch, false);
    assert_eq!(
        vc.len(),
        1,
        "expected single-segment catch_unwind violation, got: {vc:?}"
    );

    assert!(is_env_var_name("CER"));
    assert!(!is_env_var_name("S3_"));
}
