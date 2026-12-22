//! Lossless patching for local client configuration files.
//!
//! JSON and JSONC documents are parsed with byte ranges so edits only replace
//! the targeted member while preserving every unrelated byte, including
//! comments and whitespace. TOML documents are edited in place with
//! `toml_edit`, which preserves the formatting of untouched items.

use serde_json::{Map, Number, Value};
use std::collections::BTreeSet;
use std::io;
use toml_edit::{Array as TomlArray, DocumentMut, InlineTable, Item, Table, Value as TomlValue};

const MAX_JSON_DEPTH: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfigFormat {
    Json,
    Jsonc,
    Toml,
}

impl ConfigFormat {
    fn parse(format: &str) -> io::Result<Self> {
        match format.to_ascii_lowercase().as_str() {
            "json" => Ok(Self::Json),
            "jsonc" => Ok(Self::Jsonc),
            "toml" => Ok(Self::Toml),
            _ => Err(invalid_input(format!(
                "unsupported config format `{format}` (expected json, jsonc or toml)"
            ))),
        }
    }

    fn is_jsonc(self) -> bool {
        matches!(self, Self::Jsonc)
    }
}

fn invalid_data(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

fn invalid_input(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

fn section_path(section: &str) -> io::Result<Vec<&str>> {
    if section.is_empty() {
        return Err(invalid_input("section must not be empty"));
    }
    let path: Vec<&str> = section.split('.').collect();
    if path.iter().any(|segment| segment.is_empty()) {
        return Err(invalid_input(
            "section must not contain an empty path segment",
        ));
    }
    Ok(path)
}

fn validate_key(key: &str) -> io::Result<()> {
    if key.is_empty() {
        Err(invalid_input("key must not be empty"))
    } else {
        Ok(())
    }
}

/// Read the value stored at `section`/`key` without discarding extra fields.
///
/// An empty document is treated as a missing file and returns `Ok(None)`.
/// Duplicate keys and malformed configuration are reported as errors.
pub fn entry(
    format: &str,
    text: &str,
    section: &str,
    key: &str,
) -> io::Result<Option<serde_json::Value>> {
    let format = ConfigFormat::parse(format)?;
    let path = section_path(section)?;
    validate_key(key)?;
    match format {
        ConfigFormat::Json | ConfigFormat::Jsonc => json_entry(text, &path, key, format.is_jsonc()),
        ConfigFormat::Toml => toml_entry(text, &path, key),
    }
}

/// Set or remove `section`/`key` while preserving unrelated configuration.
///
/// Passing `None` removes the key. An empty document is treated as a missing
/// file, so removing from it returns an empty string unchanged.
pub fn edit(
    format: &str,
    text: &str,
    section: &str,
    key: &str,
    value: Option<&serde_json::Value>,
) -> io::Result<String> {
    let format = ConfigFormat::parse(format)?;
    let path = section_path(section)?;
    validate_key(key)?;
    match format {
        ConfigFormat::Json | ConfigFormat::Jsonc => {
            json_edit(text, &path, key, value, format.is_jsonc())
        }
        ConfigFormat::Toml => toml_edit_config(text, &path, key, value),
    }
}

/// Read the single JSON array element at `path` matching `matches`.
///
/// A missing document or array returns `Ok(None)`. More than one matching
/// element is rejected as ambiguous.
pub fn array_entry(
    format: &str,
    text: &str,
    path: &str,
    matches: &dyn Fn(&Value) -> bool,
) -> io::Result<Option<Value>> {
    let jsonc = json_format(format)?;
    let path = section_path(path)?;
    if text.is_empty() {
        return Ok(None);
    }
    let root = parse_json_root(text, jsonc)?;
    let Some(array) = json_array_node(&root, &path)? else {
        return Ok(None);
    };
    let JsonKind::Array(items) = &array.kind else {
        unreachable!()
    };
    let index = find_array_match(items, matches)?;
    Ok(index.map(|index| json_node_to_value(&items[index].value)))
}

/// Report whether a JSON array already exists at `path`.
pub fn array_present(format: &str, text: &str, path: &str) -> io::Result<bool> {
    let jsonc = json_format(format)?;
    let path = section_path(path)?;
    if text.is_empty() {
        return Ok(false);
    }
    let root = parse_json_root(text, jsonc)?;
    Ok(json_array_node(&root, &path)?.is_some())
}

/// Append one element to the JSON array at `path`, creating missing parents.
///
/// Existing elements keep their bytes and order, and the new element goes last.
pub fn array_append(format: &str, text: &str, path: &str, value: &Value) -> io::Result<String> {
    let jsonc = json_format(format)?;
    let path = section_path(path)?;
    if text.is_empty() {
        let document = build_json_path_value(&path, &Value::Array(vec![value.clone()]));
        let mut output = String::new();
        write_json_pretty(&document, "", "  ", &mut output);
        output.push('\n');
        return Ok(output);
    }
    let root = parse_json_root(text, jsonc)?;
    let mut current = &root;
    for (index, segment) in path.iter().enumerate() {
        let JsonKind::Object(members) = &current.kind else {
            let prefix = path[..index].join(".");
            if prefix.is_empty() {
                return Err(invalid_data("JSON config root must be an object"));
            }
            return Err(invalid_data(format!(
                "JSON section `{prefix}` is not an object"
            )));
        };
        match members
            .iter()
            .find(|member| member.key.as_str() == *segment)
        {
            Some(member) => {
                if index + 1 == path.len() {
                    return json_array_append_node(text, &member.value, value);
                }
                current = &member.value;
            }
            None => {
                let leaf = Value::Array(vec![value.clone()]);
                let nested = build_json_path_value(&path[index + 1..], &leaf);
                return json_insert_member(text, current, segment, &nested);
            }
        }
    }
    Err(invalid_data("JSON section path is empty"))
}

/// Replace the single JSON array element at `path` matching `matches`.
pub fn array_replace(
    format: &str,
    text: &str,
    path: &str,
    matches: &dyn Fn(&Value) -> bool,
    value: &Value,
) -> io::Result<String> {
    let jsonc = json_format(format)?;
    let path = section_path(path)?;
    if text.is_empty() {
        return Err(invalid_input(
            "cannot replace an element in an empty document",
        ));
    }
    let root = parse_json_root(text, jsonc)?;
    let Some(array) = json_array_node(&root, &path)? else {
        return Err(invalid_input(format!(
            "JSON array `{}` is missing",
            path.join(".")
        )));
    };
    let JsonKind::Array(items) = &array.kind else {
        unreachable!()
    };
    let Some(index) = find_array_match(items, matches)? else {
        return Err(invalid_input(format!(
            "JSON array `{}` has no matching element",
            path.join(".")
        )));
    };
    let item = &items[index];
    if &json_node_to_value(&item.value) == value {
        return Ok(text.to_owned());
    }
    let multiline = text[item.value.start..item.value.end].contains('\n');
    let indent = line_indent_at(text, item.value.start);
    let rendered = render_json_value(value, &indent, multiline, &indent_unit(text));
    Ok(apply_edits(
        text,
        vec![Edit {
            start: item.value.start,
            end: item.value.end,
            replacement: rendered,
        }],
    ))
}

/// Remove the single JSON array element at `path` matching `matches`.
///
/// When `prune` is true, removing the last element also removes the now-empty
/// array and its now-empty parent objects. A missing array or element is left
/// unchanged.
pub fn array_remove(
    format: &str,
    text: &str,
    path: &str,
    matches: &dyn Fn(&Value) -> bool,
    prune: bool,
) -> io::Result<String> {
    let jsonc = json_format(format)?;
    let path = section_path(path)?;
    if text.is_empty() {
        return Ok(String::new());
    }
    let root = parse_json_root(text, jsonc)?;
    let Some(array) = json_array_node(&root, &path)? else {
        return Ok(text.to_owned());
    };
    let JsonKind::Array(items) = &array.kind else {
        unreachable!()
    };
    let Some(index) = find_array_match(items, matches)? else {
        return Ok(text.to_owned());
    };
    let single = items.len() == 1;
    let updated = array_remove_node(text, array, index)?;
    if !prune || !single {
        return Ok(updated);
    }
    prune_json_path(jsonc, &updated, &path)
}

fn json_format(format: &str) -> io::Result<bool> {
    match ConfigFormat::parse(format)? {
        ConfigFormat::Json => Ok(false),
        ConfigFormat::Jsonc => Ok(true),
        ConfigFormat::Toml => Err(invalid_input(
            "array operations require the json or jsonc format",
        )),
    }
}

fn parse_json_root(text: &str, jsonc: bool) -> io::Result<JsonNode> {
    let root = parse_json_document(text, jsonc)?;
    if !matches!(&root.kind, JsonKind::Object(_)) {
        return Err(invalid_data("JSON config root must be an object"));
    }
    Ok(root)
}

fn build_json_path_value(path: &[&str], leaf: &Value) -> Value {
    let mut current = leaf.clone();
    for segment in path.iter().rev() {
        let mut map = Map::new();
        map.insert((*segment).to_owned(), current);
        current = Value::Object(map);
    }
    current
}

fn json_value_at<'a>(root: &'a JsonNode, path: &[&str]) -> io::Result<Option<&'a JsonNode>> {
    let mut current = root;
    for (index, segment) in path.iter().enumerate() {
        let JsonKind::Object(members) = &current.kind else {
            let prefix = path[..index].join(".");
            if prefix.is_empty() {
                return Err(invalid_data("JSON config root must be an object"));
            }
            return Err(invalid_data(format!(
                "JSON section `{prefix}` is not an object"
            )));
        };
        let Some(member) = members
            .iter()
            .find(|member| member.key.as_str() == *segment)
        else {
            return Ok(None);
        };
        current = &member.value;
    }
    Ok(Some(current))
}

