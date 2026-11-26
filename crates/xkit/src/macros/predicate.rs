//! Predicate closures that call functions the toolchain's `#Predicate`
//! does not know.
//!
//! The toolchain's Foundation macros are built for Linux, whose Foundation
//! lacks the localized string functions Apple's has, so its `#Predicate`
//! refuses `localizedStandardContains(_:)` and its kin; a TipKit rule calls
//! TipKit's own donation functions, which no `#Predicate` knows. Each such
//! call is set aside under a placeholder name, and `#Predicate` builds the
//! rest, where the placeholder is a captured value: `build_Arg(placeholder)`.
//! Each placeholder then becomes the call's `build_` function, applied to
//! what `#Predicate` builds of its receiver and arguments.

use serde_json::Value;

use super::foundation;
use super::syntax::{Kind, Tokens};

/// A closure's parameter list and body: `(Some("a, b"), "a < b")` for
/// `{ a, b in a < b }`, `(None, "$0 > 1")` for `{ $0 > 1 }`. `open` and
/// `close` are its braces.
pub fn closure_parts<'a>(t: &Tokens<'a>, open: usize, close: usize) -> (Option<&'a str>, &'a str) {
    let header_end = (open + 1..close)
        .find(|&i| t.is(i, "in") && t.kind(i) == Some(Kind::Ident) && depth_zero(t, open + 1, i));
    match header_end {
        Some(i) => (Some(t.span(open + 1, i).trim()), t.span(i + 1, close)),
        None => (None, t.span(open + 1, close)),
    }
}

/// Whether no bracket is open between `from` and `to`.
fn depth_zero(t: &Tokens, from: usize, to: usize) -> bool {
    let mut depth = 0i32;
    for i in from..to {
        match t.text(i) {
            "(" | "[" | "{" => depth += 1,
            ")" | "]" | "}" => depth -= 1,
            _ => {}
        }
    }
    depth == 0
}

/// The functions Apple's Foundation answers in a predicate and Linux's
/// does not: the toolchain's `#Predicate`, built for Linux, refuses them.
const DARWIN: [(&str, &str); 3] = [
    (
        "localizedStandardContains",
        "build_localizedStandardContains",
    ),
    ("localizedCompare", "build_localizedCompare"),
    ("caseInsensitiveCompare", "build_caseInsensitiveCompare"),
];

/// TipKit's donation functions, whose arguments its `build_` functions take
/// as they are written.
const TIPKIT: [(&str, &str); 3] = [
    ("donatedWithin", "build_donatedWithin"),
    ("largestSubset", "build_largestSubset"),
    ("smallestSubset", "build_smallestSubset"),
];

/// A call's arguments, as its `build_` function takes them.
enum Arguments {
    /// Written as they are: a time range, a key path.
    Raw(String),
    /// An expression the predicate builds, as it builds the receiver.
    Built(String),
}

/// One call `#Predicate` does not know, set aside under a placeholder name
/// while it builds the rest.
struct Call {
    /// The receiver's source: what the function is called on.
    receiver: String,
    function: &'static str,
    arguments: Arguments,
}

/// A predicate closure's body, with the calls the toolchain's `#Predicate`
/// does not know set aside: Apple's Foundation's string functions, and in
/// a TipKit rule, TipKit's donation functions.
pub struct Rewriter<'a> {
    header: Option<String>,
    calls: Vec<Call>,
    file: &'a str,
    offset: u64,
    tipkit: bool,
}

const PLACEHOLDER: &str = "__xtoolPredicate";

impl<'a> Rewriter<'a> {
    /// A rewriter for a closure that names its parameters in `header`
    /// (`a, b` of `{ a, b in ... }`), or uses `$0` with none.
    pub fn new(header: Option<&str>, file: &'a str, offset: u64, tipkit: bool) -> Self {
        Rewriter {
            header: header.map(str::to_owned),
            calls: Vec::new(),
            file,
            offset,
            tipkit,
        }
    }

    pub fn has_calls(&self) -> bool {
        !self.calls.is_empty()
    }

