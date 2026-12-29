//! AST-based workspace architectural invariants enforced via `syn` (`[dev-dependencies]` only).
//!
//! Enforces non-DAG rules that Cargo crate boundaries alone cannot guarantee:
//! 1. No `allow`/`expect` suppression of `clippy::string_slice` anywhere in production or tests.
//! 2. No `allow`/`expect` suppression of `clippy::disallowed_methods` outside `infra/src/config.rs`.
//! 3. No `.trusted` field access inside `crates/skills/src/` (even across line breaks or aliases).
//! 4. No untyped `"cmd:` / `"fcmd:` callback strings in `skills/src/` or `edge/src/`.
//! 5. No raw `.catch_unwind(...)` / `catch_unwind(...)` outside `infra/src/task.rs`.
//! 6. No `Client::builder` / `ClientBuilder::new` outside `infra/src/http/mod.rs`.
//! 7. No hardcoded `"rachibot/1."` / `"rachibot/3."` User-Agent strings.
//! 8. `.env.example` parity for every `UPPER_SNAKE_CASE` env var queried in `infra/src/config.rs`.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use syn::visit::{self, Visit};
use syn::{Attribute, ExprField, ExprMethodCall, ExprPath, Item, Lit, Member, Meta};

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

fn is_cfg_test_attr(attr: &Attribute) -> bool {
    if !attr.path().is_ident("cfg") {
        return false;
    }
    let mut found = false;
    let _ = attr.parse_nested_meta(|meta| {
        if meta.path.is_ident("test") {
            found = true;
        } else if meta.path.is_ident("feature") {
            let value = meta.value()?;
            let lit: syn::LitStr = value.parse()?;
            if lit.value() == "test-support" {
                found = true;
            }
        } else if meta.path.is_ident("any") || meta.path.is_ident("all") {
            let _ = meta.parse_nested_meta(|inner| {
                if inner.path.is_ident("test") {
                    found = true;
                } else if inner.path.is_ident("feature") {
                    let value = inner.value()?;
                    let lit: syn::LitStr = value.parse()?;
                    if lit.value() == "test-support" {
                        found = true;
                    }
                }
                Ok(())
            });
        }
        Ok(())
    });
    found
}

fn has_cfg_test(attrs: &[Attribute]) -> bool {
    attrs.iter().any(is_cfg_test_attr)
}

fn attr_suppresses_lint(attr: &Attribute, target_lint: &str) -> bool {
    let path = attr.path();
    let is_allow_or_expect = path.is_ident("allow") || path.is_ident("expect");
    if !is_allow_or_expect {
        return false;
    }
    let Meta::List(list) = &attr.meta else {
        return false;
    };
    let mut matched = false;
    let _ = list.parse_nested_meta(|meta| {
        if meta.path.is_ident("reason") {
            let _ = meta.value()?.parse::<syn::LitStr>();
            return Ok(());
        }
        let segs: Vec<String> = meta
            .path
            .segments
            .iter()
            .map(|s| s.ident.to_string())
            .collect();
        let full = segs.join("::");
        if full == target_lint {
            matched = true;
        }
        Ok(())
    });
    matched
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

impl<'ast> Visit<'ast> for LintSuppressionChecker<'_> {
    fn visit_attribute(&mut self, attr: &'ast Attribute) {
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
        visit::visit_attribute(self, attr);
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
}

impl<'ast> Visit<'ast> for ProdInvariantChecker<'_> {
    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        if has_cfg_test(&node.attrs) {
            return;
        }
        visit::visit_item_mod(self, node);
    }

    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        if has_cfg_test(&node.attrs) {
            return;
        }
        visit::visit_item_fn(self, node);
    }

    fn visit_item_struct(&mut self, node: &'ast syn::ItemStruct) {
        if has_cfg_test(&node.attrs) {
            return;
        }
        visit::visit_item_struct(self, node);
    }

    fn visit_item_enum(&mut self, node: &'ast syn::ItemEnum) {
        if has_cfg_test(&node.attrs) {
            return;
        }
        visit::visit_item_enum(self, node);
    }

    fn visit_item_impl(&mut self, node: &'ast syn::ItemImpl) {
        if has_cfg_test(&node.attrs) {
            return;
        }
        visit::visit_item_impl(self, node);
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
            && segs.len() >= 2
            && segs[segs.len() - 2] != "task"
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
            let val = lit.value();
            if self.check_untyped_callbacks && (val.starts_with("cmd:") || val.starts_with("fcmd:"))
            {
                self.push_violation(format!("untyped callback command string `{val}`"));
            }
            if val.starts_with("rachibot/1.") || val.starts_with("rachibot/3.") {
                self.push_violation(format!("hardcoded User-Agent version `{val}`"));
            }
            if self.collect_env_vars && is_env_var_name(&val) {
                self.env_vars.insert(val);
            }
        }
        visit::visit_lit(self, node);
    }
}

fn is_env_var_name(lit: &str) -> bool {
    lit.len() >= 4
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

    let mut all_files = Vec::new();
    for entry in fs::read_dir(crates_dir).unwrap().flatten() {
        let src_dir = entry.path().join("src");
        if src_dir.is_dir() {
            collect_rs_files(&src_dir, &mut all_files);
        }
    }
    let test_only_files = discover_test_only_files(&all_files);

    let mut all_violations = Vec::new();
    let mut env_vars = BTreeSet::new();

    for file in &all_files {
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

    assert!(
        all_violations.is_empty(),
        "architecture invariant violations:\n{}",
        all_violations.join("\n")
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
fn syn_checker_catches_multiline_trusted_and_lint_suppressions_and_skips_cfg_test() {
    let multiline_trusted = r"
pub fn bad(ctx: &Ctx) {
    let _c = &ctx
        .rt
        .http
        .trusted;
}
";
    let (v, _) = check_source("skills/src/bad.rs", multiline_trusted, false);
    assert!(
        v.iter().any(|m| m.contains(".trusted")),
        "expected multiline .trusted violation, got: {v:?}"
    );

    let safe_with_tests = r#"
pub fn ok() -> &'static str { "safe" }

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

    let bad_lint = r#"
#[allow(clippy::string_slice, reason = "nope")]
pub fn bad_slice(s: &str) -> &str { s }

#[cfg(test)]
#[expect(clippy::disallowed_methods, reason = "nope")]
fn bad_env() {}
"#;
    let (v3, _) = check_source("core/src/x.rs", bad_lint, false);
    assert_eq!(v3.len(), 2, "expected 2 lint violations, got: {v3:?}");
}
