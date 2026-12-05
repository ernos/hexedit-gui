use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::thread;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const PROTOCOL_VERSION: u64 = 1;
const PLUGIN_RESPONSE_TIMEOUT_MS: u64 = 5000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    pub command: String,
    pub args: Vec<String>,
    pub capabilities: Vec<String>,
    pub dir: PathBuf,
    pub manifest_path: PathBuf,
}

impl PluginManifest {
    pub fn has_capability(&self, cap: &str) -> bool {
        self.capabilities.iter().any(|c| c == cap)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginCommandInfo {
    pub id: String,
    pub name: String,
    pub description: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InspectorField {
    pub label: String,
    pub value: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginEdit {
    pub offset: u64,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginAnnotation {
    pub offset: u64,
    pub length: u64,
    pub label: String,
    pub comment: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginInvocationResult {
    pub message: String,
    pub edits: Vec<PluginEdit>,
    pub annotations: Vec<PluginAnnotation>,
    pub bookmarks: Vec<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginAnalyzeResult {
    pub message: String,
    pub annotations: Vec<PluginAnnotation>,
    pub bookmarks: Vec<u64>,
}

#[derive(Clone, Debug, Default)]
pub struct PluginSettings {
    pub disabled: Vec<String>,
}

impl PluginSettings {
    pub fn is_enabled(&self, id: &str) -> bool {
        !self.disabled.iter().any(|d| d == id)
    }

}

// ---- minimal JSON (no external deps) ----

#[derive(Clone, Debug, PartialEq)]
pub enum JsonValue {
    Null,
    Bool(bool),
    Number(i64),
    String(String),
    Array(Vec<JsonValue>),
    Object(BTreeMap<String, JsonValue>),
}

impl JsonValue {
    pub fn as_object(&self) -> Option<&BTreeMap<String, JsonValue>> {
        match self {
            JsonValue::Object(m) => Some(m),
            _ => None,
        }
    }
    pub fn as_array(&self) -> Option<&Vec<JsonValue>> {
        match self {
            JsonValue::Array(v) => Some(v),
            _ => None,
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            JsonValue::String(s) => Some(s),
            _ => None,
        }
    }
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            JsonValue::Number(n) if *n >= 0 => Some(*n as u64),
            _ => None,
        }
    }
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            JsonValue::Bool(b) => Some(*b),
            _ => None,
        }
    }
    pub fn get(&self, key: &str) -> Option<&JsonValue> {
        self.as_object().and_then(|m| m.get(key))
    }
    pub fn get_str(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(|v| v.as_str())
    }
    pub fn get_u64(&self, key: &str) -> Option<u64> {
        self.get(key).and_then(|v| v.as_u64())
    }
    pub fn get_bool(&self, key: &str) -> Option<bool> {
        self.get(key).and_then(|v| v.as_bool())
    }
    pub fn get_array(&self, key: &str) -> Option<&Vec<JsonValue>> {
        self.get(key).and_then(|v| v.as_array())
    }
}

pub fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c < '\u{20}' => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn json_string(s: &str) -> JsonValue {
    JsonValue::String(s.to_string())
}

pub fn json_obj(pairs: Vec<(&str, JsonValue)>) -> JsonValue {
    let mut m = BTreeMap::new();
    for (k, v) in pairs {
        m.insert(k.to_string(), v);
    }
    JsonValue::Object(m)
}

pub fn json_serialize(v: &JsonValue) -> String {
    match v {
        JsonValue::Null => "null".to_string(),
        JsonValue::Bool(b) => if *b { "true" } else { "false" }.to_string(),
        JsonValue::Number(n) => n.to_string(),
        JsonValue::String(s) => json_escape(s),
        JsonValue::Array(items) => {
            let mut out = String::from("[");
            for (i, item) in items.iter().enumerate() {
                if i > 0 { out.push(','); }
                out.push_str(&json_serialize(item));
            }
            out.push(']');
            out
        }
        JsonValue::Object(map) => {
            let mut out = String::from("{");
            for (i, (k, val)) in map.iter().enumerate() {
                if i > 0 { out.push(','); }
                out.push_str(&json_escape(k));
                out.push(':');
                out.push_str(&json_serialize(val));
            }
            out.push('}');
            out
        }
    }
}

pub fn json_parse(input: &str) -> Result<JsonValue, String> {
    let mut p = JsonParser::new(input);
    let v = p.parse_value()?;
    p.skip_ws();
    if p.pos != p.chars.len() {
        return Err(format!("trailing JSON at byte {}", p.pos));
    }
    Ok(v)
}

struct JsonParser {
    chars: Vec<char>,
    pos: usize,
}

impl JsonParser {
    fn new(input: &str) -> Self {
        Self { chars: input.chars().collect(), pos: 0 }
    }
    fn skip_ws(&mut self) {
        while self.pos < self.chars.len() && self.chars[self.pos].is_whitespace() {
            self.pos += 1;
        }
    }
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }
    fn next(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += 1;
        Some(c)
    }
    fn parse_value(&mut self) -> Result<JsonValue, String> {
        self.skip_ws();
        match self.peek() {
            Some('"') => self.parse_string().map(JsonValue::String),
            Some('{') => self.parse_object(),
            Some('[') => self.parse_array(),
            Some('t') => self.parse_literal("true", JsonValue::Bool(true)),
            Some('f') => self.parse_literal("false", JsonValue::Bool(false)),
            Some('n') => self.parse_literal("null", JsonValue::Null),
            Some('-') | Some('0'..='9') => self.parse_number(),
            Some(c) => Err(format!("unexpected char '{c}' in JSON")),
            None => Err("unexpected end of JSON".to_string()),
        }
    }
    fn parse_literal(&mut self, lit: &str, value: JsonValue) -> Result<JsonValue, String> {
        for expected in lit.chars() {
            match self.next() {
                Some(c) if c == expected => {}
                _ => return Err(format!("invalid JSON literal {lit}")),
            }
        }
        Ok(value)
    }
    fn parse_number(&mut self) -> Result<JsonValue, String> {
        let start = self.pos;
        if self.peek() == Some('-') { self.pos += 1; }
        while matches!(self.peek(), Some('0'..='9')) { self.pos += 1; }
        // For simplicity we only support integer numbers in the protocol.
        let s: String = self.chars[start..self.pos].iter().collect();
        let n: i64 = s.parse().map_err(|_| format!("invalid JSON number '{s}'"))?;
        Ok(JsonValue::Number(n))
    }
    fn parse_string(&mut self) -> Result<String, String> {
        if self.next() != Some('"') { return Err("expected string".to_string()); }
        let mut out = String::new();
        loop {
            let c = self.next().ok_or_else(|| "unterminated string".to_string())?;
            match c {
                '"' => break,
                '\\' => {
                    let e = self.next().ok_or_else(|| "unterminated escape".to_string())?;
                    match e {
                        '"' => out.push('"'),
                        '\\' => out.push('\\'),
                        '/' => out.push('/'),
                        'n' => out.push('\n'),
                        'r' => out.push('\r'),
                        't' => out.push('\t'),
                        'u' => {
                            let mut code: u32 = 0;
                            for _ in 0..4 {
                                let h = self.next().ok_or_else(|| "bad unicode escape".to_string())?;
                                code = code * 16 + h.to_digit(16).ok_or_else(|| "bad unicode escape".to_string())?;
                            }
                            if let Some(ch) = char::from_u32(code) { out.push(ch); }
                            else { return Err("invalid unicode scalar".to_string()); }
                        }
                        _ => return Err(format!("unsupported escape \\{e}")),
                    }
                }
                other => out.push(other),
            }
        }
        Ok(out)
    }
    fn parse_array(&mut self) -> Result<JsonValue, String> {
        if self.next() != Some('[') { return Err("expected [".to_string()); }
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(']') { self.pos += 1; return Ok(JsonValue::Array(items)); }
        loop {
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.next() {
                Some(',') => {}
                Some(']') => break,
                _ => return Err("expected , or ]".to_string()),
            }
        }
        Ok(JsonValue::Array(items))
    }
    fn parse_object(&mut self) -> Result<JsonValue, String> {
        if self.next() != Some('{') { return Err("expected {".to_string()); }
        let mut map = BTreeMap::new();
        self.skip_ws();
        if self.peek() == Some('}') { self.pos += 1; return Ok(JsonValue::Object(map)); }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.next() != Some(':') { return Err("expected :".to_string()); }
            let value = self.parse_value()?;
            map.insert(key, value);
            self.skip_ws();
            match self.next() {
                Some(',') => {}
                Some('}') => break,
                _ => return Err("expected , or }".to_string()),
            }
        }
        Ok(JsonValue::Object(map))
    }
}

// ---- minimal TOML manifest parser (subset) ----

#[derive(Clone, Debug, Default)]
struct TomlTable {
    values: BTreeMap<String, TomlValue>,
}

#[derive(Clone, Debug)]
enum TomlValue {
    String(String),
    Bool(bool),
    Array(Vec<String>),
}

impl TomlTable {
    fn get_string(&self, key: &str) -> Option<&str> {
        match self.values.get(key) {
            Some(TomlValue::String(s)) => Some(s),
            _ => None,
        }
    }
    fn get_array(&self, key: &str) -> Option<&Vec<String>> {
        match self.values.get(key) {
            Some(TomlValue::Array(v)) => Some(v),
            _ => None,
        }
    }
}

fn parse_toml_subset(input: &str) -> Result<BTreeMap<String, TomlTable>, String> {
    let mut sections: BTreeMap<String, TomlTable> = BTreeMap::new();
    let mut current = String::new();
    sections.entry(current.clone()).or_default();
    for (line_no, raw) in input.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            current = line[1..line.len() - 1].trim().to_string();
            if current.is_empty() {
                return Err(format!("toml line {}: empty section", line_no + 1));
            }
            sections.entry(current.clone()).or_default();
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(format!("toml line {}: expected key = value", line_no + 1));
        };
        let key = key.trim().to_string();
        let value = value.trim();
        let parsed = parse_toml_value(value).map_err(|e| format!("toml line {}: {e}", line_no + 1))?;
        sections.entry(current.clone()).or_default().values.insert(key, parsed);
    }
    Ok(sections)
}

