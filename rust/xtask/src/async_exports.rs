//! `cargo xtask check-async-exports`: fails when an async UniFFI export can poll Tokio-dependent
//! work with no Tokio runtime
//!
//! Without `async_runtime = "tokio"`, Swift or Kotlin polls an exported future on a thread that
//! has no Tokio runtime, so reqwest, Tokio timers, `FutureTimeoutExt` or backon retries in it
//! panic with "there is no reactor running". An export passes when it sets `async_runtime`, when
//! every `.await` in its body awaits a `cove_tokio::task::spawn` or `spawn_blocking`, or a
//! `cove_tokio::unblock::run_blocking`, given an async block or closure, or another export of the
//! same impl that passes, or when a `// runtime-free: <why>` comment sits right above it
//!
//! It reads source, not types: hop paths count only when written in full or imported by a `use`
//! of the same file, a join handle awaited through a variable doesn't count, and `select!`,
//! `join!` or any macro holding `.await` outside an async block counts as polling in place

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
};

use clap::Args;
use color_eyre::{
    eyre::{bail, Context},
    Result,
};
use syn::{
    punctuated::Punctuated,
    spanned::Spanned,
    visit::{self, Visit},
    Attribute, Block, Expr, ImplItem, Item, ItemUse, Meta, Signature, Token, UseTree,
};

use crate::common::print_success;

const MARKER: &str = "// runtime-free:";

/// Calls whose awaited handle runs their async block or closure on the app runtime
const RUNTIME_HOPS: [&[&str]; 3] = [
    &["cove_tokio", "task", "spawn"],
    &["cove_tokio", "task", "spawn_blocking"],
    &["cove_tokio", "unblock", "run_blocking"],
];

/// Macros that poll futures where they are written
const POLLING_MACROS: [&str; 3] = ["select", "join", "try_join"];

#[derive(Debug, Args)]
pub struct CheckAsyncExports {}

pub fn run(_args: CheckAsyncExports) -> Result<()> {
    let rust_dir = Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("xtask is in rust/xtask");
    let mut failures = Vec::new();
    let mut dirs = vec![rust_dir.join("src"), rust_dir.join("crates")];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
            let path = entry?.path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }

            if path.extension().is_none_or(|extension| extension != "rs") {
                continue;
            }

            let source = fs::read_to_string(&path)?;
            let relative = path.strip_prefix(rust_dir).unwrap_or(&path).display().to_string();
            let unchecked = unchecked_exports(&source)
                .with_context(|| format!("parsing {}", path.display()))?;

            failures.extend(
                unchecked.iter().map(|(line, name)| format!("rust/{relative}:{line} {name}")),
            );
        }
    }

    if !failures.is_empty() {
        failures.sort();
        eprintln!("{}", failures.join("\n"));
        bail!(
            "{} async UniFFI export(s) poll Tokio-dependent work with no Tokio runtime; add \
             async_runtime = \"tokio\" to the export, or add `{MARKER} <why>` above the fn when \
             nothing it awaits needs Tokio (see ARCHITECTURE.md, Async runtime)",
            failures.len()
        );
    }

    print_success("Every async UniFFI export has a Tokio runtime or says why it needn't");
    Ok(())
}

/// The line and name of each async export in `source` that can poll Tokio-dependent work with
/// no runtime and has no marker
fn unchecked_exports(source: &str) -> syn::Result<Vec<(usize, String)>> {
    let file = syn::parse_file(source)?;
    let mut imports = Imports::default();
    imports.visit_file(&file);

    let mut visitor = AsyncExports { imports: &imports, groups: Vec::new() };
    visitor.visit_file(&file);

    let lines: Vec<&str> = source.lines().collect();
    let mut unchecked = Vec::new();
    for group in visitor.groups {
        // an export that awaits a sibling passes once that sibling does, so settle the group
        let mut passing: HashSet<&str> = HashSet::new();
        loop {
            let before = passing.len();
            for export in &group {
                let passes = has_marker(&lines, export.line)
                    || (!export.polls_in_place
                        && export.self_calls.iter().all(|name| passing.contains(name.as_str())));

                if passes {
                    passing.insert(&export.name);
                }
            }

            if passing.len() == before {
                break;
            }
        }

        unchecked.extend(
            group
                .iter()
                .filter(|export| !passing.contains(export.name.as_str()))
                .map(|export| (export.line, export.name.clone())),
        );
    }

    Ok(unchecked)
}

/// The full path behind each name a file's `use` items bring in
#[derive(Default)]
struct Imports(HashMap<String, Vec<String>>);

impl Imports {
    fn add(&mut self, mut prefix: Vec<String>, tree: &UseTree) {
        match tree {
            UseTree::Path(path) => {
                prefix.push(path.ident.to_string());
                self.add(prefix, &path.tree);
            }

            UseTree::Name(name) if name.ident == "self" => {
                if let Some(last) = prefix.last().cloned() {
                    self.0.insert(last, prefix);
                }
            }

            UseTree::Name(name) => {
                prefix.push(name.ident.to_string());
                self.0.insert(name.ident.to_string(), prefix);
            }

            UseTree::Rename(rename) => {
                prefix.push(rename.ident.to_string());
                self.0.insert(rename.rename.to_string(), prefix);
            }

            UseTree::Group(group) => {
                for tree in &group.items {
                    self.add(prefix.clone(), tree);
                }
            }

            UseTree::Glob(_) => {}
        }
    }

