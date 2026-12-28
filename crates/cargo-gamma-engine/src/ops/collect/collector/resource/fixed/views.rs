// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use syn::{Expr, Lit, Pat, UnOp};

use super::{Binding, Machine, Primitive, Value, identity};

pub(super) fn condition(machine: &mut Machine<'_>, expression: &Expr) -> Option<Value> {
    let Expr::Let(node) = expression else {
        return machine.eval(
            expression,
            // #[gamma::skip(option.some_to_none, reason = "This nonprimitive expected-kind hint enables no additional evaluator form; successful values determine their own kind.", tag = "equivalent")]
            Some(Binding::Bool),
        );
    };
    if !node.attrs.is_empty() || !machine.stable_calls?.contains_key(super::super::STANDARD_OPTION) || machine.values.contains_key("Some") {
        return None;
    }
    let Pat::TupleStruct(pattern) = &*node.pat else { return None };
    if !pattern.attrs.is_empty() || !pattern.path.is_ident("Some") || pattern.elems.len() != 1 {
        return None;
    }
    let Value::Optional(value) = machine.eval(&node.expr, None)? else {
        return None;
    };
    let key = identity(format_args!("some:{value:?}"))?;
    bind(machine, &pattern.elems[0], *value)?;
    Some(Value::Symbol(key, Binding::Bool))
}

fn bind(machine: &mut Machine<'_>, pattern: &Pat, value: Value) -> Option<()> {
    machine.spend()?;
    match (pattern, value) {
        (Pat::Ident(pattern), value) if pattern.attrs.is_empty() && pattern.by_ref.is_none() && pattern.subpat.is_none() => {
            if machine
                .values
                .get(&pattern.ident.to_string())
                .is_some_and(|existing| existing != &value)
            {
                return None;
            }
            let _old = machine.values.insert(pattern.ident.to_string(), value);
            Some(())
        }
        (Pat::Wild(pattern), _) if pattern.attrs.is_empty() => Some(()),
        (Pat::Reference(pattern), Value::Reference(value)) if pattern.attrs.is_empty() && pattern.mutability.is_none() => {
            bind(machine, &pattern.pat, *value)
        }
        (Pat::Tuple(pattern), Value::Tuple(values))
            if pattern.attrs.is_empty() && pattern.elems.len() == values.len() && values.len() <= 2 =>
        {
            for (pattern, value) in pattern.elems.iter().zip(values) {
                bind(machine, pattern, value)?;
            }
            Some(())
        }
        _ => None,
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "the bounded view grammar shares typed values and one evaluation budget"
)]
pub(super) fn eval(machine: &mut Machine<'_>, expression: &Expr) -> Option<Value> {
    match expression {
        Expr::Lit(node) if node.attrs.is_empty() => match &node.lit {
            Lit::Byte(value) => Some(Value::Int(u128::from(value.value()), Primitive::Unsigned(8))),
            _ => None,
        },
        Expr::Unary(node) if node.attrs.is_empty() && matches!(node.op, UnOp::Deref(_)) => {
            let Value::Reference(value) = machine.eval(&node.expr, None)? else {
                return None;
            };
            Some(*value)
        }
        Expr::Index(node) if node.attrs.is_empty() => {
            let receiver = machine.eval(&node.expr, None)?;
            if receiver.kind() == Binding::StrReference {
                let Expr::Range(range) = &*node.index else { return None };
                if !range.attrs.is_empty() {
                    return None;
                }
                let start = match &range.start {
                    Some(start) => machine.eval(start, Some(Binding::Integer))?,
                    None => Value::IntegerZero,
                };
                let end = match &range.end {
                    Some(end) => Some(machine.eval(end, Some(Binding::Integer))?),
                    None => None,
                };
                if start.kind() != Binding::Integer || end.as_ref().is_some_and(|end| end.kind() != Binding::Integer) {
                    return None;
                }
                if start == Value::IntegerZero && end.is_none() {
                    return Some(receiver);
                }
                return Some(Value::Symbol(
                    identity(format_args!("{receiver:?}[{start:?}{:?}{end:?}]", range.limits))?,
                    Binding::StrReference,
                ));
            }
            if receiver.kind() != Binding::Bytes {
                return None;
            }
            let at = machine.eval(&node.index, Some(Binding::Integer))?;
            if at.kind() != Binding::Integer {
                return None;
            }
            Some(Value::Symbol(
                identity(format_args!("{receiver:?}[{at:?}]"))?,
                Binding::Primitive(Primitive::Unsigned(8)),
            ))
        }
        Expr::MethodCall(call) if call.attrs.is_empty() && call.turbofish.is_none() => {
            let method = call.method.to_string();
            if !matches!(
                method.as_str(),
                "peek" | "as_bytes" | "is_empty" | "find" | "get" | "is_some" | "is_none" | "is_some_and"
            ) && !scalar_predicate(Binding::Char, &method)
            {
                return None;
            }
            let receiver = machine.eval(&call.receiver, None)?;
            if method == "peek" && call.args.is_empty() {
                let element = match receiver.kind() {
                    Binding::PeekableChars => Value::Symbol(identity(format_args!("{receiver:?}.char"))?, Binding::Char),
                    Binding::PeekableCharIndices => Value::Tuple(vec![
                        Value::Symbol(identity(format_args!("{receiver:?}.index"))?, Binding::Integer),
                        Value::Symbol(identity(format_args!("{receiver:?}.char"))?, Binding::Char),
                    ]),
                    _ => return None,
                };
                return Some(Value::Optional(Box::new(Value::Reference(Box::new(element)))));
            }
            if matches!(receiver.kind(), Binding::StrReference | Binding::String) {
                if method == "as_bytes" && call.args.is_empty() {
                    return Some(Value::Symbol(identity(format_args!("{receiver:?}.bytes"))?, Binding::Bytes));
                }
                if method == "is_empty" && call.args.is_empty() {
                    return Some(Value::Symbol(identity(format_args!("{receiver:?}.empty"))?, Binding::Bool));
                }
                if method == "find" && call.args.len() == 1 {
                    let Expr::Lit(literal) = &call.args[0] else { return None };
                    if !literal.attrs.is_empty() || !matches!(&literal.lit, Lit::Str(value) if !value.value().is_empty()) {
                        return None;
                    }
                    return Some(Value::Optional(Box::new(Value::Symbol(
                        identity(format_args!("{receiver:?}.find({literal:?})"))?,
                        Binding::Integer,
                    ))));
                }
            }
            if receiver.kind() == Binding::Bytes && method == "get" && call.args.len() == 1 {
                let index = machine.eval(&call.args[0], Some(Binding::Integer))?;
                if index.kind() != Binding::Integer {
                    return None;
                }
                return Some(Value::Optional(Box::new(Value::Reference(Box::new(Value::Symbol(
                    identity(format_args!("{receiver:?}.get({index:?})"))?,
                    Binding::Primitive(Primitive::Unsigned(8)),
                ))))));
            }
            if let Value::Optional(value) = &receiver {
                if matches!(method.as_str(), "is_some" | "is_none") && call.args.is_empty() {
                    return Some(Value::Symbol(identity(format_args!("{receiver:?}.{method}"))?, Binding::Bool));
                }
                if method == "is_some_and" && call.args.len() == 1 {
                    let predicate = predicate(machine, &call.args[0], value)?;
                    if predicate == Value::Bool(false) {
                        return Some(predicate);
                    }
                    return Some(Value::Symbol(
                        identity(format_args!("{receiver:?}.predicate({predicate:?})"))?,
                        Binding::Bool,
                    ));
                }
            }
            let scalar = match &receiver {
                Value::Reference(value) => &**value,
                value => value,
            };
            if call.args.is_empty() && scalar_predicate(scalar.kind(), &method) {
                return Some(Value::Symbol(identity(format_args!("{scalar:?}.{method}"))?, Binding::Bool));
            }
            None
        }
        _ => None,
    }
}