fn json_array_node<'a>(root: &'a JsonNode, path: &[&str]) -> io::Result<Option<&'a JsonNode>> {
    let Some(node) = json_value_at(root, path)? else {
        return Ok(None);
    };
    if matches!(&node.kind, JsonKind::Array(_)) {
        Ok(Some(node))
    } else {
        Err(invalid_data(format!(
            "JSON section `{}` is not an array",
            path.join(".")
        )))
    }
}

fn find_array_match(
    items: &[JsonItem],
    matches: &dyn Fn(&Value) -> bool,
) -> io::Result<Option<usize>> {
    let mut found = None;
    for (index, item) in items.iter().enumerate() {
        if matches(&json_node_to_value(&item.value)) {
            if found.is_some() {
                return Err(invalid_data("ambiguous JSON array element match"));
            }
            found = Some(index);
        }
    }
    Ok(found)
}

fn is_horizontal_space(character: char) -> bool {
    matches!(character, ' ' | '\t' | '\r')
}

fn line_ending(text: &str) -> &'static str {
    if text.contains("\r\n") { "\r\n" } else { "\n" }
}

fn line_end_position(text: &str, from: usize) -> (usize, usize) {
    match text.as_bytes()[from..]
        .iter()
        .position(|&byte| byte == b'\n')
    {
        Some(offset) => {
            let newline = from + offset;
            (newline, newline + 1)
        }
        None => (text.len(), text.len()),
    }
}

fn indent_unit(text: &str) -> String {
    let mut previous: Option<&str> = None;
    for line in text.lines() {
        let trimmed = line.trim_start_matches([' ', '\t']);
        if trimmed.is_empty() {
            continue;
        }
        let indent = &line[..line.len() - trimmed.len()];
        if let Some(prefix) = previous {
            if indent.starts_with(prefix) && indent.len() > prefix.len() {
                return indent[prefix.len()..].to_owned();
            }
            if prefix.starts_with(indent) && prefix.len() > indent.len() {
                return prefix[indent.len()..].to_owned();
            }
        }
        previous = Some(indent);
    }
    if text.lines().any(|line| line.starts_with('\t')) {
        "\t".to_owned()
    } else {
        "  ".to_owned()
    }
}

fn json_array_append_node(text: &str, node: &JsonNode, value: &Value) -> io::Result<String> {
    let JsonKind::Array(items) = &node.kind else {
        return Err(invalid_data("JSON section is not an array"));
    };
    let open = node.start;
    let close = node.end - 1;
    let unit = indent_unit(text);
    if items.is_empty() {
        let multiline = text[open..node.end].contains('\n');
        if multiline {
            let line_start = line_start_at(text, close);
            let close_prefix = &text[line_start..close];
            if line_start > open && close_prefix.chars().all(is_horizontal_space) {
                let indent = format!("{close_prefix}{unit}");
                let rendered = render_json_value(value, &indent, true, &unit);
                let eol = line_ending(text);
                return Ok(apply_edits(
                    text,
                    vec![Edit {
                        start: line_start,
                        end: line_start,
                        replacement: format!("{indent}{rendered}{eol}"),
                    }],
                ));
            }
        }
        let rendered = render_json_value(value, "", false, &unit);
        return Ok(apply_edits(
            text,
            vec![Edit {
                start: close,
                end: close,
                replacement: rendered,
            }],
        ));
    }
    let last = &items[items.len() - 1];
    let multiline = text[open..node.end].contains('\n');
    let close_line = line_start_at(text, close);
    let close_own = close_line > open && text[close_line..close].chars().all(is_horizontal_space);
    if multiline && close_own {
        let last_line = line_start_at(text, last.value.start);
        let last_own = last_line > open
            && text[last_line..last.value.start]
                .chars()
                .all(is_horizontal_space);
        let indent = if last_own {
            text[last_line..last.value.start].to_owned()
        } else {
            format!("{}{unit}", &text[close_line..close])
        };
        let rendered = render_json_value(value, &indent, true, &unit);
        let eol = line_ending(text);
        let mut edits = Vec::new();
        if last.comma.is_none() {
            edits.push(Edit {
                start: last.value.end,
                end: last.value.end,
                replacement: ",".to_owned(),
            });
        }
        edits.push(Edit {
            start: close_line,
            end: close_line,
            replacement: format!("{indent}{rendered}{eol}"),
        });
        return Ok(apply_edits(text, edits));
    }
    let rendered = render_json_value(value, "", false, &unit);
    let insertion = if last.comma.is_some() {
        format!(" {rendered}")
    } else {
        format!(", {rendered}")
    };
    Ok(apply_edits(
        text,
        vec![Edit {
            start: close,
            end: close,
            replacement: insertion,
        }],
    ))
}

fn array_remove_node(text: &str, array: &JsonNode, index: usize) -> io::Result<String> {
    let JsonKind::Array(items) = &array.kind else {
        return Err(invalid_data("JSON section is not an array"));
    };
    let item = &items[index];
    let node = &item.value;
    let node_end = item.comma.map_or(node.end, |comma| comma + 1);
    let start_line = line_start_at(text, node.start);
    let prefix_ws = text[start_line..node.start]
        .chars()
        .all(is_horizontal_space);
    let (suffix_end, after_line) = line_end_position(text, node_end);
    let suffix_ws = text[node_end..suffix_end].chars().all(is_horizontal_space);
    let owns_line = start_line > array.start && prefix_ws && suffix_ws;
    let edit = if items.len() == 1 {
        if owns_line {
            Edit {
                start: start_line,
                end: after_line,
                replacement: String::new(),
            }
        } else {
            Edit {
                start: node.start,
                end: node_end,
                replacement: String::new(),
            }
        }
    } else if index + 1 < items.len() {
        let next = &items[index + 1];
        let next_line = line_start_at(text, next.value.start);
        if owns_line && next_line > start_line {
            Edit {
                start: start_line,
                end: next_line,
                replacement: String::new(),
            }
        } else {
            Edit {
                start: node.start,
                end: next.value.start,
                replacement: String::new(),
            }
        }
    } else {
        let previous = &items[index - 1];
        let previous_end = previous.comma.unwrap_or(previous.value.end);
        Edit {
            start: previous_end,
            end: node_end,
            replacement: String::new(),
        }
    };
    Ok(apply_edits(text, vec![edit]))
}

fn prune_json_path(jsonc: bool, text: &str, path: &[&str]) -> io::Result<String> {
    let root = parse_json_root(text, jsonc)?;
    let Some(array) = json_array_node(&root, path)? else {
        return Ok(text.to_owned());
    };
    let JsonKind::Array(items) = &array.kind else {
        unreachable!()
    };
    if !items.is_empty() {
        return Ok(text.to_owned());
    }
    let mut current = text.to_owned();
    let mut member_path = path.to_vec();
    while !member_path.is_empty() {
        let root = parse_json_root(&current, jsonc)?;
        let parent_path = &member_path[..member_path.len() - 1];
        let key = member_path[member_path.len() - 1];
        let parent = if parent_path.is_empty() {
            Some(&root)
        } else {
            json_value_at(&root, parent_path)?
        };
        let Some(parent) = parent else {
            break;
        };
        let JsonKind::Object(members) = &parent.kind else {
            return Err(invalid_data(format!(
                "JSON section `{}` is not an object",
                parent_path.join(".")
            )));
        };
        let Some((index, _)) = members
            .iter()
            .enumerate()
            .find(|(_, member)| member.key.as_str() == key)
        else {
            break;
        };
        let parent_empty = members.len() == 1;
        let edits = json_remove_member_edits_exact(&current, parent, members, index);
        current = apply_edits(&current, edits);
        if !parent_empty {
            break;
        }
        member_path.pop();
    }
    Ok(current)
}

fn json_remove_member_edits_exact(
    text: &str,
    object: &JsonNode,
    members: &[JsonMember],
    index: usize,
) -> Vec<Edit> {
    let member = &members[index];
    let end_with_comma = member.comma.map_or(member.value.end, |comma| comma + 1);
    let start_line = line_start_at(text, member.key_start);
    let prefix_ws = text[start_line..member.key_start]
        .chars()
        .all(is_horizontal_space);
    let (suffix_end, after_line) = line_end_position(text, end_with_comma);
    let suffix_ws = text[end_with_comma..suffix_end]
        .chars()
        .all(is_horizontal_space);
    let owns_line = start_line > object.start && prefix_ws && suffix_ws;
    if members.len() == 1 {
        if owns_line {
            vec![Edit {
                start: start_line,
                end: after_line,
                replacement: String::new(),
            }]
        } else {
            vec![Edit {
                start: member.key_start,
                end: end_with_comma,
                replacement: String::new(),
            }]
        }
    } else if index + 1 < members.len() {
        let next = &members[index + 1];
        let next_line = line_start_at(text, next.key_start);
        if owns_line && next_line > start_line {
            vec![Edit {
                start: start_line,
                end: next_line,
                replacement: String::new(),
            }]
        } else {
            vec![Edit {
                start: member.key_start,
                end: end_with_comma,
                replacement: String::new(),
            }]
        }
    } else {
        let previous = &members[index - 1];
        let previous_end = previous.comma.unwrap_or(previous.value.end);
        vec![Edit {
            start: previous_end,
            end: end_with_comma,
            replacement: String::new(),
        }]
    }
}

