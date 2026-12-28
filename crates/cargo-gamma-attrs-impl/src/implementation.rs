// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use core::fmt::{self, Display, Formatter};
use core::mem;

use proc_macro2::{Delimiter, Group, Literal, TokenStream, TokenTree};
use quote::ToTokens as _;
use syn::parse::Parser as _;
use syn::punctuated::Punctuated;
use syn::{Block, Expr, ImplItemFn, ItemFn, Token, TraitItemFn};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ResourceError {
    MalformedName,
    NonPortableName,
    NonTestFunction,
    UnsupportedItem,
    ExternalModule,
    ExcessiveArgumentNesting,
    ExcessiveItemNesting,
}

impl Display for ResourceError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::MalformedName => "expected one string literal, as in `#[gamma::resource(\"cargo-subprocess\")]`",
            Self::NonPortableName => {
                "resource name must start with an ASCII letter and contain only ASCII letters, digits, `.`, `_`, or `-`"
            }
            Self::NonTestFunction => "resource annotations on functions require a test attribute such as `#[test]` or `#[tokio::test]`",
            Self::UnsupportedItem => "resource annotations may only be applied to test functions or test modules",
            Self::ExternalModule => "resource annotations on modules require an inline module body",
            Self::ExcessiveArgumentNesting => "resource arguments nest too deeply to be safely parsed",
            Self::ExcessiveItemNesting => "resource item nests too deeply to be safely parsed",
        })
    }
}

enum ResourceTarget {
    Function { suffix: String, marker_attributes: TokenStream },
    Module,
}

/// Private wire-format literals shared conceptually with cargo-gamma's harness-listing decoder.
const RESOURCE_MARKER_PREFIX: &str = "__cargo_gamma_resource_";
const RESOURCE_TEST_SEPARATOR: &str = "test_";
const RESOURCE_BINARY_SUFFIX: &str = "binary";

/// Validates the argument list of `#[gamma::<name>]` and returns the item untouched.
///
/// A well-formed attribute expands to exactly the item it was written on: these macros exist so
/// that `cargo-gamma` can see a suppression in the source, not to rewrite anything. A malformed
/// one expands to the item preceded by a `compile_error!`, so the item itself still parses and the
/// user gets one clear diagnostic rather than a cascade of follow-on errors.
#[must_use]
pub fn inert(name: &str, attr: TokenStream, item: TokenStream) -> TokenStream {
    validated_item(name, validate(attr), item)
}

/// Validates a timeout-multiplier attribute and returns the item untouched.
#[must_use]
pub fn inert_timeout(name: &str, attr: &TokenStream, item: TokenStream) -> TokenStream {
    validated_item(name, validate_timeout_multiplier(attr), item)
}

/// Emits an ignored test marker carrying one test resource name.
///
/// The marker is discovered through the test harness's ordinary `--list` output. Encoding both
/// names into an identifier lets the harness add the enclosing module path, so cargo-gamma learns
/// the exact fully qualified test name without source-path heuristics or runtime registration.
#[must_use]
pub fn resource(attr: TokenStream, item: TokenStream) -> TokenStream {
    if exceeds_nesting_limit(&attr, NESTING_LIMIT) {
        return invalid_resource(ResourceError::ExcessiveArgumentNesting, item);
    }
    if exceeds_nesting_limit(&item, NESTING_LIMIT) {
        return invalid_resource(ResourceError::ExcessiveItemNesting, item);
    }

    let resource = match syn::parse2::<syn::LitStr>(attr) {
        Ok(resource) => {
            let resource = resource.value();
            if !valid_resource_name(&resource) {
                return invalid_resource(ResourceError::NonPortableName, item);
            }
            resource
        }
        Err(_cause) => return invalid_resource(ResourceError::MalformedName, item),
    };

    let target = if let Ok(function) = syn::parse2::<ItemFn>(item.clone()) {
        let Some(marker_attributes) = test_marker_attributes(&function) else {
            return invalid_resource(ResourceError::NonTestFunction, item);
        };
        ResourceTarget::Function {
            suffix: format!(
                "{RESOURCE_TEST_SEPARATOR}{}",
                hex(function.sig.ident.to_string().trim_start_matches("r#").as_bytes())
            ),
            marker_attributes,
        }
    } else if syn::parse2::<syn::ItemMod>(item.clone()).is_ok() {
        ResourceTarget::Module
    } else {
        return invalid_resource(ResourceError::UnsupportedItem, item);
    };
    let suffix = match &target {
        ResourceTarget::Function { suffix, .. } => suffix.as_str(),
        ResourceTarget::Module => RESOURCE_BINARY_SUFFIX,
    };
    // These spellings form a private protocol with cargo-gamma's harness-listing decoder.
    let marker = format!(
        "#[doc(hidden)] #[test] #[ignore = \"cargo-gamma scheduling metadata\"] fn {RESOURCE_MARKER_PREFIX}{}_{suffix}() {{}}",
        hex(resource.as_bytes())
    );
    let marker: TokenStream = marker
        .parse()
        .expect("hex-encoded resource and function names always form a valid Rust item");
    match target {
        ResourceTarget::Module => {
            marker_inside_module(item.clone(), &marker).unwrap_or_else(|| invalid_resource(ResourceError::ExternalModule, item))
        }
        ResourceTarget::Function { marker_attributes, .. } => {
            let mut output = item;
            output.extend(marker_attributes);
            output.extend(marker);
            output
        }
    }
}

fn test_marker_attributes(function: &ItemFn) -> Option<TokenStream> {
    if !function
        .attrs
        .iter()
        .any(|attribute| attribute.path().segments.last().is_some_and(|segment| segment.ident == "test"))
    {
        return None;
    }
    Some(
        function
            .attrs
            .iter()
            .filter(|attribute| attribute.path().is_ident("cfg") || attribute.path().is_ident("cfg_attr"))
            .fold(TokenStream::new(), |mut tokens, attribute| {
                attribute.to_tokens(&mut tokens);
                tokens
            }),
    )
}

fn invalid_resource(error: ResourceError, item: TokenStream) -> TokenStream {
    validated_item("resource", Err(error.to_string()), item)
}

fn marker_inside_module(item: TokenStream, marker: &TokenStream) -> Option<TokenStream> {
    let mut output = TokenStream::new();
    let mut inserted = false;
    for token in item {
        // `resource` has already established that this is an inline module, so its first brace
        // group is the module body. Inserting there lets sibling modules use the same marker name:
        // libtest's module path supplies the namespace while the original item tokens are retained.
        if !inserted
            && let TokenTree::Group(group) = &token
            && group.delimiter() == Delimiter::Brace
        {
            let mut contents = group.stream();
            contents.extend(marker.clone());
            let mut replacement = Group::new(Delimiter::Brace, contents);
            replacement.set_span(group.span());
            output.extend([TokenTree::Group(replacement)]);
            inserted = true;
        } else {
            output.extend([token]);
        }
    }
    inserted.then_some(output)
}

fn valid_resource_name(name: &str) -> bool {
    // Keep this portable alphabet aligned with cargo-gamma's resource-name validation.
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic())
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    // #[gamma::skip(literal.int_decrement, literal.int_increment, literal.int_to_zero, reason = "the saturating allocation estimate changes capacity only; every byte still appends its two hex digits")]
    let mut encoded = String::with_capacity(bytes.len().saturating_mul(2));

    for byte in bytes {
        encoded.push(char::from(DIGITS[usize::from(byte >> 4)]));
        encoded.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }

    encoded
}

/// Validates the argument of `#[gamma::value(<expr>)]` and returns the item untouched.
///
/// The attribute states the expression `cargo-gamma` substitutes for the annotated function's body
/// when it mutates its return value, in place of the one it would otherwise guess from the return
/// type. Like the suppression macros this expands to the item alone; unlike them, what it validates
/// is not a shape but a language — the argument has to be one Rust expression, because that text
/// ends up spliced into the user's crate.
///
/// Four things are rejected, each because the alternative is worse than a compile error:
///
/// - Nothing at all. `#[gamma::value()]` states no value, and reading it as "use the guess" would
///   make an attribute that looks like it did something do nothing.
/// - More than one expression. `#[gamma::value(0, 1)]` looks like a list of candidates, and this
///   is not one: a site states one value, so accepting the first and dropping the rest would be a
///   silent loss.
/// - Anything that is not an expression. The tool cannot repair `1 +`, and splicing it would move
///   the error to a mutant nobody wrote.
/// - A second `#[gamma::value(...)]` on the same item. Two stated values would leave which one
///   wins to the order the compiler happened to expand them in, and last-wins is a rule nobody can
///   see in the source.
///
/// It also insists the item is a function or method. An attribute on an `impl` block or a module
/// could only mean "every function beneath this states this value", and one expression essentially
/// never type-checks as the body of more than one signature, so the inheriting reading would be a
/// promise the compiler breaks at every use.
///
/// Finally, it rejects `const fn` and empty bodies because cargo-gamma does not define stated-value
/// mutation sites for them. Accepting the annotation would leave a hint that reads as working and
/// produces no mutant anywhere — the same silence the bodiless-declaration diagnostic already
/// exists to prevent.
#[must_use]
pub fn value(attr: TokenStream, item: TokenStream) -> TokenStream {
    let validation = validate_value(attr, &item);

    validated_item("value", validation, item)
}

/// Returns `item` unchanged when validation succeeds, or prefixes its diagnostic when it fails.
fn validated_item(name: &str, validation: Result<(), String>, item: TokenStream) -> TokenStream {
    let Err(message) = validation else {
        return item;
    };

    let mut out = error(&format!("#[gamma::{name}]: {message}"));

    out.extend(item);
    out
}

/// Whether the preceding token lets a following group continue the same expression path.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Previous {
    Other,
    Expression,
    Operator,
    Prefix,
    Break,
    BreakLabel,
}

impl Previous {
    const fn allows_postfix_group(self) -> bool {
        matches!(self, Self::Expression | Self::Operator)
    }
}

/// The deepest delimiter nesting a token stream may have and still be parsed.
///
/// Matches the limit the library side applies in `cargo_gamma_lib::parse::nesting`. Handing a
/// token stream nested deeper than this to `syn`'s recursive descent parser would exhaust the
/// stack and abort the compiler without diagnostics.
///
/// Exposed (hidden from docs) so `cargo-gamma-lib`'s agreement test can pin this copy against the
/// library's own `NESTING_LIMIT`, which is the only thing that keeps the two in step.
#[doc(hidden)]
pub(super) const NESTING_LIMIT: usize = 64;

/// The expression-path budget per allowed delimiter level, and the cost of entering a group.
///
/// This stays in step with `cargo_gamma_lib::parse::nesting`: operators, casts, calls, indexes,
/// field and method access, try links, and `else` arms all add recursive expression shape.
///
/// Exposed (hidden from docs) so `cargo-gamma-lib`'s agreement test can pin this copy against the
/// library's own `CHAIN_FACTOR`.
#[doc(hidden)]
pub(super) const CHAIN_FACTOR: usize = 4;

/// One token-stream level waiting to be walked.
struct Frame {
    iter: proc_macro2::token_stream::IntoIter,
    links: usize,
    base: usize,
    peak: usize,
    ladders: usize,
    awaiting_else: bool,
    postfix_group: bool,
    previous: Previous,
}

impl Frame {
    fn new(stream: TokenStream, base: usize, postfix_group: bool) -> Self {
        Self {
            iter: stream.into_iter(),
            links: base,
            base,
            peak: base,
            ladders: 0,
            awaiting_else: false,
            postfix_group,
            previous: Previous::Other,
        }
    }

    fn exceeds_chain_limit(&self, limit: usize) -> bool {
        self.links > limit || self.base.saturating_add(self.ladders) > limit
    }

    fn add_link(&mut self, limit: usize) -> bool {
        self.links += 1;
        self.peak = self.peak.max(self.links);
        self.exceeds_chain_limit(limit)
    }

    fn end_possible_ladder(&mut self) {
        if mem::take(&mut self.awaiting_else) {
            self.ladders = 0;
        }
    }

    fn finish_child(&mut self, child: &Self) {
        let transient = if child.postfix_group { CHAIN_FACTOR } else { 0 };
        let retained = child.peak.saturating_sub(transient);
        self.links = self.links.max(retained);
        self.peak = self.peak.max(retained);
    }
}

