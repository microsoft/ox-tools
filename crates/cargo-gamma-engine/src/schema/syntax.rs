// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Syntax facts shared by every node in one schema render.

use core::ops::Range;
use std::borrow::Cow;

use syn::punctuated::Punctuated;
use syn::visit::{self, Visit};
use syn::{Expr, Ident, Meta, Token};

use super::AssignedMutant;
use crate::parse::Extent as _;
use crate::{HashMap, HashSet};

#[derive(Default)]
/// Once-per-render syntax facts in absolute byte coordinates of the borrowed original source.
pub(super) struct Syntax<'src> {
    text: &'src str,
    leading: HashSet<Range<usize>>,
    contexts: HashMap<Range<usize>, usize>,
    returns: Vec<Vec<Range<usize>>>,
    forced_inlining: Vec<(Range<usize>, Range<usize>)>,
    returned_borrows: Vec<Range<usize>>,
    scope: usize,
}

impl<'src> Syntax<'src> {
    pub(super) fn of(text: &'src str) -> Self {
        let mut syntax = Self {
            text,
            returns: vec![Vec::new()],
            ..Self::default()
        };
        let parsed = crate::parse::shebang_as_whitespace(text);
        if let Ok(file) = syn::parse_file(&parsed) {
            syntax.visit_file(&file);
        } else if let Ok(expression) = syn::parse_str::<Expr>(text) {
            syntax.visit_expr(&expression);
        }
        syntax
            .returned_borrows
            .sort_by_key(|span| (span.start, core::cmp::Reverse(span.end)));
        // #[gamma::skip(literal.int_increment, tag = "equivalent", reason = "Recorded borrows follow function, closure, async, or return syntax and never start at byte zero.")]
        let mut end = 0;
        syntax.returned_borrows.retain(|span| {
            // #[gamma::skip(relational.lt_to_le, tag = "equivalent", reason = "Distinct borrow expressions either nest or have intervening Rust tokens, so a borrow never starts at the preceding borrow's end.")]
            if span.start < end {
                return false;
            }
            end = span.end;
            true
        });
        syntax
    }

    pub(super) fn returned_borrow(&self, span: &Range<usize>) -> Option<&Range<usize>> {
        let at = self.returned_borrows.partition_point(|borrow| borrow.start <= span.start);
        self.returned_borrows
            .get(at.checked_sub(1)?)
            .filter(|borrow| span.end <= borrow.end)
    }

    fn returned(&mut self, expression: &Expr) {
        match expression {
            Expr::Reference(reference) if reference.mutability.is_none() => {
                let mut value = &*reference.expr;
                loop {
                    // #[gamma::skip(stmt.delete_assign, loop.break_to_continue, tag = "timeout", reason = "Removing reassignment repeats the same wrapper forever. Replacing the exit with continue repeats the same non-wrapper forever.")]
                    value = match value {
                        Expr::Paren(paren) => &paren.expr,
                        Expr::Group(group) => &group.expr,
                        _ => break,
                    };
                }
                if matches!(value, Expr::Array(_) | Expr::Tuple(_) | Expr::Struct(_) | Expr::Repeat(_)) && Self::stable_borrow_shape(value)
                {
                    self.returned_borrows.push(reference.extent().byte_range());
                }
            }
            Expr::Paren(paren) => self.returned(&paren.expr),
            Expr::Group(group) => self.returned(&group.expr),
            Expr::Cast(cast) => self.returned(&cast.expr),
            Expr::Block(block) => self.returned_block(&block.block),
            Expr::If(branch) => {
                self.returned_block(&branch.then_branch);
                if let Some((_, otherwise)) = &branch.else_branch {
                    self.returned(otherwise);
                }
            }
            Expr::Match(branch) => {
                for arm in &branch.arms {
                    self.returned(&arm.body);
                }
            }
            _ => {}
        }
    }

