//! Second macOS workspace review, class 1: path I/O must stay at an OS boundary.
//!
//! This is a source guard, not Rust type or macro resolution. Sensitive import
//! aliases, glob imports, and reexports are rejected at their declaration, even
//! if unused. Method names shared with safe APIs are checked conservatively and
//! disambiguated in the inventory. Descriptor I/O is encouraged, not forbidden.
//! Scans workspace members' src/ and build.rs, not examples, integration tests,
//! generated dependencies, or I/O performed inside external libraries/processes.
//! Store rows must also say which boundary applies; working under a configured
//! store path does not by itself justify re-resolving authority by name.

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
};

use proc_macro2::{Span, TokenStream, TokenTree};
use syn::{
    Meta, Token,
    parse::Parser as _,
    punctuated::Punctuated,
    spanned::Spanned as _,
    visit::{self, Visit},
};

const INVENTORY: &str = include_str!("workspace_path_io.tsv");
const RAW_REEXPORT: &str = "raw path I/O reexport (export a boundary API instead)";
// Out-of-line test modules in src/ are skipped only while their declarations
// remain test-only. Each tuple names the file, parent and declared module.
const TEST_MODULES: &[(&str, &str, &str)] = &[
    (
        "wheat-core/src/edit_placement/tests.rs",
        "wheat-core/src/edit_placement.rs",
        "tests",
    ),
    (
        "wheat-core/src/guarded/tests.rs",
        "wheat-core/src/guarded/mod.rs",
        "tests",
    ),
    (
        "wheat-desktop/src/app_tests.rs",
        "wheat-desktop/src/app.rs",
        "tests",
    ),
    (
        "wheat-store/src/content_store/loose_dependency_tests.rs",
        "wheat-store/src/content_store.rs",
        "loose_dependency_tests",
    ),
    (
        "wheat-store/src/content_store/loose_raw_retry_tests.rs",
        "wheat-store/src/content_store.rs",
        "loose_raw_retry_tests",
    ),
    (
        "wheat-store/src/network_import/tests.rs",
        "wheat-store/src/network_import.rs",
        "tests",
    ),
    (
        "wheat-store/src/packed/catalog_tests.rs",
        "wheat-store/src/packed/mod.rs",
        "catalog_tests",
    ),
    (
        "wheat-store/src/packed/catalog_publication_tests.rs",
        "wheat-store/src/packed/catalog_tests.rs",
        "publication_tests",
    ),
    (
        "wheat-store/src/packed/catalog_strict_matrix_tests.rs",
        "wheat-store/src/packed/catalog.rs",
        "catalog_strict_matrix_tests",
    ),
    (
        "wheat-store/src/packed/catalog_strict_tests.rs",
        "wheat-store/src/packed/catalog.rs",
        "strict_tests",
    ),
    (
        "wheat-store/src/packed/catalog_open_recovery_tests.rs",
        "wheat-store/src/packed/catalog.rs",
        "open_recovery_tests",
    ),
    (
        "wheat-store/src/packed/staged_locator_tests.rs",
        "wheat-store/src/packed/staged_locator.rs",
        "tests",
    ),
    (
        "wheat-store/src/loose_publication_tests.rs",
        "wheat-store/src/loose.rs",
        "publication_tests",
    ),
    (
        "wheat-store/src/packed/store_publication_tests.rs",
        "wheat-store/src/packed/store.rs",
        "publication_tests",
    ),
    (
        "wheat-store/src/packed/publication_route_tests.rs",
        "wheat-store/src/packed/store.rs",
        "publication_route_tests",
    ),
    (
        "wheat-store/src/packed/store_bootstrap_entry_tests.rs",
        "wheat-store/src/packed/store.rs",
        "store_bootstrap_entry_tests",
    ),
    (
        "wheat-trace/src/tests.rs",
        "wheat-trace/src/lib.rs",
        "tests",
    ),
];
// Use the exact expression and enclosing scope as the key, and consume one
// occurrence at a time. A neighboring call (even a duplicate) is not exempt.
type Inventory<'a> = BTreeMap<&'a str, BTreeMap<&'a str, BTreeMap<&'a str, usize>>>;

const RAW_IMPORT: &str = "path I/O import (use the boundary, not an alias)";
const CRATE_ALIAS: &str = "path I/O crate alias";
const TYPE_ALIAS: &str = "path I/O type alias";

fn store_source(file: &str) -> bool {
    file.starts_with("wheat-store/src/")
}

fn store_reason(reason: &str) -> bool {
    // These identify distinct review obligations, not a proof of receiver type
    // or of the comment's trust assumptions. No generic store-root category.
    let Some((boundary, explanation)) = reason.split_once(": ") else {
        return false;
    };
    matches!(
        boundary,
        "Descriptor" | "Standalone read" | "Private scratch" | "SQLite VFS" | "Platform fallback"
    ) && !explanation.trim().is_empty()
}

fn load_inventory(inventory: &str) -> (Inventory<'_>, String) {
    let mut allowed = Inventory::new();
    let mut invalid = String::new();
    let mut reason = None;
    for (index, line) in inventory.lines().enumerate() {
        if line.is_empty() {
            reason = None;
            continue;
        }
        if let Some(comment) = line.strip_prefix("# ") {
            reason = Some(comment);
            continue;
        }
        let mut columns = line.splitn(3, '\t');
        let (Some(file), Some(scope), Some(call)) =
            (columns.next(), columns.next(), columns.next())
        else {
            panic!("invalid path I/O inventory row: {line}");
        };
        assert!(
            reason.is_some_and(|text| !text.trim().is_empty())
                && !file.is_empty()
                && !scope.is_empty()
                && !call.is_empty(),
            "invalid path I/O inventory row: {line}"
        );
        if store_source(file) && !reason.is_some_and(store_reason) {
            writeln!(
                invalid,
                "inventory:{}: no classified store boundary\t{line}",
                index + 1
            )
            .unwrap();
            continue;
        }
        *allowed
            .entry(file)
            .or_default()
            .entry(scope)
            .or_default()
            .entry(call)
            .or_insert(0_usize) += 1;
    }
    (allowed, invalid)
}

