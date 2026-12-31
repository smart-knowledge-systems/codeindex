//! Type-checked references to a TypeScript or JavaScript declaration, answered by the language
//! server of the TypeScript compiler, `tsc --lsp`. Nothing is read from or written to an index.

use std::{
    collections::BTreeMap,
    error::Error,
    fmt, fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

use ignore::WalkBuilder;
use serde::Serialize;
use serde_json::{Value, json};
use tree_sitter::{Language, Node, Parser};

pub(crate) const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 500;
const MAX_TEXT_CHARS: usize = 200;
/// Most mentioning files opened, so a common name cannot load an unbounded amount of source.
const MAX_OPENED_FILES: usize = 1000;
/// Bounds one answer, including the server's first load of a large project.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(120);
const EXIT_TIMEOUT: Duration = Duration::from_secs(5);
/// Refuses a length header that would make one message exhaust memory.
const MAX_MESSAGE_BYTES: usize = 64 << 20;

/// Node kinds whose `name` field declares a symbol. Other nodes also have a `name` field, such as
/// a qualified type at a use site.
const DECLARATION_KINDS: &[&str] = &[
    "abstract_class_declaration",
    "abstract_method_signature",
    "class_declaration",
    "enum_declaration",
    "function_declaration",
    "function_signature",
    "generator_function_declaration",
    "interface_declaration",
    "method_definition",
    "method_signature",
    "property_signature",
    "public_field_definition",
    "type_alias_declaration",
    "variable_declarator",
];

#[derive(Debug)]
pub(crate) struct ReferenceError(String);

impl fmt::Display for ReferenceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl Error for ReferenceError {}

fn fail<T>(message: impl Into<String>) -> Result<T, ReferenceError> {
    Err(ReferenceError(message.into()))
}

pub(crate) struct Request<'a> {
    /// The project directory. Result paths are relative to it.
    pub(crate) root: &'a Path,
    /// The declaring file, relative to `root` or absolute.
    pub(crate) file: &'a Path,
    pub(crate) symbol: &'a str,
    /// Keep only the declaration on this one-based line.
    pub(crate) line: Option<usize>,
    pub(crate) limit: usize,
    /// The TypeScript compiler to run instead of the one found for the file.
    pub(crate) tsc: Option<&'a Path>,
}

/// A one-based line and a zero-based UTF-16 column, the unit the language server counts in.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Position {
    line: usize,
    column: usize,
}

#[derive(Debug, Serialize)]
pub(crate) struct Declaration {
    path: String,
    line: usize,
}