// ---------------------------------------------------------------------------
// JSON / JSONC
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct JsonNode {
    kind: JsonKind,
    start: usize,
    end: usize,
}

#[derive(Debug)]
enum JsonKind {
    Object(Vec<JsonMember>),
    Array(Vec<JsonItem>),
    String(String),
    Number(Number),
    Bool(bool),
    Null,
}

#[derive(Debug)]
struct JsonItem {
    value: JsonNode,
    comma: Option<usize>,
}

#[derive(Debug)]
struct JsonMember {
    key: String,
    key_start: usize,
    value: JsonNode,
    comma: Option<usize>,
}

struct JsonParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    jsonc: bool,
}

impl<'a> JsonParser<'a> {
    fn new(src: &'a str, jsonc: bool) -> Self {
        let pos = if src.starts_with('\u{feff}') { 3 } else { 0 };
        Self {
            src,
            bytes: src.as_bytes(),
            pos,
            jsonc,
        }
    }

    fn error(&self, message: impl AsRef<str>) -> io::Error {
        invalid_data(format!(
            "invalid JSON at byte {}: {}",
            self.pos,
            message.as_ref()
        ))
    }

    fn skip_ws(&mut self) -> io::Result<()> {
        loop {
            while self.pos < self.bytes.len()
                && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\n' | b'\r')
            {
                self.pos += 1;
            }
            if !self.jsonc || self.pos + 1 >= self.bytes.len() {
                break;
            }
            if self.bytes[self.pos] == b'/' && self.bytes[self.pos + 1] == b'/' {
                self.pos += 2;
                while self.pos < self.bytes.len() && self.bytes[self.pos] != b'\n' {
                    self.pos += 1;
                }
                continue;
            }
            if self.bytes[self.pos] == b'/' && self.bytes[self.pos + 1] == b'*' {
                self.pos += 2;
                let mut closed = false;
                while self.pos + 1 < self.bytes.len() {
                    if self.bytes[self.pos] == b'*' && self.bytes[self.pos + 1] == b'/' {
                        self.pos += 2;
                        closed = true;
                        break;
                    }
                    self.pos += 1;
                }
                if !closed {
                    return Err(self.error("unterminated block comment"));
                }
                continue;
            }
            break;
        }
        Ok(())
    }

    fn parse_document(&mut self) -> io::Result<JsonNode> {
        self.skip_ws()?;
        if self.pos >= self.bytes.len() {
            return Err(self.error("empty document"));
        }
        let node = self.parse_value(0)?;
        self.skip_ws()?;
        if self.pos != self.bytes.len() {
            return Err(self.error("unexpected trailing characters"));
        }
        Ok(node)
    }

    fn parse_value(&mut self, depth: usize) -> io::Result<JsonNode> {
        if depth > MAX_JSON_DEPTH {
            return Err(self.error("nesting limit exceeded"));
        }
        self.skip_ws()?;
        let start = self.pos;
        let Some(byte) = self.bytes.get(self.pos).copied() else {
            return Err(self.error("unexpected end of input"));
        };
        match byte {
            b'{' => self.parse_object(depth),
            b'[' => self.parse_array(depth),
            b'"' => {
                let (string, end) = self.parse_string()?;
                Ok(JsonNode {
                    kind: JsonKind::String(string),
                    start,
                    end,
                })
            }
            b't' => self.parse_literal(b"true", JsonKind::Bool(true), start),
            b'f' => self.parse_literal(b"false", JsonKind::Bool(false), start),
            b'n' => self.parse_literal(b"null", JsonKind::Null, start),
            b'-' | b'0'..=b'9' => self.parse_number(start),
            _ => Err(self.error("unexpected character")),
        }
    }

    fn parse_literal(
        &mut self,
        literal: &[u8],
        kind: JsonKind,
        start: usize,
    ) -> io::Result<JsonNode> {
        if !self.bytes[self.pos..].starts_with(literal) {
            return Err(self.error("invalid literal"));
        }
        self.pos += literal.len();
        Ok(JsonNode {
            kind,
            start,
            end: self.pos,
        })
    }

    fn parse_object(&mut self, depth: usize) -> io::Result<JsonNode> {
        let start = self.pos;
        self.pos += 1;
        let mut members = Vec::new();
        let mut keys = BTreeSet::new();
        self.skip_ws()?;
        if self.bytes.get(self.pos).copied() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonNode {
                kind: JsonKind::Object(members),
                start,
                end: self.pos,
            });
        }
        loop {
            self.skip_ws()?;
            if self.bytes.get(self.pos).copied() != Some(b'"') {
                return Err(self.error("expected object key string"));
            }
            let key_start = self.pos;
            let (key, _) = self.parse_string()?;
            if !keys.insert(key.clone()) {
                return Err(invalid_data(format!(
                    "duplicate key `{key}` in JSON object at byte {start}"
                )));
            }
            self.skip_ws()?;
            if self.bytes.get(self.pos).copied() != Some(b':') {
                return Err(self.error("expected ':' after object key"));
            }
            self.pos += 1;
            let value = self.parse_value(depth + 1)?;
            self.skip_ws()?;
            match self.bytes.get(self.pos).copied() {
                Some(b',') => {
                    let comma = self.pos;
                    self.pos += 1;
                    self.skip_ws()?;
                    members.push(JsonMember {
                        key,
                        key_start,
                        value,
                        comma: Some(comma),
                    });
                    if self.bytes.get(self.pos).copied() == Some(b'}') {
                        if !self.jsonc {
                            return Err(self.error("trailing comma is not allowed in JSON"));
                        }
                        self.pos += 1;
                        return Ok(JsonNode {
                            kind: JsonKind::Object(members),
                            start,
                            end: self.pos,
                        });
                    }
                }
                Some(b'}') => {
                    members.push(JsonMember {
                        key,
                        key_start,
                        value,
                        comma: None,
                    });
                    self.pos += 1;
                    return Ok(JsonNode {
                        kind: JsonKind::Object(members),
                        start,
                        end: self.pos,
                    });
                }
                _ => return Err(self.error("expected ',' or '}' after object value")),
            }
        }
    }

    fn parse_array(&mut self, depth: usize) -> io::Result<JsonNode> {
        let start = self.pos;
        self.pos += 1;
        let mut items = Vec::new();
        self.skip_ws()?;
        if self.bytes.get(self.pos).copied() == Some(b']') {
            self.pos += 1;
            return Ok(JsonNode {
                kind: JsonKind::Array(items),
                start,
                end: self.pos,
            });
        }
        loop {
            let value = self.parse_value(depth + 1)?;
            self.skip_ws()?;
            match self.bytes.get(self.pos).copied() {
                Some(b',') => {
                    let comma = self.pos;
                    self.pos += 1;
                    items.push(JsonItem {
                        value,
                        comma: Some(comma),
                    });
                    self.skip_ws()?;
                    if self.bytes.get(self.pos).copied() == Some(b']') {
                        if !self.jsonc {
                            return Err(self.error("trailing comma is not allowed in JSON"));
                        }
                        self.pos += 1;
                        return Ok(JsonNode {
                            kind: JsonKind::Array(items),
                            start,
                            end: self.pos,
                        });
                    }
                }
                Some(b']') => {
                    items.push(JsonItem { value, comma: None });
                    self.pos += 1;
                    return Ok(JsonNode {
                        kind: JsonKind::Array(items),
                        start,
                        end: self.pos,
                    });
                }
                _ => return Err(self.error("expected ',' or ']' after array value")),
            }
        }
    }

    fn parse_string(&mut self) -> io::Result<(String, usize)> {
        let start = self.pos;
        self.pos += 1;
        loop {
            let Some(byte) = self.bytes.get(self.pos).copied() else {
                return Err(invalid_data(format!(
                    "invalid JSON at byte {start}: unterminated string"
                )));
            };
            match byte {
                b'"' => {
                    self.pos += 1;
                    let raw = &self.src[start..self.pos];
                    let parsed = serde_json::from_str::<String>(raw).map_err(|error| {
                        invalid_data(format!("invalid JSON string at byte {start}: {error}"))
                    })?;
                    return Ok((parsed, self.pos));
                }
                b'\\' => {
                    self.pos += 1;
                    if self.pos >= self.bytes.len() {
                        return Err(invalid_data(format!(
                            "invalid JSON at byte {start}: unterminated escape"
                        )));
                    }
                    self.pos += 1;
                }
                0x00..=0x1f => return Err(self.error("control character in string")),
                _ => self.pos += 1,
            }
        }
    }

    fn parse_number(&mut self, start: usize) -> io::Result<JsonNode> {
        let bytes = self.bytes;
        let mut pos = self.pos;
        if bytes.get(pos).copied() == Some(b'-') {
            pos += 1;
        }
        match bytes.get(pos).copied() {
            Some(b'0') => pos += 1,
            Some(b'1'..=b'9') => {
                pos += 1;
                while matches!(bytes.get(pos).copied(), Some(b'0'..=b'9')) {
                    pos += 1;
                }
            }
            _ => return Err(self.error("invalid number")),
        }
        if bytes.get(pos).copied() == Some(b'.') {
            pos += 1;
            if !matches!(bytes.get(pos).copied(), Some(b'0'..=b'9')) {
                return Err(self.error("invalid number fraction"));
            }
            while matches!(bytes.get(pos).copied(), Some(b'0'..=b'9')) {
                pos += 1;
            }
        }
        if matches!(bytes.get(pos).copied(), Some(b'e' | b'E')) {
            pos += 1;
            if matches!(bytes.get(pos).copied(), Some(b'+' | b'-')) {
                pos += 1;
            }
            if !matches!(bytes.get(pos).copied(), Some(b'0'..=b'9')) {
                return Err(self.error("invalid number exponent"));
            }
            while matches!(bytes.get(pos).copied(), Some(b'0'..=b'9')) {
                pos += 1;
            }
        }
        self.pos = pos;
        let raw = &self.src[start..pos];
        match serde_json::from_str::<Value>(raw) {
            Ok(Value::Number(number)) => Ok(JsonNode {
                kind: JsonKind::Number(number),
                start,
                end: pos,
            }),
            Ok(_) => Err(invalid_data(format!("invalid JSON number at byte {start}"))),
            Err(error) => Err(invalid_data(format!(
                "invalid JSON number at byte {start}: {error}"
            ))),
        }
    }
}