fn backend(file: &str) -> bool {
    // Client syscall boundary (including the OS-specific descriptor-to-path shim).
    file == "wheat-client/src/sys.rs" || file.starts_with("wheat-client/src/sys/")
}

#[test]
fn production_path_io_requires_an_explicit_boundary() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    // The root workspace uses `members = ["crates/*"]`.
    for entry in fs::read_dir(&crates).unwrap() {
        let member = entry.unwrap().path();
        if !member.join("Cargo.toml").is_file() {
            continue;
        }
        collect_sources(&member.join("src"), &mut files);
        let build = member.join("build.rs");
        if build.is_file() {
            files.push(build);
        }
    }
    files.sort();
    assert!(files.len() > 100, "only found {} files", files.len());
    for &(file, parent, name) in TEST_MODULES {
        assert!(
            crates.join(file).is_file(),
            "stale test-only module: {file}"
        );
        let source = fs::read_to_string(crates.join(parent)).unwrap();
        let declaration = syn::parse_file(&source).unwrap();
        assert!(
            declaration
                .items
                .iter()
                .any(|item| matches!(item, syn::Item::Mod(module)
            if is_declared_test_module(module, parent, name, file))),
            "{file} must remain a test-only module declared in {parent}"
        );
    }

    let (mut allowed, mut unexpected) = load_inventory(INVENTORY);
    for path in files {
        let file = path
            .strip_prefix(&crates)
            .unwrap()
            .to_str()
            .unwrap()
            .replace('\\', "/");
        if TEST_MODULES.iter().any(|(test, _, _)| file == *test) {
            continue;
        }
        let in_backend = backend(&file);
        let source = fs::read_to_string(&path).unwrap();
        for hit in scan(&file, &source) {
            // Backend implementations can use raw APIs, but cannot reexport
            // them and thereby make a new raw path API available to callers.
            if in_backend && hit.kind != RAW_REEXPORT {
                continue;
            }
            if !consume_allowance(&mut allowed, &file, &hit) {
                writeln!(
                    unexpected,
                    "crates/{file}:{}: {}\t{}\t{}\t{}",
                    hit.line, hit.kind, file, hit.scope, hit.code
                )
                .unwrap();
            }
        }
    }
    for (file, scopes) in allowed {
        for (scope, calls) in scopes {
            for (call, count) in calls {
                if count != 0 {
                    writeln!(
                        unexpected,
                        "stale allowance ({count})\t{file}\t{scope}\t{call}"
                    )
                    .unwrap();
                }
            }
        }
    }
    assert!(
        unexpected.is_empty(),
        "path I/O outside an approved OS boundary:\n{unexpected}"
    );
}

fn is_declared_test_module(module: &syn::ItemMod, parent: &str, name: &str, file: &str) -> bool {
    if module.ident != name || module.content.is_some() || !test_only(&module.attrs) {
        return false;
    }
    let parent = Path::new(parent);
    let directory = parent.parent().unwrap();
    if let Some(attribute) = module
        .attrs
        .iter()
        .find(|attr| attr.path().is_ident("path"))
    {
        return matches!(&attribute.meta, Meta::NameValue(value)
            if matches!(&value.value, syn::Expr::Lit(lit)
                if matches!(&lit.lit, syn::Lit::Str(path) if directory.join(path.value()) == Path::new(file))));
    }
    let directory = match parent.file_stem().unwrap().to_str().unwrap() {
        "mod" | "lib" | "main" => directory.to_owned(),
        stem => directory.join(stem),
    };
    let file = Path::new(file);
    file == directory.join(format!("{name}.rs")) || file == directory.join(name).join("mod.rs")
}

fn consume_allowance(allowed: &mut Inventory<'_>, file: &str, hit: &Hit) -> bool {
    // Allowing a hidden import or reexport would hide all its future uses from
    // this lexical scanner, not just the exact inventory row.
    if store_source(file)
        && matches!(
            hit.kind,
            RAW_IMPORT | RAW_REEXPORT | CRATE_ALIAS | TYPE_ALIAS
        )
    {
        return false;
    }
    let count = allowed
        .get_mut(file)
        .and_then(|scopes| scopes.get_mut(hit.scope.as_str()))
        .and_then(|calls| calls.get_mut(hit.code.as_str()));
    if let Some(count) = count.filter(|count| **count > 0) {
        *count -= 1;
        true
    } else {
        false
    }
}

fn collect_sources(directory: &Path, files: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect_sources(&path, files);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            files.push(path);
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Hit {
    scope: String,
    line: usize,
    code: String,
    kind: &'static str,
}

fn scan(file: &str, source: &str) -> Vec<Hit> {
    let ast = syn::parse_file(source).unwrap_or_else(|error| panic!("{file}: {error}"));
    let mut scanner = Scanner {
        source,
        store: store_source(file),
        scope: Vec::new(),
        hits: Vec::new(),
    };
    if !test_only(&ast.attrs) {
        scanner.visit_file(&ast);
    }
    scanner.hits
}

struct Scanner<'a> {
    source: &'a str,
    store: bool,
    scope: Vec<String>,
    hits: Vec<Hit>,
}

