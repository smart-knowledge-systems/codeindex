//! Code-aware terms for keyword retrieval and the query plan that weights them.

#[cfg(any(feature = "inference", test))]
use serde::Serialize;

const MIN_TERM_CHARS: usize = 2;
const MAX_TERM_CHARS: usize = 64;
#[cfg(any(feature = "inference", test))]
const MIN_KEYWORD_WEIGHT: f64 = 0.2;
#[cfg(any(feature = "inference", test))]
const MAX_KEYWORD_WEIGHT: f64 = 0.7;
/// Bounds the keyword `MATCH` or `tsquery` a long query can build.
#[cfg(any(feature = "inference", test))]
pub(crate) const MAX_QUERY_TERMS: usize = 64;
/// Bounds the exact-symbol lookups one query runs, each reading up to a full symbol pool.
#[cfg(any(feature = "inference", test))]
const MAX_SYMBOL_NAMES: usize = 16;

#[cfg(any(feature = "inference", test))]
const STOPWORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "by", "can", "do", "does", "for", "from", "how",
    "in", "is", "it", "of", "on", "or", "that", "the", "this", "to", "we", "what", "when", "where",
    "which", "who", "why", "with",
];

/// Each group lists interchangeable words. Expansion adds the others and keeps the original.
#[cfg(any(feature = "inference", test))]
const EQUIVALENTS: &[&[&str]] = &[
    &["auth", "authentication", "authenticate", "login", "signin"],
    &["delete", "remove", "erase", "destroy"],
    &["create", "add", "insert"],
    &["config", "configuration", "settings", "options"],
    &["error", "failure", "exception"],
    &["search", "query", "lookup", "find"],
    &["fetch", "retrieve", "load"],
    &["init", "initialize", "setup"],
    &["db", "database"],
    &["repo", "repository"],
    &["dir", "directory", "folder"],
    &["embed", "embedding", "vector"],
    &["parse", "parser", "parsing"],
    &["test", "tests", "spec"],
];

/// Words of a text: maximal runs of alphanumeric characters and underscores.
fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|word| !word.is_empty())
}

/// A lowercase letter or digit followed by an uppercase letter starts a new identifier part.
fn hump(previous: char, current: char) -> bool {
    (previous.is_lowercase() || previous.is_numeric()) && current.is_uppercase()
}

/// Splits snake_case, camelCase and PascalCase words, keeping acronyms such as `HTTPServer` whole.
fn subwords(word: &str) -> Vec<&str> {
    let chars: Vec<(usize, char)> = word.char_indices().collect();
    let mut parts = Vec::new();
    let mut start = 0;
    for (position, &(index, current)) in chars.iter().enumerate() {
        if current == '_' {
            parts.push(&word[start..index]);
            start = index + current.len_utf8();
            continue;
        }
        let Some(&(_, previous)) = position.checked_sub(1).and_then(|p| chars.get(p)) else {
            continue;
        };
        let next_is_lower = chars
            .get(position + 1)
            .is_some_and(|&(_, next)| next.is_lowercase());
        let camel = hump(previous, current);
        let acronym_end = previous.is_uppercase() && current.is_uppercase() && next_is_lower;
        if (camel || acronym_end) && start < index {
            parts.push(&word[start..index]);
            start = index;
        }
    }
    parts.push(&word[start..]);
    parts.retain(|part| !part.is_empty());
    parts
}

fn usable(term: &str) -> bool {
    (MIN_TERM_CHARS..=MAX_TERM_CHARS).contains(&term.chars().count())
}

/// Lowercased terms for each word followed by its identifier parts when it has more than one.
pub(crate) fn terms(text: &str) -> Vec<String> {
    let mut terms = Vec::new();
    for word in words(text) {
        let parts = subwords(word);
        let whole = word.to_lowercase();
        if usable(&whole) {
            terms.push(whole);
        }
        if parts != [word] {
            terms.extend(
                parts
                    .into_iter()
                    .map(str::to_lowercase)
                    .filter(|part| usable(part)),
            );
        }
    }
    terms
}

