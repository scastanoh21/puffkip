//! Read-only MCP server over newline-delimited JSON-RPC 2.0 stdio.
//!
//! The server never runs commands or touches the filesystem. Every tool query is
//! validated, pinned to the configured host and delegated to a trusted callback
//! that returns an already redacted JSON object.

use crate::integration::Query;
use serde_json::{Map, Value, json};
use std::io::{self, BufRead, Write};

const MAX_FRAME_BYTES: usize = 64 * 1024;
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const SERVER_NAME: &str = crate::brand::SLUG;
const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";
const SUPPORTED_PROTOCOL_VERSIONS: [&str; 3] = ["2024-11-05", "2025-03-26", "2025-06-18"];
const DEFAULT_EVENTS_LIMIT: u16 = 20;
const DEFAULT_STATUS_GROUP_BY: &str = "session";
const DEFAULT_STATUS_LIMIT: u16 = 12;
const STATUS_GROUP_BY: [&str; 4] = ["agent", "session", "project", "worktree"];

const PARSE_ERROR: (i64, &str) = (-32700, "Parse error");
const INVALID_REQUEST: (i64, &str) = (-32600, "Invalid Request");
const METHOD_NOT_FOUND: (i64, &str) = (-32601, "Method not found");
const INVALID_PARAMS: (i64, &str) = (-32602, "Invalid params");
const INTERNAL_ERROR: (i64, &str) = (-32603, "Internal error");

enum LineFrame {
    Eof,
    TooLong,
    Line(Vec<u8>),
}

/// Serve read-only MCP JSON-RPC 2.0 requests until the input reaches EOF.
pub fn serve<R: BufRead, W: Write, F: FnMut(Query) -> io::Result<Value>>(
    input: R,
    output: W,
    host: &str,
    mut query: F,
) -> io::Result<()> {
    let mut input = input;
    let mut output = output;
    loop {
        match read_line_bounded(&mut input, MAX_FRAME_BYTES)? {
            LineFrame::Eof => return Ok(()),
            LineFrame::TooLong => {
                let response = error_response(Value::Null, PARSE_ERROR);
                write_response(&mut output, &response)?;
            }
            LineFrame::Line(bytes) => {
                if bytes.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                let response = match serde_json::from_slice::<Value>(&bytes) {
                    Ok(message) => handle_message(message, host, &mut query),
                    Err(_) => Some(error_response(Value::Null, PARSE_ERROR)),
                };
                if let Some(response) = response {
                    write_response(&mut output, &response)?;
                }
            }
        }
    }
}

fn read_line_bounded<R: BufRead>(input: &mut R, limit: usize) -> io::Result<LineFrame> {
    let mut bytes = Vec::new();
    let mut saw_bytes = false;
    let mut too_long = false;
    loop {
        let buf = input.fill_buf()?;
        if buf.is_empty() {
            if !saw_bytes {
                return Ok(LineFrame::Eof);
            }
            break;
        }
        saw_bytes = true;
        if let Some(index) = buf.iter().position(|&byte| byte == b'\n') {
            if !too_long {
                if bytes.len().saturating_add(index) > limit {
                    bytes.clear();
                    too_long = true;
                } else {
                    bytes.extend_from_slice(&buf[..index]);
                }
            }
            input.consume(index + 1);
            break;
        }
        let chunk = buf.len();
        if !too_long {
            if bytes.len().saturating_add(chunk) > limit {
                bytes.clear();
                too_long = true;
            } else {
                bytes.extend_from_slice(buf);
            }
        }
        input.consume(chunk);
    }
    if too_long {
        return Ok(LineFrame::TooLong);
    }
    if bytes.last() == Some(&b'\r') {
        bytes.pop();
    }
    Ok(LineFrame::Line(bytes))
}

fn handle_message<F>(message: Value, host: &str, query: &mut F) -> Option<Value>
where
    F: FnMut(Query) -> io::Result<Value>,
{
    let Some(object) = message.as_object() else {
        return Some(error_response(Value::Null, INVALID_REQUEST));
    };
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "jsonrpc" | "id" | "method" | "params"))
    {
        return Some(error_response(Value::Null, INVALID_REQUEST));
    }
    if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Some(error_response(Value::Null, INVALID_REQUEST));
    }
    let Some(method) = object.get("method").and_then(Value::as_str) else {
        return Some(error_response(Value::Null, INVALID_REQUEST));
    };
    let id = match object.get("id") {
        None => {
            // JSON-RPC notifications never receive a response or invoke queries.
            return None;
        }
        Some(Value::String(value)) => Value::String(value.clone()),
        Some(value) if value.is_number() => value.clone(),
        Some(_) => return Some(error_response(Value::Null, INVALID_REQUEST)),
    };
    let outcome = dispatch(method, object.get("params"), host, query);
    match outcome {
        Ok(result) => {
            let mut envelope = Map::new();
            envelope.insert("jsonrpc".to_owned(), Value::String("2.0".to_owned()));
            envelope.insert("id".to_owned(), id);
            envelope.insert("result".to_owned(), result);
            Some(Value::Object(envelope))
        }
        Err(error) => Some(error_response(id, error)),
    }
}

