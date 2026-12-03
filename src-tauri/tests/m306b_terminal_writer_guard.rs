// SPDX-License-Identifier: Apache-2.0
use proc_macro2::{TokenStream, TokenTree};
use regex::Regex;
use syn::visit::{self, Visit};

fn test_only(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("cfg") && attr.parse_args::<syn::Ident>().is_ok_and(|id| id == "test")
    })
}

struct Guard<'a> {
    update: &'a Regex,
    terminal: &'a Regex,
    bypasses: Vec<String>,
}

impl Guard<'_> {
    fn sql(&mut self, text: &str) {
        for captures in self.update.captures_iter(text) {
            if self.terminal.is_match(&captures[1]) {
                self.bypasses.push(captures[0].to_string());
            }
        }
    }

    fn tokens(&mut self, tokens: TokenStream) {
        for token in tokens {
            match token {
                TokenTree::Group(group) => self.tokens(group.stream()),
                TokenTree::Literal(literal) => {
                    if let Ok(text) = syn::parse_str::<syn::LitStr>(&literal.to_string()) {
                        self.sql(&text.value());
                    }
                }
                _ => {}
            }
        }
    }
}

impl<'ast> Visit<'ast> for Guard<'_> {
    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if !test_only(&item.attrs) { visit::visit_item_mod(self, item); }
    }

    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        if !test_only(&item.attrs) { visit::visit_item_fn(self, item); }
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        if !test_only(&item.attrs) { visit::visit_impl_item_fn(self, item); }
    }

    fn visit_lit_str(&mut self, literal: &'ast syn::LitStr) {
        self.sql(&literal.value());
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        self.tokens(mac.tokens.clone());
    }
}

#[test]
fn m306b_no_production_terminal_objective_literals() {
    let update = Regex::new(r#"(?is)\bupdate\s+(?:or\s+\w+\s+)?(?:(?:main|temp)\s*\.\s*)?["`\[]?objectives["`\]]?\s+(?:(?:as\s+)?\w+\s+)?set\s+(.+?)(?:\bwhere\b|\breturning\b|;|$)"#).unwrap();
    let terminal = Regex::new(r#"(?i)(?:^|,)\s*["`\[]?status["`\]]?\s*=\s*[('"\s]*\b(?:legacy_orphan|completed|cancelled|failed)\b['"]"#).unwrap();
    let scan = |source: &str| {
        let parsed = syn::parse_file(source).expect("Rust source must parse");
        let mut guard = Guard { update: &update, terminal: &terminal, bypasses: Vec::new() };
        guard.visit_file(&parsed);
        guard.bypasses
    };
    assert_eq!(scan(r#"
        fn prod() { sqlx::query!("UPDATE objectives SET revision=revision+1, status = 'completed' WHERE id=?"); }
        #[cfg(not(test))] fn release() { let _ = "UPDATE objectives\nSET status='legacy_orphan'"; }
        #[cfg(test)] mod tests { fn fixture() { let _ = "UPDATE objectives SET status='failed'"; } }
        fn other() { let _ = "UPDATE delivery_runs SET status='cancelled'"; }
    "#).len(), 2);
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut violations = Vec::new();
    for entry in walkdir::WalkDir::new(root) {
        let entry = entry.unwrap();
        if entry.path().extension().is_some_and(|ext| ext == "rs") {
            let text = std::fs::read_to_string(entry.path()).unwrap();
            violations.extend(scan(&text).into_iter().map(|sql| format!("{}: {sql}", entry.path().display())));
        }
    }
    assert!(violations.is_empty(), "route terminal updates through transition_objective_in_tx with bound status:\n{}", violations.join("\n"));
}