    /// The path with its first segment replaced by what that name was imported as
    fn resolve(&self, segments: &[String]) -> Vec<String> {
        let Some((first, rest)) = segments.split_first() else {
            return Vec::new();
        };

        match self.0.get(first) {
            Some(full) => full.iter().chain(rest).cloned().collect(),
            None => segments.to_vec(),
        }
    }
}

impl Visit<'_> for Imports {
    fn visit_item_use(&mut self, item: &ItemUse) {
        self.add(Vec::new(), &item.tree);
    }
}

struct AsyncExport {
    /// The 1-based line of the `fn` signature
    line: usize,
    name: String,
    /// Whether it awaits something other than a runtime hop or a `self` method, or polls
    /// through a macro
    polls_in_place: bool,
    /// The `self` methods it awaits
    self_calls: Vec<String>,
}

/// Async fns that UniFFI exports without `async_runtime`, grouped by the impl block or free fn
/// that exports them
struct AsyncExports<'a> {
    imports: &'a Imports,
    groups: Vec<Vec<AsyncExport>>,
}

impl AsyncExports<'_> {
    fn export(&self, sig: &Signature, block: &Block) -> Option<AsyncExport> {
        sig.asyncness?;

        let mut awaits =
            Awaits { imports: self.imports, polls_in_place: false, self_calls: Vec::new() };
        awaits.visit_block(block);

        Some(AsyncExport {
            line: sig.fn_token.span().start().line,
            name: sig.ident.to_string(),
            polls_in_place: awaits.polls_in_place,
            self_calls: awaits.self_calls,
        })
    }
}

impl Visit<'_> for AsyncExports<'_> {
    fn visit_item(&mut self, item: &Item) {
        match item {
            Item::Fn(function) if foreign_polled(&function.attrs) => {
                let group = self.export(&function.sig, &function.block).into_iter().collect();
                self.groups.push(group);
            }

            Item::Impl(implementation) if foreign_polled(&implementation.attrs) => {
                let group = implementation
                    .items
                    .iter()
                    .filter_map(|item| match item {
                        ImplItem::Fn(method) => self.export(&method.sig, &method.block),
                        _ => None,
                    })
                    .collect();

                self.groups.push(group);
            }

            _ => {}
        }

        visit::visit_item(self, item);
    }
}

/// Whether the attributes export to UniFFI without `async_runtime`, so Swift or Kotlin polls
/// with no Tokio runtime
fn foreign_polled(attrs: &[Attribute]) -> bool {
    attrs.iter().filter_map(|attr| export_without_runtime(&attr.meta)).any(|polled| polled)
}

/// For a `uniffi::export`, directly or under `cfg_attr`, whether it leaves out `async_runtime`
fn export_without_runtime(meta: &Meta) -> Option<bool> {
    let path = meta.path();
    if path.is_ident("cfg_attr") {
        let Meta::List(list) = meta else {
            return None;
        };

        let nested = list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated).ok()?;

        // the first argument is the condition
        return nested.iter().skip(1).find_map(export_without_runtime);
    }

    let is_export = path.segments.len() == 2
        && path.segments[0].ident == "uniffi"
        && path.segments[1].ident == "export";

    if !is_export {
        return None;
    }

    let Meta::List(list) = meta else {
        return Some(true);
    };

    // an argument list this can't read counts as leaving the runtime out, so it is checked
    let has_runtime = list
        .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
        .is_ok_and(|args| args.iter().any(|arg| arg.path().is_ident("async_runtime")));

    Some(!has_runtime)
}

/// What a body awaits outside closures and async blocks, which only run where something else
/// polls them, such as inside a spawned task
struct Awaits<'a> {
    imports: &'a Imports,
    polls_in_place: bool,
    self_calls: Vec<String>,
}

impl Awaits<'_> {
    /// Whether `expr` is a hop onto the app runtime given an async block or closure, so the
    /// work, including any future it builds, starts there
    fn is_runtime_hop(&self, expr: &Expr) -> bool {
        match expr {
            Expr::Paren(paren) => self.is_runtime_hop(&paren.expr),
            Expr::Call(call) => {
                let Expr::Path(path) = call.func.as_ref() else {
                    return false;
                };

                let segments: Vec<String> =
                    path.path.segments.iter().map(|segment| segment.ident.to_string()).collect();
                let resolved = self.imports.resolve(&segments);

                let is_hop = RUNTIME_HOPS.iter().any(|hop| resolved == *hop);
                let runs_there = call.args.len() == 1
                    && matches!(call.args[0], Expr::Async(_) | Expr::Closure(_));

                is_hop && runs_there
            }

            _ => false,
        }
    }
}

