// SPDX-License-Identifier: Apache-2.0
//! These request text handlers intentionally avoid direct range indexing.
//! Unlike `str::get`, indexing can abort the desktop process in release builds.
use syn::visit::{self, Visit};
use syn::{Expr, ExprIndex, ItemMod};

#[derive(Default)]
struct RangeIndexCount(usize);

impl<'ast> Visit<'ast> for RangeIndexCount {
    fn visit_expr_index(&mut self, expr: &'ast ExprIndex) {
        let mut index = expr.index.as_ref();
        while let Expr::Paren(paren) = index {
            index = &paren.expr;
        }
        self.0 += usize::from(matches!(index, Expr::Range(_)));
        visit::visit_expr_index(self, expr);
    }

    fn visit_item_mod(&mut self, module: &'ast ItemMod) {
        if module.attrs.iter().any(|attr| {
            attr.path().is_ident("cfg") && attr.parse_args::<syn::Ident>().is_ok_and(|id| id == "test")
        }) {
            return;
        }
        visit::visit_item_mod(self, module);
    }
}

#[test]
fn m323_request_text_handlers_do_not_index_ranges() {
    for (path, source) in [
        ("dispatch", include_str!("../src/agent/dispatch.rs")),
        ("subagent", include_str!("../src/agent/subagent.rs")),
        ("http_util", include_str!("../src/http_util.rs")),
        ("git_remote/client", include_str!("../src/git_remote/client.rs")),
    ] {
        let mut count = RangeIndexCount::default();
        count.visit_file(&syn::parse_file(source).expect("parse request handler"));
        assert_eq!(count.0, 0, "{path}: use checked slicing or character iteration in request handlers");
    }
}
