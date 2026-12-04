// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! The declarative selector language a view uses to name the values it checks.
//!
//! There are two grammars, chosen by the view's format. A *tree selector* addresses the
//! map/array/scalar tree that JSON, YAML, and TOML all are; an *XML selector* addresses an element
//! tree and can end at an attribute. Both compile to a small vector of matchers that is only ever
//! *matched* against a document, never *evaluated*: there is no expression to run, no back
//! reference, and no way for a selector to name anything but a path. That is the whole safety
//! argument — a selector is data, and the worst a malformed one can do is fail to compile.

use std::borrow::Cow;

/// One step of a compiled tree selector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Step {
    /// A map member with exactly this key.
    Key(Box<str>),

    /// Any single map key at this level (`*`).
    AnyKey,

    /// The array element at this index (`[n]`).
    Index(usize),

    /// Any array element (`[]`).
    AnyIndex,

    /// Zero or more levels of maps or arrays (`**`).
    Descend,
}

/// One step of a compiled XML selector's element path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum XmlStep {
    /// An element with exactly this local name.
    Name(Box<str>),

    /// Any element at this level (`*`).
    AnyElement,

    /// Zero or more levels of elements (`//` or `**`).
    Descend,
}

/// What an XML selector ends at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum XmlTarget {
    /// The direct text nodes of the addressed element.
    Text,

    /// The value of the named attribute on the addressed element.
    Attribute(Box<str>),
}

/// One step of a concrete path through a document, built as a parser walks it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PathStep<'a> {
    /// A map member reached by this key, decoded when the document wrote it with escapes.
    Key(Cow<'a, str>),

    /// An array element reached by this index.
    Index(usize),
}

/// A compiled selector: either a tree path or an XML path with a target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Selector {
    /// A JSON/YAML/TOML tree selector.
    Tree(Vec<Step>),

    /// An XML selector.
    Xml {
        /// The element path leading to the target.
        steps: Vec<XmlStep>,

        /// What the selector ends at.
        target: XmlTarget,
    },
}

impl Selector {
    /// Compiles `path` as an XML selector when `xml` is set, or as a tree selector otherwise.
    ///
    /// # Errors
    ///
    /// Returns a message naming what is wrong when the text is not a valid selector.
    pub(crate) fn compile(path: &str, xml: bool) -> Result<Self, String> {
        if xml {
            let (steps, target) = compile_xml(path)?;
            Ok(Self::Xml { steps, target })
        } else {
            Ok(Self::Tree(compile_tree(path)?))
        }
    }

