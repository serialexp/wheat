//! Visible content is not necessarily admissible as a write dependency. Keep
//! observations at individually reviewed sites; write skips and dependency
//! checks must consume checked presence, not diagnostic metadata.
//!
//! This is a syntactic source guard, not a type resolver, semantic checker or
//! data-flow analysis. It recognizes diagnostic names such as `observed_contains`
//! without knowing the receiver's type. The exact-site inventory records which
//! uses a reviewer verified as read-only; the scanner cannot establish that
//! property or follow the results through callers.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
};

use proc_macro2::{Delimiter, Span, TokenStream, TokenTree};
use syn::{
    Attribute, Expr, ExprPath, FnArg, Item, Meta, Pat, Signature, Token, Type,
    parse::Parser as _,
    punctuated::Punctuated,
    spanned::Spanned as _,
    visit::{self, Visit},
};

const INVENTORY: &str = include_str!("content_presence_boundary.tsv");

#[derive(Debug, PartialEq, Eq)]
struct Hit {
    scope: String,
    line: usize,
    expression: String,
    reviewable: bool,
}

type Site = (String, String, String);

fn normalized(code: &str) -> String {
    code.parse::<TokenStream>().unwrap().to_string()
}

fn compare(inventory: &str, hits: impl IntoIterator<Item = (String, Hit)>) -> String {
    let mut allowed = BTreeMap::new();
    for row in inventory
        .lines()
        .filter(|row| !row.is_empty() && !row.starts_with('#'))
    {
        let columns: Vec<_> = row.split('\t').collect();
        let [file, scope, expression, reason] = columns.as_slice() else {
            panic!("expected file, scope, expression and reason: {row}");
        };
        assert!(
            columns.iter().all(|column| !column.trim().is_empty()),
            "empty field: {row}"
        );
        let site: Site = (file.to_string(), scope.to_string(), normalized(expression));
        assert!(
            allowed.insert(site, *reason).is_none(),
            "duplicate allowance: {row}"
        );
    }

    let mut errors = String::new();
    for (file, hit) in hits {
        let site = (file, hit.scope, hit.expression);
        if !hit.reviewable || allowed.remove(&site).is_none() {
            let kind = if hit.reviewable {
                "unreviewed observation"
            } else {
                "escaped observation"
            };
            writeln!(
                errors,
                "crates/{}:{}: {kind}\t{}\t{}\t{}",
                site.0, hit.line, site.0, site.1, site.2
            )
            .unwrap();
        }
    }
    for (file, scope, expression) in allowed.into_keys() {
        writeln!(errors, "stale allowance\t{file}\t{scope}\t{expression}").unwrap();
    }
    errors
}

#[test]
fn production_content_observation_requires_an_exact_read_only_site() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    for member in fs::read_dir(&crates).unwrap() {
        let member = member.unwrap().path();
        if member.join("Cargo.toml").is_file() {
            collect(&member.join("src"), &mut files);
            collect(&member.join("examples"), &mut files);
        }
    }
    files.sort();
    assert!(files.len() > 100, "only found {} source files", files.len());
    let mut hits = Vec::new();
    let mut test_modules = BTreeSet::new();
    let mut other_modules = BTreeSet::new();
    for path in files {
        let file = path
            .strip_prefix(&crates)
            .unwrap()
            .to_str()
            .unwrap()
            .replace('\\', "/");
        let source = fs::read_to_string(path).unwrap();
        let ast = syn::parse_file(&source).unwrap_or_else(|error| panic!("{file}: {error}"));
        let path = Path::new(&file);
        let directory = path.parent().unwrap();
        let module_dir = match path.file_stem().unwrap().to_str().unwrap() {
            "main" | "lib" | "mod" => directory.to_owned(),
            stem => directory.join(stem),
        };
        module_files(
            &ast.items,
            directory,
            &module_dir,
            test_only(&ast.attrs),
            &mut test_modules,
            &mut other_modules,
        );
        hits.extend(
            scan(&source, &ast)
                .into_iter()
                .map(|hit| (file.clone(), hit)),
        );
    }

    let errors = compare(
        INVENTORY,
        hits.into_iter().filter(|(file, _)| {
            let path = Path::new(file);
            !test_modules.contains(path) || other_modules.contains(path)
        }),
    );
    assert!(
        errors.is_empty(),
        "content diagnostics are not write-admission evidence:\n{errors}"
    );
}

