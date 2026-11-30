use std::{ops::Range, path::Path, sync::LazyLock};

use regex::{Regex, RegexSet};

const FORMAT_RULES: &[(&str, &str)] = &[
    (
        "aws-secret-access-key",
        r#"(?i)\baws_?secret_?access_?key["']?[ \t]*[:=][ \t]*["']?[A-Za-z0-9/+]{40}"#,
    ),
    (
        "github-token",
        r"\b(?:(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{36,}|github_pat_[A-Za-z0-9_]{82,})\b",
    ),
    ("gitlab-pat", r"\bglpat-[A-Za-z0-9_-]{20,}"),
    (
        "private-key",
        r"-----BEGIN[ A-Z0-9_-]{0,100}PRIVATE KEY(?: BLOCK)?-----",
    ),
    (
        "slack",
        r"(?i)\b(?:xox[baprs]-[0-9]{10,13}-[A-Za-z0-9-]+|xapp-[0-9]-[A-Z0-9]+-[0-9]+-[a-z0-9]+|xoxe(?:\.xox[bp])?-[0-9]-[A-Z0-9]{100,}|hooks\.slack\.com/(?:services|workflows|triggers)/[A-Za-z0-9+/]{43,56})",
    ),
    (
        "stripe-live",
        r"\b(?:sk|rk)_(?:live|prod)_[A-Za-z0-9]{10,99}\b",
    ),
    ("stripe-webhook", r"\bwhsec_[A-Za-z0-9]{32,}\b"),
    ("twilio-api-key", r"\bSK[0-9a-fA-F]{32}\b"),
    (
        "cloudflare",
        r#"(?i)\b(?:cf(?:k|ut|at)_[A-Za-z0-9_-]{40,}|(?:cloudflare|cf)_?[A-Z_]*(?:token|key)["']?[ \t]*[:=][ \t]*["']?(?:[A-Za-z0-9_-]{40}|[a-f0-9]{37,45}))"#,
    ),
    (
        "anthropic",
        r"\bsk-ant-(?:api|admin)[0-9]{2}-[A-Za-z0-9_-]{80,}",
    ),
    (
        "openai",
        r"\bsk-(?:proj-|svcacct-|admin-)?[A-Za-z0-9_-]{20,}T3BlbkFJ[A-Za-z0-9_-]{20,}",
    ),
    ("gcp-api-key", r"\bAIza[A-Za-z0-9_-]{35}"),
    (
        "datadog-api-key",
        r#"(?i)\b(?:dd|datadog)[_-]?(?:api)?[_-]?key["']?[ \t]*[:=][ \t]*["']?[a-f0-9]{32}\b"#,
    ),
    ("npm", r"\bnpm_[A-Za-z0-9]{36}\b"),
    ("sendgrid", r"\bSG\.[A-Za-z0-9_-]{22}\.[A-Za-z0-9_-]{43,}"),
];

static FORMAT: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new(FORMAT_RULES.iter().map(|&(_, pattern)| pattern))
        .expect("valid credential format patterns")
});
static FORMAT_SPANS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    FORMAT_RULES
        .iter()
        .map(|&(_, pattern)| regex(pattern))
        .collect()
});
const ENTROPY_CANDIDATE_PATTERN: &str = r"[A-Za-z0-9+/=_-]{21,}";
const AWS_ACCESS_KEY_PATTERN: &str = r"\b(?:A3T[A-Z0-9]|AKIA|ASIA|ABIA|ACCA)[A-Z2-7]{16}\b";
const URL_PASSWORD_PATTERN: &str =
    r#"(?i)\b[a-z][a-z0-9+.-]*://[^\s:/@"'`]*:([^\s/@"'`]+)@[^\s/"'`]+"#;
const ASSIGNMENT_PATTERN: &str = r#"(?i)\b([a-z0-9_-]*(?:api[_-]?key|access[_-]?token|auth[_-]?token|client[_-]?secret|(?:secret|private|signing|encryption|master)[_-]?key|credential|passw(?:or)?d|passphrase|pwd|secret|token))["']?[ \t]*(:=|=>|==|=|:)[ \t]*"#;
const TYPED_VALUE_PATTERN: &str = r"^(?:&[ \t]*(?:'[A-Za-z_]\w*[ \t]+)?(?:mut[ \t]+)?)?[A-Za-z_][\w:]*(?:<[\w:, &]+>)?[ \t]*=[ \t]*";
const AUTHORIZATION_PATTERN: &str = r"(?i)\b(?:Bearer|Basic)[ \t]+([A-Za-z0-9._~+/-]{16,}=*)";
const REFERENCE_PATTERN: &str = r"^(?:\$[A-Za-z_]\w*|\$\{[\w.$]+\}|<[^<>]+>|\{\{[^{}]+\}\})$";
const URL_EXAMPLE_PATTERN: &str =
    r"(?i)^(?:password|passwd|pass|pwd|secret|changeme|example|x+|\*+)$";