    fn fail(&self, message: &str) -> Value {
        super::failure(self.file, self.offset, message)
    }

    /// `body` with each call `#Predicate` does not know - its receiver and
    /// all - replaced by a placeholder name, innermost first.
    pub fn extract(&mut self, body: &str) -> Result<String, Value> {
        let mut body = body.to_owned();
        loop {
            let t = Tokens::new(&body);
            let known = |name: &str| {
                DARWIN.iter().any(|(n, _)| *n == name)
                    || (self.tipkit && (name == "filter" || TIPKIT.iter().any(|(n, _)| *n == name)))
            };
            let found = (1..t.len()).find(|&i| {
                t.is(i - 1, ".")
                    && known(t.text(i))
                    && (t.is(i + 1, "(") || (t.is(i + 1, "{") && t.is(i, "filter")))
            });
            let Some(name) = found else {
                return Ok(body);
            };
            let receiver_start = receiver_start(&t, name - 1);
            let receiver = t.span(receiver_start, name - 1).trim().to_owned();
            let (end, function, arguments) = match t.text(name) {
                "filter" => {
                    let (end, arguments) = self.filter(&t, name)?;
                    (end, "build_DonationFilter", Arguments::Raw(arguments))
                }
                called => {
                    let close = t.closing(name + 1);
                    let inner = t.span(name + 2, close).trim().to_owned();
                    let end = t.toks[close].end;
                    match DARWIN.iter().find(|(n, _)| *n == called) {
                        Some((_, build)) => (end, *build, Arguments::Built(inner)),
                        None => {
                            let build = TIPKIT
                                .iter()
                                .find(|(n, _)| *n == called)
                                .map(|(_, b)| *b)
                                .unwrap_or("build_donatedWithin");
                            (end, build, Arguments::Raw(inner))
                        }
                    }
                }
            };
            let start = t.toks[receiver_start].start;
            let index = self.calls.len();
            self.calls.push(Call {
                receiver,
                function,
                arguments,
            });
            body.replace_range(start..end, &format!("{PLACEHOLDER}{index}"));
        }
    }

    /// `filter { $0.field op value }`: TipKit's donation filter, which
    /// compares one field of each donation with a value.
    fn filter(&self, t: &Tokens, name: usize) -> Result<(usize, String), Value> {
        let (open, close, end) = if t.is(name + 1, "{") {
            let close = t.closing(name + 1);
            (name + 1, close, t.toks[close].end)
        } else {
            let paren = t.closing(name + 1);
            if !t.is(name + 2, "{") {
                return Err(self.fail("xtool's '#Rule' filters donations with a closure"));
            }
            (name + 2, t.closing(name + 2), t.toks[paren].end)
        };
        let unsupported = || {
            self.fail("xtool's '#Rule' filters donations by one comparison: `$0.field == value`")
        };
        let mut from = open + 1;
        let mut param = "$0".to_owned();
        if let Some(i) = (open + 1..close).find(|&i| t.is(i, "in")) {
            param = t.span(open + 1, i).trim().to_owned();
            from = i + 1;
        }
        let ops = [
            ("==", ".equal", ".equal"),
            ("!=", ".notEqual", ".notEqual"),
            ("<=", ".lessThanOrEqual", ".greaterThanOrEqual"),
            (">=", ".greaterThanOrEqual", ".lessThanOrEqual"),
            ("<", ".lessThan", ".greaterThan"),
            (">", ".greaterThan", ".lessThan"),
        ];
        // The operator: a run of operator characters between the sides.
        let body = t.span(from, close);
        let bt = Tokens::new(body);
        let mut found = None;
        let mut i = 0;
        while i < bt.len() {
            if bt.kind(i) == Some(Kind::Punct) && depth_zero(&bt, 0, i) {
                let mut j = i;
                let mut text = String::new();
                while j < bt.len()
                    && bt.kind(j) == Some(Kind::Punct)
                    && "=!<>".contains(bt.text(j))
                    && (j == i || bt.toks[j].start == bt.toks[j - 1].end)
                {
                    text.push_str(bt.text(j));
                    j += 1;
                }
                if let Some(op) = ops.iter().find(|(o, ..)| *o == text) {
                    found = Some((i, j, *op));
                    break;
                }
            }
            i += 1;
        }
        let Some((a, b, (_, forward, flipped))) = found else {
            return Err(unsupported());
        };
        let lhs = bt.span(0, a).trim();
        let rhs = bt.span(b, bt.len()).trim();
        let field = |side: &str| {
            side.strip_prefix(&format!("{param}."))
                .filter(|f| {
                    f.chars()
                        .all(|c| c.is_alphanumeric() || c == '_' || c == '.')
                })
                .map(str::to_owned)
        };
        let (key, op, value) = match (field(lhs), field(rhs)) {
            (Some(key), None) => (key, forward, rhs),
            (None, Some(key)) => (key, flipped, lhs),
            _ => return Err(unsupported()),
        };
        // The value is one: no further logic, nothing of the donation.
        let vt = Tokens::new(value);
        let compound = (0..vt.len()).any(|i| {
            vt.text(i) == param
                || ((vt.is(i, "&") || vt.is(i, "|")) && vt.is(i + 1, vt.text(i)))
                || (vt.kind(i) == Some(Kind::Punct)
                    && "=<>".contains(vt.text(i))
                    && depth_zero(&vt, 0, i))
        });
        if compound {
            return Err(unsupported());
        }
        Ok((end, format!("keyPath: \\.{key}, op: {op}, value: {value}")))
    }

