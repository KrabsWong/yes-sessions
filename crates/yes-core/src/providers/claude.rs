use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{Read as _, Seek as _, SeekFrom},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use anyhow::Result;
use chrono::Utc;
use regex::Regex;
use serde_json::{Map, Value, json};

use super::SessionProvider;
use crate::{
    AppType, MessageType, Session, SessionDetail, SessionMessage,
    model::{SessionKind, TokenUsage, ToolOutput},
};

#[derive(Debug, Clone)]
pub struct ClaudeProvider {
    root: PathBuf,
}

impl Default for ClaudeProvider {
    fn default() -> Self {
        Self {
            root: std::env::var_os("CLAUDE_CONFIG_DIR")
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".claude")),
        }
    }
}

impl ClaudeProvider {
    pub fn with_root(root: PathBuf) -> Self {
        Self { root }
    }
    fn projects_path(&self) -> PathBuf {
        self.root.join("projects")
    }
    fn transcripts_path(&self) -> PathBuf {
        self.root.join("transcripts")
    }

    fn read_values(path: &Path) -> Vec<Value> {
        fs::read_to_string(path)
            .ok()
            .map(|source| {
                source
                    .lines()
                    .filter_map(|line| serde_json::from_str(line).ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn text(value: Option<&Value>, accepted_types: &[&str]) -> String {
        match value {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(|item| {
                    let item_type = item.get("type").and_then(Value::as_str).unwrap_or_default();
                    (accepted_types.is_empty() || accepted_types.contains(&item_type))
                        .then(|| {
                            item.get("text")
                                .or_else(|| item.get("thinking"))
                                .and_then(Value::as_str)
                        })
                        .flatten()
                })
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        }
    }

    fn model(value: Option<&Value>) -> Option<String> {
        match value {
            Some(Value::String(text)) => Some(text.clone()),
            Some(Value::Object(object)) => object
                .get("modelID")
                .or_else(|| object.get("model"))
                .and_then(Value::as_str)
                .map(str::to_owned),
            _ => None,
        }
    }

    fn message_model(record: &Value, inherited: Option<String>) -> Option<String> {
        Self::model(record.pointer("/message/model"))
            .or_else(|| Self::model(record.get("model")))
            .or_else(|| Self::model(record.get("metadata")))
            .or(inherited)
    }

    fn timestamp(record: &Value) -> String {
        record
            .get("timestamp")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| Utc::now().to_rfc3339())
    }

    fn capture(content: &str, tag: &str) -> Option<String> {
        Regex::new(&format!(r"(?s)<{tag}>(.*?)</{tag}>"))
            .ok()?
            .captures(content)?
            .get(1)
            .map(|value| value.as_str().to_owned())
    }

    fn token_usage(record: &Value) -> Option<TokenUsage> {
        let usage = record
            .pointer("/message/usage")
            .or_else(|| record.get("usage"))?;
        let count = |name| usage.get(name).and_then(Value::as_u64);
        let uncached_input = count("input_tokens");
        let cache_creation_tokens = count("cache_creation_input_tokens");
        let cache_read_tokens = count("cache_read_input_tokens");
        // Anthropic reports uncached input separately from both cache reads and writes.
        let input_tokens = uncached_input.and_then(|input| {
            input
                .checked_add(cache_creation_tokens?)?
                .checked_add(cache_read_tokens?)
        });
        let output_tokens = count("output_tokens");
        // Streaming thinking/text envelopes may carry placeholder zero usage.
        if ![
            uncached_input,
            cache_creation_tokens,
            cache_read_tokens,
            output_tokens,
        ]
        .into_iter()
        .flatten()
        .any(|count| count > 0)
        {
            return None;
        }
        Some(TokenUsage {
            input_tokens,
            output_tokens,
            total_tokens: input_tokens.and_then(|input| input.checked_add(output_tokens?)),
            cache_read_tokens,
        })
    }

    // Content blocks, rather than promptId/toolUseResult, determine the message kind.
    fn parse_new_message(record: &Value, model: Option<String>) -> Vec<SessionMessage> {
        let role = record
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !matches!(role, "user" | "assistant")
            || record.get("isMeta").and_then(Value::as_bool) == Some(true)
            || record.get("isSidechain").and_then(Value::as_bool) == Some(true)
            || record
                .get("teamName")
                .and_then(Value::as_str)
                .is_some_and(|name| !name.is_empty())
        {
            return vec![];
        }
        let content = record.pointer("/message/content");
        let blocks = match content {
            Some(Value::String(text)) => vec![json!({"type":"text", "text":text})],
            Some(Value::Array(blocks)) => blocks.clone(),
            _ => vec![],
        };
        let mut messages = Vec::new();
        for block in blocks {
            let kind = block
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let mut message = SessionMessage::text(
                if role == "user" {
                    MessageType::User
                } else {
                    MessageType::Assistant
                },
                Self::timestamp(record),
                "",
            );
            match kind {
                "text" => {
                    let text = block
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if text.trim().is_empty() {
                        continue;
                    }
                    message.content = Some(text.to_owned());
                    if role == "user" {
                        for (tag, subtype) in [
                            ("local-command-caveat", "caveat"),
                            ("local-command-stdout", "command_output"),
                            ("command-name", "command"),
                        ] {
                            if text.trim_start().starts_with(&format!("<{tag}>")) {
                                message.message_type = MessageType::System;
                                message.content = Self::capture(text, tag);
                                if subtype == "command" {
                                    let name = message.content.clone().unwrap_or_default();
                                    let detail =
                                        Self::capture(text, "command-message").unwrap_or_default();
                                    let args =
                                        Self::capture(text, "command-args").unwrap_or_default();
                                    message.content =
                                        Some(format!("{name} {detail} {args}").trim().to_owned());
                                    message.metadata.insert("command".into(), json!(name));
                                }
                                message.metadata.insert("subtype".into(), json!(subtype));
                                break;
                            }
                        }
                    }
                }
                "thinking" | "redacted_thinking" if role == "assistant" => {
                    message.reasoning_content = block
                        .get("thinking")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    if kind == "redacted_thinking" {
                        continue;
                    }
                }
                "tool_use" if role == "assistant" => {
                    message.message_type = MessageType::ToolUse;
                    message.tool_name =
                        block.get("name").and_then(Value::as_str).map(str::to_owned);
                    message.call_id = block.get("id").and_then(Value::as_str).map(str::to_owned);
                    message.tool_input = block.get("input").and_then(Value::as_object).cloned();
                }
                "tool_result" if role == "user" => {
                    message.message_type = MessageType::ToolResult;
                    message.call_id = block
                        .get("tool_use_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    let output = Self::text(block.get("content"), &["text"]);
                    message.tool_output = Some(ToolOutput {
                        output: Some(output),
                        preview: None,
                        truncated: false,
                        extra: Map::new(),
                    });
                    if block.get("is_error").and_then(Value::as_bool) == Some(true) {
                        message.metadata.insert("subtype".into(), json!("error"));
                    }
                }
                "image" | "document" | "file" => {
                    if let Some(attachment) = crate::attachments::structured(&block) {
                        message.attachments.push(attachment);
                    } else {
                        continue;
                    }
                }
                _ => continue,
            }
            message.model = model.clone();
            // Adjacent text and attachments belong to one user bubble, but tool results stay separate.
            if message.message_type == MessageType::User
                && messages.last().is_some_and(|previous: &SessionMessage| {
                    previous.message_type == MessageType::User
                })
            {
                let previous = messages.last_mut().unwrap();
                for attachment in message.attachments {
                    crate::attachments::add_unique(&mut previous.attachments, attachment);
                }
                if let Some(text) = message.content.filter(|text| !text.is_empty()) {
                    let content = previous.content.get_or_insert_with(String::new);
                    if !content.is_empty() {
                        content.push_str("\n\n");
                    }
                    content.push_str(&text);
                }
            } else {
                messages.push(message);
            }
        }
        for message in &mut messages {
            crate::attachments::normalize(message, None);
        }
        if role == "assistant" {
            if let Some(usage) = Self::token_usage(record) {
                if messages.is_empty() {
                    let mut message =
                        SessionMessage::text(MessageType::Assistant, Self::timestamp(record), "");
                    message.model = model;
                    messages.push(message);
                }
                // Earlier display fragments share this response's usage; they are not
                // additional requests with missing usage.
                for message in &mut messages {
                    crate::usage::apply_usage_events(message, &[]);
                }
                let message = messages.last_mut().unwrap();
                crate::usage::apply_usage_events(
                    message,
                    &[crate::usage::UsageEvent {
                        timestamp: record
                            .get("timestamp")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        model: message.model.clone(),
                        usage,
                    }],
                );
            }
        }
        messages
    }

    fn conversation_messages(records: &[Value]) -> Vec<SessionMessage> {
        let mut current_model = None;
        let mut messages: Vec<SessionMessage> = Vec::new();
        let mut usage_indices: HashMap<&str, usize> = HashMap::new();
        for record in Self::conversation_chain(records) {
            current_model = Self::message_model(record, current_model);
            let mut parsed = Self::parse_new_message(record, current_model.clone());
            if record.pointer("/message/role").and_then(Value::as_str) == Some("assistant") {
                if let Some(id) = record.pointer("/message/id").and_then(Value::as_str) {
                    for message in &mut parsed {
                        message
                            .metadata
                            .insert("response_id".into(), serde_json::json!(id));
                    }
                }
            }
            if parsed.last().is_some_and(|message| message.usage.is_some()) {
                // One response can be saved as several thinking/text/tool envelopes.
                // Later nonzero usage replaces the earlier snapshot, never adds to it.
                if let Some(id) = record
                    .pointer("/message/id")
                    .or_else(|| record.get("uuid"))
                    .and_then(Value::as_str)
                {
                    let index = messages.len() + parsed.len() - 1;
                    if let Some(previous) = usage_indices.insert(id, index) {
                        crate::usage::apply_usage_events(&mut messages[previous], &[]);
                    }
                }
            }
            messages.extend(parsed);
        }
        messages
    }

    // Follow the current branch like the official SDK. logicalParentUuid is
    // deliberately not followed across compaction boundaries.
    fn conversation_chain(records: &[Value]) -> Vec<&Value> {
        let entries = records
            .iter()
            .filter(|record| {
                matches!(
                    record.get("type").and_then(Value::as_str),
                    Some("user" | "assistant" | "system" | "progress" | "attachment")
                ) && record.get("uuid").and_then(Value::as_str).is_some()
            })
            .collect::<Vec<_>>();
        if entries.is_empty() {
            return records.iter().collect();
        }
        let by_id = entries
            .iter()
            .enumerate()
            .map(|(index, record)| (record["uuid"].as_str().unwrap(), index))
            .collect::<HashMap<_, _>>();
        let parents = entries
            .iter()
            .filter_map(|record| record.get("parentUuid").and_then(Value::as_str))
            .collect::<HashSet<_>>();
        let mut leaves = Vec::new();
        for (index, record) in entries.iter().enumerate() {
            if parents.contains(record["uuid"].as_str().unwrap()) {
                continue;
            }
            let mut current = Some(index);
            let mut seen = HashSet::new();
            while let Some(index) = current {
                if !seen.insert(index) {
                    break;
                }
                let record = entries[index];
                if matches!(record["type"].as_str(), Some("user" | "assistant")) {
                    leaves.push(index);
                    break;
                }
                current = record
                    .get("parentUuid")
                    .and_then(Value::as_str)
                    .and_then(|id| by_id.get(id))
                    .copied();
            }
        }
        let main = leaves
            .iter()
            .copied()
            .filter(|index| {
                let record = entries[*index];
                record.get("isSidechain").and_then(Value::as_bool) != Some(true)
                    && record.get("isMeta").and_then(Value::as_bool) != Some(true)
                    && !record
                        .get("teamName")
                        .and_then(Value::as_str)
                        .is_some_and(|name| !name.is_empty())
            })
            .max();
        let mut current = main.or_else(|| leaves.into_iter().max());
        let mut chain = Vec::new();
        let mut seen = HashSet::new();
        while let Some(index) = current {
            if !seen.insert(index) {
                break;
            }
            let record = entries[index];
            chain.push(record);
            current = record
                .get("parentUuid")
                .and_then(Value::as_str)
                .and_then(|id| by_id.get(id))
                .copied();
        }
        chain.reverse();
        chain
    }

    fn project_files(&self) -> Vec<PathBuf> {
        let mut files = Vec::new();
        let Ok(projects) = fs::read_dir(self.projects_path()) else {
            return files;
        };
        for project in projects.flatten() {
            let Ok(entries) = fs::read_dir(project.path()) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(id) = path.file_stem().and_then(|name| name.to_str()) else {
                    continue;
                };
                if path.extension().is_some_and(|ext| ext == "jsonl") && Self::valid_session_id(id)
                {
                    if let Ok(path) = path.canonicalize() {
                        if self
                            .root
                            .canonicalize()
                            .is_ok_and(|root| path.starts_with(root))
                        {
                            files.push(path);
                        }
                    }
                }
            }
        }
        files.sort();
        files
    }

    fn child_identity(path: &Path) -> Option<(String, String)> {
        if path.parent()?.file_name()? != "subagents" {
            return None;
        }
        let parent = path.parent()?.parent()?.file_name()?.to_str()?;
        let agent = path.file_stem()?.to_str()?.strip_prefix("agent-")?;
        (Self::valid_session_id(parent)
            && !agent.is_empty()
            && agent
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        .then(|| (parent.to_owned(), agent.to_owned()))
    }

    fn child_agent_type(path: &Path) -> Option<String> {
        Self::child_identity(path)?;
        let meta = fs::read_to_string(path.with_extension("meta.json")).ok()?;
        let value = serde_json::from_str::<Value>(&meta).ok()?;
        ["agentType", "agent_type", "agent", "subagentType"]
            .into_iter()
            .find_map(|key| {
                value
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
            })
    }

    fn child_files(&self, parent: &Path) -> Vec<PathBuf> {
        let Ok(entries) = fs::read_dir(parent.with_extension("").join("subagents")) else {
            return Vec::new();
        };
        let Ok(root) = self.root.canonicalize() else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                if path.extension()? != "jsonl" || Self::child_identity(&path).is_none() {
                    return None;
                }
                let canonical = path.canonicalize().ok()?;
                (canonical.starts_with(&root) && canonical == path).then_some(path)
            })
            .collect()
    }

    fn file_times(path: &Path) -> (i64, i64) {
        let Ok(metadata) = fs::metadata(path) else {
            return (0, 0);
        };
        let millis = |time: std::io::Result<std::time::SystemTime>| {
            time.ok()
                .and_then(|value| value.duration_since(UNIX_EPOCH).ok())
                .map(|value| value.as_millis() as i64)
                .unwrap_or(0)
        };
        (millis(metadata.created()), millis(metadata.modified()))
    }

    fn valid_session_id(id: &str) -> bool {
        id.len() == 36
            && id.bytes().enumerate().all(|(i, byte)| {
                if [8, 13, 18, 23].contains(&i) {
                    byte == b'-'
                } else {
                    byte.is_ascii_hexdigit()
                }
            })
    }

    fn project_summary(&self, path: &Path) -> Option<Session> {
        let mut file = fs::File::open(path).ok()?;
        let mut head = Vec::new();
        (&mut file).take(256 * 1024).read_to_end(&mut head).ok()?;
        let mut records = head
            .split(|byte| *byte == b'\n')
            .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
            .collect::<Vec<_>>();
        let child = Self::child_identity(path);
        let agent_type = if child.is_some() {
            Self::child_agent_type(path).or_else(|| {
                records.iter().find_map(|record| {
                    record
                        .get("attributionAgent")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                })
            })
        } else {
            None
        };
        if child.is_some() {
            for record in &mut records {
                record["isSidechain"] = json!(false);
            }
        }
        if records
            .first()
            .is_some_and(|record| record.get("isSidechain").and_then(Value::as_bool) == Some(true))
        {
            return None;
        }
        let first = records
            .iter()
            .filter(|record| record.get("isCompactSummary").and_then(Value::as_bool) != Some(true))
            .flat_map(|record| Self::parse_new_message(record, None))
            .find(|message| {
                message.message_type == MessageType::User
                    && ![
                        "<session-start-hook>",
                        "<tick>",
                        "<goal>",
                        "[Request interrupted by user",
                    ]
                    .iter()
                    .any(|prefix| {
                        message
                            .content
                            .as_deref()
                            .unwrap_or_default()
                            .trim_start()
                            .starts_with(prefix)
                    })
            })
            .map(|message| {
                let text = message.content.unwrap_or_default();
                if text.is_empty() {
                    message
                        .attachments
                        .iter()
                        .map(|item| item.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                } else {
                    text
                }
            })
            .unwrap_or_default();
        let directory = records
            .iter()
            .find_map(|record| record.get("cwd").and_then(Value::as_str))
            .map(PathBuf::from);
        let count = records
            .iter()
            .filter(|record| {
                matches!(
                    record.get("type").and_then(Value::as_str),
                    Some("user" | "assistant")
                )
            })
            .count();
        let size = file.metadata().ok()?.len();
        if size > 256 * 1024 {
            file.seek(SeekFrom::Start(size.saturating_sub(256 * 1024)))
                .ok()?;
            let mut tail = Vec::new();
            file.take(256 * 1024).read_to_end(&mut tail).ok()?;
            records.extend(
                tail.split(|byte| *byte == b'\n')
                    .skip(1)
                    .filter_map(|line| serde_json::from_slice::<Value>(line).ok()),
            );
        }
        let title = ["customTitle", "aiTitle", "lastPrompt", "summary"]
            .into_iter()
            .find_map(|key| {
                records.iter().rev().find_map(|record| {
                    record
                        .get(key)
                        .and_then(Value::as_str)
                        .filter(|text| !text.trim().is_empty())
                })
            })
            .unwrap_or(&first)
            .chars()
            .take(200)
            .collect::<String>();
        if title.trim().is_empty() {
            return None;
        }
        let (created_at, updated_at) = Self::file_times(path);
        let is_worktree = directory
            .as_deref()
            .is_some_and(crate::workspace::is_git_worktree);
        Some(Session {
            id: child
                .as_ref()
                .map(|(parent, agent)| format!("{parent}:{agent}"))
                .unwrap_or(path.file_stem()?.to_str()?.to_owned()),
            app_type: AppType::Claude,
            file_name: path.file_name()?.to_str()?.to_owned(),
            file_path: path.to_path_buf(),
            created_at,
            updated_at,
            message_count: count,
            first_message: title,
            last_message: first.clone(),
            directory,
            uuid: None,
            kind: if child.is_some() {
                SessionKind::Subagent
            } else {
                SessionKind::Main
            },
            parent_session_id: child.map(|(parent, _)| parent),
            agent_type,
            archived: false,
            is_worktree,
        })
    }

    fn summary(&self, session_id: &str) -> Option<Session> {
        // Bound list I/O independently of transcript size. Like the other JSONL
        // providers, the message count is a prefix count until detail is opened.
        const SUMMARY_BYTES: u64 = 256 * 1024;
        let file_path = self.transcripts_path().join(format!("{session_id}.jsonl"));
        let canonical = file_path.canonicalize().ok()?;
        if !canonical.starts_with(self.root.canonicalize().ok()?) {
            return None;
        }
        let mut bytes = Vec::new();
        fs::File::open(&canonical)
            .ok()?
            .take(SUMMARY_BYTES)
            .read_to_end(&mut bytes)
            .ok()?;
        let source = String::from_utf8_lossy(&bytes);
        let mut first = String::new();
        let mut last = String::new();
        let mut count = 0;
        for record in source
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        {
            let kind = record.get("type").and_then(Value::as_str);
            if !matches!(
                kind,
                Some("user" | "assistant" | "tool_use" | "tool_result" | "system")
            ) {
                continue;
            }
            count += 1;
            let text = Self::text(
                record
                    .pointer("/message/content")
                    .or_else(|| record.get("content")),
                &["text"],
            );
            let text = if kind == Some("user") {
                crate::attachments::user_preview(&text)
            } else {
                text
            };
            if !text.trim().is_empty() {
                let preview = text.chars().take(100).collect::<String>();
                if first.is_empty() {
                    first = preview.clone();
                }
                last = preview;
            }
        }
        let (created_at, updated_at) = Self::file_times(&canonical);
        Some(Session {
            id: session_id.into(),
            app_type: AppType::Claude,
            file_name: format!("{session_id}.jsonl"),
            file_path,
            created_at,
            updated_at,
            message_count: count,
            first_message: first,
            last_message: last,
            directory: None,
            uuid: None,
            kind: SessionKind::Main,
            parent_session_id: None,
            agent_type: None,
            archived: false,
            is_worktree: false,
        })
    }

    fn new_detail(&self, file_path: &Path) -> Option<SessionDetail> {
        let mut records = Self::read_values(file_path);
        let mut session = self.project_summary(file_path)?;
        if session.kind == SessionKind::Subagent {
            for record in &mut records {
                record["isSidechain"] = json!(false);
            }
        }
        let mut messages = Self::conversation_messages(&records);
        let mut inherited_model = None;
        for message in messages.iter_mut().rev() {
            if message.model.is_some() {
                inherited_model = message.model.clone()
            } else {
                message.model = inherited_model.clone()
            }
        }
        let tool_names = messages
            .iter()
            .filter(|message| message.message_type == MessageType::ToolUse)
            .filter_map(|message| Some((message.call_id.clone()?, message.tool_name.clone()?)))
            .collect::<HashMap<_, _>>();
        for message in &mut messages {
            if message.message_type == MessageType::ToolResult {
                message.tool_name = message
                    .call_id
                    .as_ref()
                    .and_then(|id| tool_names.get(id))
                    .cloned();
            }
        }
        self.link_children(file_path, &records, &mut messages);
        session.message_count = messages.len();
        session.last_message = messages
            .last()
            .and_then(|message| message.content.clone())
            .unwrap_or_default();
        Some(SessionDetail {
            subtree_usage: None,
            session,
            messages,
        })
    }

    fn link_children(&self, path: &Path, records: &[Value], messages: &mut Vec<SessionMessage>) {
        let children = self
            .child_files(path)
            .into_iter()
            .filter_map(|path| {
                let (parent, agent) = Self::child_identity(&path)?;
                Some((agent.clone(), format!("{parent}:{agent}")))
            })
            .collect::<HashMap<_, _>>();
        let mut links = HashMap::new();
        for record in Self::conversation_chain(records) {
            let Some(result) = record.get("toolUseResult") else {
                continue;
            };
            let Some(agent) = result.get("agentId").and_then(Value::as_str) else {
                continue;
            };
            let Some(blocks) = record.pointer("/message/content").and_then(Value::as_array) else {
                continue;
            };
            // Envelope metadata belongs to a single result, never guess across parallel results.
            let results = blocks
                .iter()
                .filter(|b| b["type"] == "tool_result")
                .collect::<Vec<_>>();
            if results.len() != 1 {
                continue;
            }
            let Some(call) = results[0]["tool_use_id"].as_str() else {
                continue;
            };
            if !messages.iter().any(|m| {
                m.call_id.as_deref() == Some(call)
                    && matches!(m.tool_name.as_deref(), Some("Agent" | "Task"))
            }) {
                continue;
            }
            links.insert(call.to_owned(), agent.to_owned());
            for message in messages
                .iter_mut()
                .filter(|m| m.call_id.as_deref() == Some(call))
            {
                message.sub_agent_session_id = children.get(agent).cloned();
                if let Some(model) = result.get("resolvedModel").and_then(Value::as_str) {
                    message.model = Some(model.to_owned());
                }
                if message.message_type == MessageType::ToolResult
                    && message.metadata.get("subtype").and_then(Value::as_str) != Some("error")
                {
                    let asynchronous = result.get("isAsync").and_then(Value::as_bool) == Some(true)
                        || result["status"] == "async_launched";
                    message.metadata.insert(
                        "subtype".into(),
                        json!(if asynchronous { "running" } else { "completed" }),
                    );
                    if asynchronous {
                        message.tool_output = None;
                    }
                }
            }
        }
        let mut consumed = HashSet::new();
        for (index, notification) in messages.iter().enumerate() {
            let Some(text) = notification
                .content
                .as_deref()
                .filter(|text| text.trim_start().starts_with("<task-notification>"))
            else {
                continue;
            };
            let Some(call) = Self::capture(text, "tool-use-id") else {
                continue;
            };
            let Some(agent) = Self::capture(text, "task-id") else {
                continue;
            };
            if links.get(&call) != Some(&agent) {
                continue;
            }
            consumed.insert(index);
        }
        let notifications = messages
            .iter()
            .enumerate()
            .filter(|(index, _)| consumed.contains(index))
            .map(|(_, message)| message.content.clone().unwrap())
            .collect::<Vec<_>>();
        for text in notifications {
            let call = Self::capture(&text, "tool-use-id").unwrap();
            if let Some(message) = messages.iter_mut().find(|m| {
                m.message_type == MessageType::ToolResult && m.call_id.as_deref() == Some(&call)
            }) {
                message.metadata.insert(
                    "subtype".into(),
                    json!(Self::capture(&text, "status").unwrap_or_else(|| "running".into())),
                );
                message.tool_output = Some(ToolOutput {
                    output: Self::capture(&text, "result")
                        .or_else(|| Self::capture(&text, "summary")),
                    preview: None,
                    truncated: false,
                    extra: Map::new(),
                });
            }
        }
        let mut index = 0;
        messages.retain(|_| {
            let keep = !consumed.contains(&index);
            index += 1;
            keep
        });
    }

    fn old_detail(&self, session_id: &str) -> Option<SessionDetail> {
        let file_path = self.transcripts_path().join(format!("{session_id}.jsonl"));
        if !file_path.exists() {
            return None;
        }
        let mut messages = Vec::new();
        for record in Self::read_values(&file_path) {
            let kind = match record.get("type").and_then(Value::as_str) {
                Some("user") => MessageType::User,
                Some("assistant") => MessageType::Assistant,
                Some("tool_use") => MessageType::ToolUse,
                Some("tool_result") => MessageType::ToolResult,
                Some("system") => MessageType::System,
                _ => continue,
            };
            let content = Self::text(
                record.get("content"),
                &["text", "input_text", "output_text"],
            );
            let mut message = SessionMessage::text(
                kind,
                record
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                content,
            );
            message.reasoning_content = record
                .get("reasoning_content")
                .and_then(Value::as_str)
                .map(str::to_owned);
            message.tool_name = record
                .get("tool_name")
                .and_then(Value::as_str)
                .map(str::to_owned);
            message.tool_input = record.get("tool_input").and_then(Value::as_object).cloned();
            message.tool_output = record
                .get("tool_output")
                .and_then(|output| serde_json::from_value(output.clone()).ok());
            message.call_id = record
                .get("callId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            message.model = Self::model(record.get("model"));
            crate::attachments::normalize(&mut message, record.get("content"));
            if kind == MessageType::User
                && message.content.as_deref().unwrap_or_default().is_empty()
                && message.attachments.is_empty()
            {
                continue;
            }
            messages.push(message);
        }
        let (created_at, updated_at) = Self::file_times(&file_path);
        let first = messages
            .first()
            .and_then(|message| message.content.as_deref())
            .unwrap_or_default()
            .chars()
            .take(100)
            .collect();
        let last = messages
            .last()
            .and_then(|message| message.content.as_deref())
            .unwrap_or_default()
            .chars()
            .take(100)
            .collect();
        Some(SessionDetail {
            subtree_usage: None,
            session: Session {
                id: session_id.into(),
                app_type: AppType::Claude,
                file_name: format!("{session_id}.jsonl"),
                file_path,
                created_at,
                updated_at,
                message_count: messages.len(),
                first_message: first,
                last_message: last,
                directory: None,
                uuid: None,
                kind: SessionKind::Main,
                parent_session_id: None,
                agent_type: None,
                archived: false,
                is_worktree: false,
            },
            messages,
        })
    }
}

impl SessionProvider for ClaudeProvider {
    fn app_type(&self) -> AppType {
        AppType::Claude
    }
    fn is_available(&self) -> bool {
        self.projects_path().exists() || self.transcripts_path().exists()
    }

    fn sessions(&self) -> Result<Vec<Session>> {
        let mut sessions = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let main_files = self.project_files();
        let files = main_files
            .iter()
            .cloned()
            .chain(main_files.iter().flat_map(|path| self.child_files(path)));
        for path in files {
            if let Some(session) = self.project_summary(&path) {
                if seen.insert(session.id.clone()) {
                    sessions.push(session);
                }
            }
        }
        if let Ok(entries) = fs::read_dir(self.transcripts_path()) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !name.starts_with("ses_") || !name.ends_with(".jsonl") {
                    continue;
                }
                if let Some(session) = self.summary(name.trim_end_matches(".jsonl")) {
                    sessions.push(session)
                }
            }
        }
        sessions.sort_by_key(|session| std::cmp::Reverse(session.updated_at));
        Ok(sessions)
    }

    fn session_detail_for_search(&self, session: &Session) -> Result<Option<SessionDetail>> {
        let path = super::search_path(&self.root, &session.file_path)?;
        let detail = if session.id.starts_with("ses_") && !session.id.contains(['/', '\\']) {
            let expected = self
                .transcripts_path()
                .join(format!("{}.jsonl", session.id));
            anyhow::ensure!(
                path == super::search_path(&self.root, &expected)?,
                "Session path does not match its ID"
            );
            self.old_detail(&session.id)
        } else {
            self.new_detail(&path)
        };
        anyhow::ensure!(
            detail
                .as_ref()
                .is_none_or(|detail| detail.session.id == session.id),
            "Session path does not match its ID"
        );
        Ok(detail)
    }

    fn session_detail(&self, session_id: &str) -> Result<Option<SessionDetail>> {
        if let Some((parent, agent)) = session_id.split_once(':') {
            if !Self::valid_session_id(parent) {
                return Ok(None);
            }
            return Ok(self
                .project_files()
                .iter()
                .filter(|path| path.file_stem().and_then(|name| name.to_str()) == Some(parent))
                .flat_map(|path| self.child_files(path))
                .find(|path| Self::child_identity(path).is_some_and(|(_, id)| id == agent))
                .and_then(|path| self.new_detail(&path)));
        }
        if Self::valid_session_id(session_id) {
            Ok(self
                .project_files()
                .iter()
                .find(|path| path.file_stem().and_then(|name| name.to_str()) == Some(session_id))
                .and_then(|path| self.new_detail(path)))
        } else if session_id.starts_with("ses_") && !session_id.contains(['/', '\\']) {
            Ok(self.old_detail(session_id))
        } else {
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dashboard_usage_preserves_unknown_dates_and_replacement_dedup() {
        let record = |timestamp: Option<&str>, output: u64| {
            json!({
                "type":"assistant", "timestamp":timestamp,
                "message":{"id":"same-response", "role":"assistant", "model":"test-model",
                    "content":[{"type":"text", "text":"Answer"}],
                    "usage":{"input_tokens":100,"output_tokens":output}}
            })
        };
        let messages = ClaudeProvider::conversation_messages(&[
            record(Some("2026-09-10T23:59:59+08:00"), 10),
            record(None, 20),
        ]);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].metadata["usage_events"], json!([]));
        assert!(messages[1].metadata["usage_events"][0]["timestamp"].is_null());
        assert_eq!(
            messages[1].metadata["usage_events"][0]["model"],
            "test-model"
        );
        assert_eq!(
            messages[1].metadata["usage_events"][0]["usage"]["output_tokens"],
            20
        );
    }

    #[test]
    fn usage_normalizes_cached_input_without_double_counting_thinking() {
        let usage = ClaudeProvider::token_usage(&json!({"message":{"usage":{
            "input_tokens":100,"cache_read_input_tokens":800,
            "cache_creation_input_tokens":100,"output_tokens":50,
            "output_tokens_details":{"thinking_tokens":20}
        }}}))
        .unwrap();
        assert_eq!(usage.input_tokens, Some(1000));
        assert_eq!(usage.output_tokens, Some(50));
        assert_eq!(usage.total_tokens, Some(1050));
        assert_eq!(usage.cache_hit_rate(), Some(80.0));
        let uncached = ClaudeProvider::token_usage(&json!({"message":{"usage":{
            "input_tokens":100,"output_tokens":0
        }}}))
        .unwrap();
        assert_eq!(uncached.cache_read_tokens, None);
        assert_eq!(uncached.cache_hit_rate(), None);
        assert!(
            ClaudeProvider::token_usage(&json!({"message":{"usage":{
                "input_tokens":0,"output_tokens":0
            }}}))
            .is_none()
        );
        let partial = ClaudeProvider::token_usage(&json!({"message":{"usage":{
            "input_tokens":100,"cache_read_input_tokens":900,"output_tokens":10
        }}}))
        .unwrap();
        assert_eq!(partial.input_tokens, None);
        assert_eq!(partial.total_tokens, None);
        assert_eq!(partial.output_tokens, Some(10));
        assert_eq!(partial.cache_read_tokens, Some(900));
        assert_eq!(partial.cache_hit_rate(), None);
        let invalid_input = ClaudeProvider::token_usage(&json!({"message":{"usage":{
            "input_tokens":-1,"output_tokens":10
        }}}))
        .unwrap();
        assert_eq!(invalid_input.input_tokens, None);
        assert_eq!(invalid_input.output_tokens, Some(10));
    }

    #[test]
    fn usage_is_counted_once_per_response_across_blocks_and_envelopes() {
        let records = vec![
            json!({"type":"assistant","message":{"id":"response","usage":{"input_tokens":0,"output_tokens":0},"content":[{"type":"thinking","thinking":"Plan"}]}}),
            json!({"type":"assistant","message":{"id":"response","usage":{"input_tokens":100,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":10},"content":[{"type":"text","text":"Read"},{"type":"tool_use","id":"one","name":"Read","input":{}}]}}),
            json!({"type":"assistant","message":{"id":"response","usage":{"input_tokens":100,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":20},"content":[{"type":"tool_use","id":"two","name":"Read","input":{}}]}}),
            json!({"type":"assistant","message":{"id":"response","usage":{"input_tokens":0,"output_tokens":0},"content":[{"type":"text","text":"placeholder"}]}}),
            json!({"type":"assistant","message":{"id":"next","usage":{"input_tokens":120,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":5},"content":[{"type":"text","text":"Done"}]}}),
        ];
        let messages = ClaudeProvider::conversation_messages(&records);
        assert_eq!(messages.len(), 6);
        assert!(messages[0].usage.is_none());
        assert!(messages[1].usage.is_none());
        assert!(messages[2].usage.is_none());
        assert_eq!(messages[3].usage.as_ref().unwrap().output_tokens, Some(20));
        let total =
            TokenUsage::aggregate(messages.iter().filter_map(|m| m.usage.as_ref())).unwrap();
        assert_eq!(total.input_tokens, Some(220));
        assert_eq!(total.output_tokens, Some(25));
        assert_eq!(total.total_tokens, Some(245));
    }

    #[test]
    fn usage_only_responses_are_preserved_and_filtered_records_stay_excluded() {
        let records = vec![
            json!({"type":"assistant","message":{"id":"response","usage":{"input_tokens":100,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":10}}}),
            json!({"type":"assistant","isSidechain":true,"message":{"usage":{"input_tokens":900,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":10}}}),
            json!({"type":"assistant","isMeta":true,"message":{"usage":{"input_tokens":900,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":10}}}),
            json!({"type":"user","message":{"content":"Hello","usage":{"input_tokens":900,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"output_tokens":10}}}),
        ];
        let messages = ClaudeProvider::conversation_messages(&records);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].usage.as_ref().unwrap().total_tokens, Some(110));
        assert!(messages[1].usage.is_none());
    }

    #[test]
    fn discovers_sidechain_details_and_links_async_notifications() {
        let root = std::env::temp_dir().join(format!("yes-claude-agents-{}", std::process::id()));
        let project = root.join("projects/project");
        let parent = "33333333-3333-4333-8333-333333333333";
        let children = project.join(parent).join("subagents");
        fs::create_dir_all(&children).unwrap();
        let write = |path: PathBuf, records: Vec<Value>| {
            fs::write(
                path,
                records
                    .iter()
                    .map(Value::to_string)
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
            .unwrap()
        };
        write(
            project.join(format!("{parent}.jsonl")),
            vec![
                json!({"type":"user","message":{"content":"Inspect directories"}}),
                json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"Agent","id":"call-a","input":{"description":"Inspect videos"}},{"type":"tool_use","name":"Agent","id":"call-b","input":{"description":"Inspect scripts"}}]}}),
                json!({"type":"user","toolUseResult":{"agentId":"aaa","isAsync":true,"status":"async_launched","resolvedModel":"gateway-model"},"message":{"content":[{"type":"tool_result","tool_use_id":"call-a","content":"Internal launch metadata"}]}}),
                json!({"type":"user","toolUseResult":{"agentId":"bbb","isAsync":true},"message":{"content":[{"type":"tool_result","tool_use_id":"call-b","content":"Internal launch metadata"}]}}),
                json!({"type":"user","message":{"content":"<task-notification><task-id>bbb</task-id><tool-use-id>call-b</tool-use-id><status>completed</status><result>Scripts summary</result></task-notification>"}}),
            ],
        );
        for (agent, prompt) in [("aaa", "Analyze videos"), ("bbb", "Analyze scripts")] {
            write(
                children.join(format!("agent-{agent}.jsonl")),
                vec![
                    json!({"type":"user","uuid":"u","parentUuid":null,"isSidechain":true,"sessionId":parent,"agentId":agent,"message":{"content":prompt}}),
                    json!({"type":"assistant","uuid":"a","parentUuid":"u","isSidechain":true,"message":{"model":"gateway-model","content":[{"type":"text","text":"Analysis"}]}}),
                ],
            );
        }
        fs::write(
            children.join("agent-aaa.meta.json"),
            json!({"agentType": "Explore", "description": "Analyze videos"}).to_string(),
        )
        .unwrap();
        let provider = ClaudeProvider::with_root(root.clone());
        let sessions = provider.sessions().unwrap();
        assert_eq!(sessions.len(), 3);
        let child_id = format!("{parent}:aaa");
        let child = sessions.iter().find(|s| s.id == child_id).unwrap();
        assert_eq!(child.kind, SessionKind::Subagent);
        assert_eq!(child.parent_session_id.as_deref(), Some(parent));
        assert_eq!(child.agent_type.as_deref(), Some("Explore"));
        assert_eq!(child.first_message, "Analyze videos");
        let detail = provider.session_detail(&child_id).unwrap().unwrap();
        assert_eq!(detail.messages.len(), 2);
        assert_eq!(detail.messages[1].content.as_deref(), Some("Analysis"));
        let main = provider.session_detail(parent).unwrap().unwrap();
        assert_eq!(main.messages.len(), 5);
        for message in main
            .messages
            .iter()
            .filter(|m| m.call_id.as_deref() == Some("call-a"))
        {
            assert_eq!(
                message.sub_agent_session_id.as_deref(),
                Some(child_id.as_str())
            );
        }
        let results = main
            .messages
            .iter()
            .filter(|m| m.message_type == MessageType::ToolResult)
            .collect::<Vec<_>>();
        assert_eq!(results[0].metadata["subtype"], "running");
        assert!(results[0].tool_output.is_none());
        assert_eq!(results[1].metadata["subtype"], "completed");
        assert_eq!(
            results[1].tool_output.as_ref().unwrap().output.as_deref(),
            Some("Scripts summary")
        );
        fs::remove_file(children.join("agent-aaa.jsonl")).unwrap();
        assert!(provider.session_detail(&child_id).unwrap().is_none());
        assert!(
            provider
                .session_detail(parent)
                .unwrap()
                .unwrap()
                .messages
                .iter()
                .filter(|m| m.call_id.as_deref() == Some("call-a"))
                .all(|m| m.sub_agent_session_id.is_none())
        );
        assert!(
            provider
                .session_detail(&format!("{parent}:../../escape"))
                .unwrap()
                .is_none()
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn listing_reads_only_a_bounded_prefix_for_both_transcript_formats() {
        let root =
            std::env::temp_dir().join(format!("yes-claude-summary-test-{}", std::process::id()));
        let project = root.join("projects/-tmp-project");
        let transcripts = root.join("transcripts");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&transcripts).unwrap();
        let modern = |text: &str| {
            json!({"type": "user", "promptId": text, "message": {"content": text}}).to_string()
        };
        let legacy = |text: &str| json!({"type": "user", "content": text}).to_string();
        for (path, first, last) in [
            (
                project.join("11111111-1111-4111-8111-111111111111.jsonl"),
                modern("first"),
                modern("tail"),
            ),
            (
                transcripts.join("ses_legacy.jsonl"),
                legacy("first"),
                legacy("tail"),
            ),
        ] {
            fs::write(
                path,
                format!("{first}\n{}\n{last}\n", " ".repeat(512 * 1024)),
            )
            .unwrap();
        }
        let provider = ClaudeProvider::with_root(root.clone());
        let sessions = provider.sessions().unwrap();
        assert_eq!(sessions.len(), 2);
        for session in sessions {
            assert_eq!(session.message_count, 1);
            assert_eq!(session.first_message, "first");
            assert_eq!(session.last_message, "first");
            let detail = provider.session_detail(&session.id).unwrap().unwrap();
            assert_eq!(detail.messages.len(), 2);
            assert_eq!(detail.messages[1].content.as_deref(), Some("tail"));
        }
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn parses_ordered_blocks_without_prompt_id_and_preserves_results() {
        let user = json!({"type":"user","message":{"content":"Explain this"}});
        assert_eq!(
            ClaudeProvider::parse_new_message(&user, None)[0].message_type,
            MessageType::User
        );
        let command = json!({"type":"user","message":{"content":"<command-name>/review</command-name><command-message>Review changes</command-message><command-args>HEAD~1</command-args>"}});
        let parsed = ClaudeProvider::parse_new_message(&command, None);
        assert_eq!(parsed[0].message_type, MessageType::System);
        assert_eq!(
            parsed[0].content.as_deref(),
            Some("/review Review changes HEAD~1")
        );
        assert_eq!(parsed[0].metadata["command"], "/review");
        let assistant = json!({"type":"assistant","uuid":"envelope","message":{"content":[
            {"type":"thinking","thinking":"Plan"}, {"type":"text","text":"Before"},
            {"type":"tool_use","id":"one","name":"Read","input":{"file_path":"a"}},
            {"type":"tool_use","id":"two","name":"Bash","input":{"command":"pwd"}},
            {"type":"text","text":"After"}
        ]}});
        let messages = ClaudeProvider::parse_new_message(&assistant, None);
        assert_eq!(messages.len(), 5);
        assert_eq!(messages[0].reasoning_content.as_deref(), Some("Plan"));
        assert_eq!(messages[1].content.as_deref(), Some("Before"));
        assert_eq!(messages[2].call_id.as_deref(), Some("one"));
        assert_eq!(messages[3].call_id.as_deref(), Some("two"));
        assert_eq!(messages[4].content.as_deref(), Some("After"));
        let result = json!({"type":"user","toolUseResult":{"stdout":"not the content source"},"message":{"content":[
            {"type":"tool_result","tool_use_id":"two","content":[{"type":"text","text":"Error details"}],"is_error":true},
            {"type":"tool_result","tool_use_id":"one","content":"File contents"}
        ]}});
        let messages = ClaudeProvider::parse_new_message(&result, None);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].call_id.as_deref(), Some("two"));
        assert_eq!(messages[0].metadata["subtype"], "error");
        assert_eq!(
            messages[0].tool_output.as_ref().unwrap().output.as_deref(),
            Some("Error details")
        );
        assert_eq!(
            messages[1].tool_output.as_ref().unwrap().output.as_deref(),
            Some("File contents")
        );
    }

    #[test]
    fn follows_latest_main_branch_and_stops_at_compaction() {
        let records = vec![
            json!({"type":"user","uuid":"root","parentUuid":null}),
            json!({"type":"assistant","uuid":"old","parentUuid":"root"}),
            json!({"type":"assistant","uuid":"new","parentUuid":"root"}),
            json!({"type":"progress","uuid":"progress","parentUuid":"new"}),
            json!({"type":"assistant","uuid":"side","parentUuid":"root","isSidechain":true}),
        ];
        let chain = ClaudeProvider::conversation_chain(&records);
        assert_eq!(
            chain
                .iter()
                .map(|r| r["uuid"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["root", "new"]
        );
        let mut compacted = records;
        compacted.extend([
            json!({"type":"system","uuid":"boundary","parentUuid":null,"logicalParentUuid":"new"}),
            json!({"type":"user","uuid":"summary","parentUuid":"boundary","isCompactSummary":true,"message":{"content":"Summary"}}),
            json!({"type":"assistant","uuid":"answer","parentUuid":"summary"}),
        ]);
        let chain = ClaudeProvider::conversation_chain(&compacted);
        assert_eq!(
            chain
                .iter()
                .map(|r| r["uuid"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["boundary", "summary", "answer"]
        );
        assert_eq!(ClaudeProvider::parse_new_message(chain[1], None).len(), 1);
    }

    #[test]
    fn discovers_sessions_without_history_and_uses_saved_title() {
        let root =
            std::env::temp_dir().join(format!("yes-claude-discovery-{}", std::process::id()));
        let project = root.join("projects/custom-project-name");
        fs::create_dir_all(&project).unwrap();
        let id = "22222222-2222-4222-8222-222222222222";
        let records = [
            json!({"type":"user","uuid":"u","cwd":"/tmp/a.b_c","message":{"content":"[Bug] actual request"}}),
            json!({"type":"assistant","uuid":"a","parentUuid":"u","message":{"content":[{"type":"text","text":"Answer"}]}}),
            json!({"type":"custom-title","customTitle":"Saved name"}),
        ];
        fs::write(
            project.join(format!("{id}.jsonl")),
            records
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        let provider = ClaudeProvider::with_root(root.clone());
        let list = provider.sessions().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].first_message, "Saved name");
        assert_eq!(list[0].directory.as_deref(), Some(Path::new("/tmp/a.b_c")));
        let detail = provider.session_detail(id).unwrap().unwrap();
        assert_eq!(detail.messages.len(), 2);
        assert_eq!(detail.session.first_message, list[0].first_message);
        assert!(provider.session_detail("../../escape").unwrap().is_none());
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn user_image_and_document_blocks_join_their_text_bubble() {
        let messages = ClaudeProvider::parse_new_message(
            &json!({"type":"user","message":{"content":[{"type":"text","text":"Compare these"},{"type":"image","source":{"type":"base64","media_type":"image/png","data":"YQ=="}},{"type":"document","source":{"type":"base64","media_type":"application/pdf","data":"YQ=="}}]}}),
            None,
        );
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].attachments.len(), 2);
        assert_eq!(messages[0].content.as_deref(), Some("Compare these"));
    }
}