/// Every heuristic pattern, which `rules_sha256` covers with `FORMAT_RULES`. List a new
/// pattern here so changing it changes the digest.
const HEURISTIC_PATTERNS: &[&str] = &[
    ENTROPY_CANDIDATE_PATTERN,
    AWS_ACCESS_KEY_PATTERN,
    URL_PASSWORD_PATTERN,
    ASSIGNMENT_PATTERN,
    TYPED_VALUE_PATTERN,
    AUTHORIZATION_PATTERN,
    REFERENCE_PATTERN,
    URL_EXAMPLE_PATTERN,
];

static ENTROPY_CANDIDATE: LazyLock<Regex> = LazyLock::new(|| regex(ENTROPY_CANDIDATE_PATTERN));
static AWS_ACCESS_KEY: LazyLock<Regex> = LazyLock::new(|| regex(AWS_ACCESS_KEY_PATTERN));
static URL_PASSWORD: LazyLock<Regex> = LazyLock::new(|| regex(URL_PASSWORD_PATTERN));
static ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| regex(ASSIGNMENT_PATTERN));
static TYPED_VALUE: LazyLock<Regex> = LazyLock::new(|| regex(TYPED_VALUE_PATTERN));
static AUTHORIZATION: LazyLock<Regex> = LazyLock::new(|| regex(AUTHORIZATION_PATTERN));
static REFERENCE: LazyLock<Regex> = LazyLock::new(|| regex(REFERENCE_PATTERN));
static URL_EXAMPLE: LazyLock<Regex> = LazyLock::new(|| regex(URL_EXAMPLE_PATTERN));

/// Identifies the credential patterns, so a walk under different detection rules reports its
/// eligibility rules as changed.
pub(super) fn rules_sha256() -> String {
    let names = FORMAT_RULES.iter().map(|(name, _)| *name);
    let patterns = FORMAT_RULES.iter().map(|(_, pattern)| *pattern);
    let table: Vec<&str> = names
        .chain(patterns)
        .chain(HEURISTIC_PATTERNS.iter().copied())
        .collect();
    crate::source::sha256_hex(table.join("\0").as_bytes())
}

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid credential pattern")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScanTarget {
    Source,
    CommitSubject,
}

const MAX_SUBJECT_BYTES: usize = 4096;
const MAX_ASSIGNMENT_BYTES: usize = 4096;

fn visit_hits(source: &str, target: ScanTarget, mut emit: impl FnMut(&'static str, Range<usize>)) {
    for index in FORMAT.matches(source).iter() {
        for span in FORMAT_SPANS[index].find_iter(source) {
            emit(FORMAT_RULES[index].0, span.range());
        }
    }
    for value in AWS_ACCESS_KEY.find_iter(source) {
        if value.as_str() != "AKIAIOSFODNN7EXAMPLE" {
            emit("aws-access-key-id", value.range());
        }
    }
    for capture in URL_PASSWORD.captures_iter(source) {
        let value = &capture[1];
        if !REFERENCE.is_match(value) && !URL_EXAMPLE.is_match(value) {
            emit("url-password", capture.get_match().range());
        }
    }
    for capture in ASSIGNMENT.captures_iter(source) {
        let start = capture.get_match().end();
        if let Some(value) =
            sensitive_assignment(&capture[1], &capture[2], &source[start..], target)
        {
            emit("keyword-assignment", start + value.start..start + value.end);
        }
    }
    for capture in AUTHORIZATION.captures_iter(source) {
        let value = capture.get(1).expect("authorization value capture");
        if mixed_characters(value.as_str()) {
            emit("bearer-token", value.range());
        }
    }
    for value in ENTROPY_CANDIDATE.find_iter(source) {
        if high_entropy(value.as_str().as_bytes()) {
            emit("high-entropy", value.range());
        }
    }
}

pub(super) fn rules_in(source: &str) -> Vec<&'static str> {
    let mut rules = Vec::new();
    visit_hits(source, ScanTarget::Source, |rule, _| {
        if !rules.contains(&rule) {
            rules.push(rule);
        }
    });
    rules
}