/// Whether a whitespace-separated query token is written like code rather than prose.
#[cfg(any(feature = "inference", test))]
pub(crate) fn is_identifier(token: &str) -> bool {
    let call = token
        .trim_end_matches([',', ';', ':', '?', '!', '.'])
        .ends_with("()");
    let core = token.trim_matches(|c: char| !(c.is_alphanumeric() || c == '_' || c == '`'));
    let backticked = core.len() > 2 && core.starts_with('`') && core.ends_with('`');
    let core = core.trim_matches('`');
    let joins_words = |separator: &str| {
        let mut parts = core.split(separator);
        core.contains(separator)
            && parts.all(|part| part.chars().next().is_some_and(char::is_alphanumeric))
    };
    // Keep trailing dots so abbreviations such as e.g. fail the letter-after check.
    let dotted = token.trim_matches(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.'));
    let member_access = dotted.contains('.')
        && dotted
            .char_indices()
            .filter(|&(_, c)| c == '.')
            .all(|(index, _)| {
                let before = dotted[..index].chars().next_back();
                let after = dotted[index + 1..].chars().next();
                before.is_some_and(char::is_alphabetic) && after.is_some_and(char::is_alphabetic)
            });
    let inner_underscore = core.trim_matches('_').contains('_');
    let camel_hump = core
        .chars()
        .zip(core.chars().skip(1))
        .any(|(previous, current)| hump(previous, current));
    call || backticked
        || inner_underscore
        || camel_hump
        || member_access
        || ["::", "->", "#"].into_iter().any(joins_words)
}

#[cfg(any(feature = "inference", test))]
fn query_tokens(query: &str) -> impl Iterator<Item = &str> {
    query
        .split_whitespace()
        .filter(|token| token.chars().any(char::is_alphanumeric))
}

/// Share of query tokens that look like code identifiers, from 0 to 1.
#[cfg(any(feature = "inference", test))]
pub(crate) fn identifier_density(query: &str) -> f64 {
    let (identifiers, total) = query_tokens(query).fold((0_u32, 0_u32), |(ids, total), token| {
        (ids + u32::from(is_identifier(token)), total + 1)
    });
    if total == 0 {
        return 0.0;
    }
    f64::from(identifiers) / f64::from(total)
}

/// Keyword channel weight. It rises linearly with identifier density.
#[cfg(any(feature = "inference", test))]
pub(crate) fn keyword_weight(density: f64) -> f64 {
    MIN_KEYWORD_WEIGHT + (MAX_KEYWORD_WEIGHT - MIN_KEYWORD_WEIGHT) * density.clamp(0.0, 1.0)
}

/// Adds equivalent words and simple singular forms after the original terms, so a cap keeps
/// the original terms first. Words ending in `ss`, `us` or `is`, such as class, status or
/// analysis, are usually already singular.
#[cfg(any(feature = "inference", test))]
pub(crate) fn expand(terms: &[String]) -> Vec<String> {
    let mut expanded: Vec<String> = Vec::new();
    let mut push = |term: &str| {
        if !expanded.iter().any(|existing| existing == term) {
            expanded.push(term.to_owned());
        }
    };
    terms.iter().for_each(|term| push(term));
    for term in terms {
        if let Some(group) = EQUIVALENTS
            .iter()
            .find(|group| group.contains(&term.as_str()))
        {
            group.iter().for_each(|equivalent| push(equivalent));
        }
        let singular = term
            .strip_suffix('s')
            .filter(|stem| stem.len() >= 3 && !stem.ends_with(['s', 'u', 'i']));
        if let Some(singular) = singular {
            push(singular);
        }
    }
    expanded
}

/// Qualifiers that name the current scope rather than a declaration.
#[cfg(any(feature = "inference", test))]
const RECEIVERS: &[&str] = &["self", "Self", "this", "super", "crate"];
#[cfg(any(feature = "inference", test))]
const MAX_SYMBOL_TARGETS: usize = 16;

/// A declared name the query states exactly, such as `open` in `SearchSession::open`.
#[cfg(any(feature = "inference", test))]
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct SymbolTarget {
    /// The last name in the token, with its original case.
    pub(crate) name: String,
    /// Names written before it, which must match an enclosing declaration or path segment.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) qualifiers: Vec<String>,
}

#[cfg(any(feature = "inference", test))]
impl std::fmt::Display for SymbolTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for qualifier in &self.qualifiers {
            write!(f, "{qualifier}::")?;
        }
        f.write_str(&self.name)
    }
}

