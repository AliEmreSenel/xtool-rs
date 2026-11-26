//! Just enough Swift syntax for the macros xtool expands: a token stream
//! over the source text the compiler sends, and the declaration shapes the
//! macros read - a stored property's attributes, modifiers, name, type and
//! initializer, and a type's name, inheritance and enum cases.
//!
//! The compiler hands a macro the source of the node it is attached to, not
//! a syntax tree, so the shapes are read back from the text. Every piece a
//! macro copies into its expansion is a span of that text, kept verbatim.

/// What a token is, as far as the readers below care.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// An identifier or keyword, a backticked name among them.
    Ident,
    /// One punctuation or operator character; `->` is the one pair kept
    /// whole, so the `>` of an arrow never closes a generic argument list.
    Punct,
    /// A string literal, delimiters and interpolations included.
    Str,
    /// A number literal.
    Number,
}

#[derive(Clone, Copy, Debug)]
pub struct Token {
    pub kind: Kind,
    pub start: usize,
    pub end: usize,
}

/// The tokens of one piece of source, with the text they span.
pub struct Tokens<'a> {
    pub src: &'a str,
    pub toks: Vec<Token>,
}

impl<'a> Tokens<'a> {
    pub fn new(src: &'a str) -> Self {
        Tokens {
            src,
            toks: lex(src),
        }
    }

    pub fn len(&self) -> usize {
        self.toks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.toks.is_empty()
    }

    /// The text of token `i`, or "" past the end.
    pub fn text(&self, i: usize) -> &'a str {
        self.toks
            .get(i)
            .map(|t| &self.src[t.start..t.end])
            .unwrap_or("")
    }

    pub fn is(&self, i: usize, text: &str) -> bool {
        self.text(i) == text
    }

    pub fn kind(&self, i: usize) -> Option<Kind> {
        self.toks.get(i).map(|t| t.kind)
    }

    /// The source from the start of token `from` to the end of token
    /// `to - 1`, comments between them included: "" for an empty range.
    pub fn span(&self, from: usize, to: usize) -> &'a str {
        if from >= to || from >= self.toks.len() {
            return "";
        }
        let to = to.min(self.toks.len());
        &self.src[self.toks[from].start..self.toks[to - 1].end]
    }

    /// Whether token `i` touches the one before it, with no space between.
    fn joined_to_previous(&self, i: usize) -> bool {
        i > 0 && i < self.toks.len() && self.toks[i - 1].end == self.toks[i].start
    }

    /// Whether token `i` is a lone `=`: an assignment or initializer, not
    /// one character of `==`, `<=`, `+=` and the rest.
    pub fn is_assign(&self, i: usize) -> bool {
        if !self.is(i, "=") {
            return false;
        }
        let operator = |j: usize| self.kind(j) == Some(Kind::Punct) && is_operator(self.text(j));
        let before = self.joined_to_previous(i) && operator(i - 1);
        let after = self.joined_to_previous(i + 1) && operator(i + 1);
        !before && !after
    }

    /// The index of the token that closes the bracket at `open`, or the
    /// end of the stream when it never closes.
    pub fn closing(&self, open: usize) -> usize {
        let mut depth = 0usize;
        for i in open..self.toks.len() {
            match self.text(i) {
                "(" | "[" | "{" => depth += 1,
                ")" | "]" | "}" => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return i;
                    }
                }
                _ => {}
            }
        }
        self.toks.len()
    }

    /// Split `from..to` at the commas that stand outside every bracket;
    /// `types` counts `<` and `>` as brackets too, the way a type reads them.
    pub fn split_commas(&self, from: usize, to: usize, types: bool) -> Vec<(usize, usize)> {
        let mut parts = Vec::new();
        let mut depth = 0usize;
        let mut start = from;
        for i in from..to {
            match self.text(i) {
                "(" | "[" | "{" => depth += 1,
                ")" | "]" | "}" => depth = depth.saturating_sub(1),
                "<" if types => depth += 1,
                ">" if types => depth = depth.saturating_sub(1),
                "," if depth == 0 => {
                    parts.push((start, i));
                    start = i + 1;
                }
                _ => {}
            }
        }
        if start < to {
            parts.push((start, to));
        }
        parts
    }
}