pub(super) fn redact_subject(subject: &str) -> String {
    if subject.len() > MAX_SUBJECT_BYTES {
        return "[REDACTED]".into();
    }
    let mut spans = Vec::new();
    visit_hits(subject, ScanTarget::CommitSubject, |_, range| {
        spans.push(range)
    });
    apply_spans(subject, spans)
}

fn apply_spans(subject: &str, mut spans: Vec<Range<usize>>) -> String {
    spans.sort_unstable_by_key(|range| range.start);
    let mut spans = spans.into_iter().peekable();
    let mut redacted = String::with_capacity(subject.len());
    let mut cursor = 0;
    while let Some(mut span) = spans.next() {
        while let Some(overlap) = spans.next_if(|next| next.start <= span.end) {
            span.end = span.end.max(overlap.end);
        }
        let Some(before) = subject.get(cursor..span.start) else {
            return "[REDACTED]".into();
        };
        if span.end < span.start || !subject.is_char_boundary(span.end) {
            return "[REDACTED]".into();
        }
        redacted.push_str(before);
        redacted.push_str("[REDACTED]");
        cursor = span.end;
    }
    redacted.push_str(&subject[cursor..]);
    redacted
}

fn sensitive_assignment(
    key: &str,
    separator: &str,
    input: &str,
    target: ScanTarget,
) -> Option<Range<usize>> {
    let input = &input[..input.floor_char_boundary(input.len().min(MAX_ASSIGNMENT_BYTES))];
    let value_input = trim_value_start(input, target);
    let leading = input.len() - value_input.len();
    let direct = assignment_value(key, separator, input, target);
    if separator != ":" {
        return direct;
    }
    let annotated = TYPED_VALUE.find(value_input).and_then(|matched| {
        let offset = leading + matched.end();
        let remainder = &input[offset..];
        if remainder.is_empty() || remainder.starts_with(['=', '>']) {
            return None;
        }
        assignment_value(key, "=", remainder, target)
            .map(|range| offset + range.start..offset + range.end)
    });

    // Either interpretation can contain a credential when the value resembles a type.
    match (direct, annotated) {
        (Some(direct), Some(annotated)) if target == ScanTarget::CommitSubject => {
            Some(direct.start.min(annotated.start)..direct.end.max(annotated.end))
        }
        (direct, annotated) => direct.or(annotated),
    }
}

fn trim_value_start(input: &str, target: ScanTarget) -> &str {
    input.trim_start_matches(|ch: char| {
        ch.is_whitespace() && (target == ScanTarget::CommitSubject || !matches!(ch, '\r' | '\n'))
    })
}

