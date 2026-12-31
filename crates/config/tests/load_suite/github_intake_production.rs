//! No product code enables a GitHub intake: outside test and `test-support` code nothing
//! constructs the run purpose, writes the `github:` start text or declares the authority.
//! Definitions, patterns and reads are free.

use std::path::{Path, PathBuf};

use syn::visit::{self, Visit};

fn test_only_meta(meta: &syn::Meta) -> bool {
    match meta {
        syn::Meta::Path(path) => path.is_ident("test"),
        syn::Meta::NameValue(pair) => {
            pair.path.is_ident("feature")
                && matches!(&pair.value, syn::Expr::Lit(syn::ExprLit { lit: syn::Lit::Str(value), .. }) if value.value() == "test-support")
        }
        syn::Meta::List(list) => {
            let Ok(nested) = list.parse_args_with(
                syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
            ) else {
                return false;
            };
            if list.path.is_ident("any") {
                nested.iter().all(test_only_meta)
            } else {
                list.path.is_ident("all") && nested.iter().any(test_only_meta)
            }
        }
    }
}

fn test_only(attributes: &[syn::Attribute]) -> bool {
    attributes.iter().any(|attribute| {
        attribute.path().is_ident("cfg")
            && attribute
                .parse_args::<syn::Meta>()
                .is_ok_and(|meta| test_only_meta(&meta))
    })
}

#[derive(Default)]
struct Guard {
    found: Vec<&'static str>,
}

const PURPOSE: &str = "constructs the GitHub intake purpose";
const START_TEXT: &str = "writes the github: start text";
const AUTHORITY: &str = "declares the GitHub intake authority";

impl<'ast> Visit<'ast> for Guard {
    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if !test_only(&item.attrs) {
            visit::visit_item_mod(self, item);
        }
    }

    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        if !test_only(&item.attrs) {
            visit::visit_item_fn(self, item);
        }
    }

    fn visit_item_impl(&mut self, item: &'ast syn::ItemImpl) {
        if !test_only(&item.attrs) {
            visit::visit_item_impl(self, item);
        }
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        if !test_only(&item.attrs) {
            visit::visit_impl_item_fn(self, item);
        }
    }

    fn visit_expr_struct(&mut self, expression: &'ast syn::ExprStruct) {
        if expression
            .path
            .segments
            .last()
            .is_some_and(|segment| segment.ident == "GithubIntake")
        {
            self.found.push(PURPOSE);
        }
        visit::visit_expr_struct(self, expression);
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        if call.method == "declare_github_intake" {
            self.found.push(AUTHORITY);
        }
        // Asking whether a text starts with the prefix is a read.
        if call.method == "starts_with" || call.method == "strip_prefix" {
            self.visit_expr(&call.receiver);
        } else {
            visit::visit_expr_method_call(self, call);
        }
    }

    fn visit_expr_path(&mut self, expression: &'ast syn::ExprPath) {
        if expression
            .path
            .segments
            .last()
            .is_some_and(|segment| segment.ident == "declare_github_intake")
        {
            self.found.push(AUTHORITY);
        }
        visit::visit_expr_path(self, expression);
    }

    fn visit_lit_str(&mut self, literal: &'ast syn::LitStr) {
        let value = literal.value();
        if value == "github:" || value.starts_with("github:{") {
            self.found.push(START_TEXT);
        }
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        // syn leaves macro bodies opaque; a pattern there is written with `..`.
        let tokens = mac.tokens.to_string().replace(char::is_whitespace, "");
        if tokens
            .match_indices("GithubIntake{")
            .any(|(at, name)| !tokens[at + name.len()..].starts_with("..}"))
        {
            self.found.push(PURPOSE);
        }
        if tokens.contains("\"github:{") {
            self.found.push(START_TEXT);
        }
        if tokens.contains("declare_github_intake") {
            self.found.push(AUTHORITY);
        }
    }
}

fn violations(source: &str) -> Vec<&'static str> {
    if !["GithubIntake", "github:", "declare_github_intake"]
        .iter()
        .any(|needle| source.contains(needle))
    {
        return Vec::new();
    }
    let file = syn::parse_file(source).unwrap();
    let mut guard = Guard::default();
    if !test_only(&file.attrs) {
        guard.visit_file(&file);
    }
    guard.found
}

/// Sources of product code. A test module in its own file is named by convention.
fn product_sources(directory: &Path, files: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.is_dir() {
            if name != "tests" {
                product_sources(&path, files);
            }
        } else if name.ends_with(".rs") && name != "tests.rs" && !name.ends_with("_tests.rs") {
            files.push(path);
        }
    }
}

#[test]
fn the_guard_tells_construction_from_patterns_and_reads() {
    assert_eq!(
        violations(
            r#"
            fn production(runtime: AgentRuntime, generation: GithubGeneration) {
                let purpose = RunPurpose::GithubIntake { generation };
                let text = format!("github:{generation}");
                runtime.declare_github_intake(authority);
                let other = wrap!(RunPurpose::GithubIntake { generation });
            }
            "#
        ),
        [PURPOSE, START_TEXT, AUTHORITY, PURPOSE]
    );
    assert!(
        violations(
            r#"
            enum RunPurpose { GithubIntake { generation: GithubGeneration } }
            fn read(purpose: RunPurpose, text: &str) -> bool {
                if let RunPurpose::GithubIntake { generation } = purpose {}
                matches!(purpose, RunPurpose::GithubIntake { .. }) || text.starts_with("github:")
            }
            #[cfg(any(test, feature = "test-support"))]
            fn start(generation: GithubGeneration) -> String { format!("github:{generation}") }
            #[cfg(test)]
            mod tests { fn t() { let p = RunPurpose::GithubIntake { generation }; } }
            "#
        )
        .is_empty()
    );
    // A build another feature also reaches is a product build.
    assert_eq!(
        violations(
            r#"#[cfg(any(test, feature = "gui"))]
            fn start() { RunPurpose::GithubIntake { generation }; }"#
        ),
        [PURPOSE]
    );
}

#[test]
fn no_production_github_purpose() {
    let manifest_dir = std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    let crates = Path::new(&manifest_dir).parent().unwrap();
    let mut files = Vec::new();
    for entry in std::fs::read_dir(crates).unwrap() {
        let source = entry.unwrap().path().join("src");
        if source.is_dir() {
            product_sources(&source, &mut files);
        }
    }
    let scanned: Vec<_> = files
        .iter()
        .map(|path| path.strip_prefix(crates).unwrap())
        .collect();
    assert!(scanned.contains(&Path::new("runtime/src/github_intake.rs")));
    for path in &files {
        let found = violations(&std::fs::read_to_string(path).unwrap());
        assert!(found.is_empty(), "{}: {found:?}", path.display());
    }
}