fn parse_toml_value(value: &str) -> Result<TomlValue, String> {
    if value == "true" {
        return Ok(TomlValue::Bool(true));
    }
    if value == "false" {
        return Ok(TomlValue::Bool(false));
    }
    if value.starts_with('"') && value.ends_with('"') && value.len() >= 2 {
        return Ok(TomlValue::String(parse_toml_string(&value[1..value.len() - 1])?));
    }
    if value.starts_with('[') && value.ends_with(']') {
        let inner = value[1..value.len() - 1].trim();
        if inner.is_empty() {
            return Ok(TomlValue::Array(Vec::new()));
        }
        let mut items = Vec::new();
        for part in split_toml_array(inner) {
            let part = part.trim();
            if part.starts_with('"') && part.ends_with('"') && part.len() >= 2 {
                items.push(parse_toml_string(&part[1..part.len() - 1])?);
            } else {
                return Err(format!("unsupported array item: {part}"));
            }
        }
        return Ok(TomlValue::Array(items));
    }
    Err(format!("unsupported TOML value: {value}"))
}

fn split_toml_array(inner: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut in_string = false;
    let mut escape = false;
    for ch in inner.chars() {
        if in_string {
            current.push(ch);
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => {
                in_string = true;
                current.push(ch);
            }
            ',' => {
                out.push(current.trim().to_string());
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    if !current.trim().is_empty() {
        out.push(current.trim().to_string());
    }
    out
}

fn parse_toml_string(s: &str) -> Result<String, String> {
    let mut out = String::new();
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            let Some(e) = chars.next() else { return Err("unterminated escape".to_string()); };
            match e {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                _ => return Err(format!("unsupported escape \\{e}")),
            }
        } else {
            out.push(ch);
        }
    }
    Ok(out)
}

pub fn parse_plugin_manifest(path: &Path) -> Result<PluginManifest, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let sections = parse_toml_subset(&text)?;
    let root = sections.get("").cloned().unwrap_or_default();
    let caps = sections.get("capabilities").cloned().unwrap_or_default();
    let id = root.get_string("id").ok_or("manifest missing id")?.to_string();
    if !is_valid_plugin_id(&id) {
        return Err(format!("invalid plugin id '{id}' (use lowercase letters, digits, '-', '_')"));
    }
    let name = root.get_string("name").unwrap_or(&id).to_string();
    let version = root.get_string("version").unwrap_or("0.0.0").to_string();
    let description = root.get_string("description").unwrap_or("").to_string();
    let command = root.get_string("command").ok_or("manifest missing command")?.to_string();
    let args = root.get_array("args").cloned().unwrap_or_default();
    let mut capabilities = Vec::new();
    // capabilities can be declared as `capabilities = ["inspect","commands"]` in root
    // or as [capabilities] table with `inspect = true`.
    if let Some(list) = root.get_array("capabilities") {
        capabilities.extend(list.iter().cloned());
    }
    for (k, v) in &caps.values {
        let enabled = match v {
            TomlValue::Bool(b) => *b,
            TomlValue::String(s) => !s.is_empty(),
            TomlValue::Array(a) => !a.is_empty(),
        };
        if enabled {
            capabilities.push(k.clone());
        }
    }
    capabilities.sort();
    capabilities.dedup();
    let dir = path.parent().unwrap_or_else(|| Path::new(".")).to_path_buf();
    let dir = dir.canonicalize().unwrap_or(dir);
    let manifest_path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    Ok(PluginManifest {
        id,
        name,
        version,
        description,
        command,
        args,
        capabilities,
        dir,
        manifest_path,
    })
}