/// Returns whether a token stream exceeds its delimiter or expression-path limits.
///
/// Nested groups are walked with an explicit stack rather than recursion, because this code runs
/// inside `rustc` while compiling user code: a proc macro that exhausts the stack takes the
/// compiler with it.
///
/// An `else if` ladder nests no delimiter more deeply than one `if` does — each arm's `{ }` block
/// closes before the next opens — yet `syn` parses it into an `ExprIf` chain one level deeper per
/// `else`, and drops that chain the same way. Delimiter depth alone would let a long enough ladder
/// through to overflow the stack instead of producing this guard's diagnostic. `ladders` counts
/// every `else` that follows a completed group at the same level, mirroring
/// `cargo_gamma_engine::parse::nesting`'s `ladders` counter and bounded by the same chain limit
/// as every other expression-path chain this walk already tracks. Child groups inherit the
/// enclosing path and return their peak rather than restarting these counters at zero.
///
/// Exposed (hidden from docs) so `cargo-gamma-lib`'s agreement test can drive this scanner with
/// the same source-text corpus it drives `cargo_gamma_engine::parse::exceeds_nesting_limit` with —
/// the only way to establish that a syntax family accepted by one is not silently rejected, or
/// accepted one level later, by the other.
#[doc(hidden)]
#[must_use]
pub(super) fn exceeds_nesting_limit(stream: &TokenStream, limit: usize) -> bool {
    let chain_limit = limit.saturating_mul(CHAIN_FACTOR);
    let mut frames = vec![Frame::new(stream.clone(), 0, false)];

    'walk: while let Some(mut frame) = frames.pop() {
        while let Some(tree) = frame.iter.next() {
            match tree {
                TokenTree::Group(group) => {
                    frame.end_possible_ladder();

                    let postfix =
                        matches!(group.delimiter(), Delimiter::Parenthesis | Delimiter::Bracket) && frame.previous.allows_postfix_group();

                    if postfix && frame.add_link(chain_limit) {
                        return true;
                    }

                    // Blocks start a sibling body after their condition. Other groups continue
                    // the enclosing expression path, including prefix operators before them.
                    let inherited =
                        if group.delimiter() == Delimiter::Brace && !matches!(frame.previous, Previous::Prefix | Previous::Break) {
                            frame.base
                        } else {
                            frame.links
                        }
                        .saturating_add(CHAIN_FACTOR);

                    // Each nested group spends CHAIN_FACTOR, also enforcing delimiter depth.
                    if inherited > chain_limit {
                        return true;
                    }

                    // A complete group can be the receiver of the next call or index, or the `{ }`
                    // block an `else` ladder continues from.
                    frame.awaiting_else = group.delimiter() == Delimiter::Brace;
                    frame.previous = Previous::Expression;
                    frames.push(frame);
                    frames.push(Frame::new(group.stream(), inherited, postfix));
                    continue 'walk;
                }

                TokenTree::Ident(_) if frame.previous == Previous::BreakLabel => {
                    // A break label belongs to its existing prefix, so it spends no extra link.
                    frame.previous = Previous::Prefix;
                }

                TokenTree::Ident(ident) if ident == "as" => {
                    frame.end_possible_ladder();
                    if frame.add_link(chain_limit) {
                        return true;
                    }

                    frame.previous = Previous::Other;
                }

                TokenTree::Ident(ident) if ident == "return" || ident == "break" || ident == "yield" || ident == "become" => {
                    frame.end_possible_ladder();
                    if frame.previous == Previous::Expression {
                        frame.links = frame.base;
                    }
                    if frame.add_link(chain_limit) {
                        return true;
                    }
                    frame.previous = if ident == "break" { Previous::Break } else { Previous::Prefix };
                }

                TokenTree::Ident(ident) if ident == "else" && frame.awaiting_else => {
                    // Reached only right after a completed group, which is what an `else` following
                    // an `if`'s or a prior arm's `{ }` block looks like at the token-stream level.
                    frame.ladders += 1;

                    if frame.add_link(chain_limit) {
                        return true;
                    }

                    frame.awaiting_else = false;
                    frame.previous = Previous::Other;
                }

                TokenTree::Ident(_) | TokenTree::Literal(_) => {
                    frame.end_possible_ladder();

                    if frame.previous == Previous::Expression {
                        // An operand after an expression begins a new chain across statement and
                        // keyword boundaries. Keep `ladders`: an `else if` condition resets
                        // `links`, while the separate ladder count must span every arm.
                        frame.links = frame.base;
                    }

                    frame.previous = Previous::Expression;
                }

                TokenTree::Punct(punct) => {
                    frame.end_possible_ladder();
                    if matches!(
                        punct.as_char(),
                        '+' | '-' | '*' | '/' | '%' | '&' | '|' | '^' | '!' | '<' | '>' | '='
                    ) && frame.add_link(chain_limit)
                    {
                        return true;
                    }

                    let postfix = matches!(punct.as_char(), '.' | '?') && frame.previous.allows_postfix_group();

                    if postfix && frame.add_link(chain_limit) {
                        return true;
                    }

                    let inner_attribute = punct.as_char() == '#'
                        && matches!(frame.iter.clone().next(), Some(TokenTree::Punct(next)) if next.as_char() == '!');
                    if matches!(punct.as_char(), ',' | ';') || inner_attribute {
                        frame.links = frame.base;
                        frame.ladders = 0;
                    }

                    frame.previous = if punct.as_char() == '\'' && frame.previous == Previous::Break {
                        Previous::BreakLabel
                    } else if matches!(punct.as_char(), '?' | '>') {
                        Previous::Operator
                    } else if matches!(punct.as_char(), '+' | '-' | '*' | '/' | '%' | '&' | '|' | '^' | '!' | '<' | '=') {
                        Previous::Prefix
                    } else {
                        Previous::Other
                    };
                }
            }
        }
        if let Some(parent) = frames.last_mut() {
            parent.finish_child(&frame);
        }
    }

    false
}

/// Checks that an argument list is one expression, on a function that states no other value.
fn validate_value(attr: TokenStream, item: &TokenStream) -> Result<(), String> {
    if attr.is_empty() {
        return Err("expected one expression, as in `#[gamma::value(0)]`".to_owned());
    }

    if exceeds_nesting_limit(&attr, NESTING_LIMIT) {
        return Err("expression nests too deeply to be safely parsed".to_owned());
    }

    if exceeds_nesting_limit(item, NESTING_LIMIT) {
        return Err("item nests too deeply to be safely parsed".to_owned());
    }

    let written = attr.to_string();

    if let Err(reported) = syn::parse2::<Expr>(attr.clone()) {
        let parser = Punctuated::<Expr, Token![,]>::parse_terminated;

        return match parser.parse2(attr) {
            Ok(list) if list.len() > 1 => Err(format!(
                "expected one expression, but `{written}` is {}; a site states one value",
                list.len()
            )),
            _ => Err(format!("`{written}` is not a Rust expression: {reported}")),
        };
    }

    let Some(parsed) = parse_function(item) else {
        return Err("expected a function or method; a value stated on an `impl` block or a module would have to type-check as the body of every function beneath it".to_owned());
    };

    if !parsed.has_a_body() {
        return Err(
            "expected a function with a body; a declaration has none to replace, and a value is not inherited by the implementations of a trait method"
                .to_owned(),
        );
    }

    if parsed.constant {
        return Err(
            "expected a function that can carry a mutant; a mutant is spliced in behind a run-time guard call, which no `const fn` body may make, so this value would replace nothing"
                .to_owned(),
        );
    }

    if matches!(parsed.body, Some(Body::Empty)) {
        return Err("expected a non-empty function body; empty bodies are not eligible for stated-value mutation".to_owned());
    }

    if states_a_value(item) {
        return Err("an item may state one value; two would leave which of them applies to the order they were expanded in".to_owned());
    }

    Ok(())
}

/// What an item carrying `#[gamma::value]` turned out to be, reduced to the questions asked of it.
///
/// A free function is an `ItemFn`, a method an `ImplItemFn`, and a trait method a `TraitItemFn`
/// whose body may be absent entirely — the one shape among the three with nothing to replace. The
/// three grammars differ only in where the signature and the body sit, and every question asked
/// below is about one of those two, so the parse is reduced to the answers here rather than kept as
/// three variants each caller would have to match on again.
struct ParsedFunction {
    /// Whether the function is `const`, and so a const context throughout.
    constant: bool,

    /// The body, when the function has one at all.
    body: Option<Body>,
}

/// Whether a function's body holds anything a stated value would displace.
enum Body {
    /// `{ }`, which is not eligible for stated-value mutation.
    Empty,

    /// At least one statement, which is what a substituted value takes the place of.
    Statements,
}

impl ParsedFunction {
    /// Returns whether the parsed function has a body to replace.
    ///
    /// A trait method may be a declaration ending in `;`, and a value stated there would
    /// substitute nothing anywhere: the value is not inherited by the implementations, for the
    /// same reason it is not inherited from an `impl` block. The other two forms always carry a
    /// body — that is what makes them a function definition rather than a declaration.
    fn has_a_body(&self) -> bool {
        self.body.is_some()
    }
}

/// Parses an item as whichever of the three function grammars accepts it, so that later questions
/// about its shape — whether it is a function at all, whether it has a body, whether that body is
/// empty, and whether it is `const` — are answered from the one parse rather than parsing the
/// complete item again for each.
///
/// All three are tried, in this order, because the same attribute is written in all three
/// positions and only the grammar differs.
fn parse_function(item: &TokenStream) -> Option<ParsedFunction> {
    if let Ok(function) = syn::parse2::<ItemFn>(item.clone()) {
        return Some(ParsedFunction {
            constant: function.sig.constness.is_some(),
            body: Some(body_of(&function.block)),
        });
    }

    if let Ok(method) = syn::parse2::<ImplItemFn>(item.clone()) {
        return Some(ParsedFunction {
            constant: method.sig.constness.is_some(),
            body: Some(body_of(&method.block)),
        });
    }

    let declared = syn::parse2::<TraitItemFn>(item.clone()).ok()?;

    Some(ParsedFunction {
        constant: declared.sig.constness.is_some(),
        body: declared.default.as_ref().map(body_of),
    })
}

/// Classifies a body by whether it holds any statement at all.
fn body_of(block: &Block) -> Body {
    if block.stmts.is_empty() { Body::Empty } else { Body::Statements }
}

#[cfg(test)]
fn is_function(item: &TokenStream) -> bool {
    parse_function(item).is_some()
}

#[cfg(test)]
fn has_a_body(item: &TokenStream) -> bool {
    parse_function(item).is_some_and(|parsed| parsed.has_a_body())
}

/// Returns whether an item still carries a `#[gamma::value(...)]` attribute of its own.
///
/// Attribute macros expand outermost first, and the item handed to one still carries every
/// attribute below it. So the first of two `#[gamma::value(...)]` attributes sees the second here,
/// which is what makes the duplicate a diagnostic rather than a coin toss.
///
/// Only the item's own attributes are examined — the ones before its body — so a nested function
/// inside the body stating its own value is left alone. It is a different site, and stating a value
/// there is exactly as legitimate.
fn states_a_value(item: &TokenStream) -> bool {
    let mut trees = item.clone().into_iter().peekable();

    while let Some(tree) = trees.next() {
        match tree {
            TokenTree::Punct(punct) if punct.as_char() == '#' => {
                let Some(TokenTree::Group(group)) = trees.peek() else {
                    continue;
                };

                if group.delimiter() == Delimiter::Bracket && names_value(&group.stream()) {
                    return true;
                }
            }

            // The first token that is not part of an attribute is the start of the signature, and
            // everything past it belongs to the function rather than to what is written on it.
            TokenTree::Punct(_) | TokenTree::Group(_) => {}
            TokenTree::Ident(_) | TokenTree::Literal(_) => break,
        }
    }

    false
}

/// Returns whether the body of an attribute names `gamma::value`.
fn names_value(inner: &TokenStream) -> bool {
    let mut trees = inner.clone().into_iter();

    let Some(TokenTree::Ident(namespace)) = trees.next() else {
        return false;
    };

    if namespace != "gamma" {
        return false;
    }

    // Two `:` tokens rather than one `::`, because a path separator reaches a proc macro as a pair
    // of joint puncts and never as a single tree.
    for _separator in 0..2 {
        match trees.next() {
            Some(TokenTree::Punct(punct)) if punct.as_char() == ':' => {}
            _other => return false,
        }
    }

    matches!(trees.next(), Some(TokenTree::Ident(name)) if name == "value")
}

/// Returns whether a literal's source text is a string literal that yields a `&str`.
///
/// Rust writes a string literal in four shapes: `"x"`, `r"x"`, `r#"x"#`, and any number of hashes
/// beyond that. All of them are strings, and a `reason` or `tag` written as a raw string is a
/// perfectly reasonable thing to want — it is how one embeds a quote or a backslash without
/// escaping. Asking only whether the text opens with a quote rejected every raw form.
///
/// The prefix is what carries the type, so it is what this looks at. Stripping an optional `r` and
/// then any run of hashes must leave a quote. A byte string opens with `b` and a C string with `c`,
/// neither of which survives that strip, so both stay rejected: `b"x"` is a `&[u8]` and `c"x"` is a
/// `&CStr`, and neither is the `&str` the attribute promises. `br"x"` is rejected for the same
/// reason, since the `b` comes first and the strip never reaches its `r`.
fn is_string_literal(text: &str) -> bool {
    let body = text.strip_prefix('r').unwrap_or(text);

    body.trim_start_matches('#').starts_with('"')
}

/// The largest multiplier worth accepting, mirroring `bounds::factor` in `cargo-gamma-lib`.
///
/// The two cannot share a constant: this is a proc-macro crate and the tool does not depend on it
/// in the direction that would allow it. They must nevertheless agree, because disagreeing means
/// `cargo build` accepts a multiplier that `cargo gamma` then refuses, and the user is told about
/// their typo by whichever happens to run second.
///
/// Exposed (hidden from docs) so `cargo-gamma-lib`'s agreement test can pin this copy against the
/// library's own `MOST_FACTOR`.
#[doc(hidden)]
pub(super) const MOST_FACTOR: f64 = 1e6;

/// Checks a multiplier is positive, finite, and small enough to scale a baseline without overflow.
fn is_bounded_multiplier(value: f64) -> bool {
    // #[gamma::skip(logical.and_remove_right, reason = "the following finite upper bound rejects positive infinity, and the positive comparison rejects NaN and negative infinity; removing is_finite cannot change the final result")]
    let positive_finite = value > 0.0 && value.is_finite();
    positive_finite && value <= MOST_FACTOR
}