fn assignment_value(
    key: &str,
    separator: &str,
    input: &str,
    target: ScanTarget,
) -> Option<Range<usize>> {
    let value_input = trim_value_start(input, target);
    let leading = input.len() - value_input.len();
    let input = value_input;
    let quote = input
        .as_bytes()
        .first()
        .copied()
        .filter(|byte| matches!(byte, b'"' | b'\'' | b'`'));
    let start = leading + usize::from(quote.is_some());
    let value = match quote {
        Some(quote) => quoted_value(&input[1..], quote, target),
        None if target == ScanTarget::CommitSubject
            && key.to_ascii_lowercase().ends_with("passphrase") =>
        {
            input.trim_end()
        }
        None if target == ScanTarget::CommitSubject => {
            input.split_whitespace().next().unwrap_or_default()
        }
        None => input
            .split(|ch: char| ch.is_whitespace() || matches!(ch, '"' | '\'' | '`' | ',' | ';'))
            .next()
            .unwrap_or_default(),
    };
    let range = start..start + value.len();
    if value.is_empty() || REFERENCE.is_match(value) {
        return None;
    }
    if target == ScanTarget::CommitSubject {
        return Some(range);
    }

    if quote.is_some() {
        let mut parts = value.split_whitespace();
        let first = parts.next()?;
        let lower_key = key.to_ascii_lowercase();
        let clear_label = [
            "password", "passwd", "secret", "token", "apikey", "api_key", "api-key",
        ]
        .iter()
        .any(|label| lower_key.ends_with(label));
        let alphabetic_secret = clear_label
            && parts.clone().next().is_none()
            && first.len() >= 8
            && first.bytes().all(|b| b.is_ascii_alphabetic());
        return (!member_expression(value)
            && (alphabetic_secret
                || std::iter::once(first)
                    .chain(parts)
                    .any(|part| part.len() >= 8 && mixed_characters(part))))
        .then_some(range);
    }
    if value.len() < 8
        || !mixed_characters(value)
        || value.contains(['$', '<', '>', '{', '}', '(', ')', '[', ']'])
        || member_expression(value)
    {
        return None;
    }

    // A bare identifier in source is usually a type or variable reference.
    (!value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        || (separator == "="
            && key
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')))
    .then_some(range)
}

fn quoted_value(input: &str, quote: u8, target: ScanTarget) -> &str {
    let mut escaped = false;
    for (index, byte) in input.bytes().enumerate() {
        if (target == ScanTarget::Source && matches!(byte, b'\r' | b'\n'))
            || (!escaped && byte == quote)
        {
            return &input[..index];
        }
        escaped = !escaped && byte == b'\\';
    }
    input
}

fn mixed_characters(value: &str) -> bool {
    value.bytes().any(|byte| byte.is_ascii_alphabetic())
        && value.bytes().any(|byte| byte.is_ascii_digit())
}

fn member_expression(value: &str) -> bool {
    value.contains('.')
        && value.split('.').all(|part| {
            let mut bytes = part.bytes();
            bytes
                .next()
                .is_some_and(|byte| byte.is_ascii_alphabetic() || matches!(byte, b'_' | b'$'))
                && bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$'))
        })
}

fn high_entropy(value: &[u8]) -> bool {
    if value.len() <= 20 {
        return false;
    }
    let mut frequencies = [0_usize; 128];
    for &byte in value {
        debug_assert!(byte.is_ascii());
        frequencies[usize::from(byte)] += 1;
    }
    let entropy: f64 = frequencies
        .into_iter()
        .filter(|&count| count != 0)
        .map(|count| {
            let probability = count as f64 / value.len() as f64;
            -probability * probability.log2()
        })
        .sum();
    entropy > 4.5
}

pub(super) fn contains_credential_filename(path: &Path) -> bool {
    let Some(filename) = path.file_name() else {
        return false;
    };
    let name = filename.as_encoded_bytes().to_ascii_lowercase();
    let extension = path
        .extension()
        .map(|value| value.as_encoded_bytes().to_ascii_lowercase());
    matches!(
        name.as_slice(),
        b".env"
            | b".npmrc"
            | b".pypirc"
            | b".netrc"
            | b".git-credentials"
            | b".ssh"
            | b".aws"
            | b".kube"
            | b"credentials.json"
            | b"id_rsa"
            | b"id_dsa"
            | b"id_ecdsa"
            | b"id_ecdsa_sk"
            | b"id_ed25519"
            | b"id_ed25519_sk"
    ) || (name.starts_with(b".env.") && name != b".env.example")
        || (name.starts_with(b"service-account") && name.ends_with(b".json"))
        || matches!(
            extension.as_deref(),
            Some(b"pem" | b"key" | b"p12" | b"pfx" | b"jks" | b"keystore")
        )
        || path.ends_with(".docker/config.json")
        || path.ends_with(".aws/credentials")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_rule_ids_once_and_does_not_apply_source_markers() {
        let private_key = ["-----BEGIN", "OPENSSH PRIVATE", "KEY-----"].join(" ");
        let github = [String::from("ghp_"), "1aB2".repeat(9)].concat();
        let source = format!(
            "{private_key}\n// allow-secret github-token\n{github} // allow-secret github-token\n{github}"
        );
        assert_eq!(rules_in(&source), ["github-token", "private-key"]);
    }

    #[test]
    fn identifies_sensitive_assignments_urls_and_high_entropy_fields() {
        let source = [
            "API_TOKEN = a1fixture",
            r#"password: "test8-value: additional text""#,
            "redis://demo:fixture8pass@localhost/db",
            concat!("opaque = ", "qW4rT9uI3o", "pAsD5FgH7JkL", "_zX2cV6bNm"),
        ]
        .join("\n");
        assert_eq!(
            rules_in(&source),
            ["url-password", "keyword-assignment", "high-entropy"]
        );
    }

    #[test]
    fn permits_examples_references_and_prose() {
        let source = [
            "aws_key = AKIAIOSFODNN7EXAMPLE",
            "DATABASE_URL=postgres://localhost/dev",
            "redis://:${CACHE_PASSWORD}@cache",
            r#"password = "${TOKEN_V2}""#,
            r#"password = "Password must be 8+ characters""#,
            "const api_key = getTokenV2",
            "const token = settings.bearerTokenV2",
        ]
        .join("\n");
        assert!(rules_in(&source).is_empty());
    }

    #[test]
    fn redacts_overlapping_hits_and_preserves_unicode_and_context() {
        let value = ["ghp_", "1aB2".repeat(9).as_str()].concat();
        let subject = format!("café API_TOKEN=\"{value}\"; see runbook");
        assert_eq!(
            redact_subject(&subject),
            "café API_TOKEN=\"[REDACTED]\"; see runbook"
        );
        assert_eq!(redact_subject("fix: keep notes"), "fix: keep notes");
    }

    #[test]
    fn recognizes_typed_and_alphabetic_labeled_values() {
        assert_eq!(
            rules_in(r#"const API_TOKEN: &str = "syntheticCredential";"#),
            ["keyword-assignment"]
        );
        assert_eq!(
            rules_in(r#"let password = "syntheticfixture";"#),
            ["keyword-assignment"]
        );
    }

    #[test]
    fn commit_redaction_handles_prose_labels_and_preserves_references() {
        let subject = ["rotate password=", "sample1", ";part2", " before release"].concat();
        assert_eq!(
            redact_subject(&subject),
            "rotate password=[REDACTED] before release"
        );
        assert_eq!(
            redact_subject("use token=${TOKEN_V2}"),
            "use token=${TOKEN_V2}"
        );
    }

    #[test]
    fn preserves_padding_as_part_of_the_value() {
        let value = ["fixture", "8Value", "=="].concat();
        let subject = format!("set password: {value}");
        assert_eq!(redact_subject(&subject), "set password: [REDACTED]");
        assert_eq!(rules_in(&subject), ["keyword-assignment"]);
        let single_padding = format!(
            "set password: {} before release",
            value.trim_end_matches('=').to_owned() + "="
        );
        assert!(!redact_subject(&single_padding).contains(value.trim_end_matches('=')));
        assert_eq!(rules_in(&single_padding), ["keyword-assignment"]);
    }

    #[test]
    fn redaction_offsets_account_for_unicode_whitespace() {
        let value = ["fixture", "8Value", "€"].concat();
        let subject = format!("set password:\u{a0}{value}");
        assert_eq!(redact_subject(&subject), "set password:\u{a0}[REDACTED]");
        let annotated = format!("set password: &str =\u{a0}\"{value}\"; done");
        let redacted = redact_subject(&annotated);
        assert!(!redacted.contains(&value));
        assert!(redacted.ends_with("; done"));
    }

    #[test]
    fn subject_redaction_fails_closed_for_invalid_spans_and_overlong_input() {
        for span in [1..2, 0..5] {
            assert_eq!(apply_spans("é", vec![span]), "[REDACTED]");
        }
        let at_limit = "a".repeat(MAX_SUBJECT_BYTES);
        assert_eq!(redact_subject(&at_limit), at_limit);
        assert_eq!(redact_subject(&(at_limit + "b")), "[REDACTED]");
    }

    #[test]
    fn embedded_carriage_return_does_not_end_a_quoted_subject_value() {
        let subject = "password=\"fixture8\rtail\"; kept";
        assert_eq!(redact_subject(subject), "password=\"[REDACTED]\"; kept");
    }

    #[test]
    fn recognizes_sensitive_basenames_but_permits_example_env_files() {
        for path in [
            "deploy/.env.local",
            "deploy/.env.\nlocal",
            "certs/café.PEM",
            "id_ed25519",
            "auth/.npmrc",
            ".docker/config.json",
            "infra/service-account-dev.json",
        ] {
            assert!(contains_credential_filename(Path::new(path)));
        }
        for path in [".env.example", "docs/env.rs", "id_ed25519.pub"] {
            assert!(!contains_credential_filename(Path::new(path)));
        }
    }
}