impl Scanner<'_> {
    fn record(&mut self, span: Span, kind: &'static str) {
        let snippet = &self.source[span.byte_range()];
        // Ignore formatting-only changes to the inventory, preserving literal
        // whitespace inside each line rather than normalizing all whitespace.
        let code = snippet.lines().map(str::trim).collect::<Vec<_>>().join(" ");
        self.hits.push(Hit {
            scope: if self.scope.is_empty() {
                "<module>".into()
            } else {
                self.scope.join("::")
            },
            line: span.start().line,
            code,
            kind,
        });
    }

    fn in_scope(&mut self, name: String, f: impl FnOnce(&mut Self)) {
        self.scope.push(name);
        f(self);
        self.scope.pop();
    }

    fn check_import(&mut self, tree: &syn::UseTree, prefix: &mut Vec<String>, reexport: bool) {
        use syn::UseTree::*;
        match tree {
            Path(part) => {
                prefix.push(ident(&part.ident));
                self.check_import(&part.tree, prefix, reexport);
                prefix.pop();
            }
            Group(group) => {
                for item in &group.items {
                    self.check_import(item, prefix, reexport);
                }
            }
            Name(name) => {
                self.import_leaf(prefix, &ident(&name.ident), false, reexport, name.span())
            }
            Rename(rename) => {
                self.import_leaf(prefix, &ident(&rename.ident), true, reexport, rename.span())
            }
            Glob(glob) => self.import_leaf(prefix, "*", true, reexport, glob.span()),
        }
    }

    fn import_leaf(
        &mut self,
        prefix: &mut Vec<String>,
        leaf: &str,
        obscured: bool,
        reexport: bool,
        span: Span,
    ) {
        if leaf != "self" {
            prefix.push(leaf.to_owned());
        }
        // Reject importing the operated-on function itself (even unaliased).
        // For a module or type, permit transparent imports, e.g. `use std::fs`
        // or `use tokio::fs::File`, whose operations remain visible below.
        let parts = prefix.iter().map(String::as_str).collect::<Vec<_>>();
        if path_operation(&parts, self.store).is_some()
            || ((obscured || reexport) && sensitive_import(&parts, self.store))
        {
            self.record(span, if reexport { RAW_REEXPORT } else { RAW_IMPORT });
        }
        if leaf != "self" {
            prefix.pop();
        }
    }

    fn check_macro_tokens(&mut self, tokens: TokenStream) {
        // Standard macros usually contain expressions. Visit those normally;
        // unknown macro grammars (including macro_rules definitions) still get a
        // conservative lexical check instead of becoming an unchecked escape hatch.
        if let Ok(args) =
            Punctuated::<syn::Expr, Token![,]>::parse_terminated.parse2(tokens.clone())
        {
            for arg in &args {
                self.visit_expr(arg);
            }
            return;
        }
        let tokens = tokens.into_iter().collect::<Vec<_>>();
        let mut cursor = 0;
        while let Some(token) = tokens.get(cursor) {
            if let TokenTree::Group(group) = token {
                self.check_macro_tokens(group.stream());
            } else if let TokenTree::Ident(first) = token {
                if first == "use"
                    && let Some(terminator) = tokens[cursor..].iter().position(
                        |token| matches!(token, TokenTree::Punct(punct) if punct.as_char() == ';'),
                    )
                    && let Ok(import) = syn::parse2::<syn::ItemUse>(
                        tokens[cursor..=cursor + terminator]
                            .iter()
                            .cloned()
                            .collect(),
                    )
                {
                    self.visit_item_use(&import);
                    cursor += terminator + 1;
                    continue;
                }
                let mut end = cursor;
                let mut names = vec![ident(first)];
                while let [
                    TokenTree::Punct(a),
                    TokenTree::Punct(b),
                    TokenTree::Ident(name),
                    ..,
                ] = &tokens[end + 1..]
                {
                    if a.as_char() != ':' || b.as_char() != ':' {
                        break;
                    }
                    names.push(ident(name));
                    end += 3;
                }
                let parts = names.iter().map(String::as_str).collect::<Vec<_>>();
                if let Some(kind) = path_operation(&parts, self.store) {
                    let last_token = if self.store
                        && matches!(tokens.get(end + 1), Some(TokenTree::Group(args)) if args.delimiter() == proc_macro2::Delimiter::Parenthesis)
                    {
                        &tokens[end + 1]
                    } else {
                        &tokens[end]
                    };
                    self.record(
                        token.span().join(last_token.span()).unwrap_or(token.span()),
                        kind,
                    );
                }
                if cursor > 0
                    && matches!(&tokens[cursor - 1], TokenTree::Punct(dot) if dot.as_char() == '.')
                    && matches!(tokens.get(cursor + 1), Some(TokenTree::Group(args)) if args.delimiter() == proc_macro2::Delimiter::Parenthesis && method_operation(&names[0], if args.stream().is_empty() { 0 } else { 1 }))
                {
                    self.record(token.span(), "possible path I/O method in macro");
                }
                cursor = end;
            }
            cursor += 1;
        }
    }
}

fn ident(value: &proc_macro2::Ident) -> String {
    let value = value.to_string();
    value.strip_prefix("r#").unwrap_or(&value).to_owned()
}

fn path_method(name: &str) -> bool {
    matches!(
        name,
        "exists"
            | "try_exists"
            | "metadata"
            | "symlink_metadata"
            | "canonicalize"
            | "is_dir"
            | "is_file"
            | "is_symlink"
            | "read_dir"
            | "read_link"
    )
}

fn method_operation(name: &str, argc: usize) -> bool {
    (argc == 0 && path_method(name))
        || (argc == 1 && matches!(name, "open" | "create"))
        || matches!(name, "backup" | "restore")
        || temporary_builder_operation(name)
        || ambient_opener(name)
}