fn collect(directory: &Path, files: &mut Vec<PathBuf>) {
    match fs::read_dir(directory) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry.unwrap();
                if entry.file_type().unwrap().is_dir() {
                    collect(&entry.path(), files);
                } else if entry.path().extension().is_some_and(|ext| ext == "rs") {
                    files.push(entry.path());
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(error) => panic!("{}: {error}", directory.display()),
    }
}

// An out-of-line file remains in scope if any declaration can be built with
// test=false. Do not exempt a file just because it is named `*_tests.rs`.
fn module_files(
    items: &[Item],
    directory: &Path,
    module_dir: &Path,
    parent_test_only: bool,
    tests: &mut BTreeSet<PathBuf>,
    others: &mut BTreeSet<PathBuf>,
) {
    for item in items {
        let Item::Mod(module) = item else { continue };
        let only_test = parent_test_only || test_only(&module.attrs);
        let name = module.ident.to_string();
        if let Some((_, items)) = &module.content {
            let child = module_dir.join(&name);
            module_files(items, &child, &child, only_test, tests, others);
            continue;
        }
        let paths = if let Some(path) = module.attrs.iter().find_map(|attr| {
            let Meta::NameValue(value) = &attr.meta else {
                return None;
            };
            if !value.path.is_ident("path") {
                return None;
            }
            let Expr::Lit(lit) = &value.value else {
                return None;
            };
            let syn::Lit::Str(path) = &lit.lit else {
                return None;
            };
            Some(directory.join(path.value()))
        }) {
            vec![path]
        } else {
            vec![
                module_dir.join(format!("{name}.rs")),
                module_dir.join(name).join("mod.rs"),
            ]
        };
        let selected = if only_test { &mut *tests } else { &mut *others };
        selected.extend(paths.into_iter().map(|path| {
            // Rust module attributes can use a relative path out of a directory.
            let mut clean = PathBuf::new();
            for part in path.components() {
                if part == std::path::Component::ParentDir {
                    clean.pop();
                } else {
                    clean.push(part);
                }
            }
            clean
        }));
    }
}

fn test_only(attrs: &[Attribute]) -> bool {
    // Figure out just what is knowable with test=false; OS/feature cfgs
    // are unknown, including `any(test, target_os = ...)`.
    fn evaluate(meta: &Meta) -> Option<bool> {
        if meta.path().is_ident("test") {
            return Some(false);
        }
        let Meta::List(list) = meta else { return None };
        let args = list
            .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            .ok()?;
        if list.path.is_ident("not") && args.len() == 1 {
            return Some(!evaluate(args.first()?)?);
        }
        let all = list.path.is_ident("all");
        if !all && !list.path.is_ident("any") {
            return None;
        }
        let mut unknown = false;
        for arg in &args {
            match evaluate(arg) {
                Some(value) if value != all => return Some(value),
                Some(_) => (),
                None => unknown = true,
            }
        }
        (!unknown).then_some(all)
    }
    attrs.iter().any(|attr| {
        attr.path().is_ident("test")
            || (attr.path().is_ident("cfg")
                && attr.parse_args::<Meta>().ok().as_ref().and_then(evaluate) == Some(false))
    })
}

fn scan(source: &str, ast: &syn::File) -> Vec<Hit> {
    let mut scanner = Scanner {
        source,
        scope: Vec::new(),
        self_is_content: false,
        bindings: Vec::new(),
        hits: Vec::new(),
    };
    if !test_only(&ast.attrs) {
        scanner.visit_file(ast);
    }
    scanner.hits
}