fn parse_json_document(text: &str, jsonc: bool) -> io::Result<JsonNode> {
    JsonParser::new(text, jsonc).parse_document()
}

fn json_node_to_value(node: &JsonNode) -> Value {
    match &node.kind {
        JsonKind::Object(members) => {
            let mut map = Map::new();
            for member in members {
                map.insert(member.key.clone(), json_node_to_value(&member.value));
            }
            Value::Object(map)
        }
        JsonKind::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| json_node_to_value(&item.value))
                .collect(),
        ),
        JsonKind::String(value) => Value::String(value.clone()),
        JsonKind::Number(value) => Value::Number(value.clone()),
        JsonKind::Bool(value) => Value::Bool(*value),
        JsonKind::Null => Value::Null,
    }
}

fn json_section<'a>(root: &'a JsonNode, path: &[&str]) -> io::Result<Option<&'a JsonNode>> {
    let mut current = root;
    for (index, segment) in path.iter().enumerate() {
        let JsonKind::Object(members) = &current.kind else {
            let prefix = path[..index].join(".");
            if prefix.is_empty() {
                return Err(invalid_data("JSON config root must be an object"));
            }
            return Err(invalid_data(format!(
                "JSON section `{prefix}` is not an object"
            )));
        };
        let Some(member) = members
            .iter()
            .find(|member| member.key.as_str() == *segment)
        else {
            return Ok(None);
        };
        current = &member.value;
    }
    if !matches!(&current.kind, JsonKind::Object(_)) {
        return Err(invalid_data(format!(
            "JSON section `{}` is not an object",
            path.join(".")
        )));
    }
    Ok(Some(current))
}

fn json_entry(text: &str, path: &[&str], key: &str, jsonc: bool) -> io::Result<Option<Value>> {
    if text.is_empty() {
        return Ok(None);
    }
    let root = parse_json_document(text, jsonc)?;
    if !matches!(&root.kind, JsonKind::Object(_)) {
        return Err(invalid_data("JSON config root must be an object"));
    }
    let Some(section) = json_section(&root, path)? else {
        return Ok(None);
    };
    let JsonKind::Object(members) = &section.kind else {
        return Err(invalid_data(format!(
            "JSON section `{}` is not an object",
            path.join(".")
        )));
    };
    let Some(member) = members.iter().find(|member| member.key.as_str() == key) else {
        return Ok(None);
    };
    Ok(Some(json_node_to_value(&member.value)))
}

fn build_json_section(path_after_segment: &[&str], key: &str, value: &Value) -> Value {
    let mut map = Map::new();
    if let Some((next, rest)) = path_after_segment.split_first() {
        map.insert((*next).to_owned(), build_json_section(rest, key, value));
    } else {
        map.insert(key.to_owned(), value.clone());
    }
    Value::Object(map)
}

fn render_new_json_document(path: &[&str], key: &str, value: &Value) -> String {
    let mut root = Map::new();
    root.insert(
        path[0].to_owned(),
        build_json_section(&path[1..], key, value),
    );
    let mut output = String::new();
    write_json_pretty(&Value::Object(root), "", "  ", &mut output);
    output.push('\n');
    output
}

fn json_edit(
    text: &str,
    path: &[&str],
    key: &str,
    value: Option<&Value>,
    jsonc: bool,
) -> io::Result<String> {
    if text.is_empty() {
        return match value {
            None => Ok(String::new()),
            Some(value) => Ok(render_new_json_document(path, key, value)),
        };
    }
    let root = parse_json_document(text, jsonc)?;
    if !matches!(&root.kind, JsonKind::Object(_)) {
        return Err(invalid_data("JSON config root must be an object"));
    }
    match value {
        Some(value) => json_set_path(text, &root, path, key, value),
        None => {
            let Some(section) = json_section(&root, path)? else {
                return Ok(text.to_owned());
            };
            let JsonKind::Object(members) = &section.kind else {
                return Err(invalid_data(format!(
                    "JSON section `{}` is not an object",
                    path.join(".")
                )));
            };
            let Some((index, _)) = members
                .iter()
                .enumerate()
                .find(|(_, member)| member.key.as_str() == key)
            else {
                return Ok(text.to_owned());
            };
            let edits = json_remove_member_edits(members, index);
            Ok(apply_edits(text, edits))
        }
    }
}

fn json_set_path(
    text: &str,
    root: &JsonNode,
    path: &[&str],
    key: &str,
    value: &Value,
) -> io::Result<String> {
    let mut current = root;
    for (index, segment) in path.iter().enumerate() {
        let JsonKind::Object(members) = &current.kind else {
            let prefix = path[..index].join(".");
            if prefix.is_empty() {
                return Err(invalid_data("JSON config root must be an object"));
            }
            return Err(invalid_data(format!(
                "JSON section `{prefix}` is not an object"
            )));
        };
        match members
            .iter()
            .find(|member| member.key.as_str() == *segment)
        {
            Some(member) => {
                if index + 1 == path.len() {
                    if !matches!(&member.value.kind, JsonKind::Object(_)) {
                        return Err(invalid_data(format!(
                            "JSON section `{}` is not an object",
                            path.join(".")
                        )));
                    }
                    return json_set_key_in_object(text, &member.value, key, value);
                }
                current = &member.value;
            }
            None => {
                let nested = build_json_section(&path[index + 1..], key, value);
                return json_insert_member(text, current, segment, &nested);
            }
        }
    }
    Err(invalid_data("JSON section path is empty"))
}

fn json_set_key_in_object(
    text: &str,
    section: &JsonNode,
    key: &str,
    value: &Value,
) -> io::Result<String> {
    let JsonKind::Object(members) = &section.kind else {
        return Err(invalid_data("JSON section is not an object"));
    };
    if let Some(member) = members.iter().find(|member| member.key.as_str() == key) {
        let existing = json_node_to_value(&member.value);
        if &existing == value {
            return Ok(text.to_owned());
        }
        let indent = line_indent_at(text, member.key_start);
        let multiline = text[member.value.start..member.value.end].contains('\n');
        let rendered = render_json_value(value, &indent, multiline, &indent_unit(text));
        return Ok(apply_edits(
            text,
            vec![Edit {
                start: member.value.start,
                end: member.value.end,
                replacement: rendered,
            }],
        ));
    }
    json_insert_member(text, section, key, value)
}

fn json_insert_member(
    text: &str,
    object: &JsonNode,
    key: &str,
    value: &Value,
) -> io::Result<String> {
    let JsonKind::Object(members) = &object.kind else {
        return Err(invalid_data("JSON section is not an object"));
    };
    if members.iter().any(|member| member.key.as_str() == key) {
        return Err(invalid_data(format!("duplicate JSON key `{key}`")));
    }
    let open = object.start;
    let close = object.end - 1;
    let multiline = text[open..object.end].contains('\n');
    // Rendered JSON has no raw newlines of its own, only layout.
    let eol = line_ending(text);
    let key_json = serde_json::to_string(key)
        .map_err(|error| invalid_data(format!("invalid JSON key: {error}")))?;

    if members.is_empty() {
        if multiline {
            let child_indent = object_child_indent(text, object, members);
            let rendered = render_json_value(value, &child_indent, true, &indent_unit(text));
            let insertion = format!("\n{child_indent}{key_json}: {rendered}").replace('\n', eol);
            return Ok(apply_edits(
                text,
                vec![Edit {
                    start: open + 1,
                    end: open + 1,
                    replacement: insertion,
                }],
            ));
        }
        let rendered = render_json_value(value, "", false, &indent_unit(text));
        let insertion = format!("{key_json}: {rendered}");
        return Ok(apply_edits(
            text,
            vec![Edit {
                start: close,
                end: close,
                replacement: insertion,
            }],
        ));
    }

    let last = &members[members.len() - 1];
    let child_indent = object_child_indent(text, object, members);
    if multiline {
        let line_start = line_start_at(text, close);
        let close_prefix = &text[line_start..close];
        if close_prefix.chars().all(|c| c == ' ' || c == '\t') {
            let rendered = render_json_value(value, &child_indent, true, &indent_unit(text));
            let mut edits = Vec::new();
            if last.comma.is_none() {
                edits.push(Edit {
                    start: last.value.end,
                    end: last.value.end,
                    replacement: ",".to_owned(),
                });
            }
            edits.push(Edit {
                start: line_start,
                end: line_start,
                replacement: format!("{child_indent}{key_json}: {rendered}\n").replace('\n', eol),
            });
            return Ok(apply_edits(text, edits));
        }
    }
    let rendered = render_json_value(value, "", false, &indent_unit(text));
    let insertion = if last.comma.is_some() {
        format!(" {key_json}: {rendered}")
    } else {
        format!(", {key_json}: {rendered}")
    };
    Ok(apply_edits(
        text,
        vec![Edit {
            start: close,
            end: close,
            replacement: insertion,
        }],
    ))
}