fn is_operator(text: &str) -> bool {
    text.chars().all(|c| "/=-+!*%<>&|^~?.".contains(c))
}

fn ident_start(c: char) -> bool {
    c == '_' || c == '$' || c.is_alphabetic()
}

fn ident_continue(c: char) -> bool {
    c == '_' || c == '$' || c.is_alphanumeric()
}

/// Split `src` into tokens, dropping whitespace and comments.
fn lex(src: &str) -> Vec<Token> {
    let bytes = src.as_bytes();
    let mut toks = Vec::new();
    let mut i = 0;
    while i < src.len() {
        let c = src[i..].chars().next().unwrap_or(' ');
        let rest = &src[i..];
        if c.is_whitespace() {
            i += c.len_utf8();
        } else if rest.starts_with("//") {
            i += rest.find('\n').unwrap_or(rest.len());
        } else if rest.starts_with("/*") {
            i += block_comment(rest);
        } else if c == '`' {
            let end = rest[1..].find('`').map(|n| n + 2).unwrap_or(rest.len());
            toks.push(token(Kind::Ident, i, i + end));
            i += end;
        } else if ident_start(c) {
            let end = rest
                .char_indices()
                .find(|&(_, c)| !ident_continue(c))
                .map(|(n, _)| n)
                .unwrap_or(rest.len());
            toks.push(token(Kind::Ident, i, i + end));
            i += end;
        } else if c.is_ascii_digit() {
            let mut end = 0;
            while end < rest.len() {
                let b = bytes[i + end];
                let more = b.is_ascii_alphanumeric()
                    || b == b'_'
                    || (b == b'.' && rest[end + 1..].starts_with(|c: char| c.is_ascii_digit()));
                if !more {
                    break;
                }
                end += 1;
            }
            toks.push(token(Kind::Number, i, i + end));
            i += end;
        } else if c == '"' || (c == '#' && rest.trim_start_matches('#').starts_with('"')) {
            let end = string_literal(rest);
            toks.push(token(Kind::Str, i, i + end));
            i += end;
        } else if rest.starts_with("->") {
            toks.push(token(Kind::Punct, i, i + 2));
            i += 2;
        } else {
            toks.push(token(Kind::Punct, i, i + c.len_utf8()));
            i += c.len_utf8();
        }
    }
    toks
}

fn token(kind: Kind, start: usize, end: usize) -> Token {
    Token { kind, start, end }
}

/// The length of the block comment `rest` starts with; they nest.
fn block_comment(rest: &str) -> usize {
    let mut depth = 0usize;
    let mut i = 0;
    while i < rest.len() {
        if rest[i..].starts_with("/*") {
            depth += 1;
            i += 2;
        } else if rest[i..].starts_with("*/") {
            depth -= 1;
            i += 2;
            if depth == 0 {
                return i;
            }
        } else {
            i += rest[i..].chars().next().map_or(1, char::len_utf8);
        }
    }
    rest.len()
}

/// The length of the string literal `rest` starts with: plain, multi-line
/// or raw, interpolations and the strings inside them included.
fn string_literal(rest: &str) -> usize {
    let hashes = rest.len() - rest.trim_start_matches('#').len();
    let body = &rest[hashes..];
    let multiline = body.starts_with("\"\"\"");
    let quote = if multiline { "\"\"\"" } else { "\"" };
    let close = format!("{quote}{}", "#".repeat(hashes));
    let escape = format!("\\{}", "#".repeat(hashes));
    let mut i = hashes + quote.len();
    while i < rest.len() {
        let here = &rest[i..];
        if here.starts_with(&close) {
            return i + close.len();
        }
        if here.starts_with(&escape) {
            let after = i + escape.len();
            if rest[after..].starts_with('(') {
                i = after + interpolation(&rest[after..]);
            } else {
                i = after + rest[after..].chars().next().map_or(0, char::len_utf8);
            }
            continue;
        }
        if !multiline && here.starts_with('\n') {
            return i;
        }
        i += here.chars().next().map_or(1, char::len_utf8);
    }
    rest.len()
}

