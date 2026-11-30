use std::path::Path;

/// Lowercase hexadecimal SHA-256 of `bytes`.
pub(super) fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SourceKind {
    C,
    Cpp,
    Csharp,
    Elixir,
    Go,
    Java,
    Javascript,
    Kotlin,
    Lua,
    Markdown,
    Php,
    Python,
    Ruby,
    Rust,
    Scala,
    Swift,
    Tsx,
    Typescript,
    Zig,
    Text,
}

impl SourceKind {
    pub(super) fn for_path(path: &Path) -> Option<Self> {
        let Some(extension) = path.extension() else {
            let name = path.file_name()?.as_encoded_bytes();
            return (!name.starts_with(b".")).then_some(Self::Text);
        };
        match extension.to_str()?.to_ascii_lowercase().as_str() {
            "c" | "h" => Some(Self::C),
            "cpp" | "cc" | "cxx" | "hpp" | "hxx" => Some(Self::Cpp),
            "cs" => Some(Self::Csharp),
            "ex" | "exs" => Some(Self::Elixir),
            "go" => Some(Self::Go),
            "java" => Some(Self::Java),
            "js" | "jsx" => Some(Self::Javascript),
            "kt" | "kts" => Some(Self::Kotlin),
            "lua" => Some(Self::Lua),
            "php" => Some(Self::Php),
            "py" => Some(Self::Python),
            "rb" => Some(Self::Ruby),
            "rs" => Some(Self::Rust),
            "scala" | "sc" => Some(Self::Scala),
            "swift" => Some(Self::Swift),
            "tsx" => Some(Self::Tsx),
            "ts" => Some(Self::Typescript),
            "zig" => Some(Self::Zig),
            "md" | "mdx" => Some(Self::Markdown),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_legacy_source_and_prose_suffixes_and_extensionless_files() {
        for (names, kind) in [
            (&["input.c", "input.h"][..], SourceKind::C),
            (
                &[
                    "input.cpp",
                    "input.cc",
                    "input.cxx",
                    "input.hpp",
                    "input.hxx",
                ],
                SourceKind::Cpp,
            ),
            (&["input.cs"], SourceKind::Csharp),
            (&["input.ex", "input.exs"], SourceKind::Elixir),
            (&["input.go"], SourceKind::Go),
            (&["input.java"], SourceKind::Java),
            (&["input.js", "input.jsx"], SourceKind::Javascript),
            (&["input.kt", "input.kts"], SourceKind::Kotlin),
            (&["input.lua"], SourceKind::Lua),
            (&["input.php"], SourceKind::Php),
            (&["input.PY"], SourceKind::Python),
            (&["input.rb"], SourceKind::Ruby),
            (&["input.rs", "input.RS"], SourceKind::Rust),
            (&["input.scala", "input.sc"], SourceKind::Scala),
            (&["input.swift"], SourceKind::Swift),
            (&["input.tsx"], SourceKind::Tsx),
            (&["input.ts"], SourceKind::Typescript),
            (&["input.zig"], SourceKind::Zig),
            (&["Makefile", "Dockerfile"], SourceKind::Text),
            (&["input.md", "input.MDX"], SourceKind::Markdown),
        ] {
            for name in names {
                assert_eq!(SourceKind::for_path(Path::new(name)), Some(kind), "{name}");
            }
        }
        for name in [
            ".gitignore",
            ".indexignore",
            "input.txt",
            "image.png",
            "source.rs.",
            "Cargo.lock",
        ] {
            assert_eq!(SourceKind::for_path(Path::new(name)), None, "{name}");
        }
    }
}