/// Code-shaped tokens become symbol targets. A lone token also counts when it holds an
/// underscore, such as `__init__`, but a lone prose word does not.
#[cfg(any(feature = "inference", test))]
fn symbol_targets(query: &str) -> Vec<SymbolTarget> {
    let tokens: Vec<&str> = query_tokens(query).collect();
    let single = tokens.len() == 1;
    let mut targets: Vec<SymbolTarget> = Vec::new();
    for token in tokens {
        if !(is_identifier(token) || single && token.contains('_')) {
            continue;
        }
        let names: Vec<&str> = words(token).filter(|word| usable(word)).collect();
        let Some((name, qualifiers)) = names.split_last() else {
            continue;
        };
        let target = SymbolTarget {
            name: (*name).to_owned(),
            qualifiers: qualifiers
                .iter()
                .filter(|qualifier| !RECEIVERS.contains(qualifier))
                .map(|qualifier| (*qualifier).to_owned())
                .collect(),
        };
        if !targets.contains(&target) {
            targets.push(target);
        }
    }
    targets.truncate(MAX_SYMBOL_TARGETS);
    targets
}

#[cfg(any(feature = "inference", test))]
#[derive(Clone, Debug, Serialize)]
pub(crate) struct QueryPlan {
    pub(crate) terms: Vec<String>,
    pub(crate) symbols: Vec<SymbolTarget>,
    pub(crate) identifier_density: f64,
    pub(crate) keyword_weight: f64,
}

#[cfg(any(feature = "inference", test))]
impl QueryPlan {
    /// Every declared name the symbol route reads, including qualifiers so ranking can see
    /// which files declare them.
    pub(crate) fn symbol_names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = Vec::new();
        let declared = self
            .symbols
            .iter()
            .flat_map(|target| target.qualifiers.iter().chain([&target.name]));
        for name in declared {
            if names.len() == MAX_SYMBOL_NAMES {
                break;
            }
            if !names.contains(&name.as_str()) {
                names.push(name);
            }
        }
        names
    }
}