/// The length of the interpolation `rest` starts with, at its `(`.
fn interpolation(rest: &str) -> usize {
    let mut depth = 0usize;
    let mut i = 0;
    while i < rest.len() {
        let here = &rest[i..];
        let c = here.chars().next().unwrap_or(' ');
        if c == '"' || (c == '#' && here.trim_start_matches('#').starts_with('"')) {
            i += string_literal(here);
            continue;
        }
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
        i += c.len_utf8();
    }
    rest.len()
}

/// The declaration modifiers: the words that can stand between a
/// declaration's attributes and its introducer.
const MODIFIERS: &[&str] = &[
    "private",
    "fileprivate",
    "internal",
    "package",
    "public",
    "open",
    "static",
    "class",
    "final",
    "lazy",
    "weak",
    "unowned",
    "nonisolated",
    "override",
    "required",
    "convenience",
    "dynamic",
    "optional",
    "mutating",
    "nonmutating",
    "indirect",
    "isolated",
    "consuming",
    "borrowing",
    "__consuming",
    "distributed",
    "prefix",
    "postfix",
    "infix",
];

/// One attribute: its name as written - `State`, `SwiftUICore._State...` -
/// and the tokens inside its parentheses, if it has any.
#[derive(Debug, Clone)]
pub struct Attribute {
    pub name: String,
    pub args: Option<(usize, usize)>,
}

/// The attributes and modifiers in front of a declaration, and where its
/// introducer keyword is.
pub struct Prefix {
    pub attributes: Vec<Attribute>,
    pub modifiers: Vec<String>,
    pub keyword: usize,
}

/// Read the attributes and modifiers from token `from` on.
pub fn prefix(t: &Tokens, from: usize) -> Prefix {
    let mut attributes = Vec::new();
    let mut modifiers = Vec::new();
    let mut i = from;
    loop {
        if t.is(i, "@") && t.kind(i + 1) == Some(Kind::Ident) {
            let mut name = t.text(i + 1).to_owned();
            i += 2;
            while t.is(i, ".") && t.kind(i + 1) == Some(Kind::Ident) {
                name.push('.');
                name.push_str(t.text(i + 1));
                i += 2;
            }
            let mut args = None;
            if t.is(i, "(") && t.joined_to_previous(i) {
                let close = t.closing(i);
                args = Some((i + 1, close));
                i = close + 1;
            }
            attributes.push(Attribute { name, args });
        } else if t.kind(i) == Some(Kind::Ident) && MODIFIERS.contains(&t.text(i)) {
            // `class` introduces a type unless a declaration keyword follows.
            if t.is(i, "class")
                && !is_member_keyword(t.text(i + 1))
                && !MODIFIERS.contains(&t.text(i + 1))
            {
                break;
            }
            modifiers.push(t.text(i).to_owned());
            i += 1;
            if t.is(i, "(") {
                i = t.closing(i) + 1;
            }
        } else {
            break;
        }
    }
    Prefix {
        attributes,
        modifiers,
        keyword: i,
    }
}

fn is_member_keyword(word: &str) -> bool {
    matches!(word, "var" | "let" | "func" | "subscript" | "init")
}

/// One binding of a `var` or `let`: `name: Type = value { accessors }`.
#[derive(Debug, Clone, Default)]
pub struct Binding {
    /// The name, when the pattern is a plain identifier.
    pub name: Option<String>,
    pub ty: Option<String>,
    /// The type is `T?`: an optional, which starts out `nil`.
    pub optional: bool,
    pub value: Option<String>,
    /// The binding carries an accessor block: computed, or observed.
    pub accessors: bool,
    /// The accessor block holds observers alone - `willSet`, `didSet` - so
    /// the binding keeps its storage.
    pub observed: bool,
    /// The accessor block's braces, as token indices.
    pub block: Option<(usize, usize)>,
}

