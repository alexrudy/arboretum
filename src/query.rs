//! The search language behind the `q` parameter.
//!
//! A query is whitespace-separated terms, all of which must match:
//!
//! ```text
//! connection reset            free text: both words, anywhere in the record
//! "connection reset"          free text: the exact phrase
//! service:api                 a field equals a value
//! http.status:>=500           a numeric comparison (>, >=, <, <=)
//! http.route:/api/*           a prefix match
//! user.id:*                   the field exists
//! -level:debug  -timeout      a leading `-` negates any term
//! ```
//!
//! `service`, `level`, `target`, `trace` and `span` are built-in fields. Any
//! other name is looked up in the record's attributes.
//!
//! Text that contains a colon, like `12:30` or `http://host`, would be read as
//! a field, so put it in quotes.

use crate::db::SearchSource;
use crate::level::Level;
use tokio_rusqlite::rusqlite::ToSql;

/// A parsed search expression.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Query {
    clauses: Vec<Clause>,
}

#[derive(Debug, Clone, PartialEq)]
struct Clause {
    negated: bool,
    term: Term,
}

#[derive(Debug, Clone, PartialEq)]
enum Term {
    Text(String),
    Field { field: Field, test: Test },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Builtin {
    Service,
    Level,
    Target,
    Trace,
    Span,
}

impl Builtin {
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "service" | "service_name" => Self::Service,
            "level" => Self::Level,
            "target" => Self::Target,
            "trace" | "trace_id" => Self::Trace,
            "span" | "span_id" => Self::Span,
            _ => return None,
        })
    }

    fn column(self) -> &'static str {
        match self {
            Self::Service => "service_name",
            Self::Level => "level",
            Self::Target => "target",
            Self::Trace => "trace_id",
            Self::Span => "span_id",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Field {
    Builtin(Builtin),
    Attribute(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cmp {
    Eq,
    Lt,
    Le,
    Gt,
    Ge,
}

impl Cmp {
    fn sql(self) -> &'static str {
        match self {
            Self::Eq => "=",
            Self::Lt => "<",
            Self::Le => "<=",
            Self::Gt => ">",
            Self::Ge => ">=",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Test {
    /// Text equality (case-sensitive).
    Equals(String),
    /// Starts with (case-insensitive).
    Prefix(String),
    Exists,
    /// Numeric comparison. For `level` the number is the level's integer value.
    Compare(Cmp, f64),
}

/// A query that could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message} (at character {position})")]
pub struct ParseError {
    pub message: String,
    /// 0-based character offset of the offending term.
    pub position: usize,
}

fn err<T>(position: usize, message: impl Into<String>) -> Result<T, ParseError> {
    Err(ParseError {
        message: message.into(),
        position,
    })
}

/// One whitespace-separated term, split into its parts.
struct Token {
    negated: bool,
    /// The `name` of a `name:value` term; `None` for free text.
    field: Option<String>,
    value: String,
    /// Whether any of the value was in quotes, which turns off `*`, `>` and `<`.
    quoted: bool,
    /// 0-based character offset of the term in the input.
    position: usize,
}

fn is_field_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '.' | '-' | '/' | '@')
}

/// Split into terms on whitespace, keeping `"quoted text"` together. A quote
/// may follow a `field:` or `-` prefix, and `\"` escapes a quote inside one.
fn tokenize(input: &str) -> Result<Vec<Token>, ParseError> {
    let chars: Vec<char> = input.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;

    while i < chars.len() {
        if chars[i].is_whitespace() {
            i += 1;
            continue;
        }

        let position = i;

        // A `-` negates, but a lone `-` is just text.
        let negated = chars[i] == '-' && chars.get(i + 1).is_some_and(|c| !c.is_whitespace());
        if negated {
            i += 1;
        }

        // `name:` before the value makes this a field term. The name is
        // unquoted, so a term that starts with a quote is always free text.
        let mut field = None;
        let name_end = (i..chars.len())
            .find(|&j| !is_field_char(chars[j]))
            .unwrap_or(chars.len());
        if name_end > i && chars.get(name_end) == Some(&':') {
            field = Some(chars[i..name_end].iter().collect::<String>());
            i = name_end + 1;
        }

        let mut value = String::new();
        let mut quoted = false;
        while i < chars.len() && !chars[i].is_whitespace() {
            if chars[i] == '"' {
                quoted = true;
                i += 1;
                loop {
                    match chars.get(i) {
                        None => return err(position, "unterminated quote"),
                        Some('\\') if chars.get(i + 1) == Some(&'"') => {
                            value.push('"');
                            i += 2;
                        }
                        Some('"') => {
                            i += 1;
                            break;
                        }
                        Some(c) => {
                            value.push(*c);
                            i += 1;
                        }
                    }
                }
            } else {
                value.push(chars[i]);
                i += 1;
            }
        }

        tokens.push(Token {
            negated,
            field,
            value,
            quoted,
            position,
        });
    }

    Ok(tokens)
}

impl Query {
    pub fn parse(input: &str) -> Result<Self, ParseError> {
        let clauses = tokenize(input)?
            .into_iter()
            .map(parse_clause)
            .collect::<Result<_, _>>()?;
        Ok(Self { clauses })
    }

    pub fn is_empty(&self) -> bool {
        self.clauses.is_empty()
    }

    /// Append this query's conditions to a `WHERE` clause on `source`'s table.
    pub fn apply(
        &self,
        source: SearchSource,
        query: &mut String,
        params: &mut Vec<Box<dyn ToSql>>,
    ) {
        for clause in &self.clauses {
            let mut condition = String::new();
            clause.term.condition(source, &mut condition, params);
            if clause.negated {
                // A missing field makes the condition NULL, which should count
                // as "doesn't match", so `-field:x` keeps those rows.
                query.push_str(&format!(" AND NOT COALESCE(({condition}), 0)"));
            } else {
                query.push_str(&format!(" AND ({condition})"));
            }
        }
    }
}

fn parse_clause(token: Token) -> Result<Clause, ParseError> {
    let term = match token.field {
        None => {
            if token.value.is_empty() {
                return err(token.position, "empty quoted phrase");
            }
            Term::Text(token.value)
        }
        Some(name) => {
            let field = match Builtin::parse(&name) {
                Some(builtin) => Field::Builtin(builtin),
                None => Field::Attribute(name),
            };
            let test = parse_test(&field, &token.value, token.quoted, token.position)?;
            Term::Field { field, test }
        }
    };

    Ok(Clause {
        negated: token.negated,
        term,
    })
}

fn parse_test(
    field: &Field,
    value: &str,
    quoted: bool,
    position: usize,
) -> Result<Test, ParseError> {
    if value.is_empty() {
        return err(position, "missing value after `:`");
    }

    // Operators and wildcards only mean something outside quotes.
    if !quoted {
        if value == "*" {
            return Ok(Test::Exists);
        }

        for (prefix, cmp) in [
            (">=", Cmp::Ge),
            ("<=", Cmp::Le),
            (">", Cmp::Gt),
            ("<", Cmp::Lt),
        ] {
            if let Some(rest) = value.strip_prefix(prefix) {
                return compare(field, cmp, rest, position);
            }
        }

        if let Some(stem) = value.strip_suffix('*') {
            return match field {
                Field::Builtin(Builtin::Level) => err(position, "`level` doesn't support `*`"),
                _ => Ok(Test::Prefix(stem.to_string())),
            };
        }
    }

    match field {
        Field::Builtin(Builtin::Level) => compare(field, Cmp::Eq, value, position),
        _ => Ok(Test::Equals(value.to_string())),
    }
}

fn compare(field: &Field, cmp: Cmp, value: &str, position: usize) -> Result<Test, ParseError> {
    if value.is_empty() {
        return err(position, "missing value after comparison");
    }

    let number = match field {
        Field::Builtin(Builtin::Level) => value
            .parse::<Level>()
            .map(|level| level.to_int() as f64)
            .or_else(|_| err(position, format!("unknown level {value:?}")))?,
        Field::Builtin(other) => {
            return err(
                position,
                format!("`{}` can't be compared with an operator", other.column()),
            );
        }
        Field::Attribute(_) => value
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
            .map_or_else(
                || err(position, format!("expected a number, got {value:?}")),
                Ok,
            )?,
    };

    Ok(Test::Compare(cmp, number))
}

/// Escape `%`, `_` and the escape character itself for use in `LIKE … ESCAPE '\'`.
fn like_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// The path to a top-level attribute. Attribute names contain dots, so the name
/// has to be quoted for it to be read as one key.
fn attribute_path(name: &str) -> String {
    format!("$.\"{name}\"")
}

impl Term {
    fn condition(&self, source: SearchSource, sql: &mut String, params: &mut Vec<Box<dyn ToSql>>) {
        match self {
            Term::Text(text) => {
                let index = source.index();
                if text.chars().count() >= 3 {
                    // Quote the text so none of it is read as search syntax.
                    sql.push_str(&format!(
                        "id IN (SELECT rowid FROM {index} WHERE {index} MATCH ?)"
                    ));
                    params.push(Box::new(format!("\"{}\"", text.replace('"', "\"\""))));
                } else {
                    // The trigram index can't answer for fewer than 3 characters.
                    sql.push_str(&format!(
                        "id IN (SELECT rowid FROM {index} WHERE text LIKE ? ESCAPE '\\')"
                    ));
                    params.push(Box::new(format!("%{}%", like_escape(text))));
                }
            }
            Term::Field { field, test } => {
                let (value, path) = match field {
                    Field::Builtin(builtin) => (builtin.column().to_string(), None),
                    Field::Attribute(name) => (
                        "json_extract(attributes, ?)".to_string(),
                        Some(attribute_path(name)),
                    ),
                };
                let numeric = match field {
                    Field::Builtin(_) => value.clone(),
                    // Only real JSON numbers compare numerically; a string that
                    // happens to look like one is not treated as a number.
                    Field::Attribute(_) => format!(
                        "CASE WHEN json_type(attributes, ?) IN ('integer', 'real') THEN {value} END"
                    ),
                };
                let text = match field {
                    Field::Builtin(_) => value.clone(),
                    Field::Attribute(_) => format!("CAST({value} AS TEXT)"),
                };

                let bind_path = |params: &mut Vec<Box<dyn ToSql>>| {
                    if let Some(path) = &path {
                        params.push(Box::new(path.clone()));
                    }
                };

                match test {
                    Test::Exists => {
                        sql.push_str(&format!("{value} IS NOT NULL"));
                        bind_path(params);
                    }
                    Test::Equals(wanted) => {
                        sql.push_str(&format!("{text} = ?"));
                        bind_path(params);
                        params.push(Box::new(wanted.clone()));
                    }
                    Test::Prefix(stem) => {
                        sql.push_str(&format!("{text} LIKE ? ESCAPE '\\'"));
                        bind_path(params);
                        params.push(Box::new(format!("{}%", like_escape(stem))));
                    }
                    Test::Compare(cmp, number) => {
                        sql.push_str(&format!("{numeric} {} ?", cmp.sql()));
                        // The numeric form reads the path twice (type check, value).
                        if matches!(field, Field::Attribute(_)) {
                            bind_path(params);
                        }
                        bind_path(params);
                        params.push(Box::new(*number));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(input: &str) -> Vec<Clause> {
        Query::parse(input).unwrap().clauses
    }

    fn text(s: &str) -> Clause {
        Clause {
            negated: false,
            term: Term::Text(s.into()),
        }
    }

    #[test]
    fn free_text_and_phrases() {
        assert_eq!(
            parse("connection reset"),
            [text("connection"), text("reset")]
        );
        assert_eq!(
            parse(r#"  "connection reset"  "#),
            [text("connection reset")]
        );
        assert_eq!(parse(r#""say \"hi\"""#), [text(r#"say "hi""#)]);
        assert!(parse("").is_empty());
        assert!(parse("   ").is_empty());
    }

    #[test]
    fn quoted_text_is_never_a_field() {
        assert_eq!(parse(r#""a:b""#), [text("a:b")]);
        assert_eq!(parse(r#""-x""#), [text("-x")]);
        assert_eq!(parse("-"), [text("-")]);
    }

    #[test]
    fn fields() {
        let field = |name: &str, test| Clause {
            negated: false,
            term: Term::Field {
                field: Field::Attribute(name.into()),
                test,
            },
        };
        assert_eq!(
            parse("http.status:500"),
            [field("http.status", Test::Equals("500".into()))]
        );
        assert_eq!(
            parse("http.status:>=500"),
            [field("http.status", Test::Compare(Cmp::Ge, 500.0))]
        );
        assert_eq!(parse("a:<-1.5"), [field("a", Test::Compare(Cmp::Lt, -1.5))]);
        assert_eq!(
            parse("route:/api/*"),
            [field("route", Test::Prefix("/api/".into()))]
        );
        assert_eq!(parse("user.id:*"), [field("user.id", Test::Exists)]);
        assert_eq!(
            parse(r#"msg:"two words""#),
            [field("msg", Test::Equals("two words".into()))]
        );
    }

    #[test]
    fn quotes_turn_off_operators() {
        let clauses = parse(r#"a:">=5" b:"x*""#);
        let tests: Vec<_> = clauses
            .into_iter()
            .map(|c| match c.term {
                Term::Field { test, .. } => test,
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(
            tests,
            [Test::Equals(">=5".into()), Test::Equals("x*".into())]
        );
    }

    #[test]
    fn builtins_and_levels() {
        let clauses = parse("service:api level:warn level:>=error trace:abc");
        let fields: Vec<_> = clauses
            .iter()
            .map(|c| match &c.term {
                Term::Field { field, test } => (field.clone(), test.clone()),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(
            fields[0],
            (Field::Builtin(Builtin::Service), Test::Equals("api".into()))
        );
        assert_eq!(
            fields[1],
            (
                Field::Builtin(Builtin::Level),
                Test::Compare(Cmp::Eq, Level::Warn.to_int() as f64)
            )
        );
        assert_eq!(
            fields[2],
            (
                Field::Builtin(Builtin::Level),
                Test::Compare(Cmp::Ge, Level::Error.to_int() as f64)
            )
        );
        assert_eq!(fields[3].0, Field::Builtin(Builtin::Trace));
    }

    #[test]
    fn negation() {
        let clauses = parse("-timeout -level:debug");
        assert!(clauses.iter().all(|c| c.negated));
        assert_eq!(clauses[0].term, Term::Text("timeout".into()));
        assert!(Query::parse(r#"-"two words""#).unwrap().clauses[0].negated);
    }

    #[test]
    fn errors_say_where() {
        for (input, position) in [
            (r#"ok "unterminated"#, 3),
            ("ok a:", 3),
            ("ok a:>x", 3),
            ("ok level:loud", 3),
            ("ok level:>=", 3),
            ("ok service:>5", 3),
            ("ok level:wa*", 3),
            (r#"ok """#, 3),
        ] {
            let error = Query::parse(input).unwrap_err();
            assert_eq!(error.position, position, "{input:?}: {error}");
        }
    }
}