fn json_remove_member_edits(members: &[JsonMember], index: usize) -> Vec<Edit> {
    let member = &members[index];
    let end_with_comma = member.comma.map_or(member.value.end, |comma| comma + 1);
    if members.len() == 1 {
        vec![Edit {
            start: member.key_start,
            end: end_with_comma,
            replacement: String::new(),
        }]
    } else if index + 1 < members.len() {
        let end = member.comma.map_or(member.value.end, |comma| comma + 1);
        vec![Edit {
            start: member.key_start,
            end,
            replacement: String::new(),
        }]
    } else {
        let previous = &members[index - 1];
        let mut edits = Vec::new();
        if let Some(comma) = previous.comma {
            edits.push(Edit {
                start: comma,
                end: comma + 1,
                replacement: String::new(),
            });
        }
        edits.push(Edit {
            start: member.key_start,
            end: end_with_comma,
            replacement: String::new(),
        });
        edits
    }
}

struct Edit {
    start: usize,
    end: usize,
    replacement: String,
}

fn apply_edits(text: &str, mut edits: Vec<Edit>) -> String {
    edits.sort_by_key(|edit| (edit.start, edit.end));
    let mut output = String::with_capacity(text.len());
    let mut cursor = 0;
    for edit in edits {
        debug_assert!(
            cursor <= edit.start
                && edit.start <= edit.end
                && edit.end <= text.len()
                && text.is_char_boundary(edit.start)
                && text.is_char_boundary(edit.end)
        );
        output.push_str(&text[cursor..edit.start]);
        output.push_str(&edit.replacement);
        cursor = edit.end;
    }
    output.push_str(&text[cursor..]);
    output
}

fn line_start_at(text: &str, position: usize) -> usize {
    text.as_bytes()[..position]
        .iter()
        .rposition(|&byte| byte == b'\n')
        .map_or(0, |index| index + 1)
}

fn line_indent_at(text: &str, position: usize) -> String {
    let line_start = line_start_at(text, position);
    let prefix = &text[line_start..position];
    if prefix.chars().all(|c| c == ' ' || c == '\t') {
        prefix.to_owned()
    } else {
        prefix
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect()
    }
}

fn object_child_indent(text: &str, object: &JsonNode, members: &[JsonMember]) -> String {
    if let Some(first) = members.first() {
        let line_start = line_start_at(text, first.key_start);
        if line_start > object.start {
            let prefix = &text[line_start..first.key_start];
            if prefix.chars().all(|c| c == ' ' || c == '\t') {
                return prefix.to_owned();
            }
        }
    }
    let close = object.end - 1;
    let line_start = line_start_at(text, close);
    if line_start > object.start {
        let prefix = &text[line_start..close];
        if prefix.chars().all(|c| c == ' ' || c == '\t') {
            return format!("{prefix}  ");
        }
    }
    "  ".to_owned()
}

fn render_json_compact(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "null".to_owned())
}

fn is_nonempty_container(value: &Value) -> bool {
    matches!(value, Value::Object(map) if !map.is_empty())
        || matches!(value, Value::Array(items) if !items.is_empty())
}

fn render_json_value(value: &Value, indent: &str, pretty: bool, unit: &str) -> String {
    if pretty && is_nonempty_container(value) {
        let mut output = String::new();
        write_json_pretty(value, indent, unit, &mut output);
        output
    } else {
        render_json_compact(value)
    }
}

fn write_json_pretty(value: &Value, indent: &str, unit: &str, output: &mut String) {
    match value {
        Value::Object(map) if !map.is_empty() => {
            output.push_str("{\n");
            let child_indent = format!("{indent}{unit}");
            for (index, (key, item)) in map.iter().enumerate() {
                if index > 0 {
                    output.push_str(",\n");
                }
                output.push_str(&child_indent);
                output.push_str(&serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_owned()));
                output.push_str(": ");
                write_json_pretty(item, &child_indent, unit, output);
            }
            output.push('\n');
            output.push_str(indent);
            output.push('}');
        }
        Value::Array(items) if !items.is_empty() => {
            output.push_str("[\n");
            let child_indent = format!("{indent}{unit}");
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    output.push_str(",\n");
                }
                output.push_str(&child_indent);
                write_json_pretty(item, &child_indent, unit, output);
            }
            output.push('\n');
            output.push_str(indent);
            output.push(']');
        }
        _ => output.push_str(&render_json_compact(value)),
    }
}

// ---------------------------------------------------------------------------
// TOML
// ---------------------------------------------------------------------------

fn parse_toml_document(text: &str) -> io::Result<DocumentMut> {
    text.parse::<DocumentMut>()
        .map_err(|error| invalid_data(format!("invalid TOML: {error}")))
}

fn toml_entry(text: &str, path: &[&str], key: &str) -> io::Result<Option<Value>> {
    if text.is_empty() {
        return Ok(None);
    }
    let document = parse_toml_document(text)?;
    let mut full_path = path.to_vec();
    full_path.push(key);
    toml_lookup(document.as_table(), &full_path)
}

fn toml_lookup(table: &Table, path: &[&str]) -> io::Result<Option<Value>> {
    let Some((first, rest)) = path.split_first() else {
        return Ok(Some(toml_table_to_json(table)?));
    };
    let first = *first;
    let Some(item) = table.get(first) else {
        return Ok(None);
    };
    if item.is_none() {
        return Ok(None);
    }
    if rest.is_empty() {
        return Ok(Some(toml_item_to_json(item)?));
    }
    match item {
        Item::Table(nested) => toml_lookup(nested, rest),
        Item::Value(TomlValue::InlineTable(nested)) => toml_lookup_inline(nested, rest),
        _ => Err(invalid_data(format!(
            "TOML section `{first}` is not a table"
        ))),
    }
}

fn toml_lookup_inline(table: &InlineTable, path: &[&str]) -> io::Result<Option<Value>> {
    let Some((first, rest)) = path.split_first() else {
        return Ok(None);
    };
    let first = *first;
    let Some(value) = table.get(first) else {
        return Ok(None);
    };
    if rest.is_empty() {
        return Ok(Some(toml_value_to_json(value)?));
    }
    if let TomlValue::InlineTable(nested) = value {
        toml_lookup_inline(nested, rest)
    } else {
        Err(invalid_data(format!(
            "TOML section `{first}` is not a table"
        )))
    }
}

fn toml_item_to_json(item: &Item) -> io::Result<Value> {
    match item {
        Item::None => Ok(Value::Null),
        Item::Value(value) => toml_value_to_json(value),
        Item::Table(table) => toml_table_to_json(table),
        Item::ArrayOfTables(array) => {
            let mut items = Vec::with_capacity(array.len());
            for table in array.iter() {
                items.push(toml_table_to_json(table)?);
            }
            Ok(Value::Array(items))
        }
    }
}

fn toml_table_to_json(table: &Table) -> io::Result<Value> {
    let mut map = Map::new();
    for (key, item) in table.iter() {
        if item.is_none() {
            continue;
        }
        map.insert(key.to_owned(), toml_item_to_json(item)?);
    }
    Ok(Value::Object(map))
}

fn toml_value_to_json(value: &TomlValue) -> io::Result<Value> {
    match value {
        TomlValue::String(string) => Ok(Value::String(string.value().clone())),
        TomlValue::Integer(integer) => Ok(Value::Number(Number::from(*integer.value()))),
        TomlValue::Float(float) => Number::from_f64(*float.value())
            .map(Value::Number)
            .ok_or_else(|| invalid_data("TOML float is not finite")),
        TomlValue::Boolean(boolean) => Ok(Value::Bool(*boolean.value())),
        TomlValue::Datetime(datetime) => Ok(Value::String(datetime.value().to_string())),
        TomlValue::Array(array) => {
            let mut items = Vec::with_capacity(array.len());
            for item in array.iter() {
                items.push(toml_value_to_json(item)?);
            }
            Ok(Value::Array(items))
        }
        TomlValue::InlineTable(table) => {
            let mut map = Map::new();
            for (key, item) in table.iter() {
                map.insert(key.to_owned(), toml_value_to_json(item)?);
            }
            Ok(Value::Object(map))
        }
    }
}