/// Returns whether an argument is written as a bare number rather than as a key or a selector.
fn is_positional_multiplier(argument: &[TokenTree]) -> bool {
    match argument.first() {
        Some(TokenTree::Literal(_)) => true,
        Some(TokenTree::Punct(punct)) => matches!(punct.as_char(), '+' | '-'),
        // `inf`, `nan`, and `infinity` tokenize as identifiers, not literals, so without this arm
        // they slip past the positional check and fall through to `validate`, which treats a bare
        // identifier as a selector and accepts it. They parse as non-finite floats and are never
        // valid selectors, so a lone one is a malformed multiplier that must be refused here —
        // otherwise `#[gamma::test_timeout_multiplier(inf)]` compiles clean and the tool's scanner
        // rejects it later, or an unbounded factor reaches `Duration::mul_f64`.
        Some(TokenTree::Ident(ident)) => ident.to_string().parse::<f64>().is_ok(),
        _ => false,
    }
}

/// Checks that a timeout multiplier attribute has at least one argument and validates its contents.
///
/// The list is split on its top-level commas before any of it is read as a number, because the
/// comment-directive parser this attribute shares a grammar with splits on them too. Parsing the
/// whole stream as one `f64` instead refused `3.0, reason = "slow"` — text the directive channel
/// accepts — so deleting the `//` in front of a working directive turned it into a compile error
/// whose message blamed the numeric bound rather than the argument shape that actually confused it.
///
/// Position carries no meaning: every argument is classified on its own, exactly as the directive
/// parser classifies each of its comma-delimited segments, so `arith, 2.5` states a multiplier just
/// as `2.5, arith` does. Reading only the first argument as a number made the identical selector
/// list a compile error on one channel and an ordinary directive on the other, which is the same
/// defect the comma split above was introduced to remove.
///
/// Whatever is not a positional multiplier is the ordinary selector-and-setting grammar, read in
/// the same strict mode the keyed spelling is read in and told whether a multiplier has already
/// been stated, so that a second one — in any spelling, in either order — is refused rather than
/// silently overriding the first.
fn validate_timeout_multiplier(attr: &TokenStream) -> Result<(), String> {
    reject_empty_arguments(attr)?;

    let mut multiplier = None;
    let mut saw_argument = false;
    let mut current = Vec::new();

    for tree in attr.clone() {
        if matches!(&tree, TokenTree::Punct(punct) if punct.as_char() == ',') {
            validate_timeout_argument(&mut current, &mut multiplier, &mut saw_argument)?;
        } else {
            current.push(tree);
        }
    }

    validate_timeout_argument(&mut current, &mut multiplier, &mut saw_argument)?;

    if saw_argument {
        Ok(())
    } else {
        Err("expected a timeout multiplier, as in `#[gamma::test_timeout_multiplier(2.0)]`".to_owned())
    }
}

/// One spelling by which the argument list has already stated its multiplier.
enum Multiplier {
    Positional,
    Keyed(String),
}

/// Validates one completed top-level timeout argument and reuses its buffer.
fn validate_timeout_argument(
    argument: &mut Vec<TokenTree>,
    multiplier: &mut Option<Multiplier>,
    saw_argument: &mut bool,
) -> Result<(), String> {
    if argument.is_empty() {
        return Ok(());
    }

    *saw_argument = true;

    if is_positional_multiplier(argument) {
        let written: String = argument.iter().map(ToString::to_string).collect();

        match written.parse::<f64>() {
            Ok(value) if is_bounded_multiplier(value) => {}
            _ => {
                return Err(format!(
                    "timeout multiplier must be a positive number no greater than {MOST_FACTOR}"
                ));
            }
        }

        match multiplier {
            Some(Multiplier::Positional) => return Err(DUPLICATE_MULTIPLIER.to_owned()),
            Some(Multiplier::Keyed(key)) => {
                return Err(format!(
                    "a timeout multiplier is stated both on its own and as `{key}`; only one may apply to an item"
                ));
            }
            None => *multiplier = Some(Multiplier::Positional),
        }

        argument.clear();
        return Ok(());
    }

    validate_shape_tokens(mem::take(argument), true, multiplier)
}

/// Reported when an argument list states more than one timeout multiplier.
///
/// One item has one timeout, so a second multiplier can only mean the author believes something
/// other than what will happen. Silently keeping either one hides that; refusing says which
/// argument to delete. `cargo-gamma-lib`'s directive parser refuses the same text for the same
/// reason, so uncommenting a directive cannot change the verdict.
const DUPLICATE_MULTIPLIER: &str = "a timeout multiplier is stated a second time; only one may apply to an item";

/// Checks the structural shape of a `#[gamma::skip]`-family argument list.
///
/// A selector attribute has no numeric argument to protect, so every bare literal or sign a timeout
/// multiplier would refuse is left alone here.
fn validate(attr: TokenStream) -> Result<(), String> {
    validate_shape(attr)
}

fn reject_empty_arguments(tokens: &TokenStream) -> Result<(), String> {
    let mut current_is_empty = true;
    let mut saw_comma = false;

    for token in tokens.clone() {
        if matches!(&token, TokenTree::Punct(punct) if punct.as_char() == ',') {
            if current_is_empty {
                return Err("attribute arguments must not contain an empty comma-delimited segment".to_owned());
            }
            current_is_empty = true;
            saw_comma = true;
        } else {
            current_is_empty =
            // #[gamma::skip(assign_value.default, reason = "Default produces the same concrete false or None value as this assignment.", tag = "equivalent")]
            false;
        }
    }

    if saw_comma && current_is_empty {
        return Err("attribute arguments must not end with an empty comma-delimited segment".to_owned());
    }

    Ok(())
}

/// Checks the structural shape of an argument list.
///
/// Selector *names* are not checked here: the registry lives in the tool, and duplicating it in a
/// proc macro would mean two lists that drift apart. `cargo gamma` reports unknown selectors as
/// hard errors with a spelling suggestion. What this does check is the shape that a human is
/// likely to get wrong without noticing — a `reason` or `tag` that is not a string, or a timeout
/// multiplier that is not a positive number.
///
/// Nested groups are walked with an explicit stack rather than by recursion. The nesting is
/// whatever the user wrote inside an attribute, and this code runs inside `rustc` while their
/// crate is being compiled: a proc macro that exhausts the stack takes the compiler with it, and
/// presents as a crash nobody would think to blame on a parenthesis in an attribute argument.
/// Depth on the heap has no such cliff, and the traversal order is unchanged, so a file with more
/// than one malformed argument still reports the first one.
///
/// Each level materializes its tokens into a `Vec` rather than walking a bare iterator, because
/// the lookahead a few keys away (`trees.get(index + 1)` and beyond) needs random access within a
/// level, not just the next token. An attribute argument list is small enough that a hand-rolled
/// bounded-lookahead cursor would not pay for the churn at every lookahead site below.
fn validate_shape(attr: TokenStream) -> Result<(), String> {
    reject_empty_arguments(&attr)?;

    let mut multiplier = None;

    validate_shape_tokens(attr.into_iter().collect(), false, &mut multiplier)
}

/// Checks already materialized tokens without rebuilding their stream.
fn validate_shape_tokens(tokens: Vec<TokenTree>, reject_stray_numbers: bool, multiplier: &mut Option<Multiplier>) -> Result<(), String> {
    let mut frames: Vec<(Vec<TokenTree>, usize)> = vec![(tokens, 0)];

    'frames: while let Some((trees, mut index)) = frames.pop() {
        while index < trees.len() {
            if let TokenTree::Ident(ident) = &trees[index] {
                let key = ident.to_string();

                if matches!(key.as_str(), "reason" | "tag") {
                    let is_equals = matches!(trees.get(index + 1), Some(TokenTree::Punct(punct)) if punct.as_char() == '=');

                    if !is_equals {
                        return Err(format!("`{key}` must be written as `{key} = \"...\"`"));
                    }

                    match trees.get(index + 2) {
                        Some(TokenTree::Literal(literal)) if is_string_literal(&literal.to_string()) => {}
                        _ => return Err(format!("`{key}` must be a string literal")),
                    }

                    if trees
                        .get(index + 3)
                        .is_some_and(|tree| !matches!(tree, TokenTree::Punct(punct) if punct.as_char() == ','))
                    {
                        return Err(format!("`{key}` must not have trailing tokens after its value"));
                    }

                    // #[gamma::skip(all, reason = "the adjacent tokens are the inert `=`/literal before the cursor and an inert comma after it; each nonzero step reaches the same next meaningful token")]
                    // #[gamma::skip(literal.int_to_zero, reason = "zero leaves the cursor on the same key and makes the token walk loop forever")]
                    index += 3;
                    continue;
                }

                if matches!(
                    key.as_str(),
                    "test_timeout_multiplier" | "timeout_multiplier" | "factor" | "multiplier"
                ) {
                    let is_equals = matches!(trees.get(index + 1), Some(TokenTree::Punct(punct)) if punct.as_char() == '=');

                    if !is_equals {
                        return Err(format!("`{key}` must be written as `{key} = <number>`"));
                    }

                    match trees.get(index + 2) {
                        Some(TokenTree::Literal(literal)) if literal.to_string().parse::<f64>().is_ok_and(is_bounded_multiplier) => {}
                        _ => return Err(format!("`{key}` must be a positive number no greater than {MOST_FACTOR}")),
                    }

                    if reject_stray_numbers {
                        if let Some(previous) = multiplier.as_ref() {
                            return Err(if matches!(previous, Multiplier::Positional) {
                                format!("a timeout multiplier is stated both on its own and as `{key}`; only one may apply to an item")
                            } else {
                                format!("`{key}` states a timeout multiplier a second time; only one may apply to an item")
                            });
                        }

                        *multiplier = Some(Multiplier::Keyed(key.clone()));
                    }

                    if trees
                        .get(index + 3)
                        .is_some_and(|tree| !matches!(tree, TokenTree::Punct(punct) if punct.as_char() == ','))
                    {
                        return Err(format!("`{key}` must not have trailing tokens after its value"));
                    }

                    // #[gamma::skip(all, reason = "the fourth token, when present, is the comma required by the trailing-token check above; either control statement resumes at the same next meaningful token")]
                    index += 3;
                    // #[gamma::skip(loop.continue_to_break, reason = "the current list has only the optional comma left, so breaking it or advancing past that comma resumes the same parent frame")]
                    continue;
                }
            }

            if reject_stray_numbers {
                if let TokenTree::Literal(literal) = &trees[index] {
                    return Err(format!(
                        "unexpected `{literal}`; a timeout multiplier must be written as `test_timeout_multiplier = <number>`, or given alone"
                    ));
                }

                if let TokenTree::Punct(punct) = &trees[index]
                    && matches!(punct.as_char(), '+' | '-')
                    && matches!(trees.get(index + 1), Some(TokenTree::Literal(_)))
                {
                    return Err(
                        "unexpected signed number; a timeout multiplier must be written as `test_timeout_multiplier = <number>`, or given alone"
                            .to_owned(),
                    );
                }
            }

            if let TokenTree::Group(group) = &trees[index]
                && group.delimiter() == Delimiter::Parenthesis
            {
                let inner: Vec<TokenTree> = group.stream().into_iter().collect();

                // The rest of this list is resumed once the group is done — the point a recursive
                // walk would return to.
                // #[gamma::skip(all, reason = "multiplication by one or decrementing one leaves the cursor on the parenthesized group and makes the heap-based walk repeat it forever")]
                frames.push((trees, index + 1));
                frames.push((inner, 0));

                continue 'frames;
            }

            // #[gamma::skip(all, reason = "subtracting, removing, or zeroing this advancement intentionally makes the token walk loop forever")]
            index += 1;
        }
    }

    Ok(())
}

