use proc_macro2::{TokenStream, TokenTree};
use std::fs;
use std::path::{Path, PathBuf};
use syn::visit::{self, Visit};

const ALLOWLIST: &[(&str, &str)] = &[
    (
        "crates/scv-call-approver/src/card.rs",
        "Matches Korean approval text on the assistant's website; not application output.",
    ),
    (
        "crates/scv-call-approver/src/muse.rs",
        "Matches Korean UI labels on Muse's website; not application output.",
    ),
];

fn contains_hangul(value: &str) -> bool {
    value.chars().any(|c| {
        matches!(c, '\u{1100}'..='\u{11ff}' | '\u{3130}'..='\u{318f}'
            | '\u{a960}'..='\u{a97f}' | '\u{ac00}'..='\u{d7ff}' | '\u{ffa0}'..='\u{ffdc}')
    })
}

#[derive(Default)]
struct StringScan {
    lines: Vec<usize>,
}

impl StringScan {
    fn scan_tokens(&mut self, tokens: TokenStream) {
        for token in tokens {
            match token {
                TokenTree::Group(group) => self.scan_tokens(group.stream()),
                TokenTree::Literal(literal) => {
                    if let Ok(string) =
                        syn::parse2::<syn::LitStr>(TokenStream::from(TokenTree::Literal(literal)))
                    {
                        self.visit_lit_str(&string);
                    }
                }
                _ => {}
            }
        }
    }
}

fn test_only(attributes: &[syn::Attribute]) -> bool {
    attributes.iter().any(|attribute| {
        attribute.path().is_ident("test")
            || attribute
                .parse_args::<syn::Path>()
                .is_ok_and(|path| attribute.path().is_ident("cfg") && path.is_ident("test"))
    })
}

impl<'ast> Visit<'ast> for StringScan {
    fn visit_lit_str(&mut self, literal: &'ast syn::LitStr) {
        if contains_hangul(&literal.value()) {
            self.lines.push(literal.span().start().line);
        }
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        self.scan_tokens(mac.tokens.clone());
    }

    fn visit_attribute(&mut self, attribute: &'ast syn::Attribute) {
        // Rust presents doc comments as doc attributes, not runtime strings.
        if !attribute.path().is_ident("doc") {
            if let syn::Meta::List(list) = &attribute.meta {
                self.scan_tokens(list.tokens.clone());
            }
            visit::visit_attribute(self, attribute);
        }
    }

    fn visit_item_mod(&mut self, module: &'ast syn::ItemMod) {
        if !test_only(&module.attrs) {
            visit::visit_item_mod(self, module);
        }
    }

    fn visit_item_fn(&mut self, function: &'ast syn::ItemFn) {
        if !test_only(&function.attrs) {
            visit::visit_item_fn(self, function);
        }
    }
}

fn rust_files(dir: &Path, files: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap_or_else(|err| panic!("{}: {err}", dir.display())) {
        let entry = entry.expect("read source directory entry");
        let kind = entry.file_type().expect("read source entry type");
        let path = entry.path();
        if kind.is_dir() {
            rust_files(&path, files);
        } else if kind.is_file()
            && path.extension().is_some_and(|ext| ext == "rs")
            && !path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name == "tests.rs" || name.ends_with("_tests.rs"))
        {
            files.push(path);
        }
    }
}

fn hangul_string_lines(file: &syn::File) -> Vec<usize> {
    let mut scan = StringScan::default();
    scan.visit_file(file);
    scan.lines.sort_unstable();
    scan.lines.dedup();
    scan.lines
}

#[test]
fn production_rust_strings_contain_no_hangul() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = Vec::new();
    for entry in fs::read_dir(root.join("crates")).expect("find workspace crates") {
        let src = entry.expect("read crate entry").path().join("src");
        if src.is_dir() {
            rust_files(&src, &mut files);
        }
    }
    assert!(!files.is_empty(), "no production Rust sources found");
    files.sort();

    let mut violations = Vec::new();
    for path in files {
        let relative = path.strip_prefix(&root).expect("source under workspace");
        if ALLOWLIST
            .iter()
            .any(|(allowed, _reason)| relative == Path::new(allowed))
        {
            continue;
        }

        let source =
            fs::read_to_string(&path).unwrap_or_else(|err| panic!("{}: {err}", relative.display()));
        let parsed =
            syn::parse_file(&source).unwrap_or_else(|err| panic!("{}: {err}", relative.display()));
        for line in hangul_string_lines(&parsed) {
            violations.push(format!("{}:{line}", relative.display()));
        }
    }

    assert!(
        violations.is_empty(),
        "Hangul in production Rust string literals:\n{}",
        violations.join("\n")
    );
}

#[test]
fn scanner_handles_strings_and_ignores_comments_and_tests() {
    let example = syn::parse_file(concat!(
        "//! \u{D55C}\n",
        "fn sample() {\n",
        "    println!(r#\"\u{D55C}\"#);\n",
        "    let _ = \"\\u{D55C}\";\n",
        "    let _ = '\u{D55C}';\n",
        "}\n",
        "#[cfg(test)] mod tests { const TEXT: &str = \"\u{D55C}\"; }\n",
    ))
    .expect("parse scanner fixture");

    assert_eq!(hangul_string_lines(&example), vec![3, 4]);
}