    /// What `#Predicate` builds of `body`, as the closure it builds.
    pub fn predicate(&self, body: &str) -> Result<String, Value> {
        let closure = match &self.header {
            Some(header) => format!("{{ {header} in {body} }}"),
            None => format!("{{ {body} }}"),
        };
        foundation::predicate(&closure, self.file, self.offset)
    }

    /// The expression `#Predicate` builds of `receiver`: the body of the
    /// closure it builds.
    fn expression(&self, receiver: &str) -> Result<String, Value> {
        let closure = self.predicate(receiver)?;
        let t = Tokens::new(&closure);
        if !t.is(0, "{") {
            return Err(self.fail("unexpected #Predicate expansion"));
        }
        let close = t.closing(0);
        let from = match (1..close).find(|&i| t.is(i, "in") && depth_zero(&t, 1, i)) {
            Some(i) if self.header.is_some() => i + 1,
            _ => 1,
        };
        Ok(t.span(from, close).trim().to_owned())
    }

    /// `built` with each placeholder's `build_Arg(...)` replaced by the
    /// function it stands for, applied to its receiver's expression.
    pub fn substitute(&self, mut built: String) -> Result<String, Value> {
        for index in (0..self.calls.len()).rev() {
            let placeholder = format!("{PLACEHOLDER}{index}");
            if !built.contains(&placeholder) {
                continue;
            }
            let call = &self.calls[index];
            let receiver = self.substitute(self.expression(&call.receiver)?)?;
            let arguments = match &call.arguments {
                Arguments::Raw(raw) => raw.clone(),
                Arguments::Built(source) => self.substitute(self.expression(source)?)?,
            };
            let expression = format!(
                "PredicateExpressions.{}({receiver}, {arguments})",
                call.function
            );
            built = replace_argument(&built, &placeholder, &expression);
        }
        Ok(built)
    }
}

/// Where the receiver of the member at `dot` starts: the postfix chain
/// before it - names, `$0`, member accesses, calls and subscripts.
fn receiver_start(t: &Tokens, dot: usize) -> usize {
    let mut i = dot;
    while i > 0 {
        let prev = i - 1;
        match t.text(prev) {
            ")" | "]" | "}" => {
                // Back to the matching opener.
                let mut depth = 0i32;
                let mut j = prev;
                loop {
                    match t.text(j) {
                        ")" | "]" | "}" => depth += 1,
                        "(" | "[" | "{" => depth -= 1,
                        _ => {}
                    }
                    if depth == 0 || j == 0 {
                        break;
                    }
                    j -= 1;
                }
                i = j;
            }
            "." | "?" | "!" => i = prev,
            _ if t.kind(prev) == Some(Kind::Ident) => {
                i = prev;
                if i == 0 || !t.is(i - 1, ".") {
                    return i;
                }
            }
            _ => return i,
        }
    }
    i
}