// These select an explicit parent by pathname. Constructors using only the OS
// temp directory are not a handoff of a caller-supplied parent to tempfile.
fn temporary_builder_operation(name: &str) -> bool {
    matches!(name, "tempfile_in" | "tempdir_in" | "make_in")
}

fn temporary_type(name: &str) -> bool {
    matches!(name, "NamedTempFile" | "TempDir" | "SpooledTempFile")
}

fn sensitive_type(parts: &[&str]) -> bool {
    let Some(&name) = parts.last() else {
        return false;
    };
    temporary_type(name)
        // Builder is generic: don't treat qualified builders from other crates
        // as tempfile types. A bare Builder may be a transparent import.
        || (name == "Builder" && matches!(parts, ["Builder"] | [.., "tempfile", "Builder"]))
        || matches!(name, "File" | "OpenOptions" | "DirBuilder" | "Path" | "PathBuf" | "Connection")
}

fn sensitive_import(parts: &[&str], store: bool) -> bool {
    sensitive_type(parts)
        || matches!(parts, ["tempfile"] | ["tempfile", "*"])
        || (store
            && matches!(
                parts,
                ["nix" | "rustix"]
                    | ["nix" | "rustix", "*"]
                    | ["nix", "unistd" | "fcntl" | "dir" | "sys"]
                    | ["nix", "unistd" | "fcntl" | "dir" | "sys", "*"]
                    | ["nix", "sys", "stat"]
                    | ["nix", "sys", "stat", "*"]
            ))
        || matches!(
            parts,
            [
                "std"
                    | "tokio"
                    | "rusqlite"
                    | "libsqlite3_sys"
                    | "fs_err"
                    | "cap_std"
                    | "libc"
                    | "os"
                    | "unix"
                    | "windows",
                "*"
            ] | ["std" | "tokio" | "rusqlite" | "libsqlite3_sys" | "fs_err" | "cap_std" | "libc"]
                | [.., "fs_err", "tokio"]
                | [.., "fs_err", "tokio", "*"]
                | [
                    ..,
                    "os" | "unix" | "windows" | "fs" | "fs_utf8" | "path" | "ffi"
                ]
                | [
                    ..,
                    "os" | "unix" | "windows" | "fs" | "fs_utf8" | "path" | "ffi",
                    "*"
                ]
        )
}

fn ambient_opener(name: &str) -> bool {
    matches!(
        name,
        "open_ambient_dir"
            | "open_ambient"
            | "open_ambient_with"
            | "create_ambient"
            | "create_ambient_dir_all"
            | "open_parent_dir"
    )
}

fn store_native_operation(parts: &[&str], name: &str) -> bool {
    // Include *at operations: an fd may be CWD/AT_FDCWD, and an absolute path
    // can ignore even a real directory fd. The syscall backend is exempt.
    (matches!(parts, [.., "libc" | "unistd" | "fcntl" | "stat", _])
        && matches!(
            name,
            "open"
                | "open64"
                | "creat"
                | "creat64"
                | "openat"
                | "openat64"
                | "openat2"
                | "opendir"
                | "readlink"
                | "readlinkat"
                | "stat"
                | "stat64"
                | "lstat"
                | "lstat64"
                | "fstatat"
                | "fstatat64"
                | "statx"
                | "rename"
                | "renameat"
                | "renameat2"
                | "renameatx_np"
                | "remove"
                | "unlink"
                | "unlinkat"
                | "rmdir"
                | "mkdir"
                | "mkdirat"
                | "link"
                | "linkat"
                | "symlink"
                | "symlinkat"
                | "access"
                | "faccessat"
                | "faccessat2"
                | "chmod"
                | "fchmodat"
                | "chown"
                | "lchown"
                | "fchownat"
                | "truncate"
                | "truncate64"
                | "mkfifo"
                | "mkfifoat"
        ))
        || (matches!(parts, [.., "dir", "Dir", _]) && matches!(name, "open" | "openat"))
}

fn path_operation(parts: &[&str], store: bool) -> Option<&'static str> {
    let last = *parts.last()?;
    // When an operation can be obscured, its import is rejected at the source.
    // These prefixes cover transparent std/tokio imports and qualified paths.
    if !(store && matches!(parts, ["rustix", "fs", "fstat"]))
        && matches!(parts, [.., "fs" | "fs_err", _] | [.., "fs_err", "tokio", _])
        && last.starts_with(|ch: char| ch.is_ascii_lowercase())
    {
        return Some("filesystem path API");
    }
    if ambient_opener(last) {
        return Some("ambient directory/file API");
    }
    if store && store_native_operation(parts, last) {
        return Some("native filesystem path API");
    }
    // Even openat can consult ambient authority via AT_FDCWD or an absolute
    // path. Distinguish descriptor-relative use in the exact inventory.
    if matches!(parts, [.., "libc", _])
        && matches!(
            last,
            "open" | "open64" | "openat" | "openat64" | "openat2" | "creat" | "creat64"
        )
    {
        return Some("libc path-opening API");
    }
    let [.., owner, _] = parts else { return None };
    if (*owner == "tempfile"
        && matches!(last, "tempfile_in" | "tempdir_in" | "spooled_tempfile_in"))
        || (*owner == "Builder" && temporary_builder_operation(last))
        || (temporary_type(owner) && matches!(last, "new_in" | "with_prefix_in" | "with_suffix_in"))
    {
        return Some("temporary creation by pathname");
    }
    if (owner == &"File" && (last.starts_with("open") || last.starts_with("create")))
        || (owner == &"OpenOptions" && last == "open")
        || (owner == &"DirBuilder" && last == "create")
        || (matches!(*owner, "Path" | "PathBuf") && path_method(last))
    {
        return Some("filesystem path API");
    }
    if (owner == &"Connection"
        && matches!(
            last,
            "open" | "open_with_flags" | "open_with_flags_and_vfs" | "backup" | "restore"
        ))
        || (matches!(parts, [.., "ffi" | "rusqlite" | "libsqlite3_sys", _])
            && matches!(last, "sqlite3_open" | "sqlite3_open_v2" | "sqlite3_open16"))
    {
        return Some("SQLite pathname boundary");
    }
    None
}