/// Builds a `compile_error!` invocation carrying `message`.
///
/// The message is rendered by [`Literal::string`] rather than by escaping the text by hand, which
/// is what makes the result correct for every input: a message containing a quote, a backslash or
/// a newline needs no special handling here, and there is consequently no way for this to produce
/// something that does not parse.
fn error(message: &str) -> TokenStream {
    let rendered = format!("::core::compile_error!({});", Literal::string(message));

    rendered.parse().expect("a `Literal::string` always parses as a string literal")
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    #[test]
    fn ordinary_validation_conditions_do_not_accumulate_closed_call_delimiters() {
        for count in [32, 40] {
            let condition = std::iter::repeat_n("!sheet.values.is_empty()", count)
                .collect::<Vec<_>>()
                .join(" || ");
            let text = format!("fn check(sheet: &Sheet) -> bool {{ if {condition} {{ return false; }} true }}");
            assert!(!exceeds_nesting_limit(&stream(&text), NESTING_LIMIT), "{count} conditions");
        }
    }

    #[test]
    fn inner_attributes_reset_siblings_but_other_hash_punctuation_keeps_prefix_depth() {
        for attribute in ["#![a]", "# ![a]", "# /* gap */ ![a]", "# // gap\n ![a]"] {
            assert!(!exceeds_nesting_limit(&stream(&attribute.repeat(8)), 2), "{attribute}");
        }
        for prefix in ["!#[a] ", "!#-[a] "] {
            assert!(exceeds_nesting_limit(&stream(&prefix.repeat(3)), 2), "{prefix}");
        }
    }

    #[test]
    fn cumulative_group_and_unary_paths_share_an_exact_budget() {
        for (outer, inner, close_inner, close_outer) in [("(", "(", ")", ")"), ("[", "{", "}", "]"), ("{", "(", ")", "}")] {
            let boundary = format!("!!!!{outer}!!!!{inner}true{close_inner}{close_outer}");
            let overflow = format!("!{boundary}");
            assert!(!exceeds_nesting_limit(&stream(&boundary), 4), "{boundary}");
            assert!(exceeds_nesting_limit(&stream(&overflow), 4), "{overflow}");
        }
        for separator in [",", ";"] {
            let boundary = format!("!!!!(!!!!true{separator}!!!!false)");
            let overflow = format!("!!!!(!!!!true{separator}!!!!!false)");
            assert!(!exceeds_nesting_limit(&stream(&boundary), 3), "{boundary}");
            assert!(exceeds_nesting_limit(&stream(&overflow), 3), "{overflow}");
        }
        assert!(!exceeds_nesting_limit(&stream("(!!!!true).field"), 3));
        assert!(exceeds_nesting_limit(&stream("(!!!!!!!!true).field"), 3));
    }

    #[test]
    fn cumulative_paths_are_rejected_before_stated_or_resource_parsing() {
        // Group depth stays below NESTING_LIMIT, but each level contributes both its unary run
        // and CHAIN_FACTOR for the delimiter. Their combined cost exceeds the public path
        // allowance NESTING_LIMIT * CHAIN_FACTOR, isolating cumulative rather than depth rejection.
        let expression = format!("{}true{}", "!!!!!!!!!!!!!(".repeat(16), ")".repeat(16));
        let output = value(stream(&expression), stream("fn fixture() -> bool { true }")).to_string();
        assert!(output.contains("expression nests too deeply to be safely parsed"), "{output}");
        assert!(output.ends_with("fn fixture () -> bool { true }"), "{output}");

        let output = resource(stream(&expression), stream("#[test] fn fixture() {}")).to_string();
        assert!(
            output.contains("resource arguments nest too deeply to be safely parsed"),
            "{output}"
        );
        let item = format!("#[test] fn fixture() {{ {expression}; }}");
        let output = resource(stream("\"cargo\""), stream(&item)).to_string();
        assert!(output.contains("resource item nests too deeply to be safely parsed"), "{output}");
        let output = value(stream("true"), stream(&item)).to_string();
        assert!(output.contains("item nests too deeply to be safely parsed"), "{output}");

        let item = stream("fn fixture() -> bool { !!(!!{ !!(true) }) }");
        let expected = item.to_string();
        assert_eq!(value(stream("!!(!!{ !!(true) })"), item).to_string(), expected);
        let output = resource(stream("\"cargo\""), stream("#[test] fn fixture() { !!(!!{ !!(true) }); }")).to_string();
        assert!(!output.contains("compile_error"), "{output}");
        assert!(output.contains("__cargo_gamma_resource_636172676f_test_"), "{output}");
    }

    #[test]
    fn completed_group_peaks_reach_enclosing_postfix_expressions() {
        for (source, limit, exceeds) in [
            ("((value.a.b.c)).d", 3, false),
            ("((value.a.b.c.d)).e", 3, true),
            ("(((value.a.b.c))).d", 4, false),
            ("(((value.a.b.c.d))).e", 4, true),
        ] {
            assert_eq!(exceeds_nesting_limit(&stream(source), limit), exceeds, "{source}");
        }
    }

    #[test]
    fn statement_prefixes_carry_their_path_into_a_returned_block() {
        assert!(!exceeds_nesting_limit(&stream("return { !!!!!!!true }"), 3));
        assert!(exceeds_nesting_limit(&stream("return { !!!!!!!!true }"), 3));
    }

    #[test]
    fn labelled_breaks_preserve_the_exact_operand_budget() {
        let limit = 2;
        let chain_limit = limit * CHAIN_FACTOR;
        for prefix in [
            "break ",
            "break 'out ",
            "break 'r#a ",
            "break 'r#out ",
            "break /* label */ 'out /* value */ ",
        ] {
            for operand in ["1", "'q'", "{}"] {
                let boundary = chain_limit - if operand == "{}" { CHAIN_FACTOR } else { 0 };
                for (count, exceeds) in [(boundary, false), (boundary + 1, true)] {
                    let source = format!("{}{operand}", prefix.repeat(count));
                    assert_eq!(exceeds_nesting_limit(&stream(&source), limit), exceeds, "{source}");
                }
            }
        }
    }

    #[test]
    fn only_break_apostrophes_consume_a_label_in_opaque_tokens() {
        for keyword in ["return", "yield", "become"] {
            let source = format!("!!!!!!!{keyword} 'out value +");
            assert!(!exceeds_nesting_limit(&stream(&source), 2), "{source}");
        }
        assert!(!exceeds_nesting_limit(&stream("break + break + 1"), 1));
        assert!(exceeds_nesting_limit(&stream("break + break + break 1"), 1));
    }

    #[test]
    fn a_prefix_after_a_ladder_does_not_turn_a_syntax_error_into_a_depth_error() {
        let expression = format!(
            "if true {{}} {} return else if true {{}}",
            "else if true {}".repeat(NESTING_LIMIT * CHAIN_FACTOR)
        );
        assert!(!exceeds_nesting_limit(&stream(&expression), NESTING_LIMIT));
        let output = value(stream(&expression), stream("fn fixture() -> bool { true }")).to_string();
        assert!(output.contains("compile_error"), "{output}");
        assert!(!output.contains("nests too deeply"), "{output}");
    }

    #[test]
    fn resource_diagnostics_keep_exact_reason_and_attribute_name() {
        for (arguments, expected) in [
            ("7", "expected one string literal, as in `#[gamma::resource(\"cargo-subprocess\")]`"),
            (
                "\"7invalid\"",
                "resource name must start with an ASCII letter and contain only ASCII letters, digits, `.`, `_`, or `-`",
            ),
        ] {
            let item = stream("#[test] fn fixture() {}");
            assert_diagnostic_payload(resource(stream(arguments), item.clone()), "resource", expected, &item);
        }
    }

    #[test]
    fn resource_nesting_limits_distinguish_the_boundary_from_one_group_too_many() {
        for depth in [NESTING_LIMIT - 1, NESTING_LIMIT, NESTING_LIMIT + 1] {
            let attr = stream(&format!("{}\"cargo\"{}", "(".repeat(depth), ")".repeat(depth)));
            let output = resource(attr, stream("#[test] fn fixture() {}")).to_string();
            let expected = if depth > NESTING_LIMIT {
                "resource arguments nest too deeply to be safely parsed"
            } else {
                "expected one string literal"
            };
            assert!(output.contains(expected), "depth {depth}: {output}");

            let body_depth = depth - 1;
            let item = stream(&format!(
                "#[test] fn fixture() {{ {}1{}; }}",
                "(".repeat(body_depth),
                ")".repeat(body_depth)
            ));
            let output = resource(stream("\"cargo\""), item).to_string();
            if depth > NESTING_LIMIT {
                assert!(output.contains("resource item nests too deeply to be safely parsed"), "{output}");
            } else {
                assert!(!output.contains("compile_error"), "depth {depth}: {output}");
            }
        }
    }

    #[test]
    fn expression_chain_budget_is_exact_and_resets_between_operands() {
        for (source, exceeds) in [
            ("a + b + c + d + e", false),
            ("a + b + c + d + e + f", true),
            ("(a + b + c + d + e)", true),
            ("a.b.c.d.e", false),
            ("a.b.c.d.e.f", true),
            ("a[a][b][c][d]", true),
            ("a[a][b][c][d][e]", true),
            ("a b c d e", false),
            ("a + b + c + d + e; f + g + h + i + j", false),
            ("a + b + c + d + e, f + g + h + i + j", false),
            ("a as A as B as C as D", false),
            ("a as A as B as C as D as E", true),
        ] {
            assert_eq!(exceeds_nesting_limit(&stream(source), 1), exceeds, "{source}");
        }
    }

    #[test]
    fn fractional_timeout_multipliers_and_const_trait_methods_obey_the_contract() {
        for value in [0.01, 0.5, 1.0, MOST_FACTOR] {
            assert!(is_bounded_multiplier(value), "{value}");
        }
        for value in [0.0, -0.5, f64::INFINITY, f64::NEG_INFINITY, f64::NAN, MOST_FACTOR + 1.0] {
            assert!(!is_bounded_multiplier(value), "{value}");
        }
        assert!(validate_value(stream("1"), &stream("fn method(&self) -> u32;")).is_err());
        let error = validate_value(stream("1"), &stream("const fn method(&self) -> u32 { 2 }"))
            .expect_err("const trait methods cannot contain a runtime guard");
        assert!(error.contains("expected a function that can carry a mutant"), "{error}");
    }

    #[test]
    fn empty_argument_segments_preserve_the_exact_diagnostic() {
        for (arguments, position) in [
            (",", "contain"),
            ("arith,", "end with"),
            (",arith", "contain"),
            ("arith,,literal", "contain"),
        ] {
            assert_eq!(
                validate(stream(arguments)),
                Err(format!("attribute arguments must not {position} an empty comma-delimited segment")),
                "{arguments}"
            );
        }
    }

    /// Parses test input the way `rustc` would hand it to a proc macro.
    fn stream(source: &str) -> TokenStream {
        source.parse().expect("test input is valid Rust tokens")
    }

    #[track_caller]
    fn assert_diagnostic_payload(output: TokenStream, name: &str, reason: &str, item: &TokenStream) {
        let syntax = syn::parse2::<syn::File>(output).expect("diagnostic output is valid Rust items");
        let [syn::Item::Macro(error), preserved] = syntax.items.as_slice() else {
            panic!("the rejected expansion must contain one error and the input item");
        };
        let expected_path: syn::Path = syn::parse_quote!(::core::compile_error);
        assert_eq!(error.mac.path, expected_path);
        let message = syn::parse2::<syn::LitStr>(error.mac.tokens.clone()).expect("compile_error contains one literal");
        assert_eq!(message.value(), format!("#[gamma::{name}]: {reason}"));
        assert_eq!(preserved.to_token_stream().to_string(), item.to_string());
    }

    /// The overwhelmingly common case: a well-formed attribute must expand to the item and to
    /// nothing else. Anything extra would show up in every annotated crate in the world.
    #[test]
    fn a_valid_attribute_expands_to_the_item_alone() {
        let out = inert("skip", stream("arith, reason = \"checked by proptest\""), stream("fn f() {}"));

        assert_eq!(out.to_string(), "fn f () { }");
    }

    #[test]
    fn a_resource_attribute_emits_an_ignored_harness_marker() {
        let out = resource(stream("\"cargo-subprocess\""), stream("#[test] fn resolves_metadata() {}")).to_string();

        assert!(out.contains("# [test] fn resolves_metadata"));
        assert!(out.contains("# [ignore = \"cargo-gamma scheduling metadata\"]"));
        assert!(out.contains("__cargo_gamma_resource_636172676f2d73756270726f63657373_test_7265736f6c7665735f6d65746164617461"));
    }

    #[test]
    fn a_resource_marker_inherits_conditional_compilation() {
        let out = resource(
            stream("\"network\""),
            stream("#[cfg(unix)] #[cfg_attr(target_os = \"linux\", ignore)] #[test] fn downloads() {}"),
        )
        .to_string();

        assert_eq!(out.matches("cfg (unix)").count(), 2, "{out}");
        assert_eq!(out.matches("cfg_attr (target_os = \"linux\" , ignore)").count(), 2, "{out}");
    }

    #[test]
    fn a_resource_name_must_be_one_portable_literal() {
        for invalid in ["", "\"\"", "\"two words\"", "\"2cpu\"", "\"cargo\", \"network\""] {
            let out = resource(stream(invalid), stream("#[test] fn test() {}")).to_string();

            assert!(out.contains("compile_error"), "`{invalid}` should be rejected: {out}");
            assert!(out.contains("# [test] fn test"), "the annotated test must survive: {out}");
        }
    }

    #[test]
    fn a_resource_attribute_rejects_non_functions() {
        let item = stream("struct Fixture;");
        assert_diagnostic_payload(
            resource(stream("\"cargo\""), item.clone()),
            "resource",
            "resource annotations may only be applied to test functions or test modules",
            &item,
        );
    }

    #[test]
    fn a_function_resource_requires_a_test_attribute() {
        let item = stream("fn helper() {}");
        assert_diagnostic_payload(
            resource(stream("\"cargo\""), item.clone()),
            "resource",
            "resource annotations on functions require a test attribute such as `#[test]` or `#[tokio::test]`",
            &item,
        );
    }

    #[test]
    fn a_function_resource_accepts_a_qualified_test_attribute() {
        let out = resource(stream("\"cargo\""), stream("#[tokio::test] async fn asynchronous() {}")).to_string();

        assert!(!out.contains("compile_error"));
        assert!(out.contains("__cargo_gamma_resource_636172676f_test_6173796e6368726f6e6f7573"));
    }

    #[test]
    fn a_resource_module_emits_a_binary_wide_marker() {
        let out = resource(stream("\"cargo\""), stream("mod cargo_resource {}")).to_string();

        assert!(out.contains("__cargo_gamma_resource_636172676f_binary"));
        assert!(out.find("__cargo_gamma_resource_636172676f_binary").unwrap() < out.rfind('}').unwrap());
    }

    #[test]
    fn sibling_resource_modules_keep_their_markers_in_separate_scopes() {
        let mut out = resource(stream("\"cargo\""), stream("mod alpha {}"));
        out.extend(resource(stream("\"cargo\""), stream("mod beta {}")));

        syn::parse2::<syn::File>(out).expect("sibling modules with the same resource compose");
    }

    #[test]
    fn a_resource_module_requires_an_inline_body() {
        let item = stream("mod external;");
        assert_diagnostic_payload(
            resource(stream("\"cargo\""), item.clone()),
            "resource",
            "resource annotations on modules require an inline module body",
            &item,
        );
    }

    /// No arguments at all means every mutator, and is the shortest thing a user can write, so it
    /// must not be mistaken for a malformed list.
    #[test]
    fn an_empty_argument_list_is_accepted() {
        let out = inert("skip", stream(""), stream("fn f() {}"));

        assert_eq!(out.to_string(), "fn f () { }");
    }

    /// The whole selector vocabulary has to survive validation untouched, since none of it is
    /// checked here. This pins the shapes: bare names, dotted names, families, presets, academic
    /// aliases and negation.
    #[test]
    fn the_whole_selector_vocabulary_is_accepted() {
        for selectors in [
            "arith.add_to_sub",
            "arith",
            "@arithmetic",
            "ROR",
            "arith, !arith.add_to_sub",
            "literal, @boundary, !stmt",
        ] {
            let out = inert("skip", stream(selectors), stream("fn f() {}"));

            assert_eq!(out.to_string(), "fn f () { }", "`{selectors}` should have been accepted");
        }
    }

    /// A malformed attribute must still leave the item behind. Swallowing it would turn one
    /// diagnostic about the attribute into a pile of diagnostics about the missing function.
    #[test]
    fn malformed_inert_attributes_keep_the_item_and_name_the_macro_in_one_error() {
        let item = stream("fn f() {}");
        for (name, arguments, reason) in [
            ("skip", "reason = performance", "`reason` must be a string literal"),
            ("expect_survived", "tag = 7", "`tag` must be a string literal"),
            ("expect_killed", "reason = 5", "`reason` must be a string literal"),
        ] {
            assert_diagnostic_payload(inert(name, stream(arguments), item.clone()), name, reason, &item);
        }
    }

    /// `reason = performance` is the mistake this validation exists for: it looks like it works,
    /// and a regex-based tool would accept it. The exact wording is asserted because the wording
    /// is the entire value of the diagnostic.
    #[test]
    fn a_bare_word_value_is_rejected_as_not_a_string() {
        assert_eq!(
            validate(stream("reason = performance")),
            Err("`reason` must be a string literal".to_owned())
        );
        assert_eq!(
            validate(stream("tag = telemetry")),
            Err("`tag` must be a string literal".to_owned())
        );
    }

    /// A number is a literal but not a string literal, so [`is_string_literal`] is what separates
    /// them. Without it `reason = 42` would be accepted.
    #[test]
    fn a_non_string_literal_value_is_rejected() {
        assert_eq!(validate(stream("reason = 42")), Err("`reason` must be a string literal".to_owned()));
        assert_eq!(validate(stream("tag = 1.5")), Err("`tag` must be a string literal".to_owned()));
        assert_eq!(
            validate(stream("reason = 'c'")),
            Err("`reason` must be a string literal".to_owned())
        );
    }

    /// `reason("...")` is the other natural way to get it wrong, borrowed from attribute grammars
    /// that do use that form. It has to be reported as a spelling problem rather than accepted.
    #[test]
    fn the_call_form_is_rejected_with_the_spelling_it_should_have() {
        assert_eq!(
            validate(stream("reason(\"x\")")),
            Err("`reason` must be written as `reason = \"...\"`".to_owned())
        );
        assert_eq!(
            validate(stream("tag(\"x\")")),
            Err("`tag` must be written as `tag = \"...\"`".to_owned())
        );
    }

    /// Nesting deeper than any stack can hold is walked without one.
    ///
    /// The argument list of an attribute is user input, and this code runs inside `rustc` while
    /// the user's crate is compiled. A recursive walk turns a machine-generated argument into a
    /// compiler crash — no line, no attribute named, and no reason anyone would connect it to the
    /// parentheses they wrote. The depth here is far past what a recursive walk survives, and the
    /// argument is well-formed, so the only thing being asked is whether the walk completes.
    #[test]
    fn nesting_deeper_than_the_stack_is_still_walked_to_the_end() {
        let depth = 50_000;
        let source = format!("{}arith{}", "(".repeat(depth), ")".repeat(depth));

        assert_eq!(validate(stream(&source)), Ok(()));
    }

    /// A malformed argument buried under nesting is still found, and still reported first.
    #[test]
    fn a_malformed_argument_inside_a_nested_group_is_still_reported() {
        assert_eq!(
            validate(stream("arith, (((reason = performance))), tag = \"x\"")),
            Err("`reason` must be a string literal".to_owned())
        );
    }

    /// A key with nothing after it at all runs off the end of the token list, which must be a
    /// diagnostic rather than an out-of-bounds index.
    #[test]
    fn a_key_with_nothing_after_it_is_rejected() {
        assert_eq!(
            validate(stream("reason")),
            Err("`reason` must be written as `reason = \"...\"`".to_owned())
        );
        assert_eq!(validate(stream("reason =")), Err("`reason` must be a string literal".to_owned()));
    }

    /// A punctuation mark that is not `=` must not be mistaken for one.
    #[test]
    fn a_key_followed_by_the_wrong_punctuation_is_rejected() {
        assert_eq!(
            validate(stream("reason : \"x\"")),
            Err("`reason` must be written as `reason = \"...\"`".to_owned())
        );
    }

    /// Both named arguments are optional and may appear together, in either order, after the
    /// selectors. Skipping three tokens per key is what lets the second one be found.
    #[test]
    fn both_named_arguments_are_accepted_together_in_either_order() {
        assert_eq!(validate(stream("stmt, reason = \"why\", tag = \"group\"")), Ok(()));
        assert_eq!(validate(stream("stmt, tag = \"group\", reason = \"why\"")), Ok(()));
    }

    /// Skipping past a validated key must not skip past the value's own tokens in a way that
    /// hides a later mistake. This puts a bad key immediately after a good one.
    #[test]
    fn a_mistake_after_a_valid_named_argument_is_still_found() {
        assert_eq!(
            validate(stream("reason = \"why\", tag = broken")),
            Err("`tag` must be a string literal".to_owned())
        );
    }

    /// A word that merely contains a key name is not a key, or `reasoning` would be treated as
    /// `reason` and rejected for having no `=` after it.
    #[test]
    fn an_identifier_that_only_resembles_a_key_is_left_alone() {
        assert_eq!(validate(stream("reasoning, tagged")), Ok(()));
    }

    /// Arguments nested in parentheses are validated too, so a mistake cannot be hidden one level
    /// down.
    #[test]
    fn a_mistake_nested_in_parentheses_is_found() {
        assert_eq!(
            validate(stream("outer(reason = performance)")),
            Err("`reason` must be a string literal".to_owned())
        );
        assert_eq!(validate(stream("a(b(tag = 7))")), Err("`tag` must be a string literal".to_owned()));
    }

    /// A valid nested list is still valid, which is what stops the recursion from being a way to
    /// reject things.
    #[test]
    fn a_valid_nested_list_is_accepted() {
        assert_eq!(validate(stream("outer(reason = \"why\")")), Ok(()));
    }

    /// Only parentheses are argument lists. Brackets and braces belong to another grammar, and
    /// descending into them would invent errors in token trees this macro does not own.
    #[test]
    fn other_delimiters_are_not_treated_as_argument_lists() {
        assert_eq!(validate(stream("outer[reason = performance]")), Ok(()));
        assert_eq!(validate(stream("outer{reason = performance}")), Ok(()));
    }

    /// A byte string is not a string literal — it is a `&[u8]` — so it must be rejected. This is
    /// also what pins the check to the *start* of the literal's text: `b"x"` ends with a quote just
    /// as a real string does, and only the opening character tells them apart. `br"x"` is the case
    /// that pins the strip to a *leading* `r` rather than any `r`: its `r` must not be reached.
    #[test]
    fn a_byte_string_value_is_rejected() {
        assert_eq!(
            validate(stream("reason = b\"x\"")),
            Err("`reason` must be a string literal".to_owned())
        );
        assert_eq!(validate(stream("tag = b\"x\"")), Err("`tag` must be a string literal".to_owned()));
        assert_eq!(
            validate(stream("reason = br\"x\"")),
            Err("`reason` must be a string literal".to_owned())
        );
        assert_eq!(
            validate(stream("tag = br#\"x\"#")),
            Err("`tag` must be a string literal".to_owned())
        );
    }

    /// A raw string is a string, and it is how one writes a reason containing a quote or a
    /// backslash without escaping it. Every hash count must be accepted, since `r##"x"##` differs
    /// from `r#"x"#` only in how much of the text can appear verbatim.
    #[test]
    fn a_raw_string_value_is_accepted_at_every_hash_count() {
        assert_eq!(validate(stream("reason = r\"x\"")), Ok(()));
        assert_eq!(validate(stream("reason = r#\"x\"#")), Ok(()));
        assert_eq!(validate(stream("tag = r##\"x\"##")), Ok(()));
        assert_eq!(validate(stream("arith.add_to_sub, reason = r#\"say \"no\"\"#")), Ok(()));
    }

    /// A C string is a `&CStr`, not a `&str`, so it is rejected for the same reason a byte string
    /// is. It is asserted separately because its prefix letter differs, and a check written to
    /// name only `b` would let it through.
    #[test]
    fn a_c_string_value_is_rejected() {
        assert_eq!(
            validate(stream("reason = c\"x\"")),
            Err("`reason` must be a string literal".to_owned())
        );
        assert_eq!(validate(stream("tag = cr\"x\"")), Err("`tag` must be a string literal".to_owned()));
    }

    /// The hash strip must not be all that stands between a non-string and acceptance. A lifetime
    /// or an identifier reaching this point has no quote after its hashes — of which it has none —
    /// so the closing test on the quote is what rejects it, and this pins that test.
    #[test]
    fn a_literal_whose_prefix_strips_to_no_quote_is_rejected() {
        assert!(!is_string_literal("42"));
        assert!(!is_string_literal("r42"));
        assert!(!is_string_literal("#"));
        assert!(!is_string_literal(""));
        assert!(is_string_literal("\"x\""));
    }

    /// A named value ends at its literal. Anything before the separating comma is malformed,
    /// rather than another selector or a nested list that could hide a typo.
    #[test]
    fn trailing_tokens_after_a_named_value_are_rejected() {
        assert_eq!(
            validate(stream("reason = \"x\" (tag = broken)")),
            Err("`reason` must not have trailing tokens after its value".to_owned())
        );
        assert_eq!(
            validate(stream("test_timeout_multiplier = 2.0 + unexpected")),
            Err("`test_timeout_multiplier` must not have trailing tokens after its value".to_owned())
        );
    }

    /// This has to be a compiler error, not merely a rejected token stream: otherwise a malformed
    /// selector-free directive reaches the source scanner and widens into a suppression of all
    /// mutations in scope.
    #[test]
    fn trailing_named_value_tokens_expand_to_a_compile_error() {
        let out = inert("skip", stream("reason = \"checked\" + unexpected"), stream("fn f() {}")).to_string();

        assert!(out.contains("compile_error"), "expected a compile_error in `{out}`");
        assert!(out.contains("trailing tokens"), "expected the reason in `{out}`");
        assert!(out.ends_with("fn f () { }"), "expected the item to survive in `{out}`");
    }

    /// The message ends up inside a string literal, so a message containing a quote or a backslash
    /// has to come back out intact rather than ending the literal early. This is the case that the
    /// previous hand-rolled escaping existed to handle.
    #[test]
    fn a_message_containing_quotes_and_backslashes_still_parses() {
        let out = error(r#"he said "hi" and \ then left"#).to_string();

        assert!(out.starts_with(":: core :: compile_error !"), "unexpected shape: `{out}`");
        assert!(out.contains(r#"\"hi\""#), "quotes should be escaped in `{out}`");
        assert!(out.contains(r"\\"), "backslashes should be escaped in `{out}`");
    }

    /// The invocation is fully qualified and terminated, so that it works in a crate that has
    /// shadowed `core` and in statement position alike.
    #[test]
    fn the_error_is_a_fully_qualified_terminated_invocation() {
        assert_eq!(error("boom").to_string(), ":: core :: compile_error ! (\"boom\") ;");
    }

    /// The case every annotated function is: one expression, on a function, expanding to that
    /// function and nothing else. Anything extra would appear in every crate that states a value.
    #[test]
    fn a_stated_value_expands_to_the_item_alone() {
        let out = value(stream("u32::MAX"), stream("fn f() -> u32 { 1 }"));

        assert_eq!(out.to_string(), "fn f () -> u32 { 1 }");
    }

    /// Every shape of expression a user might reach for has to survive, since the point of the
    /// attribute is to name a value the tool could not guess — which is rarely a bare literal.
    #[test]
    fn the_expressions_worth_stating_are_accepted() {
        for expression in [
            "0",
            "-1",
            "\"xyzzy\"",
            "Box::new(File)",
            "Some(Config { size: 8 })",
            "vec![1, 2, 3]",
            "(1, 2)",
            "if cfg!(unix) { 1 } else { 2 }",
            "Vec::<u8>::new()",
            "core::iter::once(1).collect()",
        ] {
            assert_eq!(
                validate_value(stream(expression), &stream("fn f() -> u32 { 1 }")),
                Ok(()),
                "`{expression}` should have been accepted"
            );
        }
    }

    /// An empty list states nothing. Reading it as "use the guess" would make an attribute that
    /// looks deliberate do nothing at all, which is the failure this crate exists to prevent.
    #[test]
    fn stating_nothing_is_rejected() {
        assert_eq!(
            validate_value(stream(""), &stream("fn f() {}")),
            Err("expected one expression, as in `#[gamma::value(0)]`".to_owned())
        );
    }

    /// A comma-separated list looks like a set of candidate values, and it is not one. Taking the
    /// first and dropping the rest would lose the others without saying so.
    #[test]
    fn stating_more_than_one_expression_is_rejected_by_count() {
        assert_eq!(
            validate_value(stream("0, 1"), &stream("fn f() {}")),
            Err("expected one expression, but `0 , 1` is 2; a site states one value".to_owned())
        );
    }

    /// A trailing comma still contains only one expression. It must take the parser-error path,
    /// not the diagnostic reserved for lists with two or more candidates.
    #[test]
    fn one_expression_with_a_trailing_comma_is_not_reported_as_multiple_values() {
        let rejected = validate_value(stream("0,"), &stream("fn f() {}")).expect_err("a trailing comma is not one expression");

        assert!(rejected.starts_with("`0 ,` is not a Rust expression: "), "{rejected}");
    }

    /// Text that is not an expression cannot be repaired, and splicing it would move the error to
    /// a mutant the user never wrote. The parser's own words are carried through, because they are
    /// better than anything this could invent.
    #[test]
    fn text_that_is_not_an_expression_is_rejected() {
        let rejected = validate_value(stream("1 +"), &stream("fn f() {}"));

        assert!(
            rejected
                .as_ref()
                .is_err_and(|message| message.starts_with("`1 +` is not a Rust expression: ")),
            "{rejected:?}"
        );
    }

    /// A statement is not an expression, and `let` is the one users are most likely to try.
    #[test]
    fn a_statement_is_rejected() {
        let rejected = validate_value(stream("let x = 1;"), &stream("fn f() {}"));

        assert!(rejected.is_err(), "{rejected:?}");
    }

    /// Two stated values would leave which one applies to the order the compiler expanded them in,
    /// which is not a rule anyone can see in the source. The first to expand sees the second,
    /// because an attribute macro is handed the item with the attributes below it still attached.
    #[test]
    fn a_second_stated_value_on_the_same_item_is_rejected() {
        let item = stream("#[gamma::value(1)] fn f() -> u32 { 2 }");

        assert_eq!(
            validate_value(stream("0"), &item),
            Err("an item may state one value; two would leave which of them applies to the order they were expanded in".to_owned())
        );
    }

    /// The duplicate check must not reach past the signature into the body, or a nested function
    /// stating its own value — a different site, and an entirely legitimate one — would be read as
    /// a second value on the outer function.
    #[test]
    fn a_value_stated_by_a_nested_function_is_not_a_duplicate() {
        let item = stream("fn f() -> u32 { #[gamma::value(1)] fn g() -> u32 { 2 } g() }");

        assert_eq!(validate_value(stream("0"), &item), Ok(()));
    }

    /// Other attributes on the same item are not stated values, however many of them there are.
    #[test]
    fn other_attributes_on_the_item_are_not_duplicates() {
        let item = stream("#[doc = \"why\"] #[inline] #[must_use] fn f() -> u32 { 2 }");

        assert_eq!(validate_value(stream("0"), &item), Ok(()));
    }

    /// A path that merely begins like the one being looked for is not it, or `#[gamma::skip]` on
    /// the same function would be reported as a second stated value.
    #[test]
    fn another_attribute_in_the_same_namespace_is_not_a_duplicate() {
        for other in [
            "#[gamma::skip(arith)]",
            "#[gamma::expect_killed]",
            "#[mutants::skip]",
            "#[value(1)]",
        ] {
            let item = stream(&format!("{other} fn f() -> u32 {{ 2 }}"));

            assert_eq!(validate_value(stream("0"), &item), Ok(()), "`{other}` is not a stated value");
        }
    }

    /// The three positions the attribute is written in have three different grammars, and all
    /// three have to be accepted — including a trait method, which may have no body at all.
    #[test]
    fn a_function_a_method_and_a_trait_method_are_all_functions() {
        for item in [
            "fn f() -> u32 { 1 }",
            "pub async fn f() -> u32 { 1 }",
            "unsafe fn f() -> u32 { 1 }",
            "fn f<T: Clone>(t: T) -> T where T: Send { t }",
            "fn f(&self) -> u32 { self.n }",
            "fn f(&self) -> u32;",
        ] {
            assert!(is_function(&stream(item)), "`{item}` is a function");
        }

        let declaration = stream("fn f(&self) -> u32;");
        let _ = syn::parse2::<ItemFn>(declaration.clone()).unwrap_err();
        let _ = syn::parse2::<ImplItemFn>(declaration.clone()).unwrap_err();
        let _ = syn::parse2::<TraitItemFn>(declaration).unwrap();
    }

    #[test]
    fn an_impl_only_method_shape_is_parsed() {
        let method = stream("default fn f(&self) -> u32 { 1 }");

        let _not_an_item = syn::parse2::<ItemFn>(method.clone()).unwrap_err();
        let _method = syn::parse2::<ImplItemFn>(method.clone()).unwrap();
        assert_eq!(validate_value(stream("0"), &method), Ok(()));
    }

    /// A value stated on an `impl` block or a module would have to mean "every function beneath
    /// this returns this", and one expression essentially never type-checks as more than one
    /// signature's body. Rejecting it is what keeps inheritance from being invented by accident.
    #[test]
    fn a_value_stated_on_something_that_is_not_a_function_is_rejected() {
        for item in [
            "impl Cursor { fn at(&self) -> usize { self.at } }",
            "mod m { pub fn at() -> usize { 0 } }",
            "struct S { n: u8 }",
            "trait T { fn at(&self) -> usize; }",
            "const N: u8 = 1;",
        ] {
            assert!(
                validate_value(stream("0"), &stream(item)).is_err(),
                "`{item}` is not a function and must be rejected"
            );
        }
    }

    /// The exact diagnostic matters here: it explains why the attribute is not inherited rather
    /// than merely saying that parsing failed.
    #[test]
    fn a_non_function_reports_the_inheritance_problem() {
        assert_eq!(
            validate_value(stream("0"), &stream("mod m {}")),
            Err("expected a function or method; a value stated on an `impl` block or a module would have to type-check as the body of every function beneath it".to_owned())
        );
    }

    /// Attribute recognition is deliberately exact. Near misses exercise each token boundary so
    /// punctuation elsewhere in the item cannot be mistaken for `#[gamma::value]`.
    #[test]
    fn malformed_value_attribute_paths_are_not_recognized() {
        assert!(!states_a_value(&stream("! [gamma::value(1)] fn f() {}")));
        assert!(!states_a_value(&stream("fn #[gamma::value(1)]")));

        // A `#` not immediately followed by a bracketed group is not the start of an attribute,
        // whether something else follows it or it is the stream's last token; both must be passed
        // over rather than mistaken for `#[gamma::value(...)]`.
        assert!(!states_a_value(&stream("# fn f() {}")));
        assert!(!states_a_value(&stream("#")));

        for inner in ["", "other::value", "gamma=value", "gamma==value", "gamma::skip"] {
            assert!(!names_value(&stream(inner)), "`{inner}` is not gamma::value");
        }
        assert!(names_value(&stream("gamma::value")));
    }

    /// A declared trait method is a function with nothing to replace, and its implementations do
    /// not inherit the value — so an attribute there would be a hint that generates no mutant
    /// anywhere. It is the one function-shaped position a value cannot be stated on.
    #[test]
    fn a_value_stated_on_a_function_with_no_body_is_rejected() {
        assert!(has_a_body(&stream("fn f() -> u32 { 1 }")));
        assert!(!has_a_body(&stream("fn f(&self) -> u32;")));

        let rejected = validate_value(stream("0"), &stream("fn f(&self) -> u32;")).expect_err("a declaration has no body to replace");

        assert!(rejected.contains("a declaration has none"), "{rejected}");
    }

    /// A `const fn` body is a const context throughout, and the guard a mutant is spliced in behind
    /// is a run-time call no const context may make. Collection returns before it ever reads the
    /// stated value there, so accepting the attribute would leave a hint that reads as working and
    /// generates nothing — the same silence the bodiless-declaration diagnostic above prevents.
    ///
    /// All three function grammars are covered, because the attribute is written in all three
    /// positions and only one of them is an `ItemFn`.
    #[test]
    fn a_value_stated_on_a_const_function_is_rejected() {
        for item in [
            "const fn f() -> u32 { 1 }",
            "pub const fn f() -> u32 { 1 }",
            "const unsafe fn f(&self) -> u32 { self.n }",
        ] {
            let rejected = validate_value(stream("0"), &stream(item)).expect_err("a const function can carry no mutant");

            assert!(rejected.contains("no `const fn` body may make"), "`{item}`: {rejected}");
        }
    }

    /// Empty bodies are not eligible for stated-value mutation, so accepting an attribute there
    /// would leave a hint that produces no mutant.
    #[test]
    fn a_value_stated_on_an_empty_bodied_function_is_rejected() {
        for item in ["fn f() {}", "fn f(&self) {}", "fn f(&self) -> () { }"] {
            let rejected = validate_value(stream("0"), &stream(item)).expect_err("an empty body has nothing to replace");

            assert!(rejected.contains("empty bodies are not eligible"), "`{item}`: {rejected}");
        }
    }

    /// The two inert forms are refused, but nothing near them is: an ordinary function that merely
    /// mentions `const` in its body, and a `const` *item* holding a closure, both stay acceptable.
    /// A guard that keyed off the token `const` anywhere in the item would reject the first.
    #[test]
    fn a_function_that_can_carry_a_mutant_is_still_accepted() {
        for item in [
            "fn f() -> u32 { const N: u32 = 1; N }",
            "async fn f() -> u32 { 1 }",
            "fn f(&self) -> u32 { self.n }",
        ] {
            assert_eq!(validate_value(stream("0"), &stream(item)), Ok(()), "`{item}` can carry a mutant");
        }
    }

    /// A rejected value still leaves the item behind, for the same reason a malformed suppression
    /// does: one diagnostic about the attribute beats a pile about the missing function.
    #[test]
    fn a_rejected_value_keeps_the_item_and_names_the_macro() {
        let item = stream("fn f() -> u32 { 1 }");
        assert_diagnostic_payload(
            value(stream(""), item.clone()),
            "value",
            "expected one expression, as in `#[gamma::value(0)]`",
            &item,
        );
    }

    /// An accepted timeout multiplier expands to the item alone, with no `compile_error!` added —
    /// the timeout family's counterpart to
    /// [`a_valid_attribute_expands_to_the_item_alone`]. A regression that returned the
    /// `compile_error!`-carrying item from the `Ok` arm would break every valid
    /// `#[gamma::test_timeout_multiplier(...)]` in the wild.
    #[test]
    fn an_accepted_timeout_multiplier_expands_to_the_item_alone() {
        let out = inert_timeout("test_timeout_multiplier", &stream("2.0"), stream("fn f() {}"));

        assert_eq!(out.to_string(), "fn f () { }");
    }

    /// A rejected timeout multiplier leaves the item behind and names the macro, exactly as a
    /// rejected suppression or value does — the timeout family's counterpart. A regression that
    /// returned the item unchanged from the `Err` arm (dropping the `compile_error!`) would let a
    /// malformed multiplier compile clean.
    #[test]
    fn rejected_timeout_multipliers_keep_the_item_and_name_each_alias() {
        let item = stream("fn f() {}");
        for name in ["test_timeout_multiplier", "timeout_multiplier", "gamma"] {
            assert_diagnostic_payload(
                inert_timeout(name, &stream("\"fast\""), item.clone()),
                name,
                "timeout multiplier must be a positive number no greater than 1000000",
                &item,
            );
        }
    }

    /// A timeout multiplier must be a positive, bounded number when written with `key = value`.
    #[test]
    fn timeout_multiplier_validation() {
        let refused = Err("`test_timeout_multiplier` must be a positive number no greater than 1000000".to_owned());

        assert_eq!(validate(stream("test_timeout_multiplier = 2.5")), Ok(()));
        assert_eq!(validate(stream("timeout_multiplier = 3.0")), Ok(()));
        assert_eq!(validate(stream("test_timeout_multiplier = 2")), Ok(()));
        assert_eq!(validate(stream("test_timeout_multiplier = \"fast\"")), refused);
        assert_eq!(validate(stream("test_timeout_multiplier = -1.0")), refused);

        // The bound must agree with `bounds::factor` in the tool, so that a value the tool refuses
        // is not silently accepted while the user's crate compiles.
        assert_eq!(validate(stream("test_timeout_multiplier = 1e300")), refused);
        assert_eq!(validate(stream("test_timeout_multiplier = 1000001")), refused);
        assert_eq!(validate(stream("test_timeout_multiplier = 1000000")), Ok(()));

        assert_eq!(
            validate(stream("test_timeout_multiplier(2.0)")),
            Err("`test_timeout_multiplier` must be written as `test_timeout_multiplier = <number>`".to_owned())
        );
        assert_eq!(validate_timeout_multiplier(&stream("2.5")), Ok(()));
        assert_eq!(
            validate_timeout_multiplier(&stream("arith, test_timeout_multiplier = 2.5, reason = \"complex math\"")),
            Ok(())
        );
        // A leading group (here a parenthesized list) is neither a literal, a sign, nor an
        // identifier, so it falls through the positional check's wildcard arm exactly as a
        // non-numeric leading identifier does, and the argument reaches the fallback validator's
        // strict mode. There a bare literal is never a selector that merely was not recognized —
        // it is exactly the malformed multiplier this validation exists to catch, so the lone
        // parenthesized literal is rejected rather than silently walked past.
        assert_eq!(
            validate_timeout_multiplier(&stream("(2.5)")),
            Err(
                "unexpected `2.5`; a timeout multiplier must be written as `test_timeout_multiplier = <number>`, or given alone".to_owned()
            )
        );
        // A number that shares an argument with a selector, rather than occupying one of its own,
        // is separated from it by nothing at all — no comma the directive parser could split on.
        // It is therefore not a positional multiplier but a stray token inside a selector, and the
        // strict shape check is what catches it.
        assert_eq!(
            validate_timeout_multiplier(&stream("arith -1.0")),
            Err(
                "unexpected signed number; a timeout multiplier must be written as `test_timeout_multiplier = <number>`, or given alone"
                    .to_owned()
            )
        );
        assert_eq!(
            validate_timeout_multiplier(&stream("arith 2.5")),
            Err(
                "unexpected `2.5`; a timeout multiplier must be written as `test_timeout_multiplier = <number>`, or given alone".to_owned()
            )
        );
        // Two multiplier keys — even under different aliases — leave which one applies to the
        // order they were expanded in, exactly the ambiguity `#[gamma::value]`'s duplicate check
        // exists to prevent for its own attribute.
        assert_eq!(
            validate_timeout_multiplier(&stream("factor = 2.0, multiplier = 3.0")),
            Err("`multiplier` states a timeout multiplier a second time; only one may apply to an item".to_owned())
        );
        // `inf`, `nan`, and `infinity` arrive as identifiers rather than literals and parse as
        // non-finite floats, so they slip past the literal check; they must be refused like any
        // other out-of-range multiplier rather than mistaken for a bare selector and accepted.
        for value in ["0", "-1", "1e300", "\"fast\"", "inf", "nan", "infinity", "NaN"] {
            assert!(validate_timeout_multiplier(&stream(value)).is_err(), "`{value}` was accepted");
        }
        assert_eq!(
            validate_timeout_multiplier(&stream("")),
            Err("expected a timeout multiplier, as in `#[gamma::test_timeout_multiplier(2.0)]`".to_owned())
        );
        // Commas and nothing else state no multiplier either, and reading them as an empty
        // selector list would let `#[gamma::test_timeout_multiplier(,)]` compile clean while
        // stating nothing at all.
        assert_eq!(
            validate_timeout_multiplier(&stream(",")),
            Err("attribute arguments must not contain an empty comma-delimited segment".to_owned())
        );
    }

    /// The attribute and the comment directive are deliberately the same text with `//` in front,
    /// so an argument list one accepts must not be a compile error to the other. Reading the whole
    /// token stream as one `f64` made `3.0 , reason = "slow"` parse as no number at all, and the
    /// message blamed the numeric bound rather than the argument shape.
    ///
    /// `cargo-gamma-lib`'s agreement test drives both channels with this same argument text; this
    /// pins the attribute side on its own, so a regression here is reported by the crate that owns
    /// the parser rather than only by the crate that compares the two.
    #[test]
    fn a_positional_multiplier_may_be_followed_by_further_arguments() {
        for arguments in [
            "3.0, reason = \"slow\"",
            "2.5, tag = \"integration\"",
            "2.5, arith",
            "2.5, arith, reason = \"complex math\"",
            // Position carries no meaning: a multiplier stated after its selectors is the same
            // directive as one stated before them, and the tool's own test suite has read
            // `#[gamma::test_timeout_multiplier(arith, 4.0)]` that way all along.
            "arith, 2.5",
            "arith, 2.5, reason = \"complex math\"",
            "reason = \"slow\", 2.5",
            "arith, literal, 2.5",
        ] {
            assert_eq!(
                validate_timeout_multiplier(&stream(arguments)),
                Ok(()),
                "`{arguments}` should have been accepted"
            );
        }
    }

    #[test]
    fn empty_comma_delimited_arguments_are_rejected() {
        for arguments in [",arith", "arith,,reason = \"covered\"", "arith,", ","] {
            assert!(validate(stream(arguments)).is_err(), "selector attribute accepted `{arguments}`");
            assert!(
                validate_timeout_multiplier(&stream(arguments)).is_err(),
                "timeout attribute accepted `{arguments}`"
            );
        }
    }

    /// The multiplier itself is still read from its own argument rather than from everything up to
    /// the end of the list, so a bad one followed by a well-formed `reason` is refused for being a
    /// bad multiplier — not accepted because something after it parsed.
    #[test]
    fn a_bad_positional_multiplier_is_still_refused_when_arguments_follow_it() {
        for arguments in [
            "-1.0, reason = \"slow\"",
            "0, reason = \"slow\"",
            "inf, reason = \"slow\"",
            "1e300",
            // Late, too: a bad multiplier is a bad multiplier wherever in the list it sits, and
            // the arguments before it neither excuse it nor change the message.
            "arith, -1.0",
            "reason = \"slow\", 0",
            "arith, inf",
        ] {
            assert_eq!(
                validate_timeout_multiplier(&stream(arguments)),
                Err("timeout multiplier must be a positive number no greater than 1000000".to_owned()),
                "`{arguments}` should have been refused"
            );
        }
    }

    /// A positional multiplier is a stated multiplier, so a second one is the same ambiguity two
    /// keyed multipliers are — whichever spelling either arrives in, and in whichever order.
    ///
    /// The directive parser refuses the same six argument lists, so this is a rejection a user can
    /// reach from either channel rather than a rule the attribute alone enforces.
    #[test]
    fn a_second_multiplier_is_rejected_in_every_spelling_and_order() {
        let positional = Err(DUPLICATE_MULTIPLIER.to_owned());

        assert_eq!(validate_timeout_multiplier(&stream("2.0, 3.0")), positional);
        assert_eq!(validate_timeout_multiplier(&stream("2.0, arith, 3.0")), positional);
        assert_eq!(validate_timeout_multiplier(&stream("2.0, 3.0, 4.0")), positional);

        assert_eq!(
            validate_timeout_multiplier(&stream("2.0, factor = 3.0")),
            Err("a timeout multiplier is stated both on its own and as `factor`; only one may apply to an item".to_owned())
        );
        // The mixed form in the other order is the same mistake and gets the same message: which
        // of the two was written first does not change that one of them has to go.
        assert_eq!(
            validate_timeout_multiplier(&stream("factor = 2.0, 3.0")),
            Err("a timeout multiplier is stated both on its own and as `factor`; only one may apply to an item".to_owned())
        );
        assert_eq!(
            validate_timeout_multiplier(&stream("test_timeout_multiplier = 2.0, arith, 3.0")),
            Err(
                "a timeout multiplier is stated both on its own and as `test_timeout_multiplier`; only one may apply to an item".to_owned()
            )
        );
    }

    /// The arguments after a positional multiplier are read in the same strict mode the keyed
    /// spelling is read in, so a malformed `reason` there is caught rather than walked past.
    #[test]
    fn arguments_after_a_positional_multiplier_are_still_validated() {
        assert_eq!(
            validate_timeout_multiplier(&stream("2.5, reason = performance")),
            Err("`reason` must be a string literal".to_owned())
        );
        assert_eq!(
            validate_timeout_multiplier(&stream("2.5, tag(\"x\")")),
            Err("`tag` must be written as `tag = \"...\"`".to_owned())
        );
    }

    /// Deeply nested expressions or items are rejected before syn's recursive descent parser can
    /// overflow the compiler's stack.
    #[test]
    fn deeply_nested_tokens_are_rejected_safely() {
        let depth = 100;
        let deep_expr = format!("{}1{}", "(".repeat(depth), ")".repeat(depth));
        let err = validate_value(stream(&deep_expr), &stream("fn f() -> u32 { 1 }")).expect_err("nested expr rejected");
        assert_eq!(err, "expression nests too deeply to be safely parsed");

        let deep_item = format!("fn f() -> u32 {{ {}1{} }}", "(".repeat(depth), ")".repeat(depth));
        let err = validate_value(stream("1"), &stream(&deep_item)).expect_err("nested item rejected");
        assert_eq!(err, "item nests too deeply to be safely parsed");
    }

    #[test]
    fn the_documented_nesting_boundary_is_accepted_for_attributes_and_items() {
        let boundary_expression = format!("{}1{}", "(".repeat(NESTING_LIMIT), ")".repeat(NESTING_LIMIT));
        assert_eq!(validate_value(stream(&boundary_expression), &stream("fn f() -> u32 { 1 }")), Ok(()));

        let item_expression_depth = NESTING_LIMIT - 1;
        let boundary_item = format!(
            "fn f() -> u32 {{ {}1{} }}",
            "(".repeat(item_expression_depth),
            ")".repeat(item_expression_depth)
        );
        assert_eq!(validate_value(stream("1"), &stream(&boundary_item)), Ok(()));
    }

    #[test]
    fn a_value_on_an_item_one_level_beyond_the_nesting_limit_is_rejected() {
        // The enclosing function body adds one group beyond the expression's limit.
        let item = format!("fn f() -> u32 {{ {}1{} }}", "(".repeat(NESTING_LIMIT), ")".repeat(NESTING_LIMIT));
        assert_eq!(
            validate_value(stream("1"), &stream(&item)),
            Err("item nests too deeply to be safely parsed".to_owned())
        );
    }

    #[test]
    fn each_chain_counter_accepts_the_exact_limit() {
        let empty = TokenStream::new();
        let at_links_limit = Frame {
            iter: empty.clone().into_iter(),
            links: 7,
            base: 0,
            peak: 7,
            ladders: 0,
            awaiting_else: false,
            postfix_group: false,
            previous: Previous::Other,
        };
        let at_ladders_limit = Frame {
            iter: empty.into_iter(),
            links: 0,
            base: 0,
            peak: 0,
            ladders: 7,
            awaiting_else: false,
            postfix_group: false,
            previous: Previous::Other,
        };

        assert!(!at_links_limit.exceeds_chain_limit(7));
        assert!(!at_ladders_limit.exceeds_chain_limit(7));
    }

    #[test]
    fn completing_an_else_ladder_resets_its_counter_to_zero() {
        let mut frame = Frame {
            iter: TokenStream::new().into_iter(),
            links: 0,
            base: 0,
            peak: 0,
            ladders: 7,
            awaiting_else: true,
            postfix_group: false,
            previous: Previous::Other,
        };

        frame.end_possible_ladder();

        assert_eq!(frame.ladders, 0);
        assert!(!frame.awaiting_else);
    }

    #[test]
    fn survivor_new_frames_preserve_the_callers_state_and_start_no_else_ladder() {
        let frame = Frame::new(TokenStream::new(), 13, false);
        assert_eq!((frame.links, frame.base, frame.peak, frame.ladders), (13, 13, 13, 0));
        assert!(!frame.awaiting_else);
        assert!(frame.previous == Previous::Other);
        let over = format!("{}1{}", "(".repeat(NESTING_LIMIT + 1), ")".repeat(NESTING_LIMIT + 1));
        assert_eq!(
            validate_value(stream(&over), &stream("fn f() -> u32 { 1 }")),
            Err("expression nests too deeply to be safely parsed".to_owned())
        );
        assert!(!exceeds_nesting_limit(&stream("call()"), 2));
        assert!(!exceeds_nesting_limit(&stream("call()()()()"), 2));
        assert!(exceeds_nesting_limit(&stream("call()()()()()"), 2));
        assert!(!exceeds_nesting_limit(&stream(&"else ".repeat(17)), 4));
    }

    #[test]
    fn the_expression_chain_boundary_uses_the_full_chain_factor() {
        let chain_limit = NESTING_LIMIT * CHAIN_FACTOR;
        let expression = format!("1{}", " + 1".repeat(chain_limit));

        assert!(!exceeds_nesting_limit(&stream(&expression), NESTING_LIMIT));
    }

    #[test]
    fn operand_keyword_chains_spend_one_link_per_prefix() {
        let limit = 4;
        let links = limit * CHAIN_FACTOR;
        for keyword in ["return ", "break ", "yield ", "become "] {
            assert!(
                !exceeds_nesting_limit(&stream(&format!("{}1", keyword.repeat(links))), limit),
                "{keyword}"
            );
            assert!(
                exceeds_nesting_limit(&stream(&format!("{}1", keyword.repeat(links + 1))), limit),
                "{keyword}"
            );
        }
        assert!(!exceeds_nesting_limit(
            &stream(&"return_value; break_value; yield_value; become_value;".repeat(links)),
            limit
        ));
    }

    #[test]
    fn postfix_punctuation_uses_the_exact_chain_boundary() {
        let chain_limit = NESTING_LIMIT * CHAIN_FACTOR;
        let at_limit = format!("value{}", ".field".repeat(chain_limit));
        let over_limit = format!("value{}", ".field".repeat(chain_limit + 1));

        assert!(!exceeds_nesting_limit(&stream(&at_limit), NESTING_LIMIT));
        assert!(exceeds_nesting_limit(&stream(&over_limit), NESTING_LIMIT));
    }

    #[test]
    fn block_arguments_do_not_add_a_postfix_call_link() {
        for expression in ["if value.field.field.field.field {}", "if value.field.field.field.field { body }"] {
            assert!(!exceeds_nesting_limit(&stream(expression), 1), "{expression}");
        }
        assert!(exceeds_nesting_limit(&stream("if value.field.field.field.field() {}"), 1));
    }

    #[test]
    fn new_operands_restart_with_the_whole_chain_budget() {
        for keyword in ["return", "break", "yield", "become"] {
            let at_limit = format!("{keyword} value.a.b.c");
            let over_limit = format!("{keyword} value.a.b.c.d");
            assert!(!exceeds_nesting_limit(&stream(&at_limit), 1), "{at_limit}");
            assert!(exceeds_nesting_limit(&stream(&over_limit), 1), "{over_limit}");
            let sibling = format!("if value.a.b.c.d {{}} {at_limit}");
            assert!(!exceeds_nesting_limit(&stream(&sibling), 1), "{sibling}");
        }
    }

    #[test]
    fn punctuation_without_a_receiver_does_not_spend_a_postfix_link() {
        for expression in ["value.a.b.c = .other", "value.a.b.c + ?other"] {
            assert!(!exceeds_nesting_limit(&stream(expression), 1), "{expression}");
        }
        assert!(exceeds_nesting_limit(&stream("value.a.b.c.d.other"), 1));
    }

    #[test]
    fn separators_restart_the_expression_chain_budget() {
        let chain_limit = NESTING_LIMIT * CHAIN_FACTOR;

        for separator in [",", ";"] {
            let chain = format!("1{}", " + 1".repeat(chain_limit));
            let separated = format!("{chain}{separator}{chain}");

            assert!(
                !exceeds_nesting_limit(&stream(&separated), NESTING_LIMIT),
                "`{separator}` did not restart the chain budget"
            );
        }
    }

    #[test]
    fn separators_restart_the_else_ladder_budget() {
        let chain_limit = NESTING_LIMIT * CHAIN_FACTOR;
        let ladder = format!("if true {{ 0 }}{} else {{ 0 }}", " else if false { 1 }".repeat(chain_limit - 1));

        for separator in [",", ";"] {
            let separated = format!("{ladder}{separator}{ladder}");
            assert!(
                !exceeds_nesting_limit(&stream(&separated), NESTING_LIMIT),
                "`{separator}` did not restart the ladder budget"
            );
        }
    }

    #[test]
    fn survivor_postfix_and_nonprefix_punctuation_have_distinct_exact_budgets() {
        // Each pair retains two links; only the open argument group costs CHAIN_FACTOR.
        for operator in ["?", ">"] {
            for (groups, expected) in [(6, false), (7, true)] {
                let source = format!("value{}", format!("{operator}()").repeat(groups));
                assert_eq!(exceeds_nesting_limit(&stream(&source), 4), expected, "{source}");
            }
        }
        // Eleven binary links fit the twelve-link budget. A block after `.` resets its
        // inherited budget; prefix `+` instead carries that budget into the block.
        let source = format!("value{}.{{}}", " + value".repeat(11));
        assert!(!exceeds_nesting_limit(&stream(&source), 3), "{source}");
        let prefix = format!("value{} + {{}}", " + value".repeat(11));
        assert!(exceeds_nesting_limit(&stream(&prefix), 3), "{prefix}");
    }

    #[test]
    fn only_expression_ending_punctuation_makes_a_following_group_postfix() {
        let links = NESTING_LIMIT * CHAIN_FACTOR / 2 + 1;

        for operator in ["?", ">"] {
            let expression = format!("value{}", format!("{operator}()").repeat(links));
            assert!(
                exceeds_nesting_limit(&stream(&expression), NESTING_LIMIT),
                "`{operator}` did not make the following group part of the expression chain"
            );
        }

        let assignment_groups = format!("value{}", " = value".repeat(links));
        assert!(
            !exceeds_nesting_limit(&stream(&assignment_groups), NESTING_LIMIT),
            "non-postfix punctuation made following groups part of the expression chain"
        );
    }

    #[test]
    fn selector_validation_does_not_apply_timeout_only_literal_rules() {
        assert_eq!(validate(stream("42")), Ok(()));
        assert_eq!(validate(stream("-1")), Ok(()));
        assert_eq!(validate(stream("factor = 2, multiplier = 3")), Ok(()));
    }

    #[test]
    fn keyed_and_nested_arguments_do_not_hide_later_errors() {
        assert_eq!(
            validate_timeout_multiplier(&stream("factor = 2, reason = invalid")),
            Err("`reason` must be a string literal".to_owned())
        );
        assert_eq!(
            validate_timeout_multiplier(&stream("2, selector(group), tag = invalid")),
            Err("`tag` must be a string literal".to_owned())
        );
        assert_eq!(
            validate_timeout_multiplier(&stream("2, selector(group) reason = invalid")),
            Err("`reason` must be a string literal".to_owned())
        );
    }

    #[test]
    fn deeply_chained_postfix_expressions_are_rejected_safely() {
        let chains = [
            format!("call{}", "()".repeat(NESTING_LIMIT * CHAIN_FACTOR + 1)),
            format!("value{}", "[0]".repeat(NESTING_LIMIT * CHAIN_FACTOR + 1)),
            format!("value{}", ".call()".repeat(NESTING_LIMIT * CHAIN_FACTOR + 1)),
        ];

        for expression in chains {
            let err = validate_value(stream(&expression), &stream("fn f() -> u32 { 1 }")).expect_err("postfix chain rejected");

            assert_eq!(err, "expression nests too deeply to be safely parsed");
        }
    }

    #[test]
    fn deeply_chained_cast_expressions_are_rejected_safely() {
        let expression = format!("1{}", " as u64".repeat(NESTING_LIMIT * CHAIN_FACTOR + 1));
        let err = validate_value(stream(&expression), &stream("fn f() -> u32 { 1 }")).expect_err("cast chain rejected");

        assert_eq!(err, "expression nests too deeply to be safely parsed");
    }

    #[test]
    fn mixed_operator_and_cast_chains_share_one_nesting_budget() {
        let links = NESTING_LIMIT * CHAIN_FACTOR / 2 + 1;
        let expression = format!("1{}{}", " + 1".repeat(links), " as u64".repeat(links));
        let error = validate_value(stream(&expression), &stream("fn f() -> u64 { 1 }"))
            .expect_err("the combined expression chain must be rejected");

        assert_eq!(error, "expression nests too deeply to be safely parsed");
    }

    #[test]
    fn a_long_unary_chain_expands_to_a_guard_diagnostic() {
        let expression = format!("{}1", "-".repeat(NESTING_LIMIT * CHAIN_FACTOR + 1));
        let output = value(stream(&expression), stream("fn f() -> i32 { 1 }")).to_string();

        assert!(output.contains("compile_error"), "{output}");
        assert!(output.contains("expression nests too deeply"), "{output}");
    }

    #[test]
    fn a_long_binary_chain_is_rejected_by_the_guard() {
        let expression = format!("true{}", " || true".repeat(NESTING_LIMIT * CHAIN_FACTOR + 1));
        let error = validate_value(stream(&expression), &stream("fn f() -> bool { true }")).expect_err("binary chain must be rejected");

        assert_eq!(error, "expression nests too deeply to be safely parsed");
    }

    /// An `else if` ladder nests no delimiter more deeply than one `if` does — every arm's block
    /// closes before the next one opens — yet `syn` parses and drops it as a chain one `ExprIf`
    /// deeper per `else`. A guard that only counted delimiter depth would let a long enough ladder
    /// reach `syn` and overflow the compiler's stack instead of producing this diagnostic.
    #[test]
    fn a_long_else_if_ladder_is_rejected_by_the_guard() {
        let ladder = format!("if true {{ 1 }}{}", " else if true { 1 }".repeat(NESTING_LIMIT * CHAIN_FACTOR + 1));
        let item = format!("fn f() -> i32 {{ {ladder} else {{ 1 }} }}");

        let error = validate_value(stream("0"), &stream(&item)).expect_err("a deep else-if ladder must be rejected");

        assert_eq!(error, "item nests too deeply to be safely parsed");
    }

    /// A short ladder is ordinary code and must not be mistaken for the pathological case above.
    #[test]
    fn a_short_else_if_ladder_is_accepted() {
        let item = "fn f() -> i32 { if true { 1 } else if false { 2 } else { 3 } }";

        assert_eq!(validate_value(stream("0"), &stream(item)), Ok(()));
    }

    /// Independent block-expression statements do not form one `else` ladder merely because Rust
    /// permits their semicolons to be omitted.
    #[test]
    fn independent_semicolon_free_if_expressions_do_not_share_a_ladder_count() {
        let expressions = "if true { 1 } else { 2 } ".repeat(NESTING_LIMIT * CHAIN_FACTOR + 1);
        let item = format!("fn f() {{ {expressions} }}");

        assert_eq!(validate_value(stream("0"), &stream(&item)), Ok(()));
    }

    /// Every token class that can follow a completed brace group ends the possible ladder unless
    /// it is the `else` keyword itself.
    #[test]
    fn a_non_else_token_after_a_brace_ends_the_ladder_state() {
        for tokens in ["{} {}", "{} as Value", "{};"] {
            assert!(
                !exceeds_nesting_limit(&stream(tokens), NESTING_LIMIT),
                "{tokens} must remain shallow"
            );
        }
    }

    #[test]
    fn campaign_regression_macro_token_fragments_end_previous_else_ladders() {
        // Macro bodies are opaque token fragments, not necessarily complete Rust expressions.
        let ladder = format!(
            "if condition {{}}{}",
            " else if condition {}".repeat(NESTING_LIMIT * CHAIN_FACTOR - 5)
        );
        let item = stream("fn fixture() -> u8 { 1 }");
        for separator in ["{}", "as", "next", "=>"] {
            let expression = stream(&format!("tokens! {{ {ladder} {separator} else {{}} }}"));
            assert!(matches!(syn::parse2::<Expr>(expression.clone()).unwrap(), Expr::Macro(_)));
            assert_eq!(validate_value(expression, &item), Ok(()), "{separator}");
        }
        let overflow = stream(&format!("tokens! {{ {ladder} else {{}} }}"));
        assert_eq!(
            validate_value(overflow, &item),
            Err("expression nests too deeply to be safely parsed".to_owned())
        );
    }

    #[test]
    fn campaign_regression_macro_fragment_commas_restart_an_incomplete_else_ladder() {
        let ladder = format!(
            "if condition {{}}{}",
            " else if condition {}".repeat(NESTING_LIMIT * CHAIN_FACTOR - 6)
        );
        let expression = stream(&format!("tokens! {{ {ladder} else , {{}} else {{}} }}"));
        assert!(matches!(syn::parse2::<Expr>(expression.clone()).unwrap(), Expr::Macro(_)));
        assert_eq!(validate_value(expression, &stream("fn fixture() -> u8 { 1 }")), Ok(()));
    }

    #[test]
    fn campaign_regression_else_does_not_make_a_macro_fragment_group_postfix() {
        let at_limit = format!(
            "tokens! {{ if condition {{ {}value }} else (value) }}",
            "!".repeat(NESTING_LIMIT * CHAIN_FACTOR - 14)
        );
        let over_limit = format!(
            "tokens! {{ if condition {{ {}value }} else (value) }}",
            "!".repeat(NESTING_LIMIT * CHAIN_FACTOR - 13)
        );
        let item = stream("fn fixture() -> u8 { 1 }");
        let expression = stream(&at_limit);
        assert!(matches!(syn::parse2::<Expr>(expression.clone()).unwrap(), Expr::Macro(_)));
        assert_eq!(validate_value(expression, &item), Ok(()));
        assert_eq!(
            validate_value(stream(&over_limit), &item),
            Err("expression nests too deeply to be safely parsed".to_owned())
        );
    }

    #[test]
    fn module_resource_replacement_preserves_source_span_and_untouched_tokens() {
        let item = stream("\n\nmod fixture {\n    fn retained() {}\n}\n");
        let original = item
            .clone()
            .into_iter()
            .find_map(|token| match token {
                TokenTree::Group(group) if group.delimiter() == Delimiter::Brace => Some(group.span()),
                _ => None,
            })
            .expect("the inline module has a body");
        let output = marker_inside_module(item, &stream("const MARKER: () = ();")).expect("an inline body accepts a marker");
        let body = output
            .into_iter()
            .find_map(|token| match token {
                TokenTree::Group(group) if group.delimiter() == Delimiter::Brace => Some(group),
                _ => None,
            })
            .expect("the replacement keeps the module body");
        assert_eq!(body.span().start(), original.start());
        assert_eq!(body.span().end(), original.end());
        assert!(body.stream().to_string().starts_with("fn retained"));
        assert!(body.stream().to_string().ends_with("const MARKER : () = () ;"));
    }

    #[test]
    fn malformed_attribute_prefixes_do_not_hide_a_later_value_attribute() {
        assert!(states_a_value(&stream("# # [gamma::value(1)] fn f() { 2 }")));
        for source in ["# (gamma::value(1)) fn f() { 2 }", "# {gamma::value(1)} fn f() { 2 }"] {
            assert!(!states_a_value(&stream(source)), "{source}");
        }
        for constant in [false, true] {
            let source = if constant {
                "const fn method(&self) -> u32;"
            } else {
                "fn method(&self) -> u32;"
            };
            let parsed = parse_function(&stream(source)).expect("trait declarations parse");
            assert_eq!(parsed.constant, constant);
            assert!(!parsed.has_a_body());
        }
    }

    #[test]
    fn nested_expression_frames_inherit_the_enclosing_path_budget() {
        let limit = 2;
        let links = limit * CHAIN_FACTOR;
        let chain = format!("receiver{}", ".field".repeat(links - CHAIN_FACTOR));
        assert!(!exceeds_nesting_limit(&stream(&format!("({chain})")), limit));
        assert!(!exceeds_nesting_limit(&stream(&format!("({chain}), ({chain})")), limit));
        assert!(exceeds_nesting_limit(&stream(&format!("({chain}.extra)")), limit));
        assert!(!exceeds_nesting_limit(&stream("(receiver) else receiver"), limit));
        let leading_else = "(else if false {} else {})";
        assert!(
            !exceeds_nesting_limit(&stream(leading_else), limit + 1),
            "a child's leading else is not attached to a parent brace"
        );
    }
}