    fn stable_borrow_shape(expression: &Expr) -> bool {
        match expression {
            Expr::Lit(_) | Expr::Path(_) => true,
            Expr::Array(array) => array.elems.iter().all(Self::stable_borrow_shape),
            Expr::Tuple(tuple) => tuple.elems.iter().all(Self::stable_borrow_shape),
            Expr::Repeat(repeat) => Self::stable_borrow_shape(&repeat.expr) && Self::stable_borrow_shape(&repeat.len),
            Expr::Struct(record) => {
                record.fields.iter().all(|field| Self::stable_borrow_shape(&field.expr))
                    && record.rest.as_ref().is_none_or(|rest| Self::stable_borrow_shape(rest))
            }
            Expr::Reference(reference) => reference.mutability.is_none() && Self::stable_borrow_shape(&reference.expr),
            Expr::Paren(paren) => Self::stable_borrow_shape(&paren.expr),
            Expr::Group(group) => Self::stable_borrow_shape(&group.expr),
            Expr::Unary(unary) => matches!(unary.op, syn::UnOp::Neg(_)) && Self::stable_borrow_shape(&unary.expr),
            Expr::Call(call) => matches!(&*call.func, Expr::Path(_)) && call.args.iter().all(Self::stable_borrow_shape),
            _ => false,
        }
    }

    fn returned_block(&mut self, block: &syn::Block) {
        if let Some(syn::Stmt::Expr(expression, None)) = block.stmts.last() {
            self.returned(expression);
        }
    }