/// `built` with the `PredicateExpressions.build_Arg(name)` a placeholder
/// became - module selector and all - replaced by `expression`.
fn replace_argument(built: &str, name: &str, expression: &str) -> String {
    let t = Tokens::new(built);
    let mut out = String::new();
    let mut copied = 0;
    for i in 0..t.len() {
        if i < 2 || t.text(i) != name || !t.is(i - 1, "(") || !t.is(i - 2, "build_Arg") {
            continue;
        }
        let mut start = i - 2;
        if start >= 3 && t.is(start - 1, ":") && t.is(start - 2, ":") {
            start -= 3;
        }
        if start >= 2 && t.is(start - 1, ".") && t.is(start - 2, "PredicateExpressions") {
            start -= 2;
        }
        if !t.is(i + 1, ")") {
            continue;
        }
        out.push_str(&built[copied..t.toks[start].start]);
        out.push_str(expression);
        copied = t.toks[i + 1].end;
    }
    out.push_str(&built[copied..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calls_the_toolchain_does_not_know_are_set_aside_innermost_first() {
        let mut rewriter = Rewriter::new(None, "v.swift", 0, true);
        let body = rewriter
            .extract(
                " $0.donations.donatedWithin(.week).largestSubset(groupedBy: \\.day).count >= 3 ",
            )
            .unwrap();
        assert_eq!(body, " __xtoolPredicate1.count >= 3 ");
        assert_eq!(rewriter.calls[0].receiver, "$0.donations");
        assert_eq!(rewriter.calls[0].function, "build_donatedWithin");
        assert_eq!(rewriter.calls[1].receiver, "__xtoolPredicate0");
        assert_eq!(rewriter.calls[1].function, "build_largestSubset");
        assert!(
            matches!(&rewriter.calls[1].arguments, Arguments::Raw(a) if a == "groupedBy: \\.day")
        );
    }

    #[test]
    fn a_donation_filter_compares_one_field() {
        let mut rewriter = Rewriter::new(None, "v.swift", 0, true);
        let body = rewriter
            .extract("$0.donations.filter { \"red\" == $0.color }.count > 1")
            .unwrap();
        assert_eq!(body, "__xtoolPredicate0.count > 1");
        assert!(matches!(
            &rewriter.calls[0].arguments,
            Arguments::Raw(a) if a == "keyPath: \\.color, op: .equal, value: \"red\""
        ));
        let mut rewriter = Rewriter::new(None, "v.swift", 0, true);
        assert!(rewriter
            .extract("$0.donations.filter { $0.a == 1 && $0.b == 2 }.count > 1")
            .is_err());
    }

    #[test]
    fn apples_string_functions_build_their_argument() {
        // Outside a rule, TipKit's names are any other call's.
        let mut rewriter = Rewriter::new(Some("task"), "v.swift", 0, false);
        let body = rewriter
            .extract(
                "task.title.localizedStandardContains(text) && task.tags.filter { $0 }.isEmpty",
            )
            .unwrap();
        assert_eq!(body, "__xtoolPredicate0 && task.tags.filter { $0 }.isEmpty");
        assert!(matches!(&rewriter.calls[0].arguments, Arguments::Built(a) if a == "text"));
    }

    #[test]
    fn a_placeholder_argument_becomes_its_call() {
        assert_eq!(
            replace_argument(
                "PredicateExpressions.build_Comparison(lhs: PredicateExpressions.FoundationEssentials::build_Arg(__xtoolPredicate0), rhs: PredicateExpressions.build_Arg(__xtoolPredicate00))",
                "__xtoolPredicate0",
                "X",
            ),
            "PredicateExpressions.build_Comparison(lhs: X, rhs: PredicateExpressions.build_Arg(__xtoolPredicate00))"
        );
    }
}