// Evaluates only what is knowable with test=false. In particular `any(test,
// macos)` is not test-only, and `not(test)` must be checked in production.
fn cfg_without_test(meta: &Meta) -> Option<bool> {
    match meta {
        Meta::Path(path) if path.is_ident("test") => Some(false),
        Meta::List(list) => {
            let args = list
                .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
                .ok()?;
            if list.path.is_ident("not") && args.len() == 1 {
                return Some(!cfg_without_test(args.first()?)?);
            }
            let all = list.path.is_ident("all");
            if all || list.path.is_ident("any") {
                let mut unknown = false;
                for arg in &args {
                    match cfg_without_test(arg) {
                        Some(value) if value != all => return Some(value),
                        None => unknown = true,
                        _ => (),
                    }
                }
                return (!unknown).then_some(all);
            }
            None
        }
        _ => None,
    }
}

fn test_only(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("test")
            || (attr.path().is_ident("cfg")
                && attr
                    .parse_args::<Meta>()
                    .ok()
                    .and_then(|m| cfg_without_test(&m))
                    == Some(false))
    })
}

impl<'ast> Visit<'ast> for Scanner<'_> {
    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if !test_only(&item.attrs) {
            self.in_scope(item.ident.to_string(), |s| visit::visit_item_mod(s, item));
        }
    }

    fn visit_item_impl(&mut self, item: &'ast syn::ItemImpl) {
        if !test_only(&item.attrs) {
            let label = match item.self_ty.as_ref() {
                syn::Type::Path(ty) => ty.path.segments.last().unwrap().ident.to_string(),
                _ => "<impl>".to_owned(),
            };
            self.in_scope(label, |s| visit::visit_item_impl(s, item));
        }
    }

    fn visit_item_trait(&mut self, item: &'ast syn::ItemTrait) {
        if !test_only(&item.attrs) {
            self.in_scope(item.ident.to_string(), |s| visit::visit_item_trait(s, item));
        }
    }

    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        if !test_only(&item.attrs) {
            self.in_scope(item.sig.ident.to_string(), |s| {
                visit::visit_item_fn(s, item)
            });
        }
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        if !test_only(&item.attrs) {
            self.in_scope(item.sig.ident.to_string(), |s| {
                visit::visit_impl_item_fn(s, item)
            });
        }
    }

    fn visit_trait_item_fn(&mut self, item: &'ast syn::TraitItemFn) {
        if !test_only(&item.attrs) {
            self.in_scope(item.sig.ident.to_string(), |s| {
                visit::visit_trait_item_fn(s, item)
            });
        }
    }

    fn visit_item_const(&mut self, item: &'ast syn::ItemConst) {
        if !test_only(&item.attrs) {
            self.in_scope(item.ident.to_string(), |s| visit::visit_item_const(s, item));
        }
    }

    fn visit_item_static(&mut self, item: &'ast syn::ItemStatic) {
        if !test_only(&item.attrs) {
            self.in_scope(item.ident.to_string(), |s| {
                visit::visit_item_static(s, item)
            });
        }
    }

    fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
        if !test_only(&item.attrs) {
            self.check_import(
                &item.tree,
                &mut Vec::new(),
                !matches!(item.vis, syn::Visibility::Inherited),
            );
        }
    }

    fn visit_item_extern_crate(&mut self, item: &'ast syn::ItemExternCrate) {
        if !test_only(&item.attrs)
            && item.rename.is_some()
            && sensitive_import(&[&ident(&item.ident)], self.store)
        {
            self.record(item.span(), CRATE_ALIAS);
        }
    }

    fn visit_item_type(&mut self, item: &'ast syn::ItemType) {
        if !test_only(&item.attrs)
            && let syn::Type::Path(ty) = &*item.ty
        {
            let names = ty
                .path
                .segments
                .iter()
                .map(|part| ident(&part.ident))
                .collect::<Vec<_>>();
            let parts = names.iter().map(String::as_str).collect::<Vec<_>>();
            if sensitive_type(&parts) {
                self.record(item.span(), TYPE_ALIAS);
            }
        }
    }

    fn visit_local(&mut self, item: &'ast syn::Local) {
        if !test_only(&item.attrs) {
            visit::visit_local(self, item);
        }
    }

    fn visit_stmt_macro(&mut self, item: &'ast syn::StmtMacro) {
        if !test_only(&item.attrs) {
            visit::visit_stmt_macro(self, item);
        }
    }

    fn visit_item_macro(&mut self, item: &'ast syn::ItemMacro) {
        if !test_only(&item.attrs) {
            visit::visit_item_macro(self, item);
        }
    }

    fn visit_expr_block(&mut self, expr: &'ast syn::ExprBlock) {
        if !test_only(&expr.attrs) {
            visit::visit_expr_block(self, expr);
        }
    }

    fn visit_expr_if(&mut self, expr: &'ast syn::ExprIf) {
        if !test_only(&expr.attrs) {
            visit::visit_expr_if(self, expr);
        }
    }

    fn visit_expr_call(&mut self, expr: &'ast syn::ExprCall) {
        if !test_only(&expr.attrs) {
            if let Some(kind) = callee_operation(&expr.func, self.store) {
                self.record(expr.span(), kind);
                for arg in &expr.args {
                    self.visit_expr(arg);
                }
            } else {
                visit::visit_expr_call(self, expr);
            }
        }
    }

    fn visit_expr_macro(&mut self, expr: &'ast syn::ExprMacro) {
        if !test_only(&expr.attrs) {
            visit::visit_expr_macro(self, expr);
        }
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        if !test_only(&call.attrs) {
            if method_operation(&ident(&call.method), call.args.len())
                && !(call.method == "create"
                    && matches!(
                        call.args.first(),
                        Some(syn::Expr::Lit(syn::ExprLit {
                            lit: syn::Lit::Bool(_),
                            ..
                        }))
                    ))
            {
                self.record(call.span(), "possible path I/O method");
            }
            visit::visit_expr_method_call(self, call);
        }
    }

    fn visit_expr_path(&mut self, expr: &'ast syn::ExprPath) {
        if !test_only(&expr.attrs)
            && let Some(kind) = expr_path_operation(expr, self.store)
        {
            self.record(expr.span(), kind);
        }
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        self.check_macro_tokens(mac.tokens.clone());
    }
}
fn expr_path_operation(expr: &syn::ExprPath, store: bool) -> Option<&'static str> {
    let mut names = Vec::new();
    if let Some(qself) = &expr.qself
        && let syn::Type::Path(ty) = qself.ty.as_ref()
    {
        names.extend(ty.path.segments.iter().map(|segment| ident(&segment.ident)));
    }
    names.extend(
        expr.path
            .segments
            .iter()
            .skip(expr.qself.as_ref().map_or(0, |q| q.position))
            .map(|segment| ident(&segment.ident)),
    );
    path_operation(&names.iter().map(String::as_str).collect::<Vec<_>>(), store)
}