#[derive(Debug, Serialize)]
pub(crate) struct Reference {
    path: String,
    line: usize,
    column: usize,
    /// The declaration this refers to, when the file declares the name more than once.
    declaration_line: usize,
    text: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct Report {
    symbol: String,
    declarations: Vec<Declaration>,
    references: Vec<Reference>,
    total: usize,
    truncated: bool,
    /// Files mentioning the symbol that were not opened, so uses in their projects may be missing.
    unsearched_files: usize,
}

pub(crate) fn find(request: &Request<'_>) -> Result<Report, Box<dyn Error>> {
    if !(1..=MAX_LIMIT).contains(&request.limit) {
        return Err(ReferenceError(format!("limit must be from 1 to {MAX_LIMIT}")).into());
    }
    let root = fs::canonicalize(request.root)?;
    let file = fs::canonicalize(root.join(request.file))
        .map_err(|error| ReferenceError(format!("{}: {error}", request.file.display())))?;
    if !file.starts_with(&root) {
        return Err(ReferenceError("the file is outside the project directory".into()).into());
    }
    let (grammar, language_id) = language(&file)?;
    let source = fs::read_to_string(&file)?;
    let mut positions = declarations(&source, &grammar, request.symbol)?;
    positions.retain(|position| request.line.is_none_or(|line| line == position.line));
    if positions.is_empty() {
        return Err(ReferenceError(format!(
            "no declaration of '{}' in {}{}",
            request.symbol,
            relative(&root, &file),
            request
                .line
                .map(|line| format!(" on line {line}"))
                .unwrap_or_default()
        ))
        .into());
    }

    let tsc = match request.tsc {
        Some(tsc) => tsc.to_owned(),
        None => locate_tsc(&file)?,
    };
    let uri = file_uri(&file)?;
    let mentions = mentioning_files(&root, request.symbol, &file);
    let mut server = Server::start(&tsc, &root)?;
    server.open(&uri, language_id, &source)?;
    // The server only searches projects it has loaded, and loads a file's project on open.
    for path in mentions.iter().take(MAX_OPENED_FILES) {
        if let (Ok((_, language_id)), Ok(text)) = (language(path), fs::read_to_string(path)) {
            server.open(&file_uri(path)?, language_id, &text)?;
        }
    }

    // Keyed so a use reached from two overload signatures is listed once, in file order.
    let mut found: BTreeMap<(PathBuf, usize, usize), usize> = BTreeMap::new();
    for position in &positions {
        let result = server.request(
            "textDocument/references",
            json!({
                "textDocument": {"uri": uri},
                "position": {"line": position.line - 1, "character": position.column},
                "context": {"includeDeclaration": false},
            }),
        )?;
        for location in result.as_array().into_iter().flatten() {
            found.entry(location_of(location)?).or_insert(position.line);
        }
    }
    server.stop();

    let total = found.len();
    let mut contents: BTreeMap<PathBuf, String> = BTreeMap::new();
    let references = found
        .into_iter()
        .take(request.limit)
        .map(|((path, line, column), declaration_line)| {
            let content = contents
                .entry(path.clone())
                .or_insert_with(|| fs::read_to_string(&path).unwrap_or_default());
            Reference {
                text: excerpt(content, line),
                path: relative(&root, &path),
                line,
                column: column + 1,
                declaration_line,
            }
        })
        .collect::<Vec<_>>();
    let path = relative(&root, &file);
    Ok(Report {
        symbol: request.symbol.to_owned(),
        declarations: positions
            .iter()
            .map(|position| Declaration {
                path: path.clone(),
                line: position.line,
            })
            .collect(),
        truncated: total > references.len(),
        references,
        total,
        unsearched_files: mentions.len().saturating_sub(MAX_OPENED_FILES),
    })
}

/// The other source files that name `symbol`, skipping ignored files and `node_modules`.
fn mentioning_files(root: &Path, symbol: &str, declaring: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = WalkBuilder::new(root)
        .require_git(false)
        .filter_entry(|entry| entry.file_name() != "node_modules")
        .build()
        .filter_map(Result::ok)
        .map(ignore::DirEntry::into_path)
        .filter(|path| path != declaring && language(path).is_ok())
        .filter(|path| fs::read_to_string(path).is_ok_and(|text| mentions(&text, symbol)))
        .collect();
    files.sort();
    files
}

/// Whether `text` holds `symbol` as a whole identifier.
fn mentions(text: &str, symbol: &str) -> bool {
    let identifier = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    text.match_indices(symbol).any(|(start, found)| {
        !text[..start].ends_with(identifier) && !text[start + found.len()..].starts_with(identifier)
    })
}

fn language(file: &Path) -> Result<(Language, &'static str), ReferenceError> {
    let extension = file
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default();
    Ok(match extension {
        "ts" | "mts" | "cts" => (
            tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            "typescript",
        ),
        "tsx" => (
            tree_sitter_typescript::LANGUAGE_TSX.into(),
            "typescriptreact",
        ),
        "js" | "mjs" | "cjs" => (tree_sitter_javascript::LANGUAGE.into(), "javascript"),
        "jsx" => (tree_sitter_javascript::LANGUAGE.into(), "javascriptreact"),
        _ => return fail("references needs a TypeScript or JavaScript file"),
    })
}

/// Where `source` declares `symbol`, in file order.
fn declarations(
    source: &str,
    language: &Language,
    symbol: &str,
) -> Result<Vec<Position>, ReferenceError> {
    let mut parser = Parser::new();
    parser
        .set_language(language)
        .map_err(|error| ReferenceError(error.to_string()))?;
    let Some(tree) = parser.parse(source, None) else {
        return fail("the file could not be parsed");
    };
    let mut positions = Vec::new();
    let mut pending: Vec<Node<'_>> = vec![tree.root_node()];
    while let Some(node) = pending.pop() {
        if DECLARATION_KINDS.contains(&node.kind())
            && let Some(name) = node.child_by_field_name("name")
            && source.get(name.byte_range()) == Some(symbol)
        {
            let start = name.start_position();
            let line_start = name.start_byte() - start.column;
            positions.push(Position {
                line: start.row + 1,
                column: source[line_start..name.start_byte()].encode_utf16().count(),
            });
        }
        let mut cursor = node.walk();
        pending.extend(node.children(&mut cursor));
    }
    positions.sort_by_key(|position| (position.line, position.column));
    Ok(positions)
}

/// The nearest `node_modules/.bin/tsc` above the file, so a project is checked by its own
/// compiler, then the one on `PATH`.
fn locate_tsc(file: &Path) -> Result<PathBuf, ReferenceError> {
    let name = if cfg!(windows) { "tsc.cmd" } else { "tsc" };
    file.ancestors()
        .skip(1)
        .map(|directory| directory.join("node_modules/.bin").join(name))
        .chain(
            std::env::var_os("PATH")
                .iter()
                .flat_map(std::env::split_paths)
                .map(|directory| directory.join(name)),
        )
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| {
            ReferenceError(
                "no TypeScript compiler found; install TypeScript 7 or later, or pass --tsc".into(),
            )
        })
}