struct Scanner<'a> {
    source: &'a str,
    scope: Vec<String>,
    self_is_content: bool,
    bindings: Vec<BTreeMap<String, bool>>,
    hits: Vec<Hit>,
}

fn tail(path: &syn::Path) -> &syn::Ident {
    &path.segments.last().unwrap().ident
}

fn content_type(name: &syn::Ident) -> bool {
    name == "ContentStore" || name == "ContentObservation"
}

fn content_ty(ty: &Type) -> bool {
    match ty {
        Type::Path(ty) => content_type(tail(&ty.path)),
        Type::Reference(ty) => content_ty(&ty.elem),
        _ => false,
    }
}

fn read_method(name: &syn::Ident) -> bool {
    name == "observed_contains" || name == "logical_length" || name == "existing_ids"
}

fn diagnostic(name: &syn::Ident) -> bool {
    [
        "logical_length",
        "existing_ids",
        "contains_in",
        "observed_contains",
        "observed_logical_length",
        "observed_existing_ids",
    ]
    .iter()
    .any(|method| name == *method)
}

fn bare(expr: &Expr) -> &Expr {
    match expr {
        Expr::Paren(expr) => bare(&expr.expr),
        Expr::Group(expr) => bare(&expr.expr),
        _ => expr,
    }
}