#[cfg(any(feature = "inference", test))]
pub(crate) fn plan(query: &str) -> QueryPlan {
    let original: Vec<String> = terms(query)
        .into_iter()
        .filter(|term| !STOPWORDS.contains(&term.as_str()))
        .collect();
    let identifier_density = identifier_density(query);
    QueryPlan {
        terms: expand(&original)
            .into_iter()
            .take(MAX_QUERY_TERMS)
            .collect(),
        symbols: symbol_targets(query),
        identifier_density,
        keyword_weight: keyword_weight(identifier_density),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_identifiers_and_paths_while_keeping_the_original() {
        assert_eq!(
            terms("parseCommit HTTPServer read_file_v2 src/storage/search.rs x"),
            [
                "parsecommit",
                "parse",
                "commit",
                "httpserver",
                "http",
                "server",
                "read_file_v2",
                "read",
                "file",
                "v2",
                "src",
                "storage",
                "search",
                "rs",
            ]
        );
        assert_eq!(
            terms("Base64Encoder"),
            ["base64encoder", "base64", "encoder"]
        );
        assert_eq!(
            terms("__init__ café_Ünïcode"),
            ["__init__", "init", "café_ünïcode", "café", "ünïcode"]
        );
    }

    #[test]
    fn measures_identifier_density_by_query_token() {
        let cases = [
            ("where is rate limiting implemented", 0.0),
            ("Chunker", 0.0),
            ("search_sqlite", 1.0),
            ("SearchSession::open", 1.0),
            ("open the `index` file", 0.25),
            ("parse() in SearchSession", 2.0 / 3.0),
            ("embeddings.rs storage", 0.5),
            ("e.g. pi is 3.14 in v1.2", 0.0),
            ("os.path.join", 1.0),
            ("- !", 0.0),
        ];
        for (query, expected) in cases {
            assert!(
                (identifier_density(query) - expected).abs() < 1e-9,
                "{query}"
            );
        }
    }

    #[test]
    fn raises_keyword_weight_continuously_with_density() {
        assert!((keyword_weight(0.0) - MIN_KEYWORD_WEIGHT).abs() < 1e-12);
        assert!((keyword_weight(1.0) - MAX_KEYWORD_WEIGHT).abs() < 1e-12);
        assert!((keyword_weight(2.0) - MAX_KEYWORD_WEIGHT).abs() < 1e-12);
        let samples: Vec<f64> = (0..=10)
            .map(|step| keyword_weight(f64::from(step) / 10.0))
            .collect();
        assert!(samples.windows(2).all(|pair| pair[1] > pair[0]));
        assert!(
            (keyword_weight(0.5) - (MIN_KEYWORD_WEIGHT + MAX_KEYWORD_WEIGHT) / 2.0).abs() < 1e-12
        );
    }

    #[test]
    fn expands_equivalents_after_the_original_terms() {
        let original: Vec<String> = ["login", "commits", "class", "status", "analysis"]
            .map(str::to_owned)
            .to_vec();
        assert_eq!(
            expand(&original),
            [
                "login",
                "commits",
                "class",
                "status",
                "analysis",
                "auth",
                "authentication",
                "authenticate",
                "signin",
                "commit",
            ]
        );
    }

    #[test]
    fn plans_terms_symbols_and_weight_from_one_query() {
        let plan = plan("where does SearchSession::open delete the index");
        assert_eq!(
            plan.symbols,
            [SymbolTarget {
                name: "open".into(),
                qualifiers: vec!["SearchSession".into()],
            }]
        );
        assert_eq!(plan.symbols[0].to_string(), "SearchSession::open");
        assert_eq!(plan.symbol_names(), ["SearchSession", "open"]);
        assert_eq!(
            plan.terms,
            [
                "searchsession",
                "search",
                "session",
                "open",
                "delete",
                "index",
                "query",
                "lookup",
                "find",
                "remove",
                "erase",
                "destroy",
            ]
        );
        assert!((plan.identifier_density - 1.0 / 6.0).abs() < 1e-9);
        let names = |query: &str| {
            super::plan(query)
                .symbols
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        };
        assert!(names("ranking").is_empty());
        assert!(names("Chunker").is_empty());
        assert!(names("the code for chunker").is_empty());
        assert_eq!(names("search_sqlite"), ["search_sqlite"]);
        assert_eq!(names("__init__"), ["__init__"]);
        assert_eq!(names("parseCommit"), ["parseCommit"]);
        assert_eq!(names("self.write_sqlite()"), ["write_sqlite"]);
        assert_eq!(names("lexical::plan"), ["lexical::plan"]);

        let long: Vec<String> = (0..100).map(|index| format!("word{index}")).collect();
        let capped = super::plan(&format!("delete {}", long.join(" ")));
        assert_eq!(capped.terms.len(), MAX_QUERY_TERMS);
        assert_eq!(capped.terms[..2], ["delete", "word0"]);
        assert!(!capped.terms.contains(&"remove".to_owned()));

        let symbols: Vec<String> = (0..100).map(|index| format!("name_{index}")).collect();
        let capped = super::plan(&symbols.join(" "));
        assert_eq!(capped.symbol_names(), symbols[..MAX_SYMBOL_NAMES]);
    }
}