fn file_uri(path: &Path) -> Result<String, ReferenceError> {
    let Some(path) = path.to_str() else {
        return fail("the path is not UTF-8");
    };
    let mut uri = String::from("file://");
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    Ok(uri)
}

fn uri_path(uri: &str) -> Option<PathBuf> {
    let encoded = uri.strip_prefix("file://")?.as_bytes();
    let mut bytes = Vec::with_capacity(encoded.len());
    let mut index = 0;
    while index < encoded.len() {
        let escaped = (encoded[index] == b'%')
            .then(|| encoded.get(index + 1..index + 3))
            .flatten()
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match escaped {
            Some(byte) => {
                bytes.push(byte);
                index += 3;
            }
            None => {
                bytes.push(encoded[index]);
                index += 1;
            }
        }
    }
    String::from_utf8(bytes).ok().map(PathBuf::from)
}

/// The path, one-based line and zero-based column of a `Location`.
fn location_of(location: &Value) -> Result<(PathBuf, usize, usize), ReferenceError> {
    let start = &location["range"]["start"];
    let number = |value: &Value| {
        value
            .as_u64()
            .and_then(|number| usize::try_from(number).ok())
    };
    match (
        location["uri"].as_str().and_then(uri_path),
        number(&start["line"]),
        number(&start["character"]),
    ) {
        (Some(path), Some(line), Some(column)) => Ok((path, line + 1, column)),
        _ => fail("the language server returned an unreadable location"),
    }
}

fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

fn excerpt(content: &str, line: usize) -> String {
    content
        .lines()
        .nth(line - 1)
        .unwrap_or_default()
        .trim()
        .chars()
        .take(MAX_TEXT_CHARS)
        .collect()
}

fn read_message(reader: &mut impl BufRead) -> Option<Value> {
    let mut length = None;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).ok()? == 0 {
            return None;
        }
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse::<usize>().ok();
        }
    }
    let length = length.filter(|length| *length <= MAX_MESSAGE_BYTES)?;
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    serde_json::from_slice(&body).ok()
}

/// One language server process, killed when dropped.
struct Server {
    child: Child,
    input: Option<ChildStdin>,
    messages: Receiver<Value>,
    last_id: u64,
}

