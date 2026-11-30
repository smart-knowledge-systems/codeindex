use std::path::Path;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum SourceKind {
    Rust,
    Text,
}

impl SourceKind {
    pub(super) fn for_path(path: &Path) -> Option<Self> {
        let Some(extension) = path.extension() else {
            let name = path.file_name()?.as_encoded_bytes();
            return (!name.starts_with(b".")).then_some(Self::Text);
        };
        match extension.to_str()?.to_ascii_lowercase().as_str() {
            "rs" => Some(Self::Rust),
            "ts" | "tsx" | "js" | "jsx" | "py" | "go" | "java" | "c" | "cpp" | "cc" | "cxx"
            | "hpp" | "hxx" | "h" | "cs" | "kt" | "kts" | "swift" | "rb" | "php" | "lua"
            | "scala" | "sc" | "zig" | "ex" | "exs" | "md" | "mdx" => Some(Self::Text),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_legacy_source_and_prose_suffixes_and_extensionless_files() {
        for name in [
            "input.ts",
            "input.tsx",
            "input.js",
            "input.jsx",
            "input.PY",
            "input.go",
            "input.java",
            "input.c",
            "input.cpp",
            "input.cc",
            "input.cxx",
            "input.hpp",
            "input.hxx",
            "input.h",
            "input.cs",
            "input.kt",
            "input.kts",
            "input.swift",
            "input.rb",
            "input.php",
            "input.lua",
            "input.scala",
            "input.sc",
            "input.zig",
            "input.ex",
            "input.exs",
            "input.md",
            "input.MDX",
            "Makefile",
            "Dockerfile",
        ] {
            assert_eq!(
                SourceKind::for_path(Path::new(name)),
                Some(SourceKind::Text),
                "{name}"
            );
        }
        for name in ["input.rs", "input.RS"] {
            assert_eq!(
                SourceKind::for_path(Path::new(name)),
                Some(SourceKind::Rust),
                "{name}"
            );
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