fn is_valid_plugin_id(id: &str) -> bool {
    !id.is_empty()
        && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

// ---- process host ----

pub struct PluginProcess {
    child: Child,
    stdin: ChildStdin,
    stdout_lines: std::sync::mpsc::Receiver<io::Result<String>>,
    next_id: u64,
}

impl PluginProcess {
    pub fn spawn(manifest: &PluginManifest) -> Result<Self, String> {
        let mut cmd = Command::new(&manifest.command);
        let args: Vec<OsString> = manifest
            .args
            .iter()
            .map(|a| OsString::from(a.replace("{plugin_dir}", &manifest.dir.to_string_lossy())))
            .collect();
        cmd.args(&args);
        cmd.current_dir(&manifest.dir);
        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::null());
        let mut child = cmd.spawn().map_err(|e| format!("spawn {}: {e}", manifest.command))?;
        let stdin = child.stdin.take().ok_or("plugin stdin unavailable")?;
        let stdout = child.stdout.take().ok_or("plugin stdout unavailable")?;
        let (tx, rx) = std::sync::mpsc::channel::<io::Result<String>>();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        if tx.send(Ok(line)).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        break;
                    }
                }
            }
        });
        Ok(Self {
            child,
            stdin,
            stdout_lines: rx,
            next_id: 1,
        })
    }

    fn call(&mut self, mut request: JsonValue, timeout: Duration) -> Result<JsonValue, String> {
        let id = self.next_id;
        self.next_id += 1;
        if let JsonValue::Object(ref mut map) = request {
            map.insert("id".to_string(), JsonValue::Number(id as i64));
            map.insert("protocol".to_string(), JsonValue::Number(PROTOCOL_VERSION as i64));
        }
        let mut line = json_serialize(&request);
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .and_then(|_| self.stdin.flush())
            .map_err(|e| format!("write to plugin: {e}"))?;
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let now = std::time::Instant::now();
            if now >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                return Err("plugin timed out".to_string());
            }
            let remaining = deadline.saturating_duration_since(now);
            match self.stdout_lines.recv_timeout(remaining) {
                Ok(Ok(line)) => {
                    let line = line.trim();
                    if line.is_empty() {
                        continue;
                    }
                    let value = json_parse(line)?;
                    if value.get_u64("id") == Some(id) {
                        return Ok(value);
                    }
                    // Ignore unsolicited / mismatched messages.
                }
                Ok(Err(e)) => return Err(format!("read from plugin: {e}")),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    return Err("plugin timed out".to_string());
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("plugin closed stdout".to_string());
                }
            }
        }
    }

}