impl Scanner<'_> {
    fn record(&mut self, span: Span, reviewable: bool) {
        self.hits.push(Hit {
            scope: if self.scope.is_empty() {
                "<module>".to_owned()
            } else {
                self.scope.join("::")
            },
            line: span.start().line,
            expression: normalized(&self.source[span.byte_range()]),
            reviewable,
        });
    }

    fn scoped(&mut self, name: String, visit: impl FnOnce(&mut Self)) {
        self.scope.push(name);
        visit(self);
        self.scope.pop();
    }

    fn function(&mut self, sig: &Signature, visit: impl FnOnce(&mut Self)) {
        let bindings = sig
            .inputs
            .iter()
            .filter_map(|arg| {
                let FnArg::Typed(arg) = arg else { return None };
                let Pat::Ident(binding) = arg.pat.as_ref() else {
                    return None;
                };
                Some((binding.ident.to_string(), content_ty(&arg.ty)))
            })
            .collect();
        // Local functions cannot capture outer function parameters.
        let previous = std::mem::replace(&mut self.bindings, vec![bindings]);
        self.scoped(sig.ident.to_string(), visit);
        self.bindings = previous;
    }

    fn content_receiver(&self, receiver: &Expr, named: bool) -> bool {
        fn content_name(name: &syn::Ident) -> bool {
            name == "store" || name == "content" || name == "content_store" || name == "observation"
        }
        match bare(receiver) {
            Expr::Path(path) if path.path.is_ident("self") => self.self_is_content,
            Expr::Path(path) => {
                let name = tail(&path.path);
                self.bindings
                    .iter()
                    .rev()
                    .find_map(|scope| scope.get(&name.to_string()))
                    .copied()
                    .unwrap_or_else(|| named && content_name(name))
            }
            Expr::Field(field) => match &field.member {
                syn::Member::Named(name) => named && content_name(name),
                // The ContentObservation newtype delegates through self.0.
                syn::Member::Unnamed(index) => {
                    index.index == 0
                        && self.self_is_content
                        && matches!(bare(&field.base), Expr::Path(path) if path.path.is_ident("self"))
                }
            },
            Expr::Reference(reference) => self.content_receiver(&reference.expr, named),
            Expr::Unary(unary) if matches!(unary.op, syn::UnOp::Deref(_)) => {
                self.content_receiver(&unary.expr, named)
            }
            Expr::Call(call) => matches!(bare(&call.func), Expr::Path(path)
                if content_type(tail(&path.path)) || self.qualified_content(path)),
            _ => false,
        }
    }

    fn qualified_content(&self, path: &ExprPath) -> bool {
        if path
            .qself
            .as_ref()
            .is_some_and(|qself| content_ty(&qself.ty))
        {
            return true;
        }
        path.path
            .segments
            .iter()
            .rev()
            .nth(1)
            .is_some_and(|segment| {
                content_type(&segment.ident) || (segment.ident == "Self" && self.self_is_content)
            })
    }

    fn observe_call(&self, expr: &Expr) -> bool {
        match bare(expr) {
            // Zero-argument `observe` is reserved as the production marker.
            Expr::MethodCall(call) => call.method == "observe" && call.args.is_empty(),
            Expr::Call(call) => matches!(bare(&call.func), Expr::Path(path)
                if tail(&path.path) == "observe" && (self.qualified_content(path)
                    || call.args.first().is_some_and(|arg| self.content_receiver(arg, true)))),
            _ => false,
        }
    }

    fn observe_operand(&mut self, expr: &Expr) {
        // A direct read consumes the marker. Still inspect its operand for an
        // independent nested observation without counting this marker twice.
        match bare(expr) {
            Expr::MethodCall(call) => self.visit_expr(&call.receiver),
            Expr::Call(call) => self.visit_exprs(&call.args),
            _ => unreachable!(),
        }
    }

    fn visit_exprs(&mut self, expressions: &Punctuated<Expr, Token![,]>) {
        for expr in expressions {
            self.visit_expr(expr);
        }
    }

    fn macro_tokens(&mut self, tokens: TokenStream) {
        if let Ok(args) = Punctuated::<Expr, Token![,]>::parse_terminated.parse2(tokens.clone()) {
            self.visit_exprs(&args);
        } else if let Ok(statements) = syn::Block::parse_within.parse2(tokens.clone()) {
            for statement in &statements {
                self.visit_stmt(statement);
            }
        } else {
            // `macro_rules!` metavariables and DSLs are not Rust expressions.
            // Find structural markers in their groups; don't approve a partial
            // expression through the inventory.
            let tokens: Vec<_> = tokens.into_iter().collect();
            for (index, token) in tokens.iter().enumerate() {
                if let TokenTree::Group(group) = token {
                    self.macro_tokens(group.stream());
                }
                let TokenTree::Ident(name) = token else {
                    continue;
                };
                let has_prefix = index > 0
                    && matches!(&tokens[index - 1], TokenTree::Punct(p) if matches!(p.as_char(), '.' | ':'));
                let args = tokens.get(index + 1).and_then(|token| match token {
                    TokenTree::Group(group) if group.delimiter() == Delimiter::Parenthesis => {
                        Some(group.stream())
                    }
                    _ => None,
                });
                let qualified = index >= 3
                    && matches!(&tokens[index - 3], TokenTree::Ident(ty) if content_type(ty));
                if has_prefix
                    && (diagnostic(name)
                        || (name == "observe"
                            && (qualified || args.is_some_and(|args| args.is_empty()))))
                {
                    self.record(name.span(), false);
                }
            }
        }
    }
}