    pub(super) fn without_forced_inlining(&self, sites: &[&AssignedMutant<'_>]) -> Cow<'src, str> {
        let mut text = Cow::Borrowed(self.text);
        for (body, argument) in &self.forced_inlining {
            let start = sites.partition_point(|site| site.span.start < body.start);
            // #[gamma::skip(relational.lt_to_le, tag = "equivalent", reason = "instrument_with_guards filters sites through spliceable, which requires start < end. A site starting at body.end also ends after it and fails the following containment check, so < and <= select identical rewrites.")]
            if sites[start..]
                .iter()
                .take_while(|site| site.span.start < body.end)
                .any(|site| site.span.end <= body.end)
            {
                // Equal byte lengths preserve every original mutation and syntax offset.
                text.to_mut().replace_range(argument.clone(), "never ");
            }
        }
        text
    }

    fn record_inlining(&mut self, attributes: &[syn::Attribute], body: Range<usize>) {
        for attribute in attributes {
            self.record_inline_meta(&attribute.meta, &body);
        }
    }

    fn record_inline_meta(&mut self, meta: &Meta, body: &Range<usize>) {
        let Meta::List(list) = meta else { return };
        if list.path.is_ident("inline") {
            if let Ok(argument) = list.parse_args::<Ident>()
                && argument == "always"
            {
                self.forced_inlining.push((body.clone(), argument.span().byte_range()));
            }
        } else if list.path.is_ident("cfg_attr")
            && let Ok(arguments) = list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
        {
            // #[gamma::skip(literal.int_decrement, tag = "equivalent", reason = "Valid cfg_attr predicates cannot be inline(always) or cfg_attr(...); revisiting the predicate cannot record an inlining hint.")]
            for argument in arguments.iter().skip(1) {
                self.record_inline_meta(argument, body);
            }
        }
    }

    fn canonical(text: &str, span: &Range<usize>) -> Range<usize> {
        let source = &text[span.clone()];
        let mut start = span.start;
        for token in rustc_lexer::tokenize(source) {
            let raw = &text[start..start + token.len];
            // Syn includes doc comments as attributes in node spans. Retain them so canonical
            // keys still find parsed nodes, including a documented block-leading expression.
            if raw.starts_with("//!")
                || raw.starts_with("/*!")
                || (raw.starts_with("///") && !raw.starts_with("////"))
                || (raw.starts_with("/**") && !raw.starts_with("/***") &&
                    // #[gamma::skip(string.starts_with_to_ends_with, tag = "equivalent", reason = "A terminated block token starts or ends with /**/ only when it is exactly /**/; unterminated doc tokens provide no parsed contexts.")]
                    !raw.starts_with("/**/"))
            {
                break;
            }
            if !matches!(
                token.kind,
                rustc_lexer::TokenKind::Whitespace | rustc_lexer::TokenKind::LineComment | rustc_lexer::TokenKind::BlockComment { .. }
            ) {
                break;
            }
            start += token.len;
        }
        start..span.start + source.trim_end().len()
    }

    pub(super) fn block_leading(&self, span: &Range<usize>) -> bool {
        self.leading.contains(&Self::canonical(self.text, span))
    }

    pub(super) fn returns(&self, span: &Range<usize>) -> Vec<Range<usize>> {
        let span = Self::canonical(self.text, span);
        let Some(scope) = self.contexts.get(&span) else { return Vec::new() };
        let sites = &self.returns[*scope];
        // The visitor records each keyword before its operand, preserving non-overlapping source
        // order within each scope for both partition searches.
        let start = sites.partition_point(|site| site.start < span.start);
        let end = sites.partition_point(|site| site.end <= span.end);
        sites[start..end].to_vec()
    }

    fn nested(&mut self, visit: impl FnOnce(&mut Self)) {
        let scope = self.scope;
        self.scope = self.returns.len();
        self.returns.push(Vec::new());
        visit(self);
        self.scope = scope;
    }
}

pub(super) fn block_leading(expression: &Expr) -> bool {
    fn leading(expression: &Expr) -> bool {
        match expression {
            Expr::Binary(binary) => leading(&binary.left),
            Expr::Cast(cast) => leading(&cast.expr),
            Expr::Block(_)
            | Expr::Unsafe(_)
            | Expr::Const(_)
            | Expr::If(_)
            | Expr::Match(_)
            | Expr::Loop(_)
            | Expr::While(_)
            | Expr::ForLoop(_)
            | Expr::TryBlock(_) => true,
            _ => false,
        }
    }
    matches!(expression, Expr::Binary(_) | Expr::Cast(_)) && leading(expression)
}

impl<'ast> Visit<'ast> for Syntax<'_> {
    fn visit_expr(&mut self, i: &'ast Expr) {
        let span = i.extent().byte_range();
        let _previous = self.contexts.insert(span.clone(), self.scope);
        if block_leading(i) {
            let _inserted = self.leading.insert(span);
        }
        visit::visit_expr(self, i);
    }

    fn visit_block(&mut self, i: &'ast syn::Block) {
        let _previous = self.contexts.insert(i.brace_token.span.join().byte_range(), self.scope);
        visit::visit_block(self, i);
    }

    fn visit_expr_return(&mut self, i: &'ast syn::ExprReturn) {
        // Record the keyword before its operand so each scope's ranges remain in source order.
        self.returns[self.scope].push(i.return_token.span.byte_range());
        if let Some(expression) = &i.expr {
            self.returned(expression);
        }
        visit::visit_expr_return(self, i);
    }

    fn visit_expr_closure(&mut self, i: &'ast syn::ExprClosure) {
        self.record_inlining(&i.attrs, i.body.extent().byte_range());
        self.returned(&i.body);
        self.nested(|syntax| visit::visit_expr_closure(syntax, i));
    }

    fn visit_expr_async(&mut self, i: &'ast syn::ExprAsync) {
        self.returned_block(&i.block);
        self.nested(|syntax| visit::visit_expr_async(syntax, i));
    }

    fn visit_item_fn(&mut self, i: &'ast syn::ItemFn) {
        self.record_inlining(&i.attrs, i.block.brace_token.span.join().byte_range());
        self.returned_block(&i.block);
        self.nested(|syntax| visit::visit_item_fn(syntax, i));
    }

    fn visit_impl_item_fn(&mut self, i: &'ast syn::ImplItemFn) {
        self.record_inlining(&i.attrs, i.block.brace_token.span.join().byte_range());
        self.returned_block(&i.block);
        self.nested(|syntax| visit::visit_impl_item_fn(syntax, i));
    }

    fn visit_trait_item_fn(&mut self, i: &'ast syn::TraitItemFn) {
        if let Some(body) = &i.default {
            self.record_inlining(&i.attrs, body.brace_token.span.join().byte_range());
            self.returned_block(body);
        }
        self.nested(|syntax| visit::visit_trait_item_fn(syntax, i));
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn returned_borrow_lifting_requires_every_part_of_the_aggregate_to_be_supported() {
        for (expression, admitted) in [
            ("&[1, 2]", true),
            ("&[1, 1 + 2]", false),
            ("&(1, 2)", true),
            ("&(1, 1 + 2)", false),
            ("&[1; 2]", true),
            ("&[1 + 2; 2]", false),
            ("&[1; 1 + 2]", false),
            ("&Owner { field: 1, ..BASE }", true),
            ("&Owner { field: 1 + 2, ..BASE }", false),
            ("&Owner { field: 1, ..(BASE + OTHER) }", false),
            ("&Owner { first: 1, second: 1 + 2 }", false),
            ("&Owner {}", true),
            ("&[&1]", true),
            ("&[&mut 1]", false),
            ("&[&(1 + 2)]", false),
            ("&[-1]", true),
            ("&[-(1 + 2)]", false),
            ("&[!1]", false),
            ("&[Constructor(1)]", true),
            ("&[Constructor(1, 1 + 2)]", false),
            ("&[(factory())(1)]", false),
            ("&mut [1]", false),
            ("&1", false),
        ] {
            let text = format!("fn f() -> &'static Value {{ {expression} }}");
            let syntax = Syntax::of(&text);
            let expected = if admitted { vec![expression] } else { Vec::new() };
            assert_eq!(
                syntax.returned_borrows.iter().map(|span| &text[span.clone()]).collect::<Vec<_>>(),
                expected,
                "{expression}"
            );
        }
    }

    #[test]
    fn returned_borrows_follow_nested_returns_in_source_order() {
        for (text, expected) in [
            ("fn f()->&'static[i32;1]{{&[1]}}", vec!["&[1]"]),
            ("fn f(flag:bool)->&'static[i32;1]{if flag{return &[1];}&[2]}", vec!["&[1]", "&[2]"]),
            ("fn f(flag:bool)->&'static[i32;1]{if flag{&[1]}else{&[2]}}", vec!["&[1]", "&[2]"]),
            ("fn f(){let _=||&[1];}", vec!["&[1]"]),
            ("fn f(){let _=async{&[1]};}", vec!["&[1]"]),
            ("trait T{fn f()->&'static[i32;1]{&[1]}}", vec!["&[1]"]),
        ] {
            let syntax = Syntax::of(text);
            assert_eq!(
                syntax.returned_borrows.iter().map(|span| &text[span.clone()]).collect::<Vec<_>>(),
                expected,
                "{text}"
            );
            for span in &syntax.returned_borrows {
                assert_eq!(syntax.returned_borrow(span), Some(span), "{text}");
                assert_eq!(syntax.returned_borrow(&(span.start - 1..span.end)), None, "{text}");
            }
        }
    }

    #[test]
    fn returned_aggregate_borrows_follow_control_flow_and_transparent_wrappers() {
        for (text, expected) in [
            ("fn f()->&'static[i32;1]{&([1])}", vec!["&([1])"]),
            (
                "fn f(flag:bool)->&'static[i32]{(match flag {true=>&[1],false=>&[2]}) as &[i32]}",
                vec!["&[1]", "&[2]"],
            ),
            ("fn f()->&'static(i32,i32){&(1,-2)}", vec!["&(1,-2)"]),
            ("fn f()->&'static[i32;1]{&[(1)]}", vec!["&[(1)]"]),
            ("fn f()->&'static[i32;2]{&[1;2]}", vec!["&[1;2]"]),
            ("fn f()->&'static Owner{&Owner{field:1,..BASE}}", vec!["&Owner{field:1,..BASE}"]),
            ("fn f()->&'static[i32;1]{&[Constructor(1)]}", vec!["&[Constructor(1)]"]),
            ("fn f()->&'static[i32;1]{&[value.method()]}", vec![]),
            (
                "const fn make<const N:usize>()->usize{N} fn f()->&'static[usize;1]{&[make::<{const fn inner()->&'static[usize;1]{&[1]}inner()[0]}>()]}",
                vec!["&[make::<{const fn inner()->&'static[usize;1]{&[1]}inner()[0]}>()]"],
            ),
        ] {
            let syntax = Syntax::of(text);
            assert_eq!(
                syntax.returned_borrows.iter().map(|span| &text[span.clone()]).collect::<Vec<_>>(),
                expected,
                "{text}"
            );
        }
        let borrowed: Expr = syn::parse_str("&[1]").unwrap();
        let grouped = Expr::Group(syn::ExprGroup {
            attrs: Vec::new(),
            group_token: syn::token::Group::default(),
            expr: Box::new(borrowed.clone()),
        });
        let mut syntax = Syntax::default();
        syntax.returned(&grouped);
        assert_eq!(syntax.returned_borrows, vec![0..4]);
        let Expr::Reference(mut reference) = borrowed else { unreachable!() };
        reference.expr = Box::new(Expr::Group(syn::ExprGroup {
            attrs: Vec::new(),
            group_token: syn::token::Group::default(),
            expr: reference.expr,
        }));
        syntax.returned_borrows.clear();
        syntax.returned(&Expr::Reference(reference));
        assert_eq!(syntax.returned_borrows.len(), 1);
        assert!(Syntax::stable_borrow_shape(&grouped));
    }

    #[test]
    fn ordinary_inline_hints_are_preserved() {
        for attribute in ["#[inline]", "#[inline(never)]", "#[cfg_attr(all(), inline(never))]"] {
            let text = format!("{attribute} fn f() -> u8 {{ 11 }}");
            let start = text.find("11").unwrap();
            let span = start..start + 2;
            let site = AssignedMutant::from_parts(crate::schema::Ordinal::new(1), &span, "0", crate::ops::collect::Shape::Expr);
            assert_eq!(Syntax::of(&text).without_forced_inlining(&[&site]), text);
        }
    }

    #[test]
    fn inline_hint_selection_respects_both_body_boundaries() {
        let text = "#[inline(always)] fn first() -> u8 { 11 }\nfn second() -> u8 { 22 }";
        let body = text.find('{').unwrap()..text.find('}').unwrap() + 1;
        let rewritten = "#[inline(never )] fn first() -> u8 { 11 }\nfn second() -> u8 { 22 }";
        for (span, expected) in [
            (body.clone(), rewritten),
            (body.start + 1..body.end, rewritten),
            (0..body.end, text),
            (body.start + 1..text.find("22").unwrap() + 2, text),
            (body.end..body.end + 1, text),
        ] {
            let site = AssignedMutant::from_parts(crate::schema::Ordinal::new(1), &span, "0", crate::ops::collect::Shape::Expr);
            assert_eq!(Syntax::of(text).without_forced_inlining(&[&site]), expected, "{span:?}");
        }
    }

    #[test]
    fn canonical_spans_preserve_doc_comments_but_skip_ordinary_trivia() {
        for (comment, documentation) in [
            ("//! inner\n", true),
            ("/*! inner */", true),
            ("/// outer\n", true),
            ("/** outer */", true),
            ("// ordinary\n", false),
            ("//// ordinary\n", false),
            ("// ordinary //!\n", false),
            ("// ordinary ///\n", false),
            ("// ordinary ////\n", false),
            ("/* ordinary */", false),
            ("/*** ordinary */", false),
            ("/**/", false),
        ] {
            let text = format!("xx  {comment}  {{ 1 }} + 2 \n");
            let span = 2..text.len();
            let canonical = Syntax::canonical(&text, &span);
            let expected = if documentation { 4 } else { text.find("{ 1 }").unwrap() };
            assert_eq!(canonical, expected..text.find(" \n").unwrap(), "{comment:?}");
        }
        let text = " \t/* first */ // second\n { 1 } + 2 ";
        assert_eq!(Syntax::canonical(text, &(0..text.len())), 25..34);
    }

    #[test]
    fn canonical_trivia_queries_find_the_original_block_leading_expression() {
        for prefix in ["  ", "/* ordinary */ ", "//// ordinary\n", "/// outer\n", "/** outer */ "] {
            let text = format!("{prefix}{{ 1 }} + 2  ");
            let syntax = Syntax::of(&text);
            assert!(syntax.block_leading(&(0..text.len())), "{text:?}");
        }
    }

    #[test]
    fn return_queries_include_tokens_at_both_exact_span_boundaries() {
        let text = "return";
        let syntax = Syntax::of(text);
        assert_eq!(syntax.returns(&(0..6)), vec![0..6]);
        let text = "{ return return 1; }";
        let syntax = Syntax::of(text);
        assert_eq!(syntax.returns(&(0..text.len())), vec![2..8, 9..15]);
        assert_eq!(syntax.returns(&(2..17)), vec![2..8, 9..15]);
        assert_eq!(syntax.returns(&(9..17)), vec![9..15]);
    }

    #[test]
    fn nested_return_scopes_are_indexed_without_leaking_into_the_enclosing_block() {
        let text = "{ let closure = || { return 1; }; let future = async { return 2; }; struct S; impl S { fn method() { return 3; } } trait T { fn defaulted() { return 4; } } return 5; }";
        let syntax = Syntax::of(text);
        for value in 1..=4 {
            let body = format!("{{ return {value}; }}");
            let start = text.find(&body).unwrap();
            assert_eq!(syntax.returns(&(start..start + body.len())), vec![start + 2..start + 8], "{body}");
            assert_eq!(syntax.returns(&(start + 2..start + 10)), vec![start + 2..start + 8], "{body}");
        }
        let outer = text.find("return 5").unwrap();
        assert_eq!(syntax.returns(&(0..text.len())), vec![outer..outer + 6]);
    }
}
