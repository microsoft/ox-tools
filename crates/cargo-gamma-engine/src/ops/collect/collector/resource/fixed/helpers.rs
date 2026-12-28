// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use quote::ToTokens as _;
use syn::{BinOp, Expr, FnArg, Pat, ReturnType, Stmt, Type, UnOp};

use super::{Binding, Machine, Value, bare_name, binary, primitive_type};
use crate::{HashMap, HashSet};

fn kind(ty: &Type) -> Option<Binding> {
    if !matches!(ty, Type::Path(path) if path.attrs.is_empty() && path.qself.is_none())
        && !matches!(ty, Type::Reference(reference) if reference.attrs.is_empty())
    {
        return None;
    }
    match ty {
        Type::Path(path) if path.path.is_ident("usize") => Some(Binding::Integer),
        Type::Path(path) if path.path.is_ident("bool") => Some(Binding::Bool),
        Type::Path(path) if path.path.is_ident("char") => Some(Binding::Char),
        Type::Reference(reference)
            if reference.mutability.is_none()
                && matches!(&*reference.elem, Type::Path(path) if path.attrs.is_empty() && path.qself.is_none() && path.path.is_ident("str")) =>
        {
            Some(Binding::StrReference)
        }
        _ => primitive_type(ty).map(Binding::Primitive),
    }
}

pub(in super::super) fn eligible(function: &syn::ItemFn) -> bool {
    function.sig.generics.params.is_empty()
        && function.sig.asyncness.is_none()
        && matches!(function.sig.safety, syn::Safety::Default)
        && function.sig.abi.is_none()
        && function.sig.inputs.len() <= 8
        && function.block.stmts.len() <= 1
        && function.sig.inputs.iter().all(|parameter| {
            matches!(parameter, FnArg::Typed(parameter) if parameter.attrs.is_empty()
                && matches!(&*parameter.pat, Pat::Ident(pattern) if pattern.attrs.is_empty()
                    && pattern.by_ref.is_none() && pattern.subpat.is_none()))
        })
}

fn nested<'a>(values: HashMap<String, Value>, machine: &Machine<'a>) -> Machine<'a> {
    Machine {
        values,
        budget: machine.budget,
        writes: HashSet::default(),
        locals: HashSet::default(),
        facts: HashMap::default(),
        helpers: None,
        restarts: false, // #[gamma::skip(literal.bool_flip, tag = "equivalent", reason = "Both callers evaluate only a scalar tail or assignment operand; restart state is read only by statement execution.")]
        numeric_names: machine.numeric_names,
        stable_calls: None,
        paths: HashMap::default(),
        assumptions: Vec::new(),
        retry: None,
        breaks: false, // #[gamma::skip(literal.bool_flip, tag = "equivalent", reason = "Both callers evaluate only a scalar tail or assignment operand; scalar evaluation does not read break state.")]
    }
}

pub(super) fn eval(machine: &mut Machine<'_>, call: &syn::ExprCall) -> Option<Value> {
    if !machine.numeric_names {
        return None;
    }
    if bare_name(&call.func).is_some_and(|name| machine.values.contains_key(&name)) {
        return None;
    }
    let function = machine.helpers?.get(&call.func.to_token_stream().to_string())?;
    if !eligible(function) || function.sig.inputs.len() != call.args.len() {
        return None;
    }
    let ReturnType::Type(_, result) = &function.sig.output else {
        return None;
    };
    let result = kind(result)?;
    let [Stmt::Expr(tail, None)] = function.block.stmts.as_slice() else {
        return None;
    };
    let mut values = HashMap::default();
    for (parameter, argument) in function.sig.inputs.iter().zip(&call.args) {
        let FnArg::Typed(parameter) = parameter else { return None };
        let Pat::Ident(pattern) = &*parameter.pat else { return None };
        let expected = kind(&parameter.ty)?;
        let value = machine.eval(argument, Some(expected))?;
        if value.kind() != expected {
            return None;
        }
        let _old = values.insert(pattern.ident.to_string(), value);
    }
    let mut nested = nested(values, machine);
    let value = nested.eval(tail, Some(result));
    machine.budget = nested.budget;
    value.filter(|value| value.kind() == result)
}

pub(super) fn effect(machine: &mut Machine<'_>, call: &syn::ExprCall) -> Option<()> {
    if !machine.numeric_names || !call.attrs.is_empty() {
        return None;
    }
    // #[gamma::skip(try.propagate_to_unwrap, reason = "Machine::effect already found this callee in the same helper map.", tag = "equivalent")]
    let function = machine.helpers?.get(&call.func.to_token_stream().to_string())?;
    if !eligible(function) || function.sig.inputs.len() != call.args.len() || !matches!(&function.sig.output, ReturnType::Default) {
        return None;
    }
    if bare_name(&call.func).is_some_and(|name| machine.values.contains_key(&name)) {
        return None;
    }
    let mut values = HashMap::default();
    let mut target = None;
    for (parameter, argument) in function.sig.inputs.iter().zip(&call.args) {
        // #[gamma::skip(option.none_to_some, reason = "eligible already requires every input to be typed.", tag = "equivalent")]
        let FnArg::Typed(parameter) = parameter else { return None };
        // #[gamma::skip(option.none_to_some, reason = "eligible already requires an identifier pattern for every input.", tag = "equivalent")]
        let Pat::Ident(pattern) = &*parameter.pat else { return None };
        let name = pattern.ident.to_string();
        if let Type::Reference(reference) = &*parameter.ty
            && reference.attrs.is_empty()
            && reference.mutability.is_some()
            && kind(&reference.elem) == Some(Binding::Integer)
        {
            let Expr::Reference(argument) = argument else { return None };
            if !argument.attrs.is_empty() || argument.mutability.is_none() || target.is_some() {
                return None;
            }
            let place = bare_name(&argument.expr)?;
            let value = machine.values.get(&place)?.clone();
            if value.kind() != Binding::Integer {
                return None;
            }
            target = Some((name.clone(), place, value.clone()));
            let _old = values.insert(name, Value::Reference(Box::new(value)));
            continue;
        }
        let expected = kind(&parameter.ty)?;
        let value = machine.eval(argument, Some(expected))?;
        if value.kind() != expected {
            return None;
        }
        let _old = values.insert(name, value);
    }
    let (parameter, place, left) = target?;
    if function.block.stmts.is_empty() {
        return Some(());
    }
    let [Stmt::Expr(Expr::Binary(assignment), Some(_))] = function.block.stmts.as_slice() else {
        return None;
    };
    let Expr::Unary(pointer) = &*assignment.left else { return None };
    if !assignment.attrs.is_empty()
        || !pointer.attrs.is_empty()
        || !matches!(pointer.op, UnOp::Deref(_))
        || bare_name(&pointer.expr).as_deref() != Some(&parameter)
    {
        return None;
    }
    let op = match assignment.op {
        BinOp::AddAssign(_) => syn::parse_quote!(+),
        BinOp::SubAssign(_) => syn::parse_quote!(-),
        BinOp::MulAssign(_) => syn::parse_quote!(*),
        _ => return None,
    };
    let mut nested = nested(values, machine);
    let right = nested.eval(&assignment.right, Some(Binding::Integer));
    machine.budget = nested.budget;
    let value = binary(&op, left, right?)?;
    let _old = machine.values.insert(place.clone(), value);
    let _new = machine.writes.insert(place);
    Some(())
}