impl<'ast> Visit<'ast> for Scanner<'_> {
    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if !test_only(&item.attrs) {
            self.scoped(item.ident.to_string(), |s| visit::visit_item_mod(s, item));
        }
    }

    fn visit_item_impl(&mut self, item: &'ast syn::ItemImpl) {
        if test_only(&item.attrs) {
            return;
        }
        let ty = match item.self_ty.as_ref() {
            Type::Path(ty) => tail(&ty.path).to_string(),
            ty => normalized(&self.source[ty.span().byte_range()]),
        };
        let name = match &item.trait_ {
            Some((_, path, _)) => format!("<{ty} as {}>", tail(path)),
            None => ty,
        };
        let previous = std::mem::replace(&mut self.self_is_content, content_ty(&item.self_ty));
        self.scoped(name, |s| visit::visit_item_impl(s, item));
        self.self_is_content = previous;
    }

    fn visit_item_trait(&mut self, item: &'ast syn::ItemTrait) {
        if !test_only(&item.attrs) {
            self.scoped(item.ident.to_string(), |s| visit::visit_item_trait(s, item));
        }
    }

    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        if !test_only(&item.attrs) {
            self.function(&item.sig, |s| visit::visit_item_fn(s, item));
        }
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        if !test_only(&item.attrs) {
            self.function(&item.sig, |s| visit::visit_impl_item_fn(s, item));
        }
    }

    fn visit_trait_item_fn(&mut self, item: &'ast syn::TraitItemFn) {
        if !test_only(&item.attrs) {
            self.function(&item.sig, |s| visit::visit_trait_item_fn(s, item));
        }
    }

    fn visit_block(&mut self, block: &'ast syn::Block) {
        self.bindings.push(BTreeMap::new());
        visit::visit_block(self, block);
        self.bindings.pop();
    }

    fn visit_local(&mut self, local: &'ast syn::Local) {
        if test_only(&local.attrs) {
            return;
        }
        visit::visit_local(self, local);
        let (pat, known) = match &local.pat {
            Pat::Type(pat) => (pat.pat.as_ref(), Some(content_ty(&pat.ty))),
            pat => (
                pat,
                local
                    .init
                    .as_ref()
                    .and_then(|init| self.content_receiver(&init.expr, false).then_some(true)),
            ),
        };
        if let Pat::Ident(binding) = pat
            && let Some(known) = known
            && let Some(bindings) = self.bindings.last_mut()
        {
            bindings.insert(binding.ident.to_string(), known);
        }
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        let name = &call.method;
        if read_method(name) && self.observe_call(&call.receiver) {
            self.record(call.span(), true);
            self.observe_operand(&call.receiver);
            self.visit_exprs(&call.args);
            return;
        }
        if name == "observe" && call.args.is_empty() {
            self.record(call.span(), false);
        } else if diagnostic(name) {
            self.record(call.span(), true);
        }
        visit::visit_expr_method_call(self, call);
    }

    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if let Expr::Path(path) = bare(&call.func) {
            let name = tail(&path.path);
            let typed = self.qualified_content(path);
            if name == "observe"
                && (typed
                    || call
                        .args
                        .first()
                        .is_some_and(|arg| self.content_receiver(arg, true)))
            {
                self.record(call.span(), false);
                self.visit_exprs(&call.args);
                return;
            }
            if diagnostic(name) {
                self.record(call.span(), true);
                let mut args = call.args.iter();
                if let Some(operand) = args.next() {
                    if read_method(name) && self.observe_call(operand) {
                        self.observe_operand(operand);
                    } else {
                        self.visit_expr(operand);
                    }
                }
                for arg in args {
                    self.visit_expr(arg);
                }
                return;
            }
        }
        visit::visit_expr_call(self, call);
    }

    fn visit_expr_path(&mut self, path: &'ast ExprPath) {
        let name = tail(&path.path);
        if (diagnostic(name) && (path.qself.is_some() || path.path.segments.len() > 1))
            || (name == "observe" && self.qualified_content(path))
        {
            self.record(path.span(), false);
        }
    }

    fn visit_item_const(&mut self, item: &'ast syn::ItemConst) {
        if !test_only(&item.attrs) {
            self.scoped(item.ident.to_string(), |s| visit::visit_item_const(s, item));
        }
    }

    fn visit_item_static(&mut self, item: &'ast syn::ItemStatic) {
        if !test_only(&item.attrs) {
            self.scoped(item.ident.to_string(), |s| {
                visit::visit_item_static(s, item)
            });
        }
    }

    fn visit_stmt_macro(&mut self, statement: &'ast syn::StmtMacro) {
        if !test_only(&statement.attrs) {
            visit::visit_stmt_macro(self, statement);
        }
    }

    fn visit_item_macro(&mut self, item: &'ast syn::ItemMacro) {
        if !test_only(&item.attrs) {
            if let Some(name) = &item.ident {
                self.scoped(name.to_string(), |s| visit::visit_item_macro(s, item));
            } else {
                visit::visit_item_macro(self, item);
            }
        }
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        self.macro_tokens(mac.tokens.clone());
    }
}