impl Drop for PluginProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn response_error(resp: &JsonValue) -> Option<String> {
    if resp.get_bool("ok") == Some(false) {
        return Some(resp.get_str("error").unwrap_or("plugin error").to_string());
    }
    None
}

fn parse_fields(resp: &JsonValue) -> Vec<InspectorField> {
    resp.get_array("fields")
        .into_iter()
        .flatten()
        .filter_map(|v| {
            let label = v.get_str("label")?.to_string();
            let value = v.get_str("value")?.to_string();
            Some(InspectorField { label, value })
        })
        .collect()
}

fn parse_commands(resp: &JsonValue) -> Vec<PluginCommandInfo> {
    resp.get_array("commands")
        .into_iter()
        .flatten()
        .filter_map(|v| {
            let id = v.get_str("id")?.to_string();
            let name = v.get_str("name").unwrap_or(&id).to_string();
            let description = v.get_str("description").unwrap_or("").to_string();
            Some(PluginCommandInfo { id, name, description })
        })
        .collect()
}

fn parse_hex_bytes(s: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut chars = s.trim().chars().filter(|c| !c.is_whitespace());
    while let Some(hi) = chars.next() {
        let Some(lo) = chars.next() else { return Err("odd hex length".to_string()); };
        let hi = hi.to_digit(16).ok_or("invalid hex")? as u8;
        let lo = lo.to_digit(16).ok_or("invalid hex")? as u8;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn encode_hex_bytes(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn parse_edits(resp: &JsonValue) -> Result<Vec<PluginEdit>, String> {
    let Some(items) = resp.get_array("edits") else { return Ok(Vec::new()); };
    let mut out = Vec::new();
    for item in items {
        let offset = item.get_u64("offset").ok_or("edit missing offset")?;
        let hex = item.get_str("hex").ok_or("edit missing hex")?;
        let bytes = parse_hex_bytes(hex)?;
        if bytes.is_empty() {
            continue;
        }
        out.push(PluginEdit { offset, bytes });
    }
    Ok(out)
}

fn parse_annotations(resp: &JsonValue) -> Vec<PluginAnnotation> {
    resp.get_array("annotations")
        .into_iter()
        .flatten()
        .filter_map(|v| {
            let offset = v.get_u64("offset")?;
            let length = v.get_u64("length").unwrap_or(1).max(1);
            let label = v.get_str("label").unwrap_or("").to_string();
            let comment = v.get_str("comment").unwrap_or("").to_string();
            Some(PluginAnnotation { offset, length, label, comment })
        })
        .collect()
}

fn parse_u64_list(resp: &JsonValue, key: &str) -> Vec<u64> {
    resp.get_array(key)
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_u64())
        .collect()
}

fn parse_invocation(resp: &JsonValue) -> Result<PluginInvocationResult, String> {
    if let Some(err) = response_error(resp) {
        return Err(err);
    }
    Ok(PluginInvocationResult {
        message: resp.get_str("message").unwrap_or("ok").to_string(),
        edits: parse_edits(resp)?,
        annotations: parse_annotations(resp),
        bookmarks: parse_u64_list(resp, "bookmarks"),
    })
}

pub struct PluginCommandContext<'a> {
    pub command: &'a str,
    pub file: Option<&'a Path>,
    pub offset: u64,
    pub file_len: u64,
    pub selection: Option<(u64, u64)>,
    pub selection_bytes: Option<&'a [u8]>,
    pub arg: Option<&'a str>,
}

fn parse_analyze(resp: &JsonValue) -> Result<PluginAnalyzeResult, String> {
    if let Some(err) = response_error(resp) {
        return Err(err);
    }
    Ok(PluginAnalyzeResult {
        message: resp.get_str("message").unwrap_or("ok").to_string(),
        annotations: parse_annotations(resp),
        bookmarks: parse_u64_list(resp, "bookmarks"),
    })
}

// ---- manager ----

#[derive(Clone)]
pub struct PluginHandle {
    pub manifest: PluginManifest,
    pub enabled: bool,
    process: Arc<Mutex<Option<PluginProcess>>>,
}

impl PluginHandle {
    fn new(manifest: PluginManifest, enabled: bool) -> Self {
        Self {
            manifest,
            enabled,
            process: Arc::new(Mutex::new(None)),
        }
    }

    fn call(&self, request: JsonValue) -> Result<JsonValue, String> {
        let mut guard = self
            .process
            .lock()
            .map_err(|_| "plugin lock poisoned".to_string())?;
        if guard.is_none() {
            *guard = Some(PluginProcess::spawn(&self.manifest)?);
        }
        let result = guard
            .as_mut()
            .expect("just spawned")
            .call(request, Duration::from_millis(PLUGIN_RESPONSE_TIMEOUT_MS));
        if result.is_err() {
            // Reset broken process so next call retries.
            *guard = None;
        }
        result
    }

    pub fn inspect(
        &self,
        file: Option<&Path>,
        offset: u64,
        file_len: u64,
        selection: Option<(u64, u64)>,
    ) -> Result<Vec<InspectorField>, String> {
        let resp = self.call(json_obj(vec![
            ("op", json_string("inspect")),
            ("file", file.map(|p| json_string(&p.to_string_lossy())).unwrap_or(JsonValue::Null)),
            ("offset", JsonValue::Number(offset as i64)),
            ("file_len", JsonValue::Number(file_len as i64)),
            ("selection_start", selection.map(|(a, _)| JsonValue::Number(a as i64)).unwrap_or(JsonValue::Null)),
            ("selection_end", selection.map(|(_, b)| JsonValue::Number(b as i64)).unwrap_or(JsonValue::Null)),
        ]))?;
        if let Some(err) = response_error(&resp) {
            return Err(err);
        }
        Ok(parse_fields(&resp))
    }

    pub fn list_commands(&self) -> Result<Vec<PluginCommandInfo>, String> {
        let resp = self.call(json_obj(vec![("op", json_string("list_commands"))]))?;
        if let Some(err) = response_error(&resp) {
            return Err(err);
        }
        Ok(parse_commands(&resp))
    }

    pub fn invoke_command(&self, ctx: PluginCommandContext<'_>) -> Result<PluginInvocationResult, String> {
        let resp = self.call(json_obj(vec![
            ("op", json_string("invoke_command")),
            ("command", json_string(ctx.command)),
            ("file", ctx.file.map(|p| json_string(&p.to_string_lossy())).unwrap_or(JsonValue::Null)),
            ("offset", JsonValue::Number(ctx.offset as i64)),
            ("file_len", JsonValue::Number(ctx.file_len as i64)),
            ("selection_start", ctx.selection.map(|(a, _)| JsonValue::Number(a as i64)).unwrap_or(JsonValue::Null)),
            ("selection_end", ctx.selection.map(|(_, b)| JsonValue::Number(b as i64)).unwrap_or(JsonValue::Null)),
            ("selection_hex", ctx.selection_bytes.map(|b| json_string(&encode_hex_bytes(b))).unwrap_or(JsonValue::Null)),
            ("arg", ctx.arg.map(json_string).unwrap_or(JsonValue::Null)),
        ]))?;
        parse_invocation(&resp)
    }

    pub fn transform_selection(
        &self,
        file: Option<&Path>,
        offset: u64,
        bytes: &[u8],
    ) -> Result<Vec<u8>, String> {
        let resp = self.call(json_obj(vec![
            ("op", json_string("transform_selection")),
            ("file", file.map(|p| json_string(&p.to_string_lossy())).unwrap_or(JsonValue::Null)),
            ("offset", JsonValue::Number(offset as i64)),
            ("length", JsonValue::Number(bytes.len() as i64)),
            ("bytes_hex", json_string(&encode_hex_bytes(bytes))),
        ]))?;
        if let Some(err) = response_error(&resp) {
            return Err(err);
        }
        let hex = resp.get_str("bytes_hex").ok_or("transform missing bytes_hex")?;
        parse_hex_bytes(hex)
    }

    pub fn analyze(
        &self,
        file: Option<&Path>,
        file_len: u64,
        offset: u64,
        length: u64,
    ) -> Result<PluginAnalyzeResult, String> {
        let resp = self.call(json_obj(vec![
            ("op", json_string("analyze")),
            ("file", file.map(|p| json_string(&p.to_string_lossy())).unwrap_or(JsonValue::Null)),
            ("file_len", JsonValue::Number(file_len as i64)),
            ("offset", JsonValue::Number(offset as i64)),
            ("length", JsonValue::Number(length as i64)),
        ]))?;
        parse_analyze(&resp)
    }

    pub fn get_annotations(
        &self,
        file: Option<&Path>,
        start: u64,
        end: u64,
    ) -> Result<Vec<PluginAnnotation>, String> {
        let resp = self.call(json_obj(vec![
            ("op", json_string("get_annotations")),
            ("file", file.map(|p| json_string(&p.to_string_lossy())).unwrap_or(JsonValue::Null)),
            ("start", JsonValue::Number(start as i64)),
            ("end", JsonValue::Number(end as i64)),
        ]))?;
        if let Some(err) = response_error(&resp) {
            return Err(err);
        }
        Ok(parse_annotations(&resp))
    }

    pub fn set_annotation(
        &self,
        file: Option<&Path>,
        offset: u64,
        comment: &str,
    ) -> Result<PluginInvocationResult, String> {
        let resp = self.call(json_obj(vec![
            ("op", json_string("set_annotation")),
            ("file", file.map(|p| json_string(&p.to_string_lossy())).unwrap_or(JsonValue::Null)),
            ("offset", JsonValue::Number(offset as i64)),
            ("comment", json_string(comment)),
        ]))?;
        parse_invocation(&resp)
    }
}

#[derive(Clone)]
pub struct PluginManager {
    pub plugins: Vec<PluginHandle>,
}

impl PluginManager {
    pub fn new() -> Self {
        Self { plugins: Vec::new() }
    }

    pub fn discover(settings: &PluginSettings) -> Self {
        let mut manager = Self::new();
        let mut seen = std::collections::BTreeSet::new();
        for dir in plugin_search_dirs() {
            let Ok(entries) = fs::read_dir(&dir) else { continue; };
            let mut entries: Vec<_> = entries.flatten().collect();
            entries.sort_by_key(|e| e.path());
            for entry in entries {
                let path = entry.path();
                let manifest_path = if path.is_dir() {
                    path.join("plugin.toml")
                } else if path.file_name().and_then(|n| n.to_str()) == Some("plugin.toml") {
                    path.clone()
                } else {
                    continue;
                };
                if !manifest_path.is_file() {
                    continue;
                }
                match parse_plugin_manifest(&manifest_path) {
                    Ok(manifest) => {
                        if !seen.insert(manifest.id.clone()) {
                            continue; // first discovered wins
                        }
                        let enabled = settings.is_enabled(&manifest.id);
                        manager.plugins.push(PluginHandle::new(manifest, enabled));
                    }
                    Err(err) => {
                        eprintln!("hexforge: ignoring plugin manifest {}: {err}", manifest_path.display());
                    }
                }
            }
        }
        manager
    }

    pub fn enabled_plugins(&self) -> impl Iterator<Item = &PluginHandle> {
        self.plugins.iter().filter(|p| p.enabled)
    }

    pub fn enabled_with_capability(&self, cap: &str) -> Vec<PluginHandle> {
        self.plugins
            .iter()
            .filter(|p| p.enabled && p.manifest.has_capability(cap))
            .cloned()
            .collect()
    }

    pub fn has_enabled_annotation_plugin(&self) -> bool {
        self.enabled_plugins().any(|p| p.manifest.has_capability("annotations"))
    }

    pub fn set_enabled(&mut self, id: &str, enabled: bool) {
        for p in &mut self.plugins {
            if p.manifest.id == id {
                p.enabled = enabled;
            }
        }
    }
}

impl Default for PluginManager {
    fn default() -> Self {
        Self::new()
    }
}

pub fn plugin_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(path) = std::env::var_os("HEXFORGE_PLUGIN_PATH") {
        for part in std::env::split_paths(&path) {
            if !part.as_os_str().is_empty() {
                dirs.push(part);
            }
        }
    }
    if let Some(base) = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).or_else(|| {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share"))
    }) {
        dirs.push(base.join("hexforge").join("plugins"));
    }
    // Dev/local convenience.
    dirs.push(PathBuf::from("plugins"));
    dirs
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(name: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("hexforge_plugin_test_{}_{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn json_round_trip_object() {
        let v = json_obj(vec![
            ("id", JsonValue::Number(1)),
            ("op", json_string("hello")),
            ("ok", JsonValue::Bool(true)),
            ("name", json_string("x\"y")),
        ]);
        let s = json_serialize(&v);
        let parsed = json_parse(&s).unwrap();
        assert_eq!(parsed.get_u64("id"), Some(1));
        assert_eq!(parsed.get_str("op"), Some("hello"));
        assert_eq!(parsed.get_bool("ok"), Some(true));
        assert_eq!(parsed.get_str("name"), Some("x\"y"));
    }

    #[test]
    fn json_parses_array_and_nested() {
        let v = json_parse(r#"{"a":[1,"two",false,null,{"k":"v"}]}"#).unwrap();
        let arr = v.get_array("a").unwrap();
        assert_eq!(arr.len(), 5);
        assert_eq!(arr[0].as_u64(), Some(1));
        assert_eq!(arr[1].as_str(), Some("two"));
        assert_eq!(arr[2].as_bool(), Some(false));
        assert_eq!(arr[3], JsonValue::Null);
        assert_eq!(arr[4].get_str("k"), Some("v"));
    }

    #[test]
    fn toml_manifest_parses() {
        let dir = temp_dir("manifest");
        let path = dir.join("plugin.toml");
        fs::write(&path, r#"
id = "comments"
name = "Comments"
version = "0.1.0"
description = "Adds comments"
command = "python3"
args = ["{plugin_dir}/plugin.py"]

[capabilities]
inspect = true
commands = true
annotations = true
analyze = false
"#).unwrap();
        let m = parse_plugin_manifest(&path).unwrap();
        assert_eq!(m.id, "comments");
        assert_eq!(m.name, "Comments");
        assert_eq!(m.command, "python3");
        assert_eq!(m.args, vec!["{plugin_dir}/plugin.py"]);
        assert!(m.has_capability("inspect"));
        assert!(m.has_capability("commands"));
        assert!(m.has_capability("annotations"));
        assert!(!m.has_capability("analyze"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn manifest_rejects_bad_id() {
        let dir = temp_dir("badid");
        let path = dir.join("plugin.toml");
        fs::write(&path, "id = \"Bad Id\"\ncommand = \"x\"\n").unwrap();
        let err = parse_plugin_manifest(&path).unwrap_err();
        assert!(err.contains("invalid plugin id"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn process_hello_and_inspect() {
        let dir = temp_dir("proc");
        let script = dir.join("p.py");
        fs::write(&script, r#"
import json, sys
for line in sys.stdin:
    req = json.loads(line)
    op = req.get("op")
    rid = req.get("id")
    if op == "hello":
        print(json.dumps({"id": rid, "ok": True, "name": "t", "version": "1", "capabilities": ["inspect"]}))
    elif op == "inspect":
        print(json.dumps({"id": rid, "ok": True, "fields": [{"label": "A", "value": str(req.get("offset"))}]}))
    elif op == "shutdown":
        print(json.dumps({"id": rid, "ok": True}))
        break
    else:
        print(json.dumps({"id": rid, "ok": False, "error": "no"}))
    sys.stdout.flush()
"#).unwrap();
        let manifest = PluginManifest {
            id: "t".into(), name: "t".into(), version: "1".into(), description: "".into(),
            command: "python3".into(), args: vec![script.to_string_lossy().to_string()],
            capabilities: vec!["inspect".into()], dir: dir.clone(), manifest_path: dir.join("plugin.toml"),
        };
        let handle = PluginHandle::new(manifest, true);
        let fields = handle.inspect(None, 42, 100, None).unwrap();
        assert_eq!(fields, vec![InspectorField { label: "A".into(), value: "42".into() }]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn process_annotations_round_trip() {
        let dir = temp_dir("ann");
        let script = dir.join("p.py");
        fs::write(&script, r#"
import json, sys
comments = {}
for line in sys.stdin:
    req = json.loads(line)
    op = req.get("op"); rid = req.get("id")
    if op == "set_annotation":
        off = str(req.get("offset"))
        c = req.get("comment", "")
        if c == "": comments.pop(off, None)
        else: comments[off] = c
        print(json.dumps({"id": rid, "ok": True, "message": "ok"}))
    elif op == "get_annotations":
        start=req.get("start",0); end=req.get("end",0)
        anns=[{"offset":int(k),"length":1,"comment":v} for k,v in comments.items() if start <= int(k) <= end]
        print(json.dumps({"id": rid, "ok": True, "annotations": anns}))
    elif op == "shutdown":
        print(json.dumps({"id": rid, "ok": True}))
        break
    else:
        print(json.dumps({"id": rid, "ok": False, "error": "no"}))
    sys.stdout.flush()
"#).unwrap();
        let manifest = PluginManifest {
            id: "t".into(), name: "t".into(), version: "1".into(), description: "".into(),
            command: "python3".into(), args: vec![script.to_string_lossy().to_string()],
            capabilities: vec!["annotations".into()], dir: dir.clone(), manifest_path: dir.join("plugin.toml"),
        };
        let handle = PluginHandle::new(manifest, true);
        handle.set_annotation(None, 7, "hello").unwrap();
        let anns = handle.get_annotations(None, 0, 16).unwrap();
        assert!(anns.iter().any(|a| a.offset == 7 && a.comment == "hello"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn discover_finds_plugins_in_dir() {
        let dir = temp_dir("discover");
        let pdir = dir.join("myplug");
        fs::create_dir_all(&pdir).unwrap();
        fs::write(pdir.join("plugin.toml"), "id = \"myplug\"\nname=\"Mine\"\ncommand=\"echo\"\n").unwrap();
        // Point HEXFORGE_PLUGIN_PATH at our dir.
        std::env::set_var("HEXFORGE_PLUGIN_PATH", &dir);
        let settings = PluginSettings { disabled: vec![] };
        let mgr = PluginManager::discover(&settings);
        std::env::remove_var("HEXFORGE_PLUGIN_PATH");
        assert!(mgr.plugins.iter().any(|p| p.manifest.id == "myplug"));
        let _ = fs::remove_dir_all(dir);
    }
}