/// A stored or computed property, as its source reads.
pub struct Var {
    pub attributes: Vec<Attribute>,
    pub modifiers: Vec<String>,
    /// `var` or `let`.
    pub keyword: String,
    pub bindings: Vec<Binding>,
}

impl Var {
    pub fn has_modifier(&self, name: &str) -> bool {
        self.modifiers.iter().any(|m| m == name)
    }
}

/// Read a property declaration, or `None` for any other declaration.
pub fn var(t: &Tokens) -> Option<Var> {
    let p = prefix(t, 0);
    let keyword = t.text(p.keyword);
    if keyword != "var" && keyword != "let" {
        return None;
    }
    let mut bindings = Vec::new();
    let mut i = p.keyword + 1;
    while i < t.len() {
        let mut binding = Binding::default();
        if t.kind(i) == Some(Kind::Ident) {
            binding.name = Some(t.text(i).to_owned());
            i += 1;
        } else {
            // A tuple pattern: skip it, nameless.
            if t.is(i, "(") {
                i = t.closing(i) + 1;
            } else {
                i += 1;
            }
        }
        if t.is(i, ":") {
            let start = i + 1;
            let mut depth = 0usize;
            let mut j = start;
            while j < t.len() {
                match t.text(j) {
                    "(" | "[" | "<" => depth += 1,
                    ")" | "]" | ">" => depth = depth.saturating_sub(1),
                    "," | "{" if depth == 0 => break,
                    _ if depth == 0 && t.is_assign(j) => break,
                    _ => {}
                }
                j += 1;
            }
            binding.ty = Some(t.span(start, j).to_owned());
            binding.optional = j > start && t.is(j - 1, "?");
            i = j;
        }
        if t.is_assign(i) {
            let start = i + 1;
            let mut depth = 0usize;
            let mut j = start;
            while j < t.len() {
                match t.text(j) {
                    "(" | "[" => depth += 1,
                    ")" | "]" => depth = depth.saturating_sub(1),
                    "," if depth == 0 => break,
                    "{" if depth == 0 && is_observer_block(t, j) => break,
                    "{" => j = t.closing(j),
                    _ => {}
                }
                j += 1;
            }
            binding.value = Some(t.span(start, j).to_owned());
            i = j;
        }
        if t.is(i, "{") {
            binding.accessors = true;
            let close = t.closing(i);
            // Each accessor at the block's own level names itself.
            let mut depth = 0usize;
            let mut observed = true;
            let mut named_any = false;
            for j in i + 1..close {
                match t.text(j) {
                    "(" | "[" | "{" => depth += 1,
                    ")" | "]" | "}" => depth = depth.saturating_sub(1),
                    word if depth == 0 && t.kind(j) == Some(Kind::Ident) && !t.is(j - 1, "@") => {
                        if matches!(word, "willSet" | "didSet") {
                            named_any = true;
                        } else if !MODIFIERS.contains(&word) && !named_any {
                            observed = false;
                            break;
                        }
                    }
                    _ if depth == 0 && !named_any => {
                        observed = false;
                        break;
                    }
                    _ => {}
                }
            }
            binding.observed = observed && named_any;
            binding.block = Some((i, close));
            i = close + 1;
        }
        bindings.push(binding);
        if t.is(i, ",") {
            i += 1;
        } else {
            break;
        }
    }
    Some(Var {
        attributes: p.attributes,
        modifiers: p.modifiers,
        keyword: keyword.to_owned(),
        bindings,
    })
}

