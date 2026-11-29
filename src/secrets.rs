use std::{path::Path, sync::LazyLock};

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
static AWS_ACCESS_KEY: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\b(?:A3T[A-Z0-9]|AKIA|ASIA|ABIA|ACCA)[A-Z2-7]{16}\b"));
static URL_PASSWORD: LazyLock<Regex> =
    LazyLock::new(|| regex(r#"(?i)\b[a-z][a-z0-9+.-]*://[^\s:/@"'`]*:([^\s/@"'`]+)@[^\s/"'`]+"#));
static ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r#"(?i)\b([a-z0-9_-]*(?:api[_-]?key|access[_-]?token|auth[_-]?token|client[_-]?secret|credential|passw(?:or)?d|secret|token))["']?[ \t]*([:=])[ \t]*"#,
    )
});
static AUTHORIZATION: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i)\b(?:Bearer|Basic)[ \t]+([A-Za-z0-9._~+/-]{16,}=*)"));
static REFERENCE: LazyLock<Regex> =
    LazyLock::new(|| regex(r"^(?:\$[A-Za-z_]\w*|\$\{[\w.$]+\}|<[^<>]+>|\{\{[^{}]+\}\})$"));
static URL_EXAMPLE: LazyLock<Regex> =
    LazyLock::new(|| regex(r"(?i)^(?:password|passwd|pass|pwd|secret|changeme|example|x+|\*+)$"));

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid credential pattern")
}

pub(super) fn rules_in(source: &str) -> Vec<&'static str> {
    let mut rules: Vec<_> = FORMAT
        .matches(source)
        .iter()
        .map(|index| FORMAT_RULES[index].0)
        .collect();
    if AWS_ACCESS_KEY
        .find_iter(source)
        .any(|value| value.as_str() != "AKIAIOSFODNN7EXAMPLE")
    {
        rules.push("aws-access-key-id");
    }
    if URL_PASSWORD.captures_iter(source).any(|capture| {
        let value = &capture[1];
        !REFERENCE.is_match(value) && !URL_EXAMPLE.is_match(value)
    }) {
        rules.push("url-password");
    }
    if ASSIGNMENT.captures_iter(source).any(|capture| {
        let Some(prefix) = capture.get(0) else {
            return false;
        };
        assignment_looks_sensitive(&capture[1], &capture[2], &source[prefix.end()..])
    }) {
        rules.push("keyword-assignment");
    }
    if AUTHORIZATION
        .captures_iter(source)
        .any(|capture| mixed_characters(&capture[1]))
    {
        rules.push("bearer-token");
    }
    if source
        .as_bytes()
        .split(|&byte| !is_base64(byte))
        .any(high_entropy)
    {
        rules.push("high-entropy");
    }
    rules
}

fn assignment_looks_sensitive(key: &str, separator: &str, input: &str) -> bool {
    if let Some(&quote @ (b'"' | b'\'' | b'`')) = input.as_bytes().first() {
        let value = quoted_value(&input[1..], quote);
        return !REFERENCE.is_match(value)
            && !member_expression(value)
            && value
                .split_whitespace()
                .any(|part| part.len() >= 8 && mixed_characters(part));
    }

    let value = input
        .split(|ch: char| ch.is_whitespace() || matches!(ch, '"' | '\'' | '`' | ',' | ';'))
        .next()
        .unwrap_or_default();
    if value.len() < 8
        || !mixed_characters(value)
        || value.contains(['$', '<', '>', '{', '}', '(', ')', '[', ']'])
        || member_expression(value)
    {
        return false;
    }

    // Bare identifiers in source are frequently type names or variable references.
    !value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        || (separator == "="
            && key
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'))
}

fn quoted_value(input: &str, quote: u8) -> &str {
    let mut escaped = false;
    for (index, byte) in input.bytes().enumerate() {
        if matches!(byte, b'\r' | b'\n') || (!escaped && byte == quote) {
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

fn is_base64(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=' | b'-' | b'_')
}

fn high_entropy(value: &[u8]) -> bool {
    if value.len() <= 20 {
        return false;
    }
    let mut frequencies = [0_usize; 128];
    for &byte in value {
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