fn fixture(source: &str) -> Vec<Hit> {
    scan(source, &syn::parse_file(source).unwrap())
}

#[test]
fn finds_qualified_and_direct_observations_in_nested_scopes() {
    let source = r#"
        mod transfer {
            impl Agent {
                fn read(&self, db: &wheat_store::ContentStore, id: ContentId) {
                    fn nested(inner: &ContentStore, id: ContentId) {
                        let _ = inner.observed_contains(id);
                    }
                    let _ = db /* still a call */ .observe().observed_contains(id);
                    let _ = <wheat_store::ContentStore>::observe(db).logical_length(id);
                    let _ = wheat_store::ContentObservation::observed_contains(db.observe(), id);
                    let _ = <ContentStore as ContentIo>::logical_length(db, id);
                    let _ = <ContentStore>::observed_contains(db, id);
                    check!(db.existing_ids(&[id]));
                    let saved = <ContentStore>::observed_contains;
                    let read_view = db.observe();
                }
            }
        }
    "#;
    let actual = fixture(source);
    let expected = [
        (
            "transfer::Agent::read::nested",
            "inner.observed_contains(id)",
            true,
        ),
        (
            "transfer::Agent::read",
            "db.observe().observed_contains(id)",
            true,
        ),
        (
            "transfer::Agent::read",
            "<wheat_store::ContentStore>::observe(db).logical_length(id)",
            true,
        ),
        (
            "transfer::Agent::read",
            "wheat_store::ContentObservation::observed_contains(db.observe(), id)",
            true,
        ),
        (
            "transfer::Agent::read",
            "<ContentStore as ContentIo>::logical_length(db, id)",
            true,
        ),
        (
            "transfer::Agent::read",
            "<ContentStore>::observed_contains(db, id)",
            true,
        ),
        ("transfer::Agent::read", "db.existing_ids(&[id])", true),
        (
            "transfer::Agent::read",
            "<ContentStore>::observed_contains",
            false,
        ),
        ("transfer::Agent::read", "db.observe()", false),
    ];
    assert_eq!(actual.len(), expected.len(), "{actual:#?}");
    for (hit, (scope, expression, reviewable)) in actual.iter().zip(expected) {
        assert_eq!(hit.scope, scope);
        assert_eq!(hit.expression, normalized(expression));
        assert_eq!(hit.reviewable, reviewable);
    }
}

#[test]
fn ignores_comments_test_only_code_and_ordinary_collection_membership() {
    let source = r#"
        #[cfg(all(test, unix))]
        mod test_support {
            fn fake(store: &ContentStore) { let _ = store.observe(); }
        }
        fn list(content: &HashSet<ContentId>, store: &ContentStore, id: ContentId) {
            // ContentStore::observed_contains(store, id)
            let _ = "store.observe().observed_contains(id)";
            let _ = content.contains(&id);
            let _ = HashSet::contains(content, &id);
            let _ = self_content.contains(&id);
            let _ = self.store.contains('a');
            let _ = (0..10).contains(&2);
            {
                let store: &str = "abc";
                let _ = store.contains('a');
            }
            let _ = store.prove_present(id);
            observer.observe(id);
        }
        #[cfg(any(test, unix))]
        fn unix_only(store: &ContentStore, id: ContentId) { store.observe().observed_contains(id); }
        #[cfg(not(test))]
        fn still_production(store: &ContentStore, id: ContentId) { store.observe().observed_contains(id); }
    "#;
    let hits = fixture(source);
    assert_eq!(
        hits.iter()
            .map(|hit| hit.scope.as_str())
            .collect::<Vec<_>>(),
        ["unix_only", "still_production"]
    );
}