/// Whether the brace at `open` begins an accessor block - `willSet`,
/// `didSet`, `get`, `set` - rather than a trailing closure.
fn is_observer_block(t: &Tokens, open: usize) -> bool {
    let mut i = open + 1;
    // An accessor can carry attributes and modifiers of its own.
    while t.is(i, "@") || t.is(i, "nonmutating") || t.is(i, "mutating") {
        i += if t.is(i, "@") { 2 } else { 1 };
    }
    matches!(
        t.text(i),
        "willSet" | "didSet" | "get" | "set" | "_read" | "_modify" | "init"
    )
}

/// A type declaration: `struct`, `enum`, `class`, `actor` or `extension`.
pub struct TypeDecl {
    pub attributes: Vec<Attribute>,
    pub modifiers: Vec<String>,
    pub keyword: String,
    pub name: String,
    pub inherited: Vec<String>,
    /// The tokens between the body's braces.
    pub body: (usize, usize),
}

/// Read a type declaration, or `None` for any other declaration.
pub fn type_decl(t: &Tokens) -> Option<TypeDecl> {
    let p = prefix(t, 0);
    let keyword = t.text(p.keyword);
    if !matches!(
        keyword,
        "struct" | "enum" | "class" | "actor" | "extension" | "protocol"
    ) {
        return None;
    }
    let mut i = p.keyword + 1;
    let name_start = i;
    while i < t.len() && !matches!(t.text(i), ":" | "{" | "<" | "where") {
        i += 1;
    }
    let name = t.span(name_start, i).to_owned();
    if t.is(i, "<") {
        let mut depth = 0usize;
        while i < t.len() {
            match t.text(i) {
                "<" => depth += 1,
                ">" => {
                    depth -= 1;
                    if depth == 0 {
                        i += 1;
                        break;
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }
    let mut inherited = Vec::new();
    if t.is(i, ":") {
        let start = i + 1;
        let mut j = start;
        while j < t.len() && !t.is(j, "{") && !t.is(j, "where") {
            j += 1;
        }
        inherited = t
            .split_commas(start, j, true)
            .into_iter()
            .map(|(a, b)| t.span(a, b).to_owned())
            .collect();
        i = j;
    }
    while i < t.len() && !t.is(i, "{") {
        i += 1;
    }
    let close = t.closing(i);
    Some(TypeDecl {
        attributes: p.attributes,
        modifiers: p.modifiers,
        keyword: keyword.to_owned(),
        name,
        inherited,
        body: (i + 1, close),
    })
}

/// The words that introduce a declaration.
const DECLARATION_KEYWORDS: &[&str] = &[
    "var",
    "let",
    "func",
    "init",
    "deinit",
    "subscript",
    "struct",
    "class",
    "enum",
    "case",
    "typealias",
    "extension",
    "protocol",
    "actor",
    "associatedtype",
    "macro",
    "import",
];

/// The member declarations of a type's body, each as its token range: a
/// member starts on a new line (or after a `;`) with an attribute, a
/// modifier, a declaration keyword or a `#` directive, and runs to the next.
/// Attributes on lines of their own stay with the declaration they precede.
pub fn members(t: &Tokens, body: (usize, usize)) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start: Option<usize> = None;
    let mut introduced = false;
    for i in body.0..body.1 {
        if depth == 0 {
            let fresh = i == body.0
                || t.is(i - 1, ";")
                || t.src[t.toks[i - 1].end..t.toks[i].start].contains('\n');
            let word = t.text(i);
            let begins = t.is(i, "@")
                || t.is(i, "#")
                || MODIFIERS.contains(&word)
                || DECLARATION_KEYWORDS.contains(&word);
            if fresh && begins && (start.is_none() || introduced) {
                if let Some(start) = start {
                    out.push((start, i));
                }
                start = Some(i);
                introduced = false;
            }
            if DECLARATION_KEYWORDS.contains(&word) || t.is(i, "#") {
                introduced = true;
            }
        }
        match t.text(i) {
            "(" | "[" | "{" => depth += 1,
            ")" | "]" | "}" => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    if let Some(start) = start {
        out.push((start, body.1));
    }
    out
}

/// The line token `i` is on, counting `first` as the line the source starts on.
pub fn line_of(t: &Tokens, i: usize, first: u64) -> u64 {
    let at = t.toks.get(i).map_or(t.src.len(), |tok| tok.start);
    first + t.src[..at].matches('\n').count() as u64
}

/// One enum case: its name and, when it carries one, the payload as
/// written between the parentheses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Case {
    pub name: String,
    pub payload: Option<String>,
}

/// The cases a type's body declares at its own level - not the `case`
/// labels of a `switch` inside one of its members.
pub fn cases(t: &Tokens, body: (usize, usize)) -> Vec<Case> {
    let mut found = Vec::new();
    let mut depth = 0usize;
    let mut i = body.0;
    while i < body.1 {
        match t.text(i) {
            "(" | "[" | "{" => depth += 1,
            ")" | "]" | "}" => depth = depth.saturating_sub(1),
            "case" if depth == 0 => {
                i += 1;
                loop {
                    if t.kind(i) != Some(Kind::Ident) {
                        break;
                    }
                    let name = t.text(i).to_owned();
                    i += 1;
                    let mut payload = None;
                    if t.is(i, "(") {
                        let close = t.closing(i);
                        payload = Some(t.span(i + 1, close).to_owned());
                        i = close + 1;
                    }
                    if t.is_assign(i) {
                        // A raw value: one literal.
                        i += 2;
                    }
                    found.push(Case { name, payload });
                    if t.is(i, ",") {
                        i += 1;
                    } else {
                        break;
                    }
                }
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    found
}

/// The arguments of an attribute or call: each one's label, if it has one,
/// and its expression's source.
pub fn arguments(t: &Tokens, range: (usize, usize)) -> Vec<(Option<String>, String)> {
    t.split_commas(range.0, range.1, false)
        .into_iter()
        .map(|(a, b)| {
            if t.kind(a) == Some(Kind::Ident) && t.is(a + 1, ":") && !t.is(a + 2, ":") {
                (Some(t.text(a).to_owned()), t.span(a + 2, b).to_owned())
            } else {
                (None, t.span(a, b).to_owned())
            }
        })
        .collect()
}

/// The text of a string literal with one plain segment: no escapes, no
/// interpolation. `None` for anything else.
pub fn plain_string(literal: &str) -> Option<&str> {
    let inner = literal.strip_prefix('"')?.strip_suffix('"')?;
    (!inner.contains('\\') && !inner.contains('"')).then_some(inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn var_of(src: &str) -> Var {
        var(&Tokens::new(src)).expect("a property")
    }

    #[test]
    fn reads_a_property_with_its_trivia() {
        let v = var_of("\n  /// doc\n  @State private var remote: String?");
        assert_eq!(v.attributes[0].name, "State");
        assert_eq!(v.modifiers, ["private"]);
        assert_eq!(v.keyword, "var");
        let b = &v.bindings[0];
        assert_eq!(b.name.as_deref(), Some("remote"));
        assert_eq!(b.ty.as_deref(), Some("String?"));
        assert!(b.optional);
        assert_eq!(b.value, None);
    }

    #[test]
    fn reads_types_and_values_whole() {
        let v = var_of("@State var map: [String: Set<Int>] = [:]");
        let b = &v.bindings[0];
        assert_eq!(b.ty.as_deref(), Some("[String: Set<Int>]"));
        assert_eq!(b.value.as_deref(), Some("[:]"));
        assert!(!b.optional);

        let v = var_of("var f: (Int) -> Bool = { $0 == 1 }");
        assert_eq!(v.bindings[0].ty.as_deref(), Some("(Int) -> Bool"));
        assert_eq!(v.bindings[0].value.as_deref(), Some("{ $0 == 1 }"));

        let v = var_of("@State private var hasAppeared = (notifications: false, contacts: false)");
        assert_eq!(v.bindings[0].ty, None);
        assert_eq!(
            v.bindings[0].value.as_deref(),
            Some("(notifications: false, contacts: false)")
        );

        let v = var_of(r#"var s = "a, \(b("c")) = d" // trailing"#);
        assert_eq!(
            v.bindings[0].value.as_deref(),
            Some(r#""a, \(b("c")) = d""#)
        );
    }

    #[test]
    fn tells_observers_from_trailing_closures() {
        let v = var_of("var x = 0 { didSet { print(x) } }");
        assert_eq!(v.bindings[0].value.as_deref(), Some("0"));
        assert!(v.bindings[0].accessors);

        assert!(v.bindings[0].observed);
        let v = var_of("var x: Int { willSet { } didSet { } }");
        assert!(v.bindings[0].observed);
        let v = var_of("var x: Int { get { 1 } set { } }");
        assert!(v.bindings[0].accessors && !v.bindings[0].observed);
        let v = var_of("var x: Int { 1 }");
        assert!(!v.bindings[0].observed);

        let v = var_of("var x = make { 1 }");
        assert_eq!(v.bindings[0].value.as_deref(), Some("make { 1 }"));
        assert!(!v.bindings[0].accessors);

        let v = var_of("var body: some View { Text(\"x\") }");
        assert_eq!(v.bindings[0].ty.as_deref(), Some("some View"));
        assert!(v.bindings[0].accessors);
    }

    #[test]
    fn reads_modifiers_with_arguments() {
        let v = var_of("@Foo(1) public private(set) static var x: Int");
        assert_eq!(v.modifiers, ["public", "private", "static"]);
        assert_eq!(v.attributes.len(), 1);
    }

    #[test]
    fn reads_enum_cases_at_the_type_level_only() {
        let src = "@UnionValue\nenum AudioItem {\n    case song(SongEntity)\n    case album(AlbumEntity), artist(ArtistEntity)\n    var x: Int { switch self { case .song: 1 default: 2 } }\n}";
        let t = Tokens::new(src);
        let decl = type_decl(&t).unwrap();
        assert_eq!(decl.keyword, "enum");
        assert_eq!(decl.name, "AudioItem");
        assert_eq!(
            cases(&t, decl.body),
            vec![
                Case {
                    name: "song".into(),
                    payload: Some("SongEntity".into())
                },
                Case {
                    name: "album".into(),
                    payload: Some("AlbumEntity".into())
                },
                Case {
                    name: "artist".into(),
                    payload: Some("ArtistEntity".into())
                },
            ]
        );
    }

    #[test]
    fn splits_a_body_into_members() {
        let src = "struct S {\n    @available(iOS 17, *)\n    var a: Int = 1 { didSet { } }\n    let b = [1,\n        2]\n    var c: Int { 3 }; var d = 4\n    func f() {\n        var x = 1\n    }\n}";
        let t = Tokens::new(src);
        let decl = type_decl(&t).unwrap();
        let members: Vec<&str> = members(&t, decl.body)
            .into_iter()
            .map(|(a, b)| t.span(a, b))
            .collect();
        assert_eq!(
            members,
            [
                "@available(iOS 17, *)\n    var a: Int = 1 { didSet { } }",
                "let b = [1,\n        2]",
                "var c: Int { 3 };",
                "var d = 4",
                "func f() {\n        var x = 1\n    }",
            ]
        );
        let (b, _) = members_first(&t, decl.body, 1);
        assert_eq!(line_of(&t, b, 10), 13);
    }

    fn members_first(t: &Tokens, body: (usize, usize), n: usize) -> (usize, usize) {
        members(t, body)[n]
    }

    #[test]
    fn reads_inheritance() {
        let t = Tokens::new("struct SongEntity: IndexedEntity, Foo<Bar, Baz> where T: P {}");
        let decl = type_decl(&t).unwrap();
        assert_eq!(decl.inherited, ["IndexedEntity", "Foo<Bar, Baz>"]);
    }
}
