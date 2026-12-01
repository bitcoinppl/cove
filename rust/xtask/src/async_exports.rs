//! `cargo xtask check-async-exports`: fails when an async UniFFI export can poll Tokio-dependent
//! work on the foreign executor
//!
//! Without `async_runtime = "tokio"`, Swift or Kotlin polls an exported future on a thread that
//! has no Tokio runtime, so reqwest, Tokio timers, `FutureTimeoutExt` or backon retries in it
//! panic with "there is no reactor running". Each such export must await only work handed to the
//! app runtime (`cove_tokio::task::{run, spawn, spawn_blocking}` or
//! `cove_tokio::unblock::run_blocking`) or another export of the same impl that passes, or say
//! why it is safe with a `// runtime-free: <why>` comment right above it

use std::{collections::HashSet, fs, path::Path};

use clap::Args;
use color_eyre::{
    eyre::{bail, Context},
    Result,
};
use syn::{
    spanned::Spanned,
    visit::{self, Visit},
    Attribute, Block, Expr, ImplItem, Item, Meta, Signature,
};

use crate::common::print_success;

const MARKER: &str = "// runtime-free:";

/// Calls whose awaited handle runs the work on the app runtime, as path suffixes. Clippy rejects
/// `tokio::task::spawn` and `spawn_blocking`, so a `task::spawn` path is `cove_tokio`'s
const RUNTIME_HOPS: [[&str; 2]; 4] =
    [["task", "run"], ["task", "spawn"], ["task", "spawn_blocking"], ["unblock", "run_blocking"]];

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
            "{} async UniFFI export(s) without async_runtime await work on the foreign executor; \
             run it with cove_tokio::task::run(..), or add `{MARKER} <why>` above the fn when \
             nothing it awaits needs Tokio (see ARCHITECTURE.md, Async runtime)",
            failures.len()
        );
    }

    print_success("Every async UniFFI export runs on the app runtime or says why it needn't");
    Ok(())
}

/// The line and name of each async export in `source` that awaits work on the foreign executor
/// without the marker
fn unchecked_exports(source: &str) -> syn::Result<Vec<(usize, String)>> {
    let file = syn::parse_file(source)?;
    let mut visitor = AsyncExports::default();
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
                    || (!export.awaits.foreign
                        && export
                            .awaits
                            .self_calls
                            .iter()
                            .all(|name| passing.contains(name.as_str())));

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

struct AsyncExport {
    /// The 1-based line of the `fn` signature
    line: usize,
    name: String,
    awaits: Awaits,
}

/// Async fns exported by a `#[uniffi::export]` without `async_runtime`, grouped by the impl
/// block or free fn that exports them
#[derive(Default)]
struct AsyncExports {
    groups: Vec<Vec<AsyncExport>>,
}

fn async_export(sig: &Signature, block: &Block) -> Option<AsyncExport> {
    sig.asyncness?;

    let mut awaits = Awaits::default();
    awaits.visit_block(block);
    Some(AsyncExport {
        line: sig.fn_token.span().start().line,
        name: sig.ident.to_string(),
        awaits,
    })
}

impl Visit<'_> for AsyncExports {
    fn visit_item(&mut self, item: &Item) {
        match item {
            Item::Fn(function) if foreign_polled(&function.attrs) => {
                self.groups
                    .push(async_export(&function.sig, &function.block).into_iter().collect());
            }

            Item::Impl(implementation) if foreign_polled(&implementation.attrs) => {
                let group = implementation
                    .items
                    .iter()
                    .filter_map(|item| match item {
                        ImplItem::Fn(method) => async_export(&method.sig, &method.block),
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

/// Whether the attributes export to UniFFI without `async_runtime`, so the foreign side polls
fn foreign_polled(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        let path = attr.path();
        let is_export = path.segments.len() == 2
            && path.segments[0].ident == "uniffi"
            && path.segments[1].ident == "export";

        let on_compat = matches!(
            &attr.meta,
            Meta::List(list) if list.tokens.to_string().contains("async_runtime")
        );

        is_export && !on_compat
    })
}

/// What a body awaits outside closures and async blocks, which only run where something else
/// polls them, such as inside a spawned task
#[derive(Default)]
struct Awaits {
    /// Something other than a runtime hop or a `self` method
    foreign: bool,
    /// The `self` methods it awaits
    self_calls: Vec<String>,
}

impl Visit<'_> for Awaits {
    fn visit_expr_await(&mut self, await_expr: &syn::ExprAwait) {
        if let Some(name) = self_method(&await_expr.base) {
            self.self_calls.push(name);
        } else if !is_runtime_hop(&await_expr.base) {
            self.foreign = true;
        }

        visit::visit_expr_await(self, await_expr);
    }

    fn visit_expr_async(&mut self, _: &syn::ExprAsync) {}

    fn visit_expr_closure(&mut self, _: &syn::ExprClosure) {}
}

fn is_runtime_hop(expr: &Expr) -> bool {
    match expr {
        Expr::Paren(paren) => is_runtime_hop(&paren.expr),
        Expr::Call(call) => {
            let Expr::Path(path) = call.func.as_ref() else {
                return false;
            };

            let segments: Vec<String> =
                path.path.segments.iter().map(|segment| segment.ident.to_string()).collect();
            RUNTIME_HOPS.iter().any(|hop| segments.ends_with(&hop.map(String::from)))
        }

        _ => false,
    }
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
    fn flags_async_exports_polled_on_the_foreign_executor() {
        let source = r#"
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

    pub async fn hops_then_formats(&self) -> String {
        let fiat = task::run(price()).await;
        format(fiat)
    }

    pub async fn awaits_before_hop(&self) -> String {
        warm_up().await;
        cove_tokio::task::spawn(work()).await.unwrap()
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
impl Other {
    pub async fn on_compat(&self) {}
}

#[uniffi::export]
pub async fn free_fn() {
    tokio::time::sleep(DURATION).await;
}

impl NotExported {
    pub async fn private(&self) {}
}
"#;

        let unchecked: Vec<String> = unchecked_exports(source)
            .unwrap()
            .into_iter()
            .map(|(line, name)| format!("{line} {name}"))
            .collect();

        assert_eq!(
            unchecked,
            [
                "4 fetch",
                "20 awaits_before_hop",
                "32 empty_reason",
                "40 calls_failing_sibling",
                "44 calls_private_helper",
                "57 free_fn",
            ]
        );
    }
}