impl Server {
    fn start(tsc: &Path, root: &Path) -> Result<Self, ReferenceError> {
        let mut child = Command::new(tsc)
            .args(["--lsp", "--stdio"])
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| ReferenceError(format!("cannot run {}: {error}", tsc.display())))?;
        let input = child.stdin.take();
        let output = child.stdout.take();
        let (sender, messages) = mpsc::channel();
        let mut server = Self {
            child,
            input,
            messages,
            last_id: 0,
        };
        let Some(output) = output else {
            return fail("the language server has no output");
        };
        thread::spawn(move || {
            let mut reader = BufReader::new(output);
            while let Some(message) = read_message(&mut reader) {
                if sender.send(message).is_err() {
                    break;
                }
            }
        });
        server
            .request(
                "initialize",
                json!({"processId": null, "rootUri": file_uri(root)?, "capabilities": {}}),
            )
            .map_err(|error| {
                ReferenceError(format!(
                    "{error}; {} must be TypeScript 7 or later",
                    tsc.display()
                ))
            })?;
        server.notify("initialized", json!({}))?;
        Ok(server)
    }

    fn send(&mut self, message: &Value) -> Result<(), ReferenceError> {
        let body = message.to_string();
        let Some(input) = self.input.as_mut() else {
            return fail("the language server is closed");
        };
        write!(input, "Content-Length: {}\r\n\r\n{body}", body.len())
            .and_then(|()| input.flush())
            .map_err(|error| ReferenceError(format!("the language server stopped: {error}")))
    }

    fn open(&mut self, uri: &str, language_id: &str, text: &str) -> Result<(), ReferenceError> {
        self.notify(
            "textDocument/didOpen",
            json!({"textDocument": {
                "uri": uri, "languageId": language_id, "version": 1, "text": text,
            }}),
        )
    }

    fn notify(&mut self, method: &str, params: Value) -> Result<(), ReferenceError> {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}))
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value, ReferenceError> {
        self.last_id += 1;
        let id = self.last_id;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        let deadline = Instant::now() + RESPONSE_TIMEOUT;
        loop {
            let message = self
                .messages
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .map_err(|_| {
                    ReferenceError(format!("the language server did not answer {method}"))
                })?;
            match (
                message.get("method").and_then(Value::as_str),
                message.get("id"),
            ) {
                (Some(asked), Some(asked_id)) => {
                    // The server waits on its own requests, and needs one item per setting.
                    let result = if asked == "workspace/configuration" {
                        let items = message["params"]["items"].as_array().map_or(0, Vec::len);
                        Value::Array(vec![Value::Null; items])
                    } else {
                        Value::Null
                    };
                    let reply = json!({"jsonrpc": "2.0", "id": asked_id, "result": result});
                    self.send(&reply)?;
                }
                (None, Some(answered)) if answered.as_u64() == Some(id) => {
                    return match message.get("error") {
                        Some(error) => fail(format!(
                            "the language server rejected {method}: {}",
                            error["message"].as_str().unwrap_or("unknown error")
                        )),
                        None => Ok(message["result"].clone()),
                    };
                }
                _ => {}
            }
        }
    }

    /// Asks the server to exit and closes its input, which also ends a server behind a launcher
    /// script that killing the launcher would leave running.
    fn stop(mut self) {
        let _ = self.request("shutdown", Value::Null);
        let _ = self.notify("exit", Value::Null);
        self.input = None;
        let deadline = Instant::now() + EXIT_TIMEOUT;
        while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.input = None;
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declarations_find_names_in_utf16_columns_and_skip_uses() {
        let source = "import { save } from './a';\n/* é😀 */ function save() {}\nclass Store { save() { save(); } }\nlet x: ns.save;\n";
        let language = tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into();

        let found = declarations(source, &language, "save").unwrap();

        assert_eq!(
            found,
            [
                Position {
                    line: 2,
                    column: 19
                },
                Position {
                    line: 3,
                    column: 14
                },
            ]
        );
    }

    #[test]
    fn mentions_match_whole_identifiers_only() {
        assert!(mentions("store.save(x)", "save"));
        assert!(!mentions("autosave(); saved; $save; save_all", "save"));
    }

    #[test]
    fn file_uris_round_trip_reserved_characters() {
        let path = Path::new("/tmp/a b/#é%.ts");

        let uri = file_uri(path).unwrap();

        assert_eq!(uri, "file:///tmp/a%20b/%23%C3%A9%25.ts");
        assert_eq!(uri_path(&uri).unwrap(), path);
    }
}