fn json_to_toml_value(value: &Value) -> io::Result<TomlValue> {
    match value {
        Value::Null => Err(invalid_data("TOML cannot represent null")),
        Value::Bool(boolean) => Ok(TomlValue::from(*boolean)),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                Ok(TomlValue::from(integer))
            } else if let Some(float) = number.as_f64() {
                if float.is_finite() {
                    Ok(TomlValue::from(float))
                } else {
                    Err(invalid_data("TOML cannot represent non-finite floats"))
                }
            } else {
                Err(invalid_data("TOML cannot represent this number"))
            }
        }
        Value::String(string) => Ok(TomlValue::from(string.clone())),
        Value::Array(items) => {
            let mut array = TomlArray::new();
            for item in items {
                array.push(json_to_toml_value(item)?);
            }
            Ok(TomlValue::Array(array))
        }
        Value::Object(map) => Ok(TomlValue::InlineTable(json_to_toml_inline(map)?)),
    }
}

fn json_to_toml_inline(map: &Map<String, Value>) -> io::Result<InlineTable> {
    let mut table = InlineTable::new();
    for (key, value) in map {
        table.insert(key.as_str(), json_to_toml_value(value)?);
    }
    Ok(table)
}

fn toml_key_item(value: &Value) -> io::Result<Item> {
    match value {
        Value::Object(map) => {
            let mut table = Table::new();
            for (key, field) in map {
                table.insert(key.as_str(), toml_edit::value(json_to_toml_value(field)?));
            }
            Ok(Item::Table(table))
        }
        Value::Null => Err(invalid_data("TOML cannot represent null")),
        _ => Ok(toml_edit::value(json_to_toml_value(value)?)),
    }
}

fn toml_new_section(rest: &[&str], key: &str, value: &Value) -> io::Result<Table> {
    let mut table = Table::new();
    if let Some((next, more)) = rest.split_first() {
        let child = toml_new_section(more, key, value)?;
        table.insert(next, Item::Table(child));
        table.set_implicit(true);
    } else {
        let item = toml_key_item(value)?;
        let is_subtable = item.is_table();
        table.insert(key, item);
        if is_subtable {
            table.set_implicit(true);
        }
    }
    Ok(table)
}

fn toml_new_inline_section(rest: &[&str], key: &str, value: &Value) -> io::Result<InlineTable> {
    let mut table = InlineTable::new();
    if let Some((next, more)) = rest.split_first() {
        let child = toml_new_inline_section(more, key, value)?;
        table.insert(*next, TomlValue::InlineTable(child));
    } else {
        table.insert(key, json_to_toml_value(value)?);
    }
    Ok(table)
}

fn replace_table_item(existing: &mut Item, new_item: Item) {
    match new_item {
        Item::Value(mut new_value) => {
            if let Item::Value(old_value) = existing {
                *new_value.decor_mut() = old_value.decor().clone();
                *old_value = new_value;
            } else {
                *existing = Item::Value(new_value);
            }
        }
        Item::Table(mut new_table) => {
            if let Item::Table(old_table) = existing {
                *new_table.decor_mut() = old_table.decor().clone();
                *old_table = new_table;
            } else {
                *existing = Item::Table(new_table);
            }
        }
        other => *existing = other,
    }
}

fn toml_set_table_key(table: &mut Table, key: &str, value: &Value) -> io::Result<()> {
    if let Some(existing) = table.get_mut(key)
        && !existing.is_none()
    {
        let current = toml_item_to_json(existing)?;
        if &current == value {
            return Ok(());
        }
        let new_item = if existing.is_value() {
            Item::Value(json_to_toml_value(value)?)
        } else {
            toml_key_item(value)?
        };
        replace_table_item(existing, new_item);
        return Ok(());
    }
    let item = toml_key_item(value)?;
    table.insert(key, item);
    Ok(())
}

fn toml_set_table(table: &mut Table, path: &[&str], key: &str, value: &Value) -> io::Result<()> {
    let Some((segment, rest)) = path.split_first() else {
        return toml_set_table_key(table, key, value);
    };
    let segment = *segment;
    let missing = match table.get(segment) {
        None => true,
        Some(item) => item.is_none(),
    };
    if missing {
        let child = toml_new_section(rest, key, value)?;
        table.insert(segment, Item::Table(child));
        return Ok(());
    }
    match table.get_mut(segment) {
        Some(Item::Table(nested)) => toml_set_table(nested, rest, key, value),
        Some(Item::Value(TomlValue::InlineTable(nested))) => {
            toml_set_inline(nested, rest, key, value)
        }
        Some(_) => Err(invalid_data(format!(
            "TOML section `{segment}` is not a table"
        ))),
        None => Err(invalid_data(format!("TOML section `{segment}` is missing"))),
    }
}

fn toml_set_inline_key(table: &mut InlineTable, key: &str, value: &Value) -> io::Result<()> {
    if let Some(existing) = table.get_mut(key) {
        let current = toml_value_to_json(existing)?;
        if &current == value {
            return Ok(());
        }
        let mut new_value = json_to_toml_value(value)?;
        *new_value.decor_mut() = existing.decor().clone();
        *existing = new_value;
        return Ok(());
    }
    let new_value = json_to_toml_value(value)?;
    table.insert(key, new_value);
    Ok(())
}

fn toml_set_inline(
    table: &mut InlineTable,
    path: &[&str],
    key: &str,
    value: &Value,
) -> io::Result<()> {
    let Some((segment, rest)) = path.split_first() else {
        return toml_set_inline_key(table, key, value);
    };
    let segment = *segment;
    if !table.contains_key(segment) {
        let nested = toml_new_inline_section(rest, key, value)?;
        table.insert(segment, TomlValue::InlineTable(nested));
        return Ok(());
    }
    match table.get_mut(segment) {
        Some(TomlValue::InlineTable(nested)) => toml_set_inline(nested, rest, key, value),
        Some(_) => Err(invalid_data(format!(
            "TOML section `{segment}` is not a table"
        ))),
        None => Err(invalid_data(format!("TOML section `{segment}` is missing"))),
    }
}

fn toml_remove_table(table: &mut Table, path: &[&str], key: &str) -> io::Result<bool> {
    let Some((segment, rest)) = path.split_first() else {
        match table.get(key) {
            None => return Ok(false),
            Some(item) if item.is_none() => return Ok(false),
            Some(_) => {}
        }
        return Ok(table.remove(key).is_some());
    };
    let segment = *segment;
    match table.get_mut(segment) {
        None => Ok(false),
        Some(Item::None) => Ok(false),
        Some(Item::Table(nested)) => toml_remove_table(nested, rest, key),
        Some(Item::Value(TomlValue::InlineTable(nested))) => toml_remove_inline(nested, rest, key),
        Some(_) => Err(invalid_data(format!(
            "TOML section `{segment}` is not a table"
        ))),
    }
}

fn toml_remove_inline(table: &mut InlineTable, path: &[&str], key: &str) -> io::Result<bool> {
    let Some((segment, rest)) = path.split_first() else {
        return Ok(table.remove(key).is_some());
    };
    let segment = *segment;
    match table.get_mut(segment) {
        None => Ok(false),
        Some(TomlValue::InlineTable(nested)) => toml_remove_inline(nested, rest, key),
        Some(_) => Err(invalid_data(format!(
            "TOML section `{segment}` is not a table"
        ))),
    }
}