fn callee_operation(expr: &syn::Expr, store: bool) -> Option<&'static str> {
    match expr {
        syn::Expr::Path(path) => expr_path_operation(path, store),
        syn::Expr::Paren(paren) => callee_operation(&paren.expr, store),
        syn::Expr::Group(group) => callee_operation(&group.expr, store),
        _ => None,
    }
}

#[test]
fn recognizes_qualified_free_functions_builders_and_path_methods() {
    let cases = [
        "::std::fs::copy(from, to)?",
        "tokio::fs::remove_file(path).await?",
        "fs_err::read(path)?",
        "fs_err::tokio::write(path, bytes).await?",
        "fs_err::File::open(path)?",
        "cap_std::fs::Dir::open_ambient_dir(path, ambient_authority())?",
        "cap_std::fs_utf8::File::open_ambient_with(path, &options, ambient_authority())?",
        "Dir::create_ambient_dir_all(path, ambient_authority())?",
        "directory.open_parent_dir(ambient_authority())?",
        "libc::open(path, flags)",
        "libc::open64(path, flags)",
        "libc::openat(directory, path, flags)",
        "libc::openat64(directory, path, flags)",
        "libc::openat2(directory, path, how, size)",
        "libc::creat(path, mode)",
        "libc::creat64(path, mode)",
        "std::os::unix::fs::symlink(from, to)?",
        "fs::File::create_new(path)?",
        "<fs::File>::open(path)?",
        "(fs::File::open)(path)?",
        "File::open(path)?",
        "OpenOptions::new().read(true).open(path)?",
        "File::options().write(true).open(path)?",
        "options.open(path)?",
        "OpenOptions::open(&options, path)?",
        "std::fs::DirBuilder::new().recursive(true).create(path)?",
        "std::fs::DirBuilder::create(&builder, path)?",
        "assert!(path.exists())",
        "assert!(path.try_exists()?)",
        "path.metadata()?",
        "path.symlink_metadata()?",
        "path.canonicalize()?",
        "path.is_dir()",
        "path.is_file()",
        "path.is_symlink()",
        "path.read_dir()?",
        "path.read_link()?",
        "std::path::Path::exists(path)",
        "PathBuf::read_dir(path)",
        "Path::exists",
        "Connection::open_with_flags(path, flags)?",
        "rusqlite::Connection::open_with_flags_and_vfs(path, flags, vfs)?",
        "rusqlite::ffi::sqlite3_open_v2(path, out, flags, vfs)",
    ];
    for case in cases {
        let hits = scan("fixture.rs", &format!("fn example() {{ {case}; }}"));
        assert_eq!(hits.len(), 1, "{case}: {hits:?}");
    }
    let hits = scan(
        "fixture.rs",
        "fn example() { let _ = \"🦀\"; std::fs::read(p)?; }",
    );
    assert_eq!(hits[0].code, "std::fs::read(p)");
}

#[test]
fn detects_temporary_creations_in_a_supplied_directory() {
    for case in [
        "tempfile::Builder::new().prefix(prefix).tempfile_in(root)?",
        "builder.tempfile_in(root)?",
        "Builder::tempfile_in(&builder, root)?",
        "<tempfile::Builder>::tempfile_in(&builder, root)?",
        "tempfile::tempfile_in(root)?",
        "tempfile::tempdir_in(root)?",
        "tempfile::Builder::tempdir_in(&builder, root)?",
        "tempfile::Builder::new().tempdir_in(root)?",
        "tempfile::Builder::new().make_in(root, create)?",
        "NamedTempFile::new_in(root)?",
        "tempfile::NamedTempFile::with_prefix_in(prefix, root)?",
        "tempfile::TempDir::new_in(root)?",
        "TempDir::with_suffix_in(suffix, root)?",
        "tempfile::spooled_tempfile_in(limit, root)",
        "tempfile::SpooledTempFile::new_in(limit, root)",
        "assert!(builder.tempfile_in(root).is_ok())",
        "macro_rules! create { ($root:expr) => { builder.tempfile_in($root) }; }",
    ] {
        let hits = scan("fixture.rs", &format!("fn example() {{ {case}; }}"));
        assert_eq!(hits.len(), 1, "{case}: {hits:?}");
    }
}

