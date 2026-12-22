// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use syn::{BinOp, Expr, ExprCall, ExprMethodCall, Lit, PathArguments, Stmt, Type};

use super::indexes::import_target;
use super::noop::LocalCalls;
use super::predicates::{expr_attrs, stmt_attrs};
use super::{Collector, types, values};
use crate::cfg::Verdict;
use crate::parse::Extent as _;

impl Collector<'_> {
    pub(super) fn try_is_infallible(&self, expression: &Expr) -> bool {
        if !self.resource_transparent || !self.local_calls.scope_is_transparent(&self.scope_path) {
            return false;
        }
        let Some(expression) = transparent(expression) else {
            return false;
        };
        if let Some((destination, argument)) = self.integer_conversion(expression)
            && let Some(source) = self.integer_expression(argument)
        {
            return contains(destination, source);
        }
        let Expr::MethodCall(call) = expression else {
            return false;
        };
        if !plain_method(call) || !self.closed_method(call.method.to_string().as_str()) {
            return false;
        }
        let Some(receiver) = self.inferred_expression_type(&call.receiver) else {
            return false;
        };
        let types = self.types();
        let mut receiver = types.resolve_alias(&receiver);
        while let Type::Reference(reference) = values::strip(receiver) {
            // #[gamma::skip(stmt.delete_assign, tag = "timeout", reason = "Without reassignment the same reference layer is inspected forever.")]
            receiver = types.resolve_alias(&reference.elem);
        }
        let Type::Array(array) = values::strip(receiver) else {
            return false;
        };
        let Some(length) = integer_literal(&array.len) else {
            return false;
        };
        match call.method.to_string().as_str() {
            "get" | "get_mut" => call.args.len() == 1 && integer_literal(&call.args[0]).is_some_and(|index| index < length),
            "first" | "first_mut" | "last" | "last_mut" => call.args.is_empty() && length != 0,
            _ => false,
        }
    }

    pub(super) fn record_infallible_try(&mut self, previous: &Stmt, statement: &Stmt) {
        if !self.resource_transparent
            || !self.local_calls.scope_is_transparent(&self.scope_path)
            || !LocalCalls::nontransforming_attributes(stmt_attrs(statement))
            || !LocalCalls::nontransforming_attributes(stmt_attrs(previous))
            || !self.cfg.guaranteed_for(stmt_attrs(previous))
        {
            return;
        }
        let Stmt::Expr(Expr::If(guard), _) = previous else {
            return;
        };
        if guard.else_branch.is_some() || guard.then_branch.stmts.len() != 1 {
            return;
        }
        let Stmt::Expr(Expr::Return(returned), _) = &guard.then_branch.stmts[0] else {
            return;
        };
        if !LocalCalls::nontransforming_attributes(&returned.attrs) || !self.cfg.guaranteed_for(&returned.attrs) {
            return;
        }
        let Some(Expr::Binary(condition)) = transparent(&guard.cond) else {
            return;
        };
        let expression = match statement {
            Stmt::Local(local) => local.init.as_ref().filter(|init| init.diverge.is_none()).map(|init| &*init.expr),
            Stmt::Expr(expression, _) => Some(expression),
            _ => None,
        };
        let Some(Expr::Try(tried)) = expression.and_then(transparent) else {
            return;
        };
        let Some(expression) = transparent(&tried.expr) else {
            return;
        };
        let proven = if let Expr::MethodCall(call) = expression
            && matches!(call.method.to_string().as_str(), "get" | "get_mut")
            && plain_method(call)
            && call.args.len() == 1
            && self.closed_method(call.method.to_string().as_str())
            && self.slice_receiver(&call.receiver)
            && self.pure_value(&call.args[0])
            && (integer_literal(&call.args[0]).is_some()
                || self
                    .inferred_expression_type(&call.args[0])
                    .is_some_and(|ty| self.types().supports_primitive_type(&ty, "usize")))
        {
            match condition.op {
                BinOp::Ge(_) => self.same_value(&condition.left, &call.args[0]) && self.length_of(&condition.right, &call.receiver),
                BinOp::Le(_) => self.same_value(&condition.right, &call.args[0]) && self.length_of(&condition.left, &call.receiver),
                _ => false,
            }
        } else if let Some((destination, argument)) = self.integer_conversion(expression)
            && self.integer_expression(argument).is_some_and(|(signed, _)| !signed)
            && self.same_value(&condition.left, argument)
            && let Some(limit) = integer_literal(&condition.right)
        {
            let maximum = match condition.op {
                BinOp::Ge(_) => limit.checked_sub(1),
                BinOp::Gt(_) => Some(limit),
                _ => None,
            };
            maximum.is_some_and(|maximum| maximum <= positive_max(destination))
        } else {
            false
        };
        if proven {
            let _inserted = self.infallible_tries.insert(tried.extent().byte_range());
        }
    }

    fn integer_conversion<'a>(&self, expression: &'a Expr) -> Option<((bool, u32), &'a Expr)> {
        let expression = match expression {
            Expr::MethodCall(call) if call.method == "ok" && plain_method(call) && call.args.is_empty() => transparent(&call.receiver)?,
            expression => expression,
        };
        let Expr::Call(ExprCall { func, args, .. }) = expression else {
            return None;
        };
        let Expr::Path(path) = transparent(func)? else {
            return None;
        };
        if path.qself.is_some() || args.len() != 1 {
            return None;
        }
        let mut owner = path.path.clone();
        let method = owner
            .segments
            .pop()
            .expect("a parsed expression path contains at least one segment");
        if method.ident != "try_from" || !matches!(method.arguments, PathArguments::None) {
            return None;
        }
        // An explicit trait import also works before the 2021 prelude. Do not infer the
        // trait from its method name or from the edition of Gamma itself.
        let imports = self.current_imports();
        imports.get("TryFrom")?.as_ref()?;
        if !self.types().unshadowed_type_path(&syn::parse_quote!(TryFrom)).is_some_and(|path| {
            matches!(path.as_slice(), [root, module, name]
                if matches!(root.as_str(), "std" | "core") && module == "convert" && name == "TryFrom")
        }) {
            return None;
        }
        let target = Type::Path(syn::TypePath {
            attrs: Vec::new(),
            qself: None,
            path: owner,
        });
        Some((self.integer_type(&target)?, &args[0]))
    }

    fn integer_expression(&self, expression: &Expr) -> Option<(bool, u32)> {
        let expression = transparent(expression)?;
        let ty = match expression {
            Expr::Path(_) => self.inferred_expression_type(expression)?,
            Expr::Cast(cast) if transparent(&cast.expr).is_some() => (*cast.ty).clone(),
            Expr::Lit(literal) => {
                let Lit::Int(integer) = &literal.lit else { return None };
                let ty = syn::parse_str::<Type>(integer.suffix()).ok()?;
                if !self.types().supports_primitive_type(&ty, integer.suffix()) {
                    return None;
                }
                ty
            }
            Expr::MethodCall(call) if call.method == "len" && call.args.is_empty() && plain_method(call) => {
                if !self.slice_receiver(&call.receiver)
                    || !self.closed_method("len")
                    || !self.types().supports_primitive_type(&syn::parse_quote!(usize), "usize")
                {
                    // #[gamma::skip(return_value.default, reason = "The default Option<(bool, u32)> value is the same None returned here.", tag = "equivalent")]
                    return None;
                }
                syn::parse_quote!(usize)
            }
            _ => return None,
        };
        self.integer_type(&ty)
    }

    fn integer_type(&self, ty: &Type) -> Option<(bool, u32)> {
        let types = self.types();
        for (name, signed, bits) in
            // #[gamma::skip(collection.reverse_array, reason = "Each resolved primitive matches at most one name, so lookup order cannot change its range.", tag = "equivalent")]
            [
                ("u8", false, 8),
                ("u16", false, 16),
                ("u32", false, 32),
                ("u64", false, 64),
                ("u128", false, 128),
                ("i8", true, 8),
                ("i16", true, 16),
                ("i32", true, 32),
                ("i64", true, 64),
                ("i128", true, 128),
            ]
        {
            if types.supports_primitive_type(ty, name) {
                return Some((signed, bits));
            }
        }
        for (name, signed) in
            // #[gamma::skip(collection.reverse_array, reason = "A resolved primitive cannot be both usize and isize, so lookup order cannot change its range.", tag = "equivalent")]
            [("usize", false), ("isize", true)]
        {
            if types.supports_primitive_type(ty, name) {
                return
                // #[gamma::skip(collection.reverse_array, reason = "A supported Rust target has exactly one target_pointer_width, so lookup order cannot change the matching width.", tag = "equivalent")]
                [16, 32, 64, 128].into_iter().find_map(|bits| {
                    (self.cfg.decide_str(&format!("target_pointer_width = \"{bits}\"")) == Verdict::Yes).then_some((signed, bits))
                });
            }
        }
        None
    }

    fn slice_receiver(&self, expression: &Expr) -> bool {
        let Some(expression) = transparent(expression) else { return false };
        if !matches!(expression, Expr::Path(path) if path.qself.is_none() && path.path.get_ident().is_some()) {
            return false;
        }
        let Some(receiver) = self.inferred_expression_type(expression) else {
            return false;
        };
        let types = self.types();
        let mut receiver = types.resolve_alias(&receiver);
        while let Type::Reference(reference) = values::strip(receiver) {
            // #[gamma::skip(stmt.delete_assign, tag = "timeout", reason = "Without reassignment the same reference layer is inspected forever.")]
            receiver = types.resolve_alias(&reference.elem);
        }
        matches!(values::strip(receiver), Type::Array(_) | Type::Slice(_))
            || types.supports_primitive_type(receiver, "str")
            || types.supports_string_api(receiver)
            || types.supports_collection_api(receiver) && types.standard_type_name(receiver).as_deref() == Some("Vec")
    }

    fn pure_value(&self, expression: &Expr) -> bool {
        let Some(expression) = transparent(expression) else {
            // #[gamma::skip(literal.bool_flip, reason = "Both proof paths also normalize this operand in same_value, which rejects attributed operands independently.", tag = "equivalent")]
            return false;
        };
        match expression {
            Expr::Path(path) => path.path.get_ident().is_some(),
            Expr::Lit(literal) => matches!(literal.lit, Lit::Int(_)),
            Expr::MethodCall(call) => {
                // #[gamma::skip(logical.and_remove_right, reason = "Every proof using this length call independently requires a closed len method.", tag = "equivalent")]
                (
                    // #[gamma::skip(logical.and_remove_left, logical.and_remove_right, logical.and_to_or, reason = "Integer conversions already check this length grammar. Slice indexes need an inferred usize, but standard length calls have no inferred return type and local methods cannot have a closed standard-slice receiver.", tag = "equivalent")]
                    call.method == "len" && plain_method(call) && call.args.is_empty() && self.slice_receiver(&call.receiver)
                ) && self.closed_method(
                    // #[gamma::skip(literal.str_to_empty, reason = "The caller independently requires a closed len method, which also implies that the empty method name passes these same scope and import checks.", tag = "equivalent")]
                    "len",
                )
            }
            _ => false,
        }
    }

    fn same_value(&self, left: &Expr, right: &Expr) -> bool {
        let (Some(left), Some(right)) = (transparent(left), transparent(right)) else {
            return false;
        };
        self.pure_value(left) && self.text_of(left.extent()) == self.text_of(right.extent())
    }

    fn length_of(&self, expression: &Expr, receiver: &Expr) -> bool {
        let Some(Expr::MethodCall(call)) = transparent(expression) else {
            return false;
        };
        call.method == "len"
            && plain_method(call)
            && call.args.is_empty()
            && self.closed_method("len")
            && self.same_value(&call.receiver, receiver)
    }

    fn closed_method(&self, method: &str) -> bool {
        if !self.calls.method_name_absent(method) {
            return false;
        }
        let imports = self.current_imports();
        let inline = imports
            .get(types::LOCAL_MODULE)
            .and_then(Option::as_ref)
            .map_or(&[][..], Vec::as_slice);
        let sources = self.defaults.resource_sources();
        sources.closed_methods_for(self.file.path.as_ref(), inline)
            && sources.method_imports_closed_for(
                self.file.path.as_ref(),
                inline,
                imports
                    .iter()
                    .filter(|(name, _)| {
                        !matches!(name.as_str(), types::LOCAL_MODULE | types::BLOCK_TYPES | types::SOURCE_FILE)
                            && !name.starts_with(super::indexes::EXTERN_ROOT_PREFIX)
                    })
                    .map(|(_, path)| path.as_deref().map(import_target)),
            )
    }
}

fn transparent(expression: &Expr) -> Option<&Expr> {
    if !LocalCalls::nontransforming_attributes(expr_attrs(expression)) {
        return None;
    }
    match expression {
        Expr::Paren(paren) => transparent(&paren.expr),
        Expr::Group(group) => transparent(&group.expr),
        expression => Some(expression),
    }
}

fn plain_method(call: &ExprMethodCall) -> bool {
    call.turbofish.is_none()
}

fn integer_literal(expression: &Expr) -> Option<u128> {
    let Expr::Lit(literal) = transparent(expression)? else {
        return None;
    };
    let Lit::Int(integer) = &literal.lit else { return None };
    integer.base10_parse().ok()
}

fn contains((destination_signed, destination_bits): (bool, u32), (source_signed, source_bits): (bool, u32)) -> bool {
    match (destination_signed, source_signed) {
        (false, true) => false,
        (true, false) => destination_bits > source_bits,
        _ => destination_bits >= source_bits,
    }
}

fn positive_max((signed, bits): (bool, u32)) -> u128 {
    u128::MAX >> (128 - bits + u32::from(signed))
}