    /// Whether this tree selector reaches exactly the scalar at `path`.
    pub(crate) fn matches_tree(&self, path: &[PathStep<'_>]) -> bool {
        match self {
            Self::Tree(steps) => tree_matches(steps, path),
            Self::Xml { .. } => false,
        }
    }

    /// Whether this XML selector selects the direct text of the element at `elements`.
    pub(crate) fn matches_xml_text(&self, elements: &[&str]) -> bool {
        matches!(self, Self::Xml { steps, target: XmlTarget::Text } if xml_matches(steps, elements))
    }

    /// Whether this XML selector selects `attribute` on the element at `elements`.
    pub(crate) fn matches_xml_attribute(&self, elements: &[&str], attribute: &str) -> bool {
        match self {
            Self::Xml {
                steps,
                target: XmlTarget::Attribute(name),
            } => name.as_ref() == attribute && xml_matches(steps, elements),
            Self::Tree(_) | Self::Xml { .. } => false,
        }
    }
}

/// Matches a compiled tree selector against a concrete path, both fully consumed.
fn tree_matches(steps: &[Step], path: &[PathStep<'_>]) -> bool {
    path_matches(steps, path, |step| *step == Step::Descend, step_matches)
}

/// Matches `steps` against `path`, both fully consumed, where a step `descends` over zero or more
/// path steps and every other step matches exactly one path step that `matches` it.
///
/// Fills one row of "the remaining steps match the remaining path from here" per step, last step
/// first, so a selector of `k` steps against a path `d` deep costs `O(k·d)` however many of its
/// steps descend, rather than retrying every split for every descent.
fn path_matches<S, P>(steps: &[S], path: &[P], descends: impl Fn(&S) -> bool, matches: impl Fn(&S, &P) -> bool) -> bool {
    // #[gamma::skip(cond.always_false, tag = "performance-only", reason = "Without a descending step the table below matches each step to exactly one path step, which is the same answer as this direct comparison.")]
    if !steps.iter().any(&descends) {
        return steps.len() == path.len() && steps.iter().zip(path).all(|(step, head)| matches(step, head));
    }

    // `next[at]`: the steps after the current one match `path[at..]`.
    // #[gamma::skip(expr.increment, tag = "equivalent", reason = "An extra trailing slot is never read: the table reads next[at] for at <= path.len() and next[at + 1] only for at < path.len().")]
    let mut next: Vec<bool> = (0..=path.len()).map(|at| at == path.len()).collect();
    let mut row = vec![false; path.len() + 1];
    for step in steps.iter().rev() {
        for at in (0..=path.len()).rev() {
            row[at] = match path.get(at) {
                _ if descends(step) && next[at] => true,
                Some(_) if descends(step) => row[at + 1],
                Some(head) => matches(step, head) && next[at + 1],
                None => false,
            };
        }
        core::mem::swap(&mut next, &mut row);
    }

    next[0]
}

/// Whether one selector step matches one path step.
fn step_matches(step: &Step, head: &PathStep<'_>) -> bool {
    match (step, head) {
        (Step::Key(key), PathStep::Key(name)) => **key == **name,
        (Step::Index(index), PathStep::Index(at)) => index == at,
        (Step::AnyKey, PathStep::Key(_)) | (Step::AnyIndex, PathStep::Index(_)) => true,
        _ => false,
    }
}

/// Matches a compiled XML element path against a concrete element stack, both fully consumed.
fn xml_matches(steps: &[XmlStep], path: &[&str]) -> bool {
    path_matches(
        steps,
        path,
        |step| *step == XmlStep::Descend,
        |step, head| match step {
            XmlStep::Name(name) => name.as_ref() == *head,
            XmlStep::AnyElement | XmlStep::Descend => true,
        },
    )
}

/// Compiles a JSON/YAML/TOML tree selector.
fn compile_tree(input: &str) -> Result<Vec<Step>, String> {
    if input.is_empty() {
        return Err(String::from("the selector is empty"));
    }

    let mut steps = Vec::new();
    let mut rest = input;

    loop {
        if let Some(after) = rest.strip_prefix('[') {
            let (step, tail) = parse_bracket(after)?;
            steps.push(step);
            // #[gamma::skip(stmt.delete_assign, tag = "outofmem", reason = "Dropping the assignment leaves rest at the same `[`, so the loop re-parses it and pushes steps without bound.")]
            rest = tail;
        } else {
            let end = rest
                .find(
                    // #[gamma::skip(collection.reverse_array, tag = "equivalent", reason = "str::find on a character-array pattern finds the earliest occurrence of either delimiter. Reversing the array does not change the recognized character set or earliest index.")]
                    ['.', '['],
                )
                .unwrap_or(rest.len());
            let word =
            // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "The tree bareword end is either str::find of an ASCII delimiter or rest.len(). Both are in-bounds UTF-8 boundaries, so rest.get(..end) cannot fail and its diagnostic cannot be emitted.")]
            rest.get(..end).ok_or_else(|| String::from(
            // #[gamma::skip(literal.str_to_empty, literal.str_to_xyzzy, tag = "equivalent", reason = "The tree bareword end is either str::find of an ASCII delimiter or rest.len(). Both are in-bounds UTF-8 boundaries, so rest.get(..end) cannot fail and its diagnostic cannot be emitted.")]
            "the selector is not valid text"))?;
            if word.is_empty() {
                return Err(String::from("the selector has an empty step"));
            }
            steps.push(bareword_step(word));
            rest = rest.get(end..).unwrap_or(
                // #[gamma::skip(literal.str_to_xyzzy, tag = "equivalent", reason = "end is either str::find of an ASCII delimiter or rest.len(), an in-bounds UTF-8 boundary, so rest.get(end..) is always Some and the fallback is never used.")]
                "",
            );
        }

        if rest.is_empty() {
            break;
        }
        if rest.starts_with('[') {
            continue;
        }
        if let Some(after) = rest.strip_prefix('.') {
            if after.is_empty() {
                return Err(String::from("the selector ends with `.`"));
            }
            if
            // #[gamma::skip(cond.always_false, tag = "equivalent", reason = "Skipping this check leaves rest starting with `.`; the next iteration finds that delimiter at offset zero and returns the identical empty-step error.")]
            after.starts_with('.') {
                return Err(String::from("the selector has an empty step"));
            }
            rest = after;
            continue;
        }

        return Err(format!("unexpected `{rest}` in the selector"));
    }

    Ok(steps)
}

/// Parses one `[...]` attachment, given the text just after the `[`.
fn parse_bracket(after: &str) -> Result<(Step, &str), String> {
    if let Some(rest) = after.strip_prefix(']') {
        return Ok((Step::AnyIndex, rest));
    }
    if let Some(rest) = after.strip_prefix('"') {
        return parse_quoted_key(rest, '"');
    }
    if let Some(rest) = after.strip_prefix('\'') {
        return parse_quoted_key(rest, '\'');
    }

    let end = after.find(']').ok_or_else(|| String::from("a `[` has no matching `]`"))?;
    let digits =
    // #[gamma::skip(try.propagate_to_unwrap, tag = "equivalent", reason = "The bracket end is returned by str::find of ASCII ]. It is necessarily an in-bounds UTF-8 boundary, so after.get(..end) cannot fail and its diagnostic cannot be emitted.")]
    after.get(..end).ok_or_else(|| String::from(
    // #[gamma::skip(literal.str_to_empty, literal.str_to_xyzzy, tag = "equivalent", reason = "The bracket end is returned by str::find of ASCII ]. It is necessarily an in-bounds UTF-8 boundary, so after.get(..end) cannot fail and its diagnostic cannot be emitted.")]
    "the selector is not valid text"))?;
    let index = digits
        .parse::<usize>()
        .map_err(|_error| format!("`{digits}` is not an array index"))?;
    let rest = after.get(end + 1..).unwrap_or(
        // #[gamma::skip(literal.str_to_xyzzy, tag = "equivalent", reason = "The closing-bracket index points to a one-byte ASCII ] within after; end+1 is an in-bounds character boundary. The trailing substring fallback cannot be used.")]
        "",
    );

    Ok((Step::Index(index), rest))
}

/// Parses a quoted key literal, given the text just after the opening quote.
fn parse_quoted_key(after: &str, quote: char) -> Result<(Step, &str), String> {
    let end = after.find(quote).ok_or_else(|| String::from("a quoted key has no closing quote"))?;
    let key =
        // #[gamma::skip(try.propagate_to_unwrap, literal.str_to_empty, literal.str_to_xyzzy, tag = "equivalent", reason = "The key end is returned by str::find of the quote character, so it is an in-bounds UTF-8 boundary; after.get(..end) cannot fail and its diagnostic cannot be emitted.")]
        after.get(..end).ok_or_else(|| String::from("the selector is not valid text"))?;
    let remainder = after.get(end + quote.len_utf8()..).unwrap_or(
        // #[gamma::skip(literal.str_to_xyzzy, tag = "equivalent", reason = "end is the found quote's offset, so end plus its UTF-8 length is an in-bounds character boundary and the fallback is never used.")]
        "",
    );
    let rest = remainder
        .strip_prefix(']')
        .ok_or_else(|| String::from("a quoted key is not closed by `]`"))?;

    Ok((Step::Key(Box::from(key)), rest))
}

/// Turns one bareword step into `AnyKey`, `Descend`, or a literal `Key`.
fn bareword_step(word: &str) -> Step {
    match word {
        "*" => Step::AnyKey,
        "**" => Step::Descend,
        name => Step::Key(Box::from(name)),
    }
}

/// Compiles an XML selector into an element path and a target.
fn compile_xml(input: &str) -> Result<(Vec<XmlStep>, XmlTarget), String> {
    if input.is_empty() {
        return Err(String::from("the selector is empty"));
    }

    let mut steps = Vec::new();
    let mut target = XmlTarget::Text;
    let parts: Vec<&str> = input.split('/').collect();
    let last = parts.len().saturating_sub(1);

    for (index, part) in parts.iter().enumerate() {
        if part.is_empty() {
            push_descend(&mut steps);
            continue;
        }
        if let Some(name) = part.strip_prefix('@') {
            if index != last {
                return Err(String::from("an attribute `@name` may only be the last step"));
            }
            if name.is_empty() {
                return Err(String::from("an attribute step names no attribute"));
            }
            target = XmlTarget::Attribute(Box::from(name));
            // #[gamma::skip(loop.continue_to_break, tag = "equivalent", reason = "A valid XML attribute target is required to be the last part before this continue. continue and break both exit the last iteration with the same steps/target; nonfinal attributes returned an error earlier.")]
            continue;
        }

        match *part {
            "**" => push_descend(&mut steps),
            "*" => steps.push(XmlStep::AnyElement),
            name => steps.push(XmlStep::Name(Box::from(name))),
        }
    }

    Ok((steps, target))
}

/// Pushes a recursive-descent step, collapsing it into an adjacent one.
fn push_descend(steps: &mut Vec<XmlStep>) {
    if !matches!(steps.last(), Some(XmlStep::Descend)) {
        steps.push(XmlStep::Descend);
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use proptest::collection;
    use proptest::prelude::{Just, Strategy, prop_assert_eq, prop_oneof, proptest};

    use super::{PathStep, Selector, Step, XmlStep, XmlTarget, tree_matches, xml_matches};

    /// The definition of a match: a descent tries every number of levels it could stand for.
    fn by_definition(steps: &[Step], path: &[PathStep<'_>]) -> bool {
        match steps.split_first() {
            None => path.is_empty(),
            Some((Step::Descend, rest)) => (0..=path.len()).any(|skip| by_definition(rest, &path[skip..])),
            Some((step, rest)) => path.split_first().is_some_and(|(head, tail)| {
                let one = match (step, head) {
                    (Step::Key(key), PathStep::Key(name)) => **key == **name,
                    (Step::Index(index), PathStep::Index(at)) => index == at,
                    (Step::AnyKey, PathStep::Key(_)) | (Step::AnyIndex, PathStep::Index(_)) => true,
                    _ => false,
                };
                one && by_definition(rest, tail)
            }),
        }
    }

    fn step() -> impl Strategy<Value = Step> {
        prop_oneof![
            Just(Step::Key(Box::from("a"))),
            Just(Step::Key(Box::from("b"))),
            Just(Step::AnyKey),
            Just(Step::Index(0)),
            Just(Step::AnyIndex),
            Just(Step::Descend),
        ]
    }

    fn path_step() -> impl Strategy<Value = PathStep<'static>> {
        prop_oneof![
            Just(PathStep::Key(Cow::Borrowed("a"))),
            Just(PathStep::Key(Cow::Borrowed("b"))),
            Just(PathStep::Index(0)),
            Just(PathStep::Index(1))
        ]
    }

    proptest! {
        #[test]
        fn a_tree_selector_matches_exactly_the_paths_its_definition_does(
            steps in collection::vec(step(), 0..7),
            path in collection::vec(path_step(), 0..7),
        ) {
            prop_assert_eq!(tree_matches(&steps, &path), by_definition(&steps, &path));
        }
    }

    #[test]
    fn many_descents_over_a_deep_path_match_in_one_pass_per_step() {
        let mut steps: Vec<Step> = (0..40).flat_map(|_| [Step::Descend, Step::Key(Box::from("a"))]).collect();
        steps.push(Step::Key(Box::from("b")));
        let mut path = vec![PathStep::Key(Cow::Borrowed("a")); 400];

        assert!(!tree_matches(&steps, &path), "no `b` ends the path");
        path.push(PathStep::Key(Cow::Borrowed("b")));
        assert!(tree_matches(&steps, &path));
        assert!(tree_matches(&steps, &path[360..]));
        assert!(!tree_matches(&steps, &path[361..]), "fewer `a`s than the selector names");

        let elements = vec!["a"; 400];
        let xml = [
            XmlStep::Descend,
            XmlStep::AnyElement,
            XmlStep::Descend,
            XmlStep::Name(Box::from("b")),
        ];
        assert!(!xml_matches(&xml, &elements));
        assert!(xml_matches(&xml[..3], &elements));
    }

    fn tree(path: &str) -> Vec<Step> {
        match Selector::compile(path, false).expect("valid tree selector") {
            Selector::Tree(steps) => steps,
            Selector::Xml { .. } => panic!("expected a tree selector"),
        }
    }

    #[test]
    fn regression_selector_errors_explain_empty_steps_brackets_and_attributes() {
        for (source, xml, expected) in [
            ("", false, "the selector is empty"),
            (".name", false, "the selector has an empty step"),
            ("items[12", false, "a `[` has no matching `]`"),
            ("a.", false, "the selector ends with `.`"),
            ("a.b.", false, "the selector ends with `.`"),
            ("", true, "the selector is empty"),
            ("root/@name/child", true, "an attribute `@name` may only be the last step"),
            ("root/@", true, "an attribute step names no attribute"),
            ("a..b", false, "the selector has an empty step"),
            ("a[0]x", false, "unexpected `x` in the selector"),
            ("['abc", false, "a quoted key has no closing quote"),
            ("['a'x", false, "a quoted key is not closed by `]`"),
        ] {
            assert_eq!(Selector::compile(source, xml).expect_err("invalid selector"), expected);
        }
    }

    #[test]
    fn a_dot_step_may_start_with_any_character_but_a_dot() {
        assert_eq!(tree("a.xyz"), vec![Step::Key(Box::from("a")), Step::Key(Box::from("xyz"))]);
        assert_eq!(tree("a.\0b"), vec![Step::Key(Box::from("a")), Step::Key(Box::from("\0b"))]);
    }

    #[test]
    fn a_trailing_descent_matches_the_remaining_path_of_any_length() {
        let selector = Selector::compile("a.**", false).expect("valid");
        assert!(selector.matches_tree(&[PathStep::Key(Cow::Borrowed("a"))]));
        assert!(selector.matches_tree(&[PathStep::Key(Cow::Borrowed("a")), PathStep::Key(Cow::Borrowed("x"))]));
        assert!(
            !Selector::compile("a", true)
                .expect("valid")
                .matches_tree(&[PathStep::Key(Cow::Borrowed("a"))])
        );
    }

    #[test]
    fn xml_steps_must_each_consume_a_matching_element() {
        assert!(!Selector::compile("a//c", true).expect("valid").matches_xml_text(&["a", "b"]));
        assert!(!Selector::compile("a/b", true).expect("valid").matches_xml_text(&["a", "c"]));
        assert!(!Selector::compile("root/*", true).expect("valid").matches_xml_text(&["root"]));
    }

    #[test]
    fn adjacent_xml_descents_collapse_into_one_step() {
        assert_eq!(
            Selector::compile("a//**/b", true).expect("valid"),
            Selector::Xml {
                steps: vec![XmlStep::Name(Box::from("a")), XmlStep::Descend, XmlStep::Name(Box::from("b"))],
                target: XmlTarget::Text,
            }
        );
    }

    #[test]
    fn regression_bracket_indices_can_be_followed_by_unicode_keys() {
        let selector = Selector::compile("items[12].café", false).expect("valid selector");
        assert!(selector.matches_tree(&[
            PathStep::Key(Cow::Borrowed("items")),
            PathStep::Index(12),
            PathStep::Key(Cow::Borrowed("café"))
        ]));
        assert!(!selector.matches_tree(&[PathStep::Key(Cow::Borrowed("items")), PathStep::Index(12)]));
    }

    #[test]
    fn a_dotted_path_of_keys_compiles_to_key_steps() {
        assert_eq!(
            tree("info.title"),
            vec![Step::Key(Box::from("info")), Step::Key(Box::from("title"))]
        );
    }

    #[test]
    fn wildcards_indices_and_descent_each_compile() {
        assert_eq!(
            tree("paths.*.*.description"),
            vec![
                Step::Key(Box::from("paths")),
                Step::AnyKey,
                Step::AnyKey,
                Step::Key(Box::from("description")),
            ]
        );
        assert_eq!(
            tree("servers[].url"),
            vec![Step::Key(Box::from("servers")), Step::AnyIndex, Step::Key(Box::from("url"))]
        );
        assert_eq!(tree("items[2]"), vec![Step::Key(Box::from("items")), Step::Index(2)]);
        assert_eq!(tree("**.title"), vec![Step::Descend, Step::Key(Box::from("title"))]);
    }

    #[test]
    fn a_quoted_key_may_contain_delimiters() {
        assert_eq!(tree(r#"["a.b"]"#), vec![Step::Key(Box::from("a.b"))]);
        assert_eq!(tree("['a b'].c"), vec![Step::Key(Box::from("a b")), Step::Key(Box::from("c"))]);
    }

    #[test]
    fn malformed_tree_selectors_are_refused() {
        for bad in ["", ".", "a.", "a..b", "a[", "a[abc]", "a['b]", "['b'"] {
            assert!(Selector::compile(bad, false).is_err(), "`{bad}` should be refused");
        }
    }

    #[test]
    fn a_tree_selector_matches_only_a_fully_consumed_path() {
        let selector = Selector::compile("paths.*.description", false).expect("valid");
        assert!(selector.matches_tree(&[
            PathStep::Key(Cow::Borrowed("paths")),
            PathStep::Key(Cow::Borrowed("/pets")),
            PathStep::Key(Cow::Borrowed("description"))
        ]));
        assert!(!selector.matches_tree(&[PathStep::Key(Cow::Borrowed("paths")), PathStep::Key(Cow::Borrowed("/pets"))]));
        assert!(!selector.matches_tree(&[
            PathStep::Key(Cow::Borrowed("paths")),
            PathStep::Index(0),
            PathStep::Key(Cow::Borrowed("description"))
        ]));
    }

    #[test]
    fn descent_matches_any_depth_including_zero() {
        let selector = Selector::compile("**.text", false).expect("valid");
        assert!(selector.matches_tree(&[PathStep::Key(Cow::Borrowed("text"))]));
        assert!(selector.matches_tree(&[
            PathStep::Key(Cow::Borrowed("a")),
            PathStep::Index(1),
            PathStep::Key(Cow::Borrowed("text"))
        ]));
        assert!(!selector.matches_tree(&[PathStep::Key(Cow::Borrowed("other"))]));
    }

    #[test]
    fn an_index_step_matches_only_that_index() {
        let selector = Selector::compile("items[1].text", false).expect("valid");
        assert!(selector.matches_tree(&[
            PathStep::Key(Cow::Borrowed("items")),
            PathStep::Index(1),
            PathStep::Key(Cow::Borrowed("text"))
        ]));
        assert!(!selector.matches_tree(&[
            PathStep::Key(Cow::Borrowed("items")),
            PathStep::Index(0),
            PathStep::Key(Cow::Borrowed("text"))
        ]));
    }

    #[test]
    fn an_xml_text_selector_compiles_and_matches_by_element_path() {
        let selector = Selector::compile("root/data/value", true).expect("valid xml selector");
        assert!(matches!(
            &selector,
            Selector::Xml {
                target: XmlTarget::Text,
                ..
            }
        ));
        assert!(selector.matches_xml_text(&["root", "data", "value"]));
        assert!(!selector.matches_xml_text(&["root", "value"]));
    }

    #[test]
    fn a_recursive_xml_selector_matches_any_depth() {
        let selector = Selector::compile("//value", true).expect("valid");
        assert!(selector.matches_xml_text(&["value"]));
        assert!(selector.matches_xml_text(&["a", "b", "value"]));

        let embedded = Selector::compile("a//c", true).expect("valid");
        assert!(embedded.matches_xml_text(&["a", "b", "c"]));
        assert!(embedded.matches_xml_text(&["a", "c"]));

        let named = Selector::compile("a/**/c", true).expect("valid");
        assert!(named.matches_xml_text(&["a", "x", "y", "c"]));
        assert!(named.matches_xml_text(&["a", "c"]));
    }

    #[test]
    fn an_xml_attribute_selector_targets_the_named_attribute() {
        let anywhere = Selector::compile("//@alt", true).expect("valid");
        assert!(anywhere.matches_xml_attribute(&["img"], "alt"));
        assert!(anywhere.matches_xml_attribute(&["a", "img"], "alt"));
        assert!(!anywhere.matches_xml_attribute(&["img"], "src"));
        assert!(!anywhere.matches_xml_text(&["img"]));

        let rooted = Selector::compile("a/@x", true).expect("valid");
        assert!(rooted.matches_xml_attribute(&["a"], "x"));
        assert!(!rooted.matches_xml_attribute(&["b", "a"], "x"));
    }

    #[test]
    fn a_star_matches_any_single_element() {
        let selector = Selector::compile("root/*/value", true).expect("valid");
        assert!(selector.matches_xml_text(&["root", "data", "value"]));
        assert!(!selector.matches_xml_text(&["root", "value"]));
    }

    #[test]
    fn malformed_xml_selectors_are_refused() {
        for bad in ["", "a/@b/c", "a/@"] {
            assert!(Selector::compile(bad, true).is_err(), "`{bad}` should be refused");
        }
    }

    #[test]
    fn a_tree_selector_never_matches_xml_queries() {
        let selector = Selector::compile("a.b", false).expect("valid");
        assert!(!selector.matches_xml_text(&["a", "b"]));
        assert!(!selector.matches_xml_attribute(&["a"], "b"));
    }
}