fn scalar_predicate(kind: Binding, method: &str) -> bool {
    matches!(kind, Binding::Char | Binding::Primitive(Primitive::Unsigned(8)))
        && (matches!(method, "is_ascii" | "is_ascii_whitespace" | "is_ascii_digit")
            || kind == Binding::Char && matches!(method, "is_whitespace" | "is_alphanumeric"))
}

fn predicate(machine: &mut Machine<'_>, expression: &Expr, value: &Value) -> Option<Value> {
    if let Expr::Path(path) = expression
        && path.attrs.is_empty()
        && path.qself.is_none()
        && path.path.leading_colon.is_none()
        && path.path.segments.len() == 2
        && machine.numeric_names
        && path
            .path
            .segments
            .iter()
            .all(|part| matches!(part.arguments, syn::PathArguments::None))
        && path.path.segments[0].ident == "u8"
        && let Value::Reference(value) = value
        && value.kind() == Binding::Primitive(Primitive::Unsigned(8))
    {
        let method = path.path.segments[1].ident.to_string();
        return scalar_predicate(value.kind(), &method)
            .then(|| identity(format_args!("{value:?}.{method}")).map(|key| Value::Symbol(key, Binding::Bool)))
            .flatten();
    }
    let Expr::Closure(closure) = expression else { return None };
    if !closure.attrs.is_empty() || closure.asyncness.is_some() || closure.inputs.len() != 1 {
        return None;
    }
    let mut values = machine.values.clone();
    machine.values.clear();
    let result = bind(machine, &closure.inputs[0], value.clone()).and_then(|()| {
        machine.eval(
            &closure.body,
            // #[gamma::skip(option.some_to_none, reason = "This nonprimitive expected-kind hint enables no additional evaluator form; successful values determine their own kind.", tag = "equivalent")]
            Some(Binding::Bool),
        )
    });
    std::mem::swap(&mut machine.values, &mut values);
    result.filter(|value| value.kind() == Binding::Bool)
}