#[test]
fn detects_temporary_creation_aliases_before_calls() {
    for (case, kind) in [
        ("use tempfile as scratch;", RAW_IMPORT),
        ("extern crate tempfile as tf;", CRATE_ALIAS),
        ("use tempfile::Builder as Build;", RAW_IMPORT),
        ("use Builder as Build;", RAW_IMPORT),
        ("type Build = tempfile::Builder;", TYPE_ALIAS),
        ("type Build = Builder;", TYPE_ALIAS),
        ("use tempfile::NamedTempFile as Scratch;", RAW_IMPORT),
        ("use tempfile::TempDir as Scratch;", RAW_IMPORT),
        ("type Scratch = tempfile::SpooledTempFile;", TYPE_ALIAS),
        ("use tempfile::tempfile_in as create;", RAW_IMPORT),
        ("use tempfile::tempdir_in;", RAW_IMPORT),
        ("use tempfile::*;", RAW_IMPORT),
        ("pub(crate) use tempfile::Builder;", RAW_REEXPORT),
    ] {
        let hits = scan("fixture.rs", case);
        assert_eq!(hits.len(), 1, "{case}: {hits:?}");
        assert_eq!(hits[0].kind, kind, "{case}: {hits:?}");
    }
}

#[test]
fn directory_backend_has_no_whole_file_exemption() {
    assert!(!backend("wheat-store/src/directory_fs.rs"));
}

#[test]
fn rejects_aliases_at_their_declaration_even_before_calls() {
    for (case, hit) in [
        (
            "use ::std::{fs::{self as disk, File as Handle, OpenOptions as Build}};",
            3,
        ),
        (
            "use tokio::{self as runtime, fs::{read as slurp, File as AsyncFile}};",
            3,
        ),
        ("use std::fs::{self, read}; use fs::rename as mv;", 2),
        ("use std::fs::*;", 1),
        ("use fs_err::{self as disk, read as get, *};", 3),
        ("use fs_err::tokio as async_disk; use fs_err::tokio::*;", 2),
        ("extern crate libc as posix; pub use libc::open64;", 2),
        (
            "use cap_std::fs_utf8 as capability; use cap_std::fs::Dir::open_ambient_dir as ambient;",
            2,
        ),
        ("use libc::{self as posix, openat as open, *};", 3),
        ("use std::{self as platform, fs::{self as f}};", 2),
        ("use self::File as Local;", 1),
        ("use self::fs as disk;", 1),
        ("use super::fs::{read as get, *};", 2),
        ("use crate::ffi::sqlite3_open_v2 as raw_open;", 1),
        ("use os::unix::fs as unix_fs;", 1),
        (
            "macro_rules! alias { () => {{ use std::fs as data; data::read(path); }}; }",
            1,
        ),
        ("use std::{path as p, path::PathBuf as Location};", 2),
        ("use std::os::unix::{self as u, fs as unix_fs};", 2),
        ("pub(crate) use std::fs::File;", 1),
        ("extern crate std as platform;", 1),
        ("type Build = std::fs::OpenOptions;", 1),
        ("use rusqlite::{Connection as Db, ffi as c};", 2),
        ("type Db = rusqlite::Connection;", 1),
        ("use libsqlite3_sys::sqlite3_open as raw_open;", 1),
        (
            "mod platform { pub use std::fs as disk; } use platform::disk as other;",
            1,
        ),
        (
            "fn example() { use tokio::fs::File as AsyncFile; AsyncFile::open(path); }",
            1,
        ),
    ] {
        assert_eq!(scan("fixture.rs", case).len(), hit, "{case}");
    }
}

#[test]
fn keeps_platform_production_and_ignores_test_code_and_safe_calls() {
    let source = r#"
        use std::{fs::{self, File, OpenOptions}, os::unix::fs::MetadataExt as _};
        use rusqlite::Connection;
        use tempfile::{Builder, NamedTempFile, TempDir};
        #[cfg(all(test, unix))] mod helper { fn temp() { std::fs::create_dir(path); } }
        #[cfg(test)] use std::fs::read;
        #[cfg(not(test))] fn production() { fs::read(path)?; }
        #[cfg(any(test, target_os = "macos"))] fn also_production() { path.exists(); }
        fn safe() {
            #[cfg(test)] let bytes = fs::read(path)?;
            #[cfg(test)] { fs::write(path, bytes)?; }
            #[cfg(test)] assert!(path.exists());
            let _ = File::from(fd);
            let _ = options.create(true).truncate(true);
            let _ = fs::File::metadata(&file);
            let _ = fd.sync_all();
            let _ = Path::new("literal").join("name");
            let _ = Connection::open_in_memory();
            let _ = statement.exists(params![key]);
            let _ = std::io::Read::read(&mut fd, &mut bytes);
            let _ = cap_std::fs::Dir::from_std_file(fd);
            let _ = libc::fchdir(directory_fd);
            let _ = tempfile::tempfile();
            let _ = Builder::new().tempdir();
            let _ = NamedTempFile::new();
            let _ = TempDir::with_prefix("scratch");
            let _ = Vec::new_in(allocator);
        }
    "#;
    let hits = scan("fixture.rs", source);
    assert_eq!(
        hits.iter().map(|h| h.scope.as_str()).collect::<Vec<_>>(),
        ["production", "also_production"],
        "{hits:?}"
    );
}