fn dispatch<F>(
    method: &str,
    params: Option<&Value>,
    host: &str,
    query: &mut F,
) -> Result<Value, (i64, &'static str)>
where
    F: FnMut(Query) -> io::Result<Value>,
{
    match method {
        "initialize" => initialize(params),
        "notifications/initialized" => {
            require_empty_params(params)?;
            Ok(Value::Object(Map::new()))
        }
        "ping" => {
            require_empty_params(params)?;
            Ok(Value::Object(Map::new()))
        }
        "tools/list" => {
            require_empty_params(params)?;
            Ok(json!({ "tools": tool_definitions() }))
        }
        "tools/call" => call_tool(params, host, query),
        _ => Err(METHOD_NOT_FOUND),
    }
}

fn params_object(params: Option<&Value>) -> Result<Map<String, Value>, (i64, &'static str)> {
    match params {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(Value::Object(map)) => Ok(map.clone()),
        Some(_) => Err(INVALID_PARAMS),
    }
}

fn require_empty_params(params: Option<&Value>) -> Result<(), (i64, &'static str)> {
    if params_object(params)?.is_empty() {
        Ok(())
    } else {
        Err(INVALID_PARAMS)
    }
}

fn initialize(params: Option<&Value>) -> Result<Value, (i64, &'static str)> {
    let params = params_object(params)?;
    if params.keys().any(|key| {
        !matches!(
            key.as_str(),
            "protocolVersion" | "capabilities" | "clientInfo"
        )
    }) {
        return Err(INVALID_PARAMS);
    }
    let version = match params.get("protocolVersion") {
        None => DEFAULT_PROTOCOL_VERSION,
        Some(Value::String(value)) if !value.is_empty() => {
            if SUPPORTED_PROTOCOL_VERSIONS.contains(&value.as_str()) {
                value.as_str()
            } else {
                DEFAULT_PROTOCOL_VERSION
            }
        }
        Some(_) => return Err(INVALID_PARAMS),
    };
    if params
        .get("capabilities")
        .is_some_and(|value| !value.is_object())
    {
        return Err(INVALID_PARAMS);
    }
    if params
        .get("clientInfo")
        .is_some_and(|value| !value.is_object())
    {
        return Err(INVALID_PARAMS);
    }
    Ok(json!({
        "protocolVersion": version,
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": { "name": SERVER_NAME, "version": env!("CARGO_PKG_VERSION") }
    }))
}

fn host_schema() -> Value {
    json!({
        "type": "string",
        "description": "Execution host identity; must match the pinned host."
    })
}

fn tool_definitions() -> Vec<Value> {
    let read_only = || {
        json!({
            "readOnlyHint": true,
            "destructiveHint": false,
            "idempotentHint": true,
            "openWorldHint": false
        })
    };
    vec![
        json!({
            "name": "status",
            "description": "Read redacted host status, jobs, prevention and external build guidance.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "host": host_schema(),
                    "group_by": {
                        "type": "string",
                        "enum": STATUS_GROUP_BY,
                        "default": DEFAULT_STATUS_GROUP_BY,
                        "description": "Group jobs by an attribution field."
                    },
                    "agent": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": crate::origin::MAX_AGENT_NAME,
                        "pattern": "^[A-Za-z0-9][A-Za-z0-9._-]{0,31}$",
                        "not": { "enum": ["unknown", "conflict"] },
                        "description": "Restrict grouped status to a known agent such as claude or omp, or any other safe agent name."
                    },
                    "session": {
                        "type": "string",
                        "pattern": "^[0-9a-f]{64}$",
                        "description": "Opaque lowercase hexadecimal session reference."
                    },
                    "project": {
                        "type": "string",
                        "pattern": "^[0-9a-f]{64}$",
                        "description": "Opaque lowercase hexadecimal project reference."
                    },
                    "worktree": {
                        "type": "string",
                        "pattern": "^[0-9a-f]{64}$",
                        "description": "Opaque lowercase hexadecimal worktree reference."
                    },
                    "after": {
                        "type": "integer",
                        "minimum": 0,
                        "default": 0,
                        "description": "Last seen ticket; omit or use 0 to start."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 12,
                        "default": DEFAULT_STATUS_LIMIT,
                        "description": "Maximum number of jobs in the page."
                    }
                },
                "required": ["host"],
                "additionalProperties": false
            },
            "annotations": read_only()
        }),
        json!({
            "name": "plan",
            "description": "Read the admission plan for a known heavy profile.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "host": host_schema(),
                    "profile": {
                        "type": "string",
                        "enum": ["cargo", "rustc", "docker", "tsc", "vite", "vitest", "build"],
                        "description": "Known heavy operation profile."
                    }
                },
                "required": ["host", "profile"],
                "additionalProperties": false
            },
            "annotations": read_only()
        }),
        json!({
            "name": "why",
            "description": "Read the redacted blockers and evidence for a queued ticket.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "host": host_schema(),
                    "ticket": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Positive scheduler ticket number."
                    }
                },
                "required": ["host", "ticket"],
                "additionalProperties": false
            },
            "annotations": read_only()
        }),
        json!({
            "name": "events",
            "description": "Read redacted lifecycle events after a cursor.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "host": host_schema(),
                    "after": {
                        "type": "integer",
                        "minimum": 0,
                        "default": 0,
                        "description": "Last seen event sequence; omit or use 0 to start."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 100,
                        "default": DEFAULT_EVENTS_LIMIT,
                        "description": "Maximum number of events in the page."
                    }
                },
                "required": ["host"],
                "additionalProperties": false
            },
            "annotations": read_only()
        }),
    ]
}

fn call_tool<F>(
    params: Option<&Value>,
    host: &str,
    query: &mut F,
) -> Result<Value, (i64, &'static str)>
where
    F: FnMut(Query) -> io::Result<Value>,
{
    let params = params_object(params)?;
    if params
        .keys()
        .any(|key| !matches!(key.as_str(), "name" | "arguments"))
    {
        return Err(INVALID_PARAMS);
    }
    let Some(Value::String(name)) = params.get("name") else {
        return Err(INVALID_PARAMS);
    };
    let arguments = match params.get("arguments") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => return Err(INVALID_PARAMS),
    };
    let request = parse_tool_arguments(name, &arguments, host)?;
    let is_events = matches!(request, Query::Events { .. });
    let is_grouped = matches!(request, Query::Grouped { .. });
    let result = match query(request) {
        Ok(result) => result,
        Err(e) if is_events && e.kind() == io::ErrorKind::InvalidInput => {
            return Err((-32602, "Expired cursor. Restart with after=0."));
        }
        Err(_) => return Err(INTERNAL_ERROR),
    };
    let result = validate_result(result, host, is_events, is_grouped)?;
    let text = serde_json::to_string(&result).map_err(|_| INTERNAL_ERROR)?;
    Ok(json!({
        "content": [{ "type": "text", "text": text }],
        "isError": false
    }))
}

fn require_known_keys(
    arguments: &Map<String, Value>,
    allowed: &[&str],
) -> Result<(), (i64, &'static str)> {
    if arguments.keys().all(|key| allowed.contains(&key.as_str())) {
        Ok(())
    } else {
        Err(INVALID_PARAMS)
    }
}