impl Visit<'_> for Awaits<'_> {
    fn visit_expr_await(&mut self, await_expr: &syn::ExprAwait) {
        if let Some(name) = self_method(&await_expr.base) {
            self.self_calls.push(name);
        } else if !self.is_runtime_hop(&await_expr.base) {
            self.polls_in_place = true;
        }

        visit::visit_expr_await(self, await_expr);
    }

    fn visit_macro(&mut self, mac: &syn::Macro) {
        let polling = mac
            .path
            .segments
            .last()
            .is_some_and(|segment| POLLING_MACROS.iter().any(|name| segment.ident == name));

        // syn leaves macro bodies as tokens, so an `.await` inside one is found by text
        let awaits = mac.tokens.to_string().contains(". await");
        if polling || awaits {
            self.polls_in_place = true;
        }
    }

    fn visit_expr_async(&mut self, _: &syn::ExprAsync) {}

    fn visit_expr_closure(&mut self, _: &syn::ExprClosure) {}
}

/// The method name when `expr` is `self.method(..)`
fn self_method(expr: &Expr) -> Option<String> {
    let Expr::MethodCall(call) = expr else {
        return None;
    };

    let Expr::Path(receiver) = call.receiver.as_ref() else {
        return None;
    };

    receiver.path.is_ident("self").then(|| call.method.to_string())
}

/// Whether the comment, doc and attribute lines right above the `fn` line hold the marker with
/// a reason
fn has_marker(lines: &[&str], fn_line: usize) -> bool {
    lines[..fn_line.saturating_sub(1)]
        .iter()
        .rev()
        .map(|line| line.trim())
        .take_while(|line| line.starts_with("//") || line.starts_with("#["))
        .any(|line| line.strip_prefix(MARKER).is_some_and(|reason| !reason.trim().is_empty()))
}

#[cfg(test)]
mod tests {
    use super::unchecked_exports;

    #[test]
    fn flags_async_exports_polled_with_no_runtime() {
        let source = r#"
use cove_tokio::task;
use crate::local::runner;

#[uniffi::export]
impl Manager {
    pub async fn fetch(&self) -> String {
        reqwest_get().await
    }

    pub async fn hops(&self) -> Result<String, Error> {
        let me = self.clone();
        cove_tokio::task::spawn(async move { me.fetch_inner().await })
            .await
            .map_err(Error::from)?
    }

    pub async fn hops_through_import(&self) -> String {
        let fiat = task::spawn(async move { price().await }).await.unwrap();
        format(fiat)
    }

    pub async fn hops_off_blocking(&self) -> String {
        cove_tokio::unblock::run_blocking(move || read_file()).await
    }

    pub async fn lookalike_hop(&self) -> String {
        runner::spawn(async move { price().await }).await.unwrap()
    }

    pub async fn timer_built_before_hop(&self) {
        cove_tokio::task::spawn(tokio::time::sleep(DELAY)).await.unwrap();
    }

    pub async fn awaits_before_hop(&self) -> String {
        warm_up().await;
        cove_tokio::task::spawn(async { work().await }).await.unwrap()
    }

    pub async fn polls_in_select(&self) {
        tokio::select! {
            _ = first() => {}
            _ = second() => {}
        }
    }

    pub async fn awaits_in_macro(&self) {
        log_result!(fetch().await);
    }

    /// Reads a value
    // runtime-free: only reads a lock-free cache
    pub async fn cached(&self) -> String {
        self.cache.read().await
    }

    // runtime-free:
    pub async fn empty_reason(&self) {
        self.load().await;
    }

    pub async fn calls_passing_sibling(&self) -> String {
        format(self.hops().await)
    }

    pub async fn calls_failing_sibling(&self) -> String {
        self.fetch().await
    }

    pub async fn calls_private_helper(&self) -> String {
        self.fetch_inner().await
    }

    pub fn sync_is_fine(&self) {}
}

#[uniffi::export(async_runtime = "tokio")]
impl OnRuntime {
    pub async fn on_compat(&self) {
        reqwest_get().await;
    }
}

#[uniffi::export(name = "fetch_async_runtime")]
pub async fn renamed() {
    reqwest_get().await;
}

#[cfg_attr(feature = "ffi", uniffi::export)]
pub async fn conditional() {
    reqwest_get().await;
}

#[cfg_attr(feature = "ffi", uniffi::export(async_runtime = "tokio"))]
pub async fn conditional_on_runtime() {
    reqwest_get().await;
}

#[uniffi::export]
pub async fn free_fn() {
    tokio::time::sleep(DURATION).await;
}

impl NotExported {
    pub async fn private(&self) {
        reqwest_get().await;
    }
}
"#;

        let mut unchecked: Vec<String> =
            unchecked_exports(source).unwrap().into_iter().map(|(_, name)| name).collect();
        unchecked.sort();

        assert_eq!(
            unchecked,
            [
                "awaits_before_hop",
                "awaits_in_macro",
                "calls_failing_sibling",
                "calls_private_helper",
                "conditional",
                "empty_reason",
                "fetch",
                "free_fn",
                "lookalike_hop",
                "polls_in_select",
                "renamed",
                "timer_built_before_hop",
            ]
        );
    }
}