#[test]
fn out_of_line_test_exclusion_requires_the_correct_cfg_and_file() {
    let parent = "crate/src/panel.rs";
    let file = "crate/src/panel_tests.rs";
    for (declaration, expected) in [
        (
            r#"#[cfg(test)] #[path = "panel_tests.rs"] mod tests;"#,
            true,
        ),
        (
            r#"#[cfg(not(test))] #[path = "panel_tests.rs"] mod tests;"#,
            false,
        ),
        (r#"#[cfg(test)] #[path = "other.rs"] mod tests;"#, false),
        ("#[cfg(test)] mod tests;", false),
        ("#[cfg(test)] mod tests {}", false),
    ] {
        let module = syn::parse_str(declaration).unwrap();
        assert_eq!(
            is_declared_test_module(&module, parent, "tests", file),
            expected,
            "{declaration}"
        );
    }
}

#[test]
fn looks_inside_macro_bodies_and_argument_tokens() {
    let hits = scan(
        "fixture.rs",
        r#"
        macro_rules! some_io {
            ($path:expr) => {{ std::fs::read($path)?; $path.exists(); }};
            (native $path:expr) => {{ libc::openat(libc::AT_FDCWD, $path, flags); }};
        }
        fn example() { assert_eq!(File::open(path)?.metadata()?.len(), 0); }
    "#,
    );
    assert_eq!(hits.len(), 5, "{hits:?}");
}
#[test]
fn exact_allowance_does_not_cover_duplicates_other_paths_or_scopes() {
    let mut allowed = Inventory::from([(
        "fixture.rs",
        BTreeMap::from([("approved", BTreeMap::from([("fs::read(trusted)", 1)]))]),
    )]);
    let source = r#"
        fn approved() { fs::read(other); fs::read(trusted); fs::read(trusted); }
        fn unapproved() { fs::read(trusted); }
    "#;
    let hits = scan("fixture.rs", source);
    let decisions: Vec<_> = hits
        .iter()
        .map(|hit| consume_allowance(&mut allowed, "fixture.rs", hit))
        .collect();
    assert_eq!(decisions, [false, true, false, false]);
}

#[test]
fn store_authority_detects_reads_probes_and_mutations() {
    let hits = scan(
        "wheat-store/src/packed/catalog.rs",
        r#"
        fn recovery() {
            fs::read(head)?;
            File::open(snapshot)?;
            fs::read_dir(root)?;
            fs::metadata(root.join(name))?;
            root.join(name).metadata()?;
            fs::rename(from, to)?;
            fs::remove_file(orphan)?;
            fs::remove_dir_all(abandoned)?;
            libc::rename(from, to);
            libc::unlinkat(libc::AT_FDCWD, name, 0);
            nix::sys::stat::fstatat(nix::fcntl::AT_FDCWD, name, flags);
            rustix::fs::unlinkat(rustix::fs::CWD, name, flags);
            macro_rules! remove { ($path:expr) => { libc::unlink($path) }; }
            file.read_exact(bytes)?;
            fs::File::metadata(&file)?;
            rustix::fs::fstat(&file)?;
        }
        "#,
    );
    assert_eq!(
        hits.iter()
            .map(|hit| (hit.scope.as_str(), hit.code.as_str()))
            .collect::<Vec<_>>(),
        [
            ("recovery", "fs::read(head)"),
            ("recovery", "File::open(snapshot)"),
            ("recovery", "fs::read_dir(root)"),
            ("recovery", "fs::metadata(root.join(name))"),
            ("recovery", "root.join(name).metadata()"),
            ("recovery", "fs::rename(from, to)"),
            ("recovery", "fs::remove_file(orphan)"),
            ("recovery", "fs::remove_dir_all(abandoned)"),
            ("recovery", "libc::rename(from, to)"),
            ("recovery", "libc::unlinkat(libc::AT_FDCWD, name, 0)"),
            (
                "recovery",
                "nix::sys::stat::fstatat(nix::fcntl::AT_FDCWD, name, flags)"
            ),
            (
                "recovery",
                "rustix::fs::unlinkat(rustix::fs::CWD, name, flags)"
            ),
            ("recovery", "libc::unlink($path)"),
        ],
    );
}

#[test]
fn store_allowances_need_classified_reasons_and_cannot_hide_aliases() {
    let file = "wheat-store/src/packed/catalog.rs";
    let (mut inventory, invalid) = load_inventory(concat!(
        "# Trusted store-owned root.\n",
        "wheat-store/src/packed/catalog.rs\tread\tfs::read(head)\n",
        "# Standalone read: inspect a caller-selected file without selecting store authority.\n",
        "wheat-store/src/packed/catalog.rs\tread\tFile::open(input)\n",
        "wheat-store/src/packed/catalog.rs\t<module>\tread as slurp\n",
        "wheat-store/src/packed/catalog.rs\t<module>\tunistd as disk\n",
    ));
    assert_eq!(invalid.lines().count(), 1, "{invalid}");
    assert!(invalid.ends_with("\tread\tfs::read(head)\n"), "{invalid}");
    let hits = scan(
        file,
        r#"
        use std::fs::read as slurp;
        use nix::unistd as disk;
        fn read() { fs::read(head); File::open(input); File::open(input); }
    "#,
    );
    assert_eq!(
        hits.iter()
            .map(|hit| (
                hit.code.as_str(),
                consume_allowance(&mut inventory, file, hit)
            ))
            .collect::<Vec<_>>(),
        [
            ("read as slurp", false),
            ("unistd as disk", false),
            ("fs::read(head)", false),
            ("File::open(input)", true),
            ("File::open(input)", false),
        ],
    );
}