#[test]
fn only_an_exact_site_can_use_a_read_only_allowance() {
    let file = "wheat-store/src/content_copy.rs";
    let inventory = "wheat-store/src/content_copy.rs\tread_length\tstore.observe().logical_length(id)\tBound read buffer size\n";
    let source = r#"
        fn read_length(store: &ContentStore, id: ContentId) {
            let _ = store
                .observe()
                .logical_length(id);
        }
        fn copy_if_absent(store: &ContentStore, id: ContentId, bytes: &[u8]) {
            if store.observe().logical_length(id).is_ok() { return; }
            store.put(bytes);
        }
    "#;
    let hits = || {
        fixture(source)
            .into_iter()
            .map(|hit| (file.to_owned(), hit))
    };
    let errors = compare(inventory, hits());
    assert_eq!(errors.lines().count(), 1, "{errors}");
    assert!(errors.contains("\tcopy_if_absent\t"), "{errors}");
    assert!(compare(inventory, hits().take(1)).is_empty());
    assert!(compare(inventory, hits().skip(1)).contains("stale allowance"));
    let wrong_operand = inventory.replace("logical_length(id)", "logical_length(other_id)");
    let mismatch = compare(&wrong_operand, hits().take(1));
    assert!(mismatch.contains("unreviewed observation") && mismatch.contains("stale allowance"));
    assert!(
        compare(inventory, hits().take(1).chain(hits().take(1))).contains("unreviewed observation")
    );
    assert!(
        compare(
            inventory,
            hits().map(|(_, hit)| ("other.rs".to_owned(), hit))
        )
        .contains("stale allowance")
    );
}

#[test]
fn out_of_line_module_exclusion_depends_on_its_declaration() {
    let ast = syn::parse_file(
        r#"
        #[cfg(test)] mod suite;
        #[cfg(test)] #[path = "check.rs"] mod some_checks;
        #[cfg(any(test, unix))] #[path = "check.rs"] mod production_checks;
    "#,
    )
    .unwrap();
    let mut tests = BTreeSet::new();
    let mut others = BTreeSet::new();
    let directory = Path::new("src");
    module_files(
        &ast.items,
        directory,
        &directory.join("content_store"),
        false,
        &mut tests,
        &mut others,
    );
    assert!(tests.contains(&directory.join("content_store/suite.rs")));
    assert!(tests.contains(&directory.join("check.rs")));
    assert!(others.contains(&directory.join("check.rs")));
}

#[test]
fn macro_metavariables_do_not_hide_observation_markers() {
    let hits = fixture(
        r#"
        macro_rules! write_if_absent {
            ($db:expr, $id:expr) => { !$db.observed_contains($id) };
        }
        macro_rules! escape {
            ($db:expr) => { $db.observe() };
        }
    "#,
    );
    let actual: Vec<_> = hits
        .iter()
        .map(|hit| (hit.scope.as_str(), hit.expression.as_str(), hit.reviewable))
        .collect();
    assert_eq!(
        actual,
        [
            ("write_if_absent", "observed_contains", false),
            ("escape", "observe", false),
        ]
    );
}

#[test]
fn observations_require_review_without_recognizing_receiver_or_type_names() {
    let hits = fixture(
        r#"
        type Db = wheat_store::ContentStore;
        fn accept_dependency(db: &Db, base: ContentId) -> Result<()> {
            if db.observed_contains(base) { return Ok(()); }
            if <Db>::observed_contains(db, base) { return Ok(()); }
            let diagnostic = Db::observed_contains;
            Err(Missing(base))
        }
    "#,
    );
    let errors = compare(
        "",
        hits.into_iter().map(|hit| ("fixture.rs".to_owned(), hit)),
    );
    let lines: Vec<_> = errors.lines().collect();
    assert_eq!(lines.len(), 3, "{errors}");
    for (line, (kind, expression)) in lines.iter().zip([
        ("unreviewed observation", "db.observed_contains(base)"),
        (
            "unreviewed observation",
            "<Db>::observed_contains(db, base)",
        ),
        ("escaped observation", "Db::observed_contains"),
    ]) {
        let expected = format!(
            "{kind}\tfixture.rs\taccept_dependency\t{}",
            normalized(expression)
        );
        assert!(line.ends_with(&expected), "{line}");
    }
}