fn parse_tool_arguments(
    name: &str,
    arguments: &Map<String, Value>,
    host: &str,
) -> Result<Query, (i64, &'static str)> {
    match arguments.get("host") {
        Some(Value::String(value)) if value.as_str() == host => {}
        _ => return Err(INVALID_PARAMS),
    }
    match name {
        "status" => {
            require_known_keys(
                arguments,
                &[
                    "host", "group_by", "agent", "session", "project", "worktree", "after", "limit",
                ],
            )?;
            if arguments.len() == 1 {
                return Ok(Query::Status);
            }
            let group_by = match arguments.get("group_by") {
                None => DEFAULT_STATUS_GROUP_BY.to_owned(),
                Some(Value::String(value)) if STATUS_GROUP_BY.contains(&value.as_str()) => {
                    value.clone()
                }
                Some(_) => return Err(INVALID_PARAMS),
            };
            let agent = match arguments.get("agent") {
                None => None,
                Some(Value::String(value)) if crate::origin::safe_agent(value) => {
                    Some(value.clone())
                }
                Some(_) => return Err(INVALID_PARAMS),
            };
            let digest = |key: &str| -> Result<Option<String>, (i64, &'static str)> {
                match arguments.get(key) {
                    None => Ok(None),
                    Some(Value::String(value)) if valid_digest(value) => Ok(Some(value.clone())),
                    Some(_) => Err(INVALID_PARAMS),
                }
            };
            let session = digest("session")?;
            let project = digest("project")?;
            let worktree = digest("worktree")?;
            let after = match arguments.get("after") {
                None => 0,
                Some(value) => value.as_u64().ok_or(INVALID_PARAMS)?,
            };
            let limit = match arguments.get("limit") {
                None => DEFAULT_STATUS_LIMIT,
                Some(value) => {
                    let value = value.as_u64().ok_or(INVALID_PARAMS)?;
                    if !(1..=u64::from(DEFAULT_STATUS_LIMIT)).contains(&value) {
                        return Err(INVALID_PARAMS);
                    }
                    u16::try_from(value).map_err(|_| INVALID_PARAMS)?
                }
            };
            Ok(Query::Grouped {
                group_by,
                agent,
                session,
                project,
                worktree,
                after,
                limit,
            })
        }
        "plan" => {
            require_known_keys(arguments, &["host", "profile"])?;
            let Some(Value::String(profile)) = arguments.get("profile") else {
                return Err(INVALID_PARAMS);
            };
            if <crate::calibration::Profile as clap::ValueEnum>::from_str(profile, false).is_err() {
                return Err(INVALID_PARAMS);
            }
            Ok(Query::Plan {
                profile: profile.clone(),
            })
        }
        "why" => {
            require_known_keys(arguments, &["host", "ticket"])?;
            let Some(ticket) = arguments.get("ticket").and_then(Value::as_u64) else {
                return Err(INVALID_PARAMS);
            };
            if ticket == 0 {
                return Err(INVALID_PARAMS);
            }
            Ok(Query::Why { ticket })
        }
        "events" => {
            require_known_keys(arguments, &["host", "after", "limit"])?;
            let after = match arguments.get("after") {
                None => 0,
                Some(value) => value.as_u64().ok_or(INVALID_PARAMS)?,
            };
            let limit = match arguments.get("limit") {
                None => DEFAULT_EVENTS_LIMIT,
                Some(value) => {
                    let value = value.as_u64().ok_or(INVALID_PARAMS)?;
                    if !(1..=100).contains(&value) {
                        return Err(INVALID_PARAMS);
                    }
                    u16::try_from(value).map_err(|_| INVALID_PARAMS)?
                }
            };
            Ok(Query::Events { after, limit })
        }
        _ => Err(INVALID_PARAMS),
    }
}

fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn validate_result(
    result: Value,
    host: &str,
    is_events: bool,
    is_grouped: bool,
) -> Result<Value, (i64, &'static str)> {
    let Some(object) = result.as_object() else {
        return Err(INTERNAL_ERROR);
    };
    match object.get("host") {
        Some(Value::String(value)) if value.as_str() == host => {}
        _ => return Err(INTERNAL_ERROR),
    }
    if is_grouped {
        let total = object
            .get("total")
            .and_then(Value::as_u64)
            .ok_or(INTERNAL_ERROR)?;
        let (Some(groups), Some(jobs), Some(observed), Some(next)) = (
            object.get("groups"),
            object.get("jobs"),
            object.get("observed"),
            object.get("next"),
        ) else {
            return Err(INTERNAL_ERROR);
        };
        return Ok(json!({
            "host": host,
            "total":total,
            "groups": groups.clone(),
            "jobs": jobs.clone(),
            "observed": observed.clone(),
            "next": next.clone()
        }));
    }
    if !is_events {
        return Ok(result);
    }
    let Some(next) = object.get("next").and_then(Value::as_u64) else {
        return Err(INTERNAL_ERROR);
    };
    let Some(Value::Array(events)) = object.get("events") else {
        return Err(INTERNAL_ERROR);
    };
    let mut sanitized = Vec::with_capacity(events.len());
    for event in events {
        let Some(event) = event.as_object() else {
            return Err(INTERNAL_ERROR);
        };
        let (Some(seq), Some(ticket), Some(phase)) = (
            event.get("seq").and_then(Value::as_u64),
            event.get("ticket").and_then(Value::as_u64),
            event.get("phase"),
        ) else {
            return Err(INTERNAL_ERROR);
        };
        if !matches!(phase, Value::String(_) | Value::Object(_)) {
            return Err(INTERNAL_ERROR);
        }
        sanitized.push(json!({
            "seq": seq,
            "ticket": ticket,
            "phase": phase.clone()
        }));
    }
    Ok(json!({
        "host": host,
        "events": sanitized,
        "next": next
    }))
}

fn error_response(id: Value, (code, message): (i64, &str)) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message }
    })
}

struct LimitedBuffer {
    bytes: Vec<u8>,
    limit: usize,
}

impl Write for LimitedBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.bytes.len().saturating_add(buf.len()) > self.limit {
            return Err(io::Error::other("response too large"));
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn encode_response(response: &Value) -> io::Result<Vec<u8>> {
    let mut buffer = LimitedBuffer {
        bytes: Vec::new(),
        limit: MAX_RESPONSE_BYTES.saturating_sub(1),
    };
    serde_json::to_writer(&mut buffer, response).map_err(io::Error::other)?;
    Ok(buffer.bytes)
}

fn write_response<W: Write>(output: &mut W, response: &Value) -> io::Result<()> {
    if let Ok(mut bytes) = encode_response(response) {
        bytes.push(b'\n');
        output.write_all(&bytes)?;
        return output.flush();
    }
    let id = response.get("id").cloned().unwrap_or(Value::Null);
    let fallback = error_response(id, (-32603, "Response too large"));
    let bytes = match encode_response(&fallback) {
        Ok(bytes) => bytes,
        Err(_) => encode_response(&error_response(Value::Null, INTERNAL_ERROR))?,
    };
    output.write_all(&bytes)?;
    output.write_all(b"\n")?;
    output.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const HOST: &str = "host-synthetic-1";
    const SECRET: &str = "synthetic-secret-token";

    fn exchange<F>(lines: &[String], host: &str, mut callback: F) -> (Vec<Value>, Vec<Query>)
    where
        F: FnMut(Query) -> io::Result<Value>,
    {
        let mut input = lines.join("\n");
        input.push('\n');
        let mut output = Vec::new();
        let mut seen = Vec::new();
        let mut wrapped = |query: Query| {
            seen.push(query.clone());
            callback(query)
        };
        serve(
            Cursor::new(input.into_bytes()),
            &mut output,
            host,
            &mut wrapped,
        )
        .expect("serve succeeds");
        let text = String::from_utf8(output).expect("utf8 output");
        let responses = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("json response"))
            .collect();
        (responses, seen)
    }