fn toml_edit_config(
    text: &str,
    path: &[&str],
    key: &str,
    value: Option<&Value>,
) -> io::Result<String> {
    if text.is_empty() {
        return match value {
            None => Ok(String::new()),
            Some(value) => {
                let mut document = DocumentMut::new();
                toml_set_table(document.as_table_mut(), path, key, value)?;
                Ok(document.to_string())
            }
        };
    }
    match value {
        Some(value) => {
            if matches!(toml_entry(text, path, key)?, Some(existing) if &existing == value) {
                return Ok(text.to_owned());
            }
            let mut document = parse_toml_document(text)?;
            toml_set_table(document.as_table_mut(), path, key, value)?;
            Ok(document.to_string())
        }
        None => {
            let mut document = parse_toml_document(text)?;
            if toml_remove_table(document.as_table_mut(), path, key)? {
                Ok(document.to_string())
            } else {
                Ok(text.to_owned())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        array_append, array_entry, array_present, array_remove, array_replace, edit, entry,
    };
    use serde_json::json;
    use std::fs;
    use std::path::{Path, PathBuf};
    use tempfile::tempdir;

    fn write_fixture(dir: &Path, name: &str, content: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, content).expect("write synthetic fixture");
        path
    }

    fn read_fixture(path: &Path) -> String {
        fs::read_to_string(path).expect("read synthetic fixture")
    }

    #[test]
    fn json_entry_keeps_extra_fields_and_round_trips_through_tempdir() {
        let dir = tempdir().expect("tempdir");
        let path = write_fixture(
            dir.path(),
            "config.json",
            r#"{
  "theme": "dark",
  "mcpServers": {
    "other": { "command": "other" },
    "puffkip": {
      "command": "puffkip",
      "args": ["mcp", "--host", "abc"],
      "env": { "KEEP": "yes" }
    }
  }
}
"#,
        );
        let text = read_fixture(&path);
        let current = entry("json", &text, "mcpServers", "puffkip")
            .expect("entry")
            .expect("present");
        assert_eq!(current["command"], "puffkip");
        assert_eq!(current["env"]["KEEP"], "yes");
        assert_eq!(entry("json", &text, "mcpServers", "missing").unwrap(), None);
        assert_eq!(entry("json", "", "mcpServers", "puffkip").unwrap(), None);

        let updated = json!({
            "command": "puffkip",
            "args": ["mcp", "--host", "def"],
            "env": { "KEEP": "yes", "NEW": "1" }
        });
        let edited = edit("json", &text, "mcpServers", "puffkip", Some(&updated))
            .expect("edit generated json");
        fs::write(&path, &edited).expect("write edited fixture");
        let reread = read_fixture(&path);
        assert!(reread.contains("\"theme\": \"dark\""));
        assert!(reread.contains("\"other\": { \"command\": \"other\" }"));
        assert_eq!(
            entry("json", &reread, "mcpServers", "puffkip").unwrap(),
            Some(updated)
        );
        assert_eq!(
            edit("json", "{}", "mcpServers", "puffkip", None).unwrap(),
            "{}"
        );
        assert_eq!(edit("json", "", "mcpServers", "puffkip", None).unwrap(), "");
    }

    #[test]
    fn jsonc_preserves_comments_and_duplicates_are_rejected() {
        let dir = tempdir().expect("tempdir");
        let original = r#"// top comment
{
  /* block comment */
  "mcpServers": {
    "other": { "command": "other" }, // other comment
    "puffkip": { "command": "old" },
  },
}
"#;
        let path = write_fixture(dir.path(), "opencode.jsonc", original);
        let text = read_fixture(&path);
        assert!(entry("json", &text, "mcpServers", "puffkip").is_err());

        let value = json!({"command": "new", "args": ["mcp", "--host", "abc"]});
        let edited =
            edit("jsonc", &text, "mcpServers", "puffkip", Some(&value)).expect("jsonc edit");
        fs::write(&path, &edited).expect("write edited jsonc");
        let reread = read_fixture(&path);
        assert!(reread.contains("// top comment"));
        assert!(reread.contains("/* block comment */"));
        assert!(reread.contains("// other comment"));
        assert!(reread.contains("\"other\": { \"command\": \"other\" }"));
        assert_eq!(
            entry("jsonc", &reread, "mcpServers", "puffkip").unwrap(),
            Some(value)
        );

        let removed =
            edit("jsonc", &reread, "mcpServers", "puffkip", None).expect("remove from jsonc");
        assert_eq!(
            entry("jsonc", &removed, "mcpServers", "puffkip").unwrap(),
            None
        );
        assert!(removed.contains("// top comment"));
        assert!(removed.contains("// other comment"));
        assert!(removed.contains("\"other\": { \"command\": \"other\" }"));

        let duplicate = r#"{"unrelated":1,"unrelated":2,"mcpServers":{}}"#;
        assert!(entry("json", duplicate, "mcpServers", "puffkip").is_err());
        let duplicate_target = r#"{"mcpServers":{"puffkip":1,"puffkip":2}}"#;
        assert!(edit("json", duplicate_target, "mcpServers", "puffkip", None).is_err());
    }

    #[test]
    fn json_adds_nested_sections_and_handles_member_commas() {
        let dir = tempdir().expect("tempdir");
        let path = write_fixture(dir.path(), "nested.json", "{\n  \"keep\": 1\n}\n");
        let text = read_fixture(&path);
        let value = json!({"command": "puffkip", "args": ["mcp", "--host", "abc"]});
        let edited =
            edit("json", &text, "mcp.servers", "puffkip", Some(&value)).expect("nested edit");
        fs::write(&path, &edited).expect("write nested fixture");
        let reread = read_fixture(&path);
        assert!(reread.contains("\"keep\": 1"));
        assert_eq!(
            entry("json", &reread, "mcp.servers", "puffkip").unwrap(),
            Some(value.clone())
        );

        let removed = edit("json", &reread, "mcp.servers", "puffkip", None).expect("nested remove");
        assert_eq!(
            entry("json", &removed, "mcp.servers", "puffkip").unwrap(),
            None
        );
        assert!(removed.contains("\"keep\": 1"));

        assert_eq!(
            edit(
                "json",
                "{\"mcpServers\":{\"puffkip\":1,\"other\":2}}",
                "mcpServers",
                "puffkip",
                None
            )
            .unwrap(),
            "{\"mcpServers\":{\"other\":2}}"
        );
        assert_eq!(
            edit(
                "json",
                "{\"mcpServers\":{\"puffkip\":1,\"other\":2}}",
                "mcpServers",
                "other",
                None
            )
            .unwrap(),
            "{\"mcpServers\":{\"puffkip\":1}}"
        );
        assert_eq!(
            edit(
                "json",
                "{\"mcpServers\":{\"puffkip\":1}}",
                "mcpServers",
                "puffkip",
                None
            )
            .unwrap(),
            "{\"mcpServers\":{}}"
        );

        let trailing = "{\n  \"mcpServers\": {\n    \"other\": {},\n  },\n}\n";
        let added = edit(
            "jsonc",
            trailing,
            "mcpServers",
            "puffkip",
            Some(&json!({"command": "puffkip"})),
        )
        .unwrap();
        assert_eq!(
            entry("jsonc", &added, "mcpServers", "puffkip").unwrap(),
            Some(json!({"command": "puffkip"}))
        );
        assert!(edit("json", trailing, "mcpServers", "puffkip", None).is_err());
    }

    #[test]
    fn toml_entry_keeps_extra_fields_and_edit_preserves_unrelated_text() {
        let dir = tempdir().expect("tempdir");
        let original = r#"# user settings
model = "gpt-5"

[mcp_servers.other]
command = "other"
args = ["--x"]

[mcp_servers.puffkip]
command = "puffkip"
args = ["mcp", "--host", "abc"]
extra = true
env = { KEEP = "yes" }
"#;
        let path = write_fixture(dir.path(), "config.toml", original);
        let text = read_fixture(&path);
        let current = entry("toml", &text, "mcp_servers", "puffkip")
            .expect("entry")
            .expect("present");
        assert_eq!(current["command"], "puffkip");
        assert_eq!(current["args"], json!(["mcp", "--host", "abc"]));
        assert_eq!(current["extra"], json!(true));
        assert_eq!(current["env"]["KEEP"], "yes");
        assert_eq!(
            entry("toml", &text, "mcp_servers", "missing").unwrap(),
            None
        );
        assert_eq!(entry("toml", "", "mcp_servers", "puffkip").unwrap(), None);

        let updated = json!({
            "command": "puffkip",
            "args": ["mcp", "--host", "def"],
            "extra": true,
            "env": { "KEEP": "yes" }
        });
        let edited =
            edit("toml", &text, "mcp_servers", "puffkip", Some(&updated)).expect("toml edit");
        assert!(edited.contains("# user settings"));
        assert!(edited.contains("model = \"gpt-5\""));
        assert!(edited.contains("[mcp_servers.other]\ncommand = \"other\"\nargs = [\"--x\"]"));
        assert_eq!(
            entry("toml", &edited, "mcp_servers", "puffkip").unwrap(),
            Some(updated.clone())
        );
        assert_eq!(
            edit("toml", &edited, "mcp_servers", "puffkip", Some(&updated)).unwrap(),
            edited
        );

        let removed =
            edit("toml", &edited, "mcp_servers", "puffkip", None).expect("remove from toml");
        assert_eq!(
            entry("toml", &removed, "mcp_servers", "puffkip").unwrap(),
            None
        );
        assert!(removed.contains("# user settings"));
        assert!(removed.contains("[mcp_servers.other]\ncommand = \"other\"\nargs = [\"--x\"]"));

        let readded = edit("toml", &removed, "mcp_servers", "puffkip", Some(&updated))
            .expect("re-add to toml");
        assert_eq!(
            entry("toml", &readded, "mcp_servers", "puffkip").unwrap(),
            Some(updated)
        );
    }

    #[test]
    fn toml_creates_sections_from_empty_supports_inline_and_rejects_duplicates() {
        let dir = tempdir().expect("tempdir");
        let value = json!({"command": "puffkip", "args": ["mcp", "--host", "abc"]});
        let created =
            edit("toml", "", "mcp_servers", "puffkip", Some(&value)).expect("create toml");
        assert_eq!(
            entry("toml", &created, "mcp_servers", "puffkip").unwrap(),
            Some(value.clone())
        );
        assert!(created.contains("[mcp_servers.puffkip]"));
        assert!(created.contains("command = \"puffkip\""));
        assert_eq!(
            edit("toml", "", "mcp_servers", "puffkip", None).unwrap(),
            ""
        );

        let nested = edit(
            "toml",
            "# existing\nmodel = \"x\"\n",
            "mcp.servers",
            "puffkip",
            Some(&value),
        )
        .expect("nested toml edit");
        let path = write_fixture(dir.path(), "nested.toml", &nested);
        let text = read_fixture(&path);
        assert!(text.contains("# existing"));
        assert!(text.contains("model = \"x\""));
        assert_eq!(
            entry("toml", &text, "mcp.servers", "puffkip").unwrap(),
            Some(value)
        );
        assert_eq!(
            edit("toml", &text, "mcp.servers", "absent", None).unwrap(),
            text
        );

        let duplicate =
            "[mcp_servers]\npuffkip = { command = \"a\" }\npuffkip = { command = \"b\" }\n";
        assert!(entry("toml", duplicate, "mcp_servers", "puffkip").is_err());
        assert!(edit("toml", duplicate, "mcp_servers", "puffkip", None).is_err());

        let inline = "mcp_servers = { puffkip = { command = \"old\", args = [] } }\n";
        let updated = json!({
            "command": "new",
            "args": ["mcp", "--host", "abc"],
            "extra": 1
        });
        let edited = edit("toml", inline, "mcp_servers", "puffkip", Some(&updated))
            .expect("inline toml edit");
        assert_eq!(
            entry("toml", &edited, "mcp_servers", "puffkip").unwrap(),
            Some(updated.clone())
        );
        let removed_inline =
            edit("toml", &edited, "mcp_servers", "puffkip", None).expect("inline toml remove");
        assert_eq!(
            entry("toml", &removed_inline, "mcp_servers", "puffkip").unwrap(),
            None
        );

        let section_inline = "[mcp_servers]\npuffkip = { command = \"old\", args = [] } # keep trailing comment\nother = 1\n";
        let edited_inline = edit(
            "toml",
            section_inline,
            "mcp_servers",
            "puffkip",
            Some(&updated),
        )
        .expect("inline value edit");
        assert!(edited_inline.contains("# keep trailing comment"));
        assert!(edited_inline.contains("other = 1"));
        assert_eq!(
            entry("toml", &edited_inline, "mcp_servers", "puffkip").unwrap(),
            Some(updated)
        );
    }

    fn hook_value(command: &str) -> serde_json::Value {
        json!({
            "matcher": "Bash",
            "hooks": [{"type": "command", "command": command, "timeout": 10}]
        })
    }

    fn is_our_hook(value: &serde_json::Value) -> bool {
        value["hooks"][0]["command"]
            .as_str()
            .is_some_and(|command| command.contains("puffkip") && command.contains(" hook claude"))
    }

    #[test]
    fn json_array_round_trips_ugly_input_and_preserves_foreign_elements() {
        let command = "\"/synthetic/puffkip\" hook claude 2>/dev/null || true";
        let ours = hook_value(command);
        let foreign =
            json!({"matcher": "Edit", "hooks": [{"type": "command", "command": "other"}]});

        let cases = [
            // Multiline, tabs, CRLF, pre-existing empty array.
            "{\r\n\t\"hooks\": {\r\n\t\t\"PreToolUse\": [\r\n\t\t]\r\n\t},\r\n\t\"theme\": \"dark\"\r\n}\r\n",
            // One line, no trailing newline, empty array.
            "{\"hooks\":{\"PreToolUse\":[]}}",
            // One line with an existing foreign hook and trailing newline.
            "{\"hooks\":{\"PreToolUse\":[{\"matcher\":\"Edit\",\"hooks\":[{\"type\":\"command\",\"command\":\"other\"}]}]}}\n",
            // Multiline with nested empty arrays and tabs.
            "{\n\t\"hooks\": {\n\t\t\"PreToolUse\": [\n\t\t\t{\n\t\t\t\t\"matcher\": \"Edit\",\n\t\t\t\t\"hooks\": []\n\t\t\t}\n\t\t]\n\t},\n\t\"nested\": [[]]\n}\n",
        ];
        for original in cases {
            let appended = array_append("json", original, "hooks.PreToolUse", &ours).unwrap();
            assert_eq!(
                array_entry("json", &appended, "hooks.PreToolUse", &is_our_hook).unwrap(),
                Some(ours.clone())
            );
            let parsed: serde_json::Value = serde_json::from_str(&appended).unwrap();
            let items = parsed["hooks"]["PreToolUse"].as_array().unwrap();
            assert_eq!(items.last().unwrap(), &ours);
            let removed =
                array_remove("json", &appended, "hooks.PreToolUse", &is_our_hook, false).unwrap();
            assert_eq!(removed, original);
        }

        // Foreign hooks survive a middle removal byte for byte.
        let after = json!({"matcher": "Read", "hooks": [{"type": "command", "command": "after"}]});
        let middle = format!(
            "{{\n\t\"hooks\": {{\n\t\t\"PreToolUse\": [\n\t\t\t{},\n\t\t\t{},\n\t\t\t{}\n\t\t]\n\t}}\n}}\n",
            foreign, ours, after
        );
        let removed =
            array_remove("json", &middle, "hooks.PreToolUse", &is_our_hook, false).unwrap();
        assert!(!removed.contains("hook claude"));
        assert!(removed.contains(&format!("\t\t\t{foreign},\n")));
        assert!(removed.contains(&format!("\t\t\t{after}\n")));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&removed).unwrap()["hooks"]["PreToolUse"]
                .as_array()
                .unwrap()
                .len(),
            2
        );

        // Replacing only touches the matched element and keeps its layout style.
        let replaced_value = hook_value("\"/new/puffkip\" hook claude 2>/dev/null || true");
        let replaced = array_replace(
            "json",
            &middle,
            "hooks.PreToolUse",
            &is_our_hook,
            &replaced_value,
        )
        .unwrap();
        assert!(replaced.contains("other") && replaced.contains("after"));
        assert!(replaced.contains("/new/puffkip"));
        assert_eq!(
            array_entry("json", &replaced, "hooks.PreToolUse", &is_our_hook).unwrap(),
            Some(replaced_value)
        );
    }

    #[test]
    fn json_array_rejects_ambiguous_matches_and_creates_and_prunes_parents() {
        let ours = hook_value("\"/synthetic/puffkip\" hook claude 2>/dev/null || true");
        let ambiguous = format!("{{\"hooks\":{{\"PreToolUse\":[{},{}]}}}}", ours, ours);
        for error in [
            array_entry("json", &ambiguous, "hooks.PreToolUse", &is_our_hook).unwrap_err(),
            array_replace("json", &ambiguous, "hooks.PreToolUse", &is_our_hook, &ours).unwrap_err(),
            array_remove("json", &ambiguous, "hooks.PreToolUse", &is_our_hook, false).unwrap_err(),
        ] {
            assert!(error.to_string().contains("ambiguous"));
        }

        let nested = array_append("json", "{}", "hooks.PreToolUse", &ours).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&nested).unwrap(),
            json!({"hooks": {"PreToolUse": [ours.clone()]}})
        );
        assert!(array_present("json", &nested, "hooks.PreToolUse").unwrap());
        assert_eq!(
            array_remove("json", &nested, "hooks.PreToolUse", &is_our_hook, true).unwrap(),
            "{}"
        );
        assert_eq!(
            array_remove("json", &nested, "hooks.PreToolUse", &is_our_hook, false).unwrap(),
            "{\"hooks\": {\"PreToolUse\":[]}}"
        );

        let pretty = "{\n\t\"theme\": \"dark\"\n}\n";
        let appended = array_append("json", pretty, "hooks.PreToolUse", &ours).unwrap();
        assert!(appended.contains("\t\"hooks\": {"));
        assert!(appended.contains("\t\t\"PreToolUse\": ["));
        assert_eq!(
            array_remove("json", &appended, "hooks.PreToolUse", &is_our_hook, true).unwrap(),
            pretty
        );

        let crlf = "{\r\n\t\"theme\": \"dark\"\r\n}\r\n";
        let appended = array_append("json", crlf, "hooks.PreToolUse", &ours).unwrap();
        assert_eq!(
            appended.matches('\n').count(),
            appended.matches("\r\n").count()
        );
        assert_eq!(
            array_remove("json", &appended, "hooks.PreToolUse", &is_our_hook, true).unwrap(),
            crlf
        );

        let existing = "{\"hooks\":{\"PreToolUse\":[]}}";
        let appended = array_append("json", existing, "hooks.PreToolUse", &ours).unwrap();
        assert_eq!(
            array_remove("json", &appended, "hooks.PreToolUse", &is_our_hook, false).unwrap(),
            existing
        );
        assert_eq!(
            array_remove("json", &appended, "hooks.PreToolUse", &is_our_hook, true).unwrap(),
            "{}"
        );

        let created = array_append("json", "", "hooks.PreToolUse", &ours).unwrap();
        assert!(created.contains("\"PreToolUse\": ["));
        let pruned =
            array_remove("json", &created, "hooks.PreToolUse", &is_our_hook, true).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&pruned).unwrap(),
            json!({})
        );
        assert_eq!(
            array_remove("json", "{\"other\":1}", "hooks.missing", &is_our_hook, true).unwrap(),
            "{\"other\":1}"
        );
        assert!(array_append("json", "{}", "", &ours).is_err());
        assert!(array_append("json", "{\"hooks\":[]}", "hooks.PreToolUse", &ours).is_err());
    }

    #[test]
    fn rejects_unknown_formats_and_empty_paths() {
        assert!(entry("yaml", "{}", "mcpServers", "puffkip").is_err());
        assert!(entry("json", "{}", "", "puffkip").is_err());
        assert!(entry("json", "{}", "a..b", "puffkip").is_err());
        assert!(edit("json", "{}", "mcpServers", "", Some(&json!(1))).is_err());
        assert!(entry("json", "[]", "mcpServers", "puffkip").is_err());
        assert!(entry("toml", "not = [valid", "mcp_servers", "puffkip").is_err());
    }
}