    fn request(id: u64, method: &str, params: Value) -> String {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        })
        .to_string()
    }

    fn call(id: u64, name: &str, arguments: Value) -> String {
        request(
            id,
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        )
    }

    fn synthetic_result(query: Query) -> Value {
        match query {
            Query::Status => json!({
                "host": HOST,
                "draining": false,
                "jobs": [{ "id": "J1", "ticket": 4, "phase": "Running" }]
            }),
            Query::Plan { profile } => json!({
                "host": HOST,
                "profile": profile,
                "decision": { "admitted": true, "blockers": [] }
            }),
            Query::Why { ticket } => json!({
                "host": HOST,
                "ticket": ticket,
                "blockers": [{ "reason": "memory" }]
            }),
            Query::Events { after, limit } => json!({
                "host": HOST,
                "events": [{ "seq": after + 1, "ticket": 7, "phase": "Queued" }],
                "next": after + 1,
                "limit": limit
            }),
            Query::Grouped {
                group_by,
                agent,
                session,
                project,
                worktree,
                after,
                limit,
            } => json!({
                "host": HOST,
                "groups": [{
                    "key": group_by,
                    "agent": agent,
                    "session": session,
                    "project": project,
                    "worktree": worktree
                }],
                "jobs": [{ "ticket": after + 1, "phase": "Queued" }],
                "observed": { "trees": [] },
                "total": 42,
                "next": after + 1,
                "limit": limit
            }),
        }
    }

    fn text_result(response: &Value) -> Value {
        assert_eq!(response["result"]["isError"], false);
        let text = response["result"]["content"][0]["text"]
            .as_str()
            .expect("text content");
        serde_json::from_str(text).expect("json text content")
    }

    fn error_code(response: &Value) -> i64 {
        response["error"]["code"]
            .as_i64()
            .expect("error code present")
    }

    #[test]
    fn initialize_ping_and_tools_list_are_strict_and_read_only() {
        let lines = vec![
            request(
                1,
                "initialize",
                json!({
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": { "name": "synthetic", "version": "1" }
                }),
            ),
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string(),
            request(2, "ping", json!({})),
            request(3, "tools/list", json!({})),
        ];
        let (responses, seen) = exchange(&lines, HOST, |query| Ok(synthetic_result(query)));
        assert!(seen.is_empty());
        assert_eq!(responses.len(), 3);

        let init = &responses[0]["result"];
        assert_eq!(init["protocolVersion"], "2025-03-26");
        assert_eq!(init["capabilities"]["tools"]["listChanged"], false);
        assert_eq!(init["serverInfo"]["name"], SERVER_NAME);
        assert_eq!(responses[1]["id"], 2);
        assert_eq!(responses[1]["result"], json!({}));

        let tools = responses[2]["result"]["tools"]
            .as_array()
            .expect("tools array");
        let names: Vec<&str> = tools
            .iter()
            .map(|tool| tool["name"].as_str().expect("tool name"))
            .collect();
        assert_eq!(names, vec!["status", "plan", "why", "events"]);
        for tool in tools {
            assert_eq!(tool["annotations"]["readOnlyHint"], true);
            assert_eq!(tool["inputSchema"]["additionalProperties"], false);
            let required = tool["inputSchema"]["required"]
                .as_array()
                .expect("required array");
            assert!(required.iter().any(|item| item == "host"));
        }
        let status = &tools[0]["inputSchema"]["properties"];
        assert_eq!(
            status["group_by"]["enum"],
            json!(["agent", "session", "project", "worktree"])
        );
        assert_eq!(status["group_by"]["default"], "session");
        assert!(status["agent"].get("enum").is_none());
        assert_eq!(status["agent"]["type"], "string");
        assert_eq!(status["agent"]["minLength"], 1);
        assert_eq!(status["agent"]["maxLength"], 32);
        assert_eq!(
            status["agent"]["pattern"],
            "^[A-Za-z0-9][A-Za-z0-9._-]{0,31}$"
        );
        assert_eq!(
            status["agent"]["not"]["enum"],
            json!(["unknown", "conflict"])
        );
        for key in ["session", "project", "worktree"] {
            assert_eq!(status[key]["pattern"], "^[0-9a-f]{64}$");
        }
        assert_eq!(status["after"]["minimum"], 0);
        assert_eq!(status["after"]["default"], 0);
        assert_eq!(status["limit"]["minimum"], 1);
        assert_eq!(status["limit"]["maximum"], 12);
        assert_eq!(status["limit"]["default"], 12);
        assert!(status.get("mine").is_none());
        assert_eq!(
            tools[1]["inputSchema"]["properties"]["profile"]["enum"],
            json!(["cargo", "rustc", "docker", "tsc", "vite", "vitest", "build"])
        );
        assert_eq!(
            tools[2]["inputSchema"]["properties"]["ticket"]["minimum"],
            1
        );
        assert_eq!(tools[3]["inputSchema"]["properties"]["after"]["default"], 0);
        assert_eq!(tools[3]["inputSchema"]["properties"]["limit"]["minimum"], 1);
        assert_eq!(
            tools[3]["inputSchema"]["properties"]["limit"]["maximum"],
            100
        );
    }

    #[test]
    fn status_returns_text_json_and_delegates_the_pinned_query() {
        let lines = vec![call(10, "status", json!({ "host": HOST }))];
        let (responses, seen) = exchange(&lines, HOST, |query| Ok(synthetic_result(query)));
        assert_eq!(responses.len(), 1);
        assert_eq!(seen, vec![Query::Status]);
        assert_eq!(responses[0]["id"], 10);
        let text = text_result(&responses[0]);
        assert_eq!(text["host"], HOST);
        assert_eq!(text["draining"], false);
        assert_eq!(text["jobs"][0]["id"], "J1");
    }

    #[test]
    fn status_optional_filters_create_grouped_queries_with_defaults() {
        let session = "a".repeat(64);
        let project = "b".repeat(64);
        let worktree = "c".repeat(64);
        let lines = vec![
            call(1, "status", json!({ "host": HOST, "group_by": "agent" })),
            call(
                2,
                "status",
                json!({
                    "host": HOST,
                    "group_by": "worktree",
                    "agent": "claude",
                    "session": session,
                    "project": project,
                    "worktree": worktree,
                    "after": 7,
                    "limit": 5
                }),
            ),
            call(3, "status", json!({ "host": HOST, "agent": "agy" })),
        ];
        let (responses, seen) = exchange(&lines, HOST, |query| Ok(synthetic_result(query)));
        assert_eq!(
            seen,
            vec![
                Query::Grouped {
                    group_by: "agent".to_owned(),
                    agent: None,
                    session: None,
                    project: None,
                    worktree: None,
                    after: 0,
                    limit: DEFAULT_STATUS_LIMIT,
                },
                Query::Grouped {
                    group_by: "worktree".to_owned(),
                    agent: Some("claude".to_owned()),
                    session: Some(session.clone()),
                    project: Some(project.clone()),
                    worktree: Some(worktree),
                    after: 7,
                    limit: 5,
                },
                Query::Grouped {
                    group_by: "session".to_owned(),
                    agent: Some("agy".to_owned()),
                    session: None,
                    project: None,
                    worktree: None,
                    after: 0,
                    limit: DEFAULT_STATUS_LIMIT,
                },
            ]
        );
        assert_eq!(responses.len(), 3);
        for response in &responses {
            let text = text_result(response);
            assert_eq!(text["host"], HOST);
            assert!(text.get("groups").is_some());
            assert!(text.get("jobs").is_some());
            assert!(text.get("observed").is_some());
            assert!(text.get("next").is_some());
            assert!(text.get("limit").is_none());
        }
        assert_eq!(text_result(&responses[1])["groups"][0]["key"], "worktree");
    }

    #[test]
    fn status_agent_filter_accepts_safe_custom_names() {
        let names = [
            "claude",
            "codex",
            "opencode",
            "pi",
            "agy",
            "omp",
            "aider",
            "goose-cli",
            "my_agent.v2",
            "Agent9",
            "gemini",
            "Claude",
        ];
        let lines: Vec<String> = names
            .iter()
            .enumerate()
            .map(|(index, name)| {
                call(
                    index as u64 + 1,
                    "status",
                    json!({ "host": HOST, "agent": name }),
                )
            })
            .collect();
        let (responses, seen) = exchange(&lines, HOST, |query| Ok(synthetic_result(query)));
        assert_eq!(responses.len(), names.len());
        assert_eq!(seen.len(), names.len());
        for (index, name) in names.iter().enumerate() {
            assert_eq!(
                seen[index],
                Query::Grouped {
                    group_by: "session".to_owned(),
                    agent: Some((*name).to_owned()),
                    session: None,
                    project: None,
                    worktree: None,
                    after: 0,
                    limit: DEFAULT_STATUS_LIMIT,
                }
            );
            assert_eq!(text_result(&responses[index])["groups"][0]["agent"], *name);
        }
    }

    #[test]
    fn status_agent_filter_rejects_paths_reserved_words_and_unsafe_names() {
        let long = "a".repeat(crate::origin::MAX_AGENT_NAME + 1);
        let unsafe_names = [
            "",
            "unknown",
            "conflict",
            ".",
            "..",
            ".hidden",
            "-flag",
            "a/b",
            "../a",
            "a\\b",
            "a b",
            "a\nb",
            "a\0b",
            "agént",
            long.as_str(),
        ];
        let lines: Vec<String> = unsafe_names
            .iter()
            .enumerate()
            .map(|(index, name)| {
                call(
                    index as u64 + 1,
                    "status",
                    json!({ "host": HOST, "agent": name }),
                )
            })
            .collect();
        let (responses, seen) = exchange(&lines, HOST, |query| Ok(synthetic_result(query)));
        assert!(seen.is_empty());
        assert_eq!(responses.len(), unsafe_names.len());
        for response in &responses {
            assert_eq!(error_code(response), -32602);
            assert!(response.get("result").is_none());
        }
    }

    #[test]
    fn status_filters_reject_invalid_values_and_mutations_before_callbacks() {
        let digest_short = "a".repeat(63);
        let digest_long = "a".repeat(65);
        let digest_upper = "A".repeat(64);
        let digest_nonhex = "g".repeat(64);
        let bad = [
            call(1, "status", json!({ "host": HOST, "group_by": "ticket" })),
            call(2, "status", json!({ "host": HOST, "group_by": "Session" })),
            call(3, "status", json!({ "host": HOST, "group_by": null })),
            call(4, "status", json!({ "host": HOST, "agent": "unknown" })),
            call(5, "status", json!({ "host": HOST, "agent": "conflict" })),
            call(6, "status", json!({ "host": HOST, "agent": 1 })),
            call(
                7,
                "status",
                json!({ "host": HOST, "session": digest_short }),
            ),
            call(8, "status", json!({ "host": HOST, "session": digest_long })),
            call(
                9,
                "status",
                json!({ "host": HOST, "project": digest_upper }),
            ),
            call(
                10,
                "status",
                json!({ "host": HOST, "worktree": digest_nonhex }),
            ),
            call(11, "status", json!({ "host": HOST, "session": 7 })),
            call(12, "status", json!({ "host": HOST, "after": -1 })),
            call(13, "status", json!({ "host": HOST, "after": 1.5 })),
            call(14, "status", json!({ "host": HOST, "after": "1" })),
            call(15, "status", json!({ "host": HOST, "limit": 0 })),
            call(16, "status", json!({ "host": HOST, "limit": 13 })),
            call(17, "status", json!({ "host": HOST, "limit": 2.5 })),
            call(18, "status", json!({ "host": HOST, "limit": "3" })),
            call(19, "status", json!({ "host": HOST, "mine": true })),
            call(
                20,
                "status",
                json!({ "host": HOST, "group_by": "session", "mine": false }),
            ),
            call(21, "status", json!({ "host": HOST, "command": "true" })),
            call(22, "status", json!({ "host": HOST, "cancel": 1 })),
            call(23, "status", json!({ "host": HOST, "drain": true })),
            call(
                24,
                "status",
                json!({ "host": HOST, "group_by": "agent", "extra": 1 }),
            ),
            call(
                25,
                "status",
                json!({ "host": "host-other", "group_by": "agent" }),
            ),
        ];
        let (responses, seen) = exchange(&bad, HOST, |query| Ok(synthetic_result(query)));
        assert!(seen.is_empty());
        assert_eq!(responses.len(), bad.len());
        for response in &responses {
            assert_eq!(error_code(response), -32602);
            assert!(response.get("result").is_none());
            let text = response.to_string();
            assert!(!text.contains("command"));
            assert!(!text.contains("cancel"));
            assert!(!text.contains("drain"));
        }

        let bounds = vec![
            call(1, "status", json!({ "host": HOST, "limit": 1 })),
            call(
                2,
                "status",
                json!({
                    "host": HOST,
                    "group_by": "project",
                    "agent": "pi",
                    "project": "d".repeat(64),
                    "after": 0,
                    "limit": 12
                }),
            ),
            call(3, "status", json!({ "host": HOST, "group_by": "session" })),
        ];
        let (responses, seen) = exchange(&bounds, HOST, |query| Ok(synthetic_result(query)));
        assert_eq!(
            seen,
            vec![
                Query::Grouped {
                    group_by: "session".to_owned(),
                    agent: None,
                    session: None,
                    project: None,
                    worktree: None,
                    after: 0,
                    limit: 1,
                },
                Query::Grouped {
                    group_by: "project".to_owned(),
                    agent: Some("pi".to_owned()),
                    session: None,
                    project: Some("d".repeat(64)),
                    worktree: None,
                    after: 0,
                    limit: 12,
                },
                Query::Grouped {
                    group_by: "session".to_owned(),
                    agent: None,
                    session: None,
                    project: None,
                    worktree: None,
                    after: 0,
                    limit: 12,
                },
            ]
        );
        assert_eq!(responses.len(), 3);
    }

    #[test]
    fn callback_grouped_results_are_host_pinned_and_allowlisted() {
        let lines = vec![
            call(1, "status", json!({ "host": HOST, "group_by": "session" })),
            call(2, "status", json!({ "host": HOST, "group_by": "agent" })),
            call(3, "status", json!({ "host": HOST, "group_by": "project" })),
            call(4, "status", json!({ "host": HOST, "group_by": "worktree" })),
            call(5, "status", json!({ "host": HOST, "group_by": "agent" })),
            call(6, "status", json!({ "host": HOST, "group_by": "agent" })),
        ];
        let mut call_count = 0;
        let (responses, _) = exchange(&lines, HOST, |_| {
            call_count += 1;
            match call_count {
                1 => Ok(json!({
                    "host": HOST,
                    "groups": [{ "key": "opaque", "queued": 1, "running": 2 }],
                    "jobs": [{ "ticket": 1, "phase": "Queued" }],
                    "observed": { "trees": [{ "partial": true }] },
                    "total": 3,
                    "next": 1,
                    "argv": [SECRET],
                    "command": SECRET
                })),
                2 => Ok(json!({
                    "host": "host-other",
                    "groups": [],
                    "jobs": [],
                    "observed": {},
                    "next": 0
                })),
                3 => Ok(json!({ "host": HOST, "jobs": [], "observed": {}, "next": 0 })),
                4 => Ok(json!({ "host": HOST, "groups": [], "observed": {}, "next": 0 })),
                5 => Ok(json!({ "host": HOST, "groups": [], "jobs": [], "next": 0 })),
                _ => Ok(json!({ "host": HOST, "groups": [], "jobs": [], "observed": {} })),
            }
        });
        assert_eq!(responses.len(), 6);
        let first = text_result(&responses[0]);
        assert_eq!(first["host"], HOST);
        assert_eq!(
            first["groups"],
            json!([{ "key": "opaque", "queued": 1, "running": 2 }])
        );
        assert_eq!(first["jobs"], json!([{ "ticket": 1, "phase": "Queued" }]));
        assert_eq!(first["observed"], json!({ "trees": [{ "partial": true }] }));
        assert_eq!(first["next"], 1);
        assert_eq!(first["total"], 3);
        assert_eq!(first.as_object().expect("object").len(), 6);
        assert!(!responses[0].to_string().contains(SECRET));
        for response in &responses[1..] {
            assert_eq!(error_code(response), -32603);
            assert_eq!(response["error"]["message"], "Internal error");
            assert!(response.get("result").is_none());
            assert!(!response.to_string().contains("host-other"));
        }
    }

    #[test]
    fn plan_accepts_only_known_profiles() {
        for (index, profile) in ["cargo", "rustc", "docker", "tsc", "vite", "vitest", "build"]
            .into_iter()
            .enumerate()
        {
            let line = call(
                index as u64 + 1,
                "plan",
                json!({ "host": HOST, "profile": profile }),
            );
            let (responses, seen) = exchange(&[line], HOST, |query| Ok(synthetic_result(query)));
            assert_eq!(seen.len(), 1);
            assert_eq!(
                seen[0],
                Query::Plan {
                    profile: profile.to_owned()
                }
            );
            assert_eq!(text_result(&responses[0])["profile"], profile);
        }
        let bad = [
            call(1, "plan", json!({ "host": HOST, "profile": "shell" })),
            call(2, "plan", json!({ "host": HOST, "profile": "Cargo" })),
            call(3, "plan", json!({ "host": HOST, "profile": 7 })),
            call(4, "plan", json!({ "host": HOST })),
            call(
                5,
                "plan",
                json!({ "host": HOST, "profile": "cargo", "extra": true }),
            ),
        ];
        let (responses, seen) = exchange(&bad, HOST, |query| Ok(synthetic_result(query)));
        assert!(seen.is_empty());
        assert_eq!(responses.len(), bad.len());
        for response in &responses {
            assert_eq!(error_code(response), -32602);
        }
    }

    #[test]
    fn why_accepts_only_positive_integer_tickets() {
        let line = call(1, "why", json!({ "host": HOST, "ticket": 42 }));
        let (responses, seen) = exchange(&[line], HOST, |query| Ok(synthetic_result(query)));
        assert_eq!(seen, vec![Query::Why { ticket: 42 }]);
        assert_eq!(text_result(&responses[0])["ticket"], 42);

        let bad = [
            call(1, "why", json!({ "host": HOST, "ticket": 0 })),
            call(2, "why", json!({ "host": HOST, "ticket": -1 })),
            call(3, "why", json!({ "host": HOST, "ticket": 1.5 })),
            call(4, "why", json!({ "host": HOST, "ticket": "9" })),
            call(5, "why", json!({ "host": HOST })),
            call(
                6,
                "why",
                json!({ "host": HOST, "ticket": 9, "unknown": null }),
            ),
        ];
        let (responses, seen) = exchange(&bad, HOST, |query| Ok(synthetic_result(query)));
        assert!(seen.is_empty());
        for response in &responses {
            assert_eq!(error_code(response), -32602);
        }
    }

    #[test]
    fn wrong_and_stale_hosts_are_rejected_before_callbacks_or_results() {
        let lines = vec![
            call(1, "status", json!({})),
            call(2, "status", json!({ "host": "host-other" })),
            call(3, "status", json!({ "host": "host-stale" })),
            call(4, "status", json!({ "host": 7 })),
            call(
                5,
                "events",
                json!({ "host": "host-stale", "after": 0, "limit": 5 }),
            ),
        ];
        let (responses, seen) = exchange(&lines, HOST, |query| Ok(synthetic_result(query)));
        assert!(seen.is_empty());
        for response in &responses {
            assert_eq!(error_code(response), -32602);
            assert!(response.get("result").is_none());
        }

        let stale = vec![call(1, "status", json!({ "host": HOST }))];
        let (responses, seen) = exchange(&stale, HOST, |_| {
            Ok(json!({ "host": "host-stale", "draining": false }))
        });
        assert_eq!(seen, vec![Query::Status]);
        assert_eq!(responses.len(), 1);
        assert_eq!(error_code(&responses[0]), -32603);
        assert_eq!(responses[0]["error"]["message"], "Internal error");
        assert!(!responses[0].to_string().contains("host-stale"));
    }

    #[test]
    fn events_defaults_pagination_bounds_and_cursor() {
        let lines = vec![
            call(1, "events", json!({ "host": HOST })),
            call(
                2,
                "events",
                json!({ "host": HOST, "after": 5, "limit": 100 }),
            ),
        ];
        let (responses, seen) = exchange(&lines, HOST, |query| Ok(synthetic_result(query)));
        assert_eq!(
            seen,
            vec![
                Query::Events {
                    after: 0,
                    limit: DEFAULT_EVENTS_LIMIT
                },
                Query::Events {
                    after: 5,
                    limit: 100
                }
            ]
        );
        assert_eq!(responses.len(), 2);

        let invalid = [
            call(1, "events", json!({ "host": HOST, "after": -1 })),
            call(2, "events", json!({ "host": HOST, "after": 1.5 })),
            call(3, "events", json!({ "host": HOST, "after": "1" })),
            call(4, "events", json!({ "host": HOST, "limit": 0 })),
            call(5, "events", json!({ "host": HOST, "limit": 101 })),
            call(6, "events", json!({ "host": HOST, "limit": 2.5 })),
            call(7, "events", json!({ "host": HOST, "cursor": "abc" })),
        ];
        let (responses, seen) = exchange(&invalid, HOST, |query| Ok(synthetic_result(query)));
        assert!(seen.is_empty());
        for response in &responses {
            assert_eq!(error_code(response), -32602);
        }

        // Synthetic event log paged by cursor; all state stays in memory.
        let journal: Vec<Value> = (1_u64..=8)
            .map(|seq| json!({ "seq": seq, "ticket": seq * 10, "phase": "Queued" }))
            .collect();
        let page = |id: u64, after: u64| {
            call(
                id,
                "events",
                json!({ "host": HOST, "after": after, "limit": 3 }),
            )
        };
        let lines = vec![page(1, 0), page(2, 3), page(3, 6)];
        let (responses, seen) = exchange(&lines, HOST, move |query| match query {
            Query::Events { after, limit } => {
                let start = usize::try_from(after).expect("cursor fits");
                let end = (start + usize::from(limit)).min(journal.len());
                let events: Vec<Value> = journal
                    .get(start..end)
                    .unwrap_or(&[])
                    .iter()
                    .map(|event| {
                        json!({
                            "seq": event["seq"].as_u64().expect("seq"),
                            "ticket": event["ticket"].as_u64().expect("ticket"),
                            "phase": event["phase"].as_str().expect("phase")
                        })
                    })
                    .collect();
                let next = events
                    .last()
                    .and_then(|event| event["seq"].as_u64())
                    .unwrap_or(after);
                Ok(json!({ "host": HOST, "events": events, "next": next }))
            }
            _ => Err(io::Error::other("unexpected query")),
        });
        assert_eq!(
            seen,
            vec![
                Query::Events { after: 0, limit: 3 },
                Query::Events { after: 3, limit: 3 },
                Query::Events { after: 6, limit: 3 }
            ]
        );
        let mut cursor = 0;
        for response in &responses {
            let text = text_result(response);
            let events = text["events"].as_array().expect("events array");
            assert!(events.len() <= 3);
            for event in events {
                let seq = event["seq"].as_u64().expect("seq");
                assert!(seq > cursor);
                cursor = seq;
                assert_eq!(event.as_object().expect("event object").len(), 3);
            }
            assert!(text["next"].as_u64().expect("next cursor") >= cursor);
        }
        assert_eq!(cursor, 8);
    }

    #[test]
    fn malformed_json_bad_requests_notifications_and_unknown_methods() {
        let mut overlong = "a".repeat(MAX_FRAME_BYTES + 1);
        overlong.push('\n');
        let mut lines = vec![
            "{not json".to_owned(),
            json!({ "jsonrpc": "2.0", "id": 1 }).to_string(),
            json!({ "jsonrpc": "1.0", "id": 2, "method": "ping" }).to_string(),
            json!({ "jsonrpc": "2.0", "id": 3, "method": "ping", "extra": 1 }).to_string(),
            json!({ "jsonrpc": "2.0", "id": null, "method": "ping" }).to_string(),
            json!({ "jsonrpc": "2.0", "id": true, "method": "ping" }).to_string(),
            json!([{ "jsonrpc": "2.0", "id": 4, "method": "ping" }]).to_string(),
            request(5, "ping", json!([1, 2])),
            json!({ "jsonrpc": "2.0", "id": 6, "method": "shell/exec" }).to_string(),
            json!({ "jsonrpc": "2.0", "method": "unknown/notification" }).to_string(),
            json!({ "jsonrpc": "2.0", "id": 7, "method": "ping" }).to_string(),
            overlong,
            request(8, "ping", json!({})),
        ];
        lines.insert(0, String::new());
        let (responses, seen) = exchange(&lines, HOST, |query| Ok(synthetic_result(query)));
        assert!(seen.is_empty());
        // Responses: parse, invalid envelope x6, params, unknown method, ping,
        // overlong parse, ping.
        assert_eq!(responses.len(), 12);
        assert_eq!(error_code(&responses[0]), -32700);
        assert!(responses[0]["id"].is_null());
        for response in &responses[1..7] {
            assert_eq!(error_code(response), -32600);
            assert!(response["id"].is_null());
        }
        assert_eq!(error_code(&responses[7]), -32602);
        assert_eq!(error_code(&responses[8]), -32601);
        assert_eq!(responses[9]["id"], 7);
        assert_eq!(responses[9]["result"], json!({}));
        assert_eq!(error_code(&responses[10]), -32700);
        assert!(responses[10]["id"].is_null());
        assert_eq!(responses[11]["id"], 8);
        assert_eq!(responses[11]["result"], json!({}));
    }

    #[test]
    fn unsupported_tools_and_mutations_never_reach_the_callback() {
        let lines = vec![
            call(1, "run", json!({ "host": HOST, "command": "true" })),
            call(2, "shell", json!({ "host": HOST })),
            call(3, "cancel", json!({ "host": HOST, "id": "J1" })),
            call(4, "recover", json!({ "host": HOST, "ticket": 1 })),
            call(5, "drain", json!({ "host": HOST })),
            call(6, "status", json!({ "host": HOST, "command": "true" })),
            request(7, "resources/read", json!({ "uri": "file:///etc/passwd" })),
            request(8, "prompts/get", json!({ "name": "x" })),
            request(
                9,
                "tools/call",
                json!({ "name": "status", "arguments": { "host": HOST }, "extra": true }),
            ),
        ];
        let (responses, seen) = exchange(&lines, HOST, |query| Ok(synthetic_result(query)));
        assert!(seen.is_empty());
        assert_eq!(responses.len(), lines.len());
        for response in &responses[..6] {
            assert_eq!(error_code(response), -32602);
        }
        for response in &responses[6..8] {
            assert_eq!(error_code(response), -32601);
        }
        assert_eq!(error_code(&responses[8]), -32602);
        for response in &responses {
            assert!(response.get("result").is_none());
            let text = response.to_string();
            assert!(!text.contains("/etc/passwd"));
            assert!(!text.contains("command"));
        }
    }

    #[test]
    fn callback_errors_and_malformed_results_are_hidden() {
        let lines = vec![
            call(1, "status", json!({ "host": HOST })),
            call(2, "status", json!({ "host": HOST })),
            call(3, "status", json!({ "host": HOST })),
            call(4, "status", json!({ "host": HOST })),
            call(5, "status", json!({ "host": HOST })),
        ];
        let mut call_count = 0;
        let (responses, _) = exchange(&lines, HOST, |_| {
            call_count += 1;
            match call_count {
                1 => Err(io::Error::other(format!(
                    "failed reading /private/{SECRET}/state.json"
                ))),
                2 => Ok(Value::String(format!("unexpected {SECRET}"))),
                3 => Ok(json!({ "draining": false })),
                4 => Ok(json!({ "host": HOST, "draining": false })),
                _ => Ok(json!({ "host": "host-other", "value": SECRET })),
            }
        });
        assert_eq!(responses.len(), 5);
        for (index, response) in responses.iter().enumerate() {
            if index == 3 {
                assert_eq!(response["result"]["isError"], false);
            } else {
                assert_eq!(error_code(response), -32603);
                assert_eq!(response["error"]["message"], "Internal error");
                assert!(response.get("result").is_none());
            }
            let text = response.to_string();
            assert!(!text.contains(SECRET));
            assert!(!text.contains("/private"));
            assert!(!text.contains("host-other"));
        }
    }

    #[test]
    fn callback_events_results_are_validated_and_redacted() {
        let lines = vec![
            call(1, "events", json!({ "host": HOST })),
            call(2, "events", json!({ "host": HOST })),
            call(3, "events", json!({ "host": HOST })),
            call(4, "events", json!({ "host": HOST })),
            call(5, "events", json!({ "host": HOST })),
        ];
        let mut call_count = 0;
        let (responses, _) = exchange(&lines, HOST, |_| {
            call_count += 1;
            match call_count {
                1 => Ok(json!({
                    "host": HOST,
                    "events": [{
                        "seq": 1,
                        "ticket": 2,
                        "phase": "Running",
                        "command": SECRET
                    }],
                    "next": 1,
                    "argv": [SECRET]
                })),
                2 => Ok(json!({ "host": HOST, "events": [], "next": "2" })),
                3 => Ok(json!({ "host": HOST, "events": [] })),
                4 => Ok(json!({
                    "host": HOST,
                    "events": [{ "seq": 1, "ticket": 2, "phase": null }],
                    "next": 1
                })),
                _ => Ok(json!({
                    "host": HOST,
                    "events": [{ "seq": 1, "ticket": 2 }],
                    "next": 1
                })),
            }
        });
        assert_eq!(responses.len(), 5);
        let first = text_result(&responses[0]);
        assert_eq!(first["host"], HOST);
        assert_eq!(first["next"], 1);
        assert_eq!(
            first["events"],
            json!([{ "seq": 1, "ticket": 2, "phase": "Running" }])
        );
        assert!(!responses[0].to_string().contains(SECRET));
        for response in &responses[1..] {
            assert_eq!(error_code(response), -32603);
            assert_eq!(response["error"]["message"], "Internal error");
        }
    }

    #[test]
    fn oversized_responses_are_replaced_and_serving_continues() {
        let lines = vec![
            call(1, "status", json!({ "host": HOST })),
            request(2, "ping", json!({})),
        ];
        let (responses, _) = exchange(&lines, HOST, |query| match query {
            Query::Status => Ok(json!({
                "host": HOST,
                "blob": "x".repeat(MAX_RESPONSE_BYTES * 2)
            })),
            _ => Ok(json!({})),
        });
        assert_eq!(responses.len(), 2);
        assert_eq!(error_code(&responses[0]), -32603);
        assert_eq!(responses[0]["error"]["message"], "Response too large");
        assert!(responses[0].to_string().len() < MAX_RESPONSE_BYTES);
        assert_eq!(responses[1]["id"], 2);
        assert_eq!(responses[1]["result"], json!({}));
    }
}
