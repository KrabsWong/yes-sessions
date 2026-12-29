use std::{
    collections::{HashMap, VecDeque},
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags, OptionalExtension as _, params};
use serde_json::{Map, Value};

use crate::{
    AppType, AttachmentSource, MessageType, Session, SessionAttachment, SessionDetail,
    SessionMessage,
    model::{SessionKind, TokenUsage, ToolOutput},
};

use super::SessionProvider;
use super::opencode::{find_linked_opencode_session_with_conn, open_linked_db};
use super::pi::{PiProvider, command_mentions_pi, find_linked_pi_session_in_window};

#[derive(Debug, Clone)]
pub struct AntigravityProvider {
    root_dir: PathBuf,
    opencode_db_path: Option<PathBuf>,
    pi_sessions_dir: Option<PathBuf>,
}

#[derive(Debug)]
struct SummaryRow {
    id: String,
    title: String,
    preview: String,
    step_count: i64,
    last_modified_time: String,
    workspace_uris: String,
    parent_conversation_id: String,
    agent_name: String,
    last_user_input_time: String,
}

const SUMMARY_COLUMNS: &str = "conversation_id, COALESCE(title, ''), COALESCE(preview, ''), \
    COALESCE(step_count, 0), COALESCE(last_modified_time, ''), COALESCE(workspace_uris, ''), \
    COALESCE(parent_conversation_id, ''), COALESCE(agent_name, ''), \
    COALESCE(last_user_input_time, '')";

impl Default for AntigravityProvider {
    fn default() -> Self {
        Self {
            root_dir: dirs::home_dir()
                .unwrap_or_default()
                .join(".gemini/antigravity-cli"),
            opencode_db_path: default_opencode_db_path(),
            pi_sessions_dir: Some(PiProvider::default_sessions_dir()),
        }
    }
}

impl AntigravityProvider {
    pub fn with_root_dir(root_dir: PathBuf) -> Self {
        Self {
            root_dir,
            opencode_db_path: default_opencode_db_path(),
            pi_sessions_dir: Some(PiProvider::default_sessions_dir()),
        }
    }

    pub fn with_opencode_db_path(mut self, path: Option<PathBuf>) -> Self {
        self.opencode_db_path = path;
        self
    }

    pub fn with_pi_sessions_dir(mut self, path: Option<PathBuf>) -> Self {
        self.pi_sessions_dir = path;
        self
    }

    fn database_path(&self) -> PathBuf {
        self.root_dir.join("conversation_summaries.db")
    }

    fn logs_dir(&self, conversation_id: &str) -> PathBuf {
        self.root_dir
            .join("brain")
            .join(conversation_id)
            .join(".system_generated")
            .join("logs")
    }

    fn preferred_transcript_path(&self, conversation_id: &str) -> PathBuf {
        self.logs_dir(conversation_id).join("transcript_full.jsonl")
    }

    fn existing_transcript_path(&self, conversation_id: &str) -> Option<PathBuf> {
        let logs_dir = self.logs_dir(conversation_id);
        let full = logs_dir.join("transcript_full.jsonl");
        if full.is_file() {
            return Some(full);
        }
        let fallback = logs_dir.join("transcript.jsonl");
        fallback.is_file().then_some(fallback)
    }

    fn connection(&self) -> Result<Connection> {
        Connection::open_with_flags(self.database_path(), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| {
                format!(
                    "open Antigravity database {}",
                    self.database_path().display()
                )
            })
    }

    fn row_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SummaryRow> {
        Ok(SummaryRow {
            id: row.get(0)?,
            title: row.get(1)?,
            preview: row.get(2)?,
            step_count: row.get(3)?,
            last_modified_time: row.get(4)?,
            workspace_uris: row.get(5)?,
            parent_conversation_id: row.get(6)?,
            agent_name: row.get(7)?,
            last_user_input_time: row.get(8)?,
        })
    }

    fn session_from_row(&self, row: SummaryRow) -> Option<Session> {
        let transcript = self.existing_transcript_path(&row.id);
        if transcript.is_none() && row.step_count <= 0 && row.title.trim().is_empty() {
            return None;
        }
        let workspace_path = parse_workspace_uri(&row.workspace_uris);
        let project_name = workspace_path
            .as_deref()
            .and_then(Path::file_name)
            .map(|name| name.to_string_lossy().into_owned())
            .filter(|name| !name.trim().is_empty());
        let title = non_empty(&row.title)
            .or_else(|| non_empty(&row.preview))
            .or_else(|| non_empty(&row.agent_name))
            .or_else(|| project_name)
            .unwrap_or_else(|| row.id.clone());
        let last_modified = parse_timestamp_ms(&row.last_modified_time);
        let last_user_input = parse_timestamp_ms(&row.last_user_input_time);
        let created_at = last_user_input.or(last_modified).unwrap_or(0);
        let updated_at = last_modified.or(last_user_input).unwrap_or(0);
        let parent_session_id = non_empty(&row.parent_conversation_id);
        let kind = if parent_session_id.is_some() {
            SessionKind::Subagent
        } else {
            SessionKind::Main
        };
        let is_worktree = workspace_path
            .as_deref()
            .is_some_and(crate::workspace::is_git_worktree);
        Some(Session {
            id: row.id.clone(),
            app_type: AppType::Antigravity,
            file_name: title.clone(),
            file_path: transcript.unwrap_or_else(|| self.preferred_transcript_path(&row.id)),
            created_at,
            updated_at,
            message_count: row.step_count.max(0) as usize,
            first_message: title,
            last_message: row.preview,
            directory: workspace_path,
            uuid: None,
            kind,
            parent_session_id,
            agent_type: non_empty(&row.agent_name),
            archived: false,
            is_worktree,
        })
    }

    fn detail_from_session(&self, session: &Session) -> Result<Option<SessionDetail>> {
        let transcript_path = self
            .existing_transcript_path(&session.id)
            .unwrap_or_else(|| session.file_path.clone());
        let source = match fs::read_to_string(&transcript_path) {
            Ok(source) => source,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("read Antigravity transcript {}", transcript_path.display())
                });
            }
        };
        let (mut messages, first_message_timestamp) = Self::parse_transcript(&source);
        let tool_execution_times = messages
            .iter()
            .filter(|message| message.message_type == MessageType::ToolResult)
            .filter_map(|message| {
                let call_id = message.call_id.clone()?;
                Some((call_id, tool_result_execution_times(message)))
            })
            .collect::<HashMap<_, _>>();
        let needs_linking = messages.iter().any(|message| {
            message.message_type == MessageType::ToolUse
                && message.tool_name.as_deref() == Some("run_command")
                && command_line_from_message(message)
                    .is_some_and(|command| command_mentions_opencode(command))
        });
        if needs_linking
            && let Some(opencode_db_path) = self.opencode_db_path.as_deref()
            && let Some((connection, tables)) = open_linked_db(opencode_db_path)
        {
            let workspace_path = session.directory.as_ref().and_then(|path| path.to_str());
            for message in &mut messages {
                if message.message_type != MessageType::ToolUse
                    || message.tool_name.as_deref() != Some("run_command")
                {
                    continue;
                }
                let Some(command_line) = command_line_from_message(message) else {
                    continue;
                };
                if !command_mentions_opencode(command_line) {
                    continue;
                }
                let Some(timestamp_ms) = parse_timestamp_ms(&message.timestamp) else {
                    continue;
                };
                message.linked_session = find_linked_opencode_session_with_conn(
                    &connection,
                    &tables,
                    command_line,
                    workspace_path,
                    timestamp_ms,
                );
            }
        }
        let needs_pi_linking = messages.iter().any(|message| {
            message.message_type == MessageType::ToolUse
                && message.tool_name.as_deref() == Some("run_command")
                && command_line_from_message(message).is_some_and(command_mentions_pi)
        });
        if needs_pi_linking
            && let Some(pi_sessions_dir) = self.pi_sessions_dir.as_deref()
            && pi_sessions_dir.is_dir()
        {
            let pi_sessions = PiProvider::with_sessions_dir(pi_sessions_dir.to_path_buf())
                .sessions()
                .unwrap_or_default();
            let workspace_path = session.directory.as_ref().and_then(|path| path.to_str());
            for message in &mut messages {
                if message.linked_session.is_some()
                    || message.message_type != MessageType::ToolUse
                    || message.tool_name.as_deref() != Some("run_command")
                {
                    continue;
                }
                let Some(command_line) = command_line_from_message(message) else {
                    continue;
                };
                if !command_mentions_pi(command_line) {
                    continue;
                }
                let Some(timestamp_ms) = parse_timestamp_ms(&message.timestamp) else {
                    continue;
                };
                let (exec_start_ms, exec_end_ms) = message
                    .call_id
                    .as_deref()
                    .and_then(|call_id| tool_execution_times.get(call_id))
                    .copied()
                    .unwrap_or((None, None));
                message.linked_session = find_linked_pi_session_in_window(
                    &pi_sessions,
                    command_line,
                    workspace_path,
                    timestamp_ms,
                    exec_start_ms.unwrap_or(timestamp_ms),
                    exec_end_ms.or(exec_start_ms),
                );
            }
        }
        let mut session = session.clone();
        session.file_path = transcript_path;
        session.message_count = messages.len();
        if let Some(created_at) = first_message_timestamp {
            session.created_at = created_at;
        }
        Ok(Some(SessionDetail {
            subtree_usage: None,
            session,
            messages,
        }))
    }

    fn parse_transcript(source: &str) -> (Vec<SessionMessage>, Option<i64>) {
        let mut messages = Vec::new();
        let mut pending_tools = VecDeque::<(String, String)>::new();
        let mut step_index = 0usize;
        let mut first_message_timestamp = None;
        for line in source.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(record) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let before = messages.len();
            let (timestamp, timestamp_ms) = message_timestamp(&record);
            match record.get("type").and_then(Value::as_str) {
                Some("USER_INPUT") => {
                    let raw_content = record
                        .get("content")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let content = extract_user_request(raw_content);
                    let mut message = SessionMessage::text(MessageType::User, timestamp, content);
                    message.attachments = parse_media(record.get("media"));
                    messages.push(message);
                }
                Some("PLANNER_RESPONSE") => {
                    let content = record
                        .get("content")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let thinking = record
                        .get("thinking")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let model = model_name(record.get("model"));
                    let usage = token_usage(&record);
                    let tool_calls = record
                        .get("tool_calls")
                        .and_then(Value::as_array)
                        .map(Vec::as_slice)
                        .unwrap_or_default();
                    let has_content = !content.is_empty();
                    let has_thinking = !thinking.is_empty();
                    let mut emitted_assistant = false;
                    if has_content || tool_calls.is_empty() {
                        let mut message = SessionMessage::text(
                            MessageType::Assistant,
                            timestamp.clone(),
                            content,
                        );
                        message.model = model.clone();
                        if has_thinking {
                            message.reasoning_content = Some(thinking.clone());
                        }
                        message.usage = usage.clone();
                        messages.push(message);
                        emitted_assistant = true;
                    }
                    let mut first_tool_use = None;
                    for (tool_index, tool_call) in tool_calls.iter().enumerate() {
                        let tool_name = tool_call
                            .get("name")
                            .and_then(Value::as_str)
                            .filter(|name| !name.is_empty())
                            .unwrap_or("tool")
                            .to_owned();
                        let tool_input = parse_tool_args(tool_call.get("args"));
                        let call_id = format!("step-{step_index}-tc-{tool_index}");
                        let mut message =
                            SessionMessage::text(MessageType::ToolUse, timestamp.clone(), "");
                        message.content = None;
                        message.tool_name = Some(tool_name.clone());
                        message.tool_input = Some(tool_input);
                        message.call_id = Some(call_id.clone());
                        message.model = model.clone();
                        if first_tool_use.is_none() {
                            first_tool_use = Some(messages.len());
                        }
                        messages.push(message);
                        pending_tools.push_back((call_id, tool_name));
                    }
                    if !emitted_assistant && let Some(index) = first_tool_use {
                        if has_thinking {
                            messages[index].reasoning_content = Some(thinking);
                        }
                        messages[index].usage = usage;
                    }
                    step_index += 1;
                }
                Some("GENERIC") => {
                    let output = record
                        .get("content")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let (call_id, tool_name) = pending_tools
                        .pop_front()
                        .map(|(call_id, tool_name)| (Some(call_id), Some(tool_name)))
                        .unwrap_or((None, None));
                    let mut extra = Map::new();
                    let mut metadata = Map::new();
                    for key in ["exit_code", "error"] {
                        if let Some(value) = record.get(key).filter(|value| !value.is_null()) {
                            extra.insert(key.to_owned(), value.clone());
                            metadata.insert(key.to_owned(), value.clone());
                        }
                    }
                    let mut message = SessionMessage::text(MessageType::ToolResult, timestamp, "");
                    message.content = None;
                    message.tool_name = tool_name;
                    message.call_id = call_id;
                    message.tool_output = Some(ToolOutput {
                        output: Some(output),
                        preview: None,
                        truncated: false,
                        extra,
                    });
                    message.metadata = metadata;
                    messages.push(message);
                }
                Some("ERROR_MESSAGE") => {
                    if let Some(error) = record.get("error").filter(|error| !error.is_null()) {
                        let content = if let Some(text) = error.as_str() {
                            text.to_owned()
                        } else {
                            serde_json::to_string(error).unwrap_or_default()
                        };
                        if !content.is_empty() {
                            messages.push(SessionMessage::text(
                                MessageType::System,
                                timestamp,
                                content,
                            ));
                        }
                    }
                }
                Some("SYSTEM_MESSAGE" | "CHECKPOINT") | None | Some(_) => {}
            }
            if messages.len() > before && first_message_timestamp.is_none() {
                first_message_timestamp = timestamp_ms;
            }
        }
        (messages, first_message_timestamp)
    }
}

impl SessionProvider for AntigravityProvider {
    fn app_type(&self) -> AppType {
        AppType::Antigravity
    }

    fn is_available(&self) -> bool {
        self.root_dir.join("conversation_summaries.db").exists()
            || self.root_dir.join("brain").exists()
    }

    fn sessions(&self) -> Result<Vec<Session>> {
        if !self.database_path().exists() {
            return Ok(Vec::new());
        }
        let connection = self.connection()?;
        let mut statement = connection.prepare(&format!(
            "SELECT {SUMMARY_COLUMNS} FROM conversation_summaries"
        ))?;
        let rows = statement.query_map([], Self::row_from_row)?;
        let mut sessions = Vec::new();
        for row in rows {
            if let Some(session) = self.session_from_row(row?) {
                sessions.push(session);
            }
        }
        sessions.sort_by_key(|session| std::cmp::Reverse(session.updated_at));
        Ok(sessions)
    }

    fn session_detail(&self, session_id: &str) -> Result<Option<SessionDetail>> {
        if !self.database_path().exists() {
            return Ok(None);
        }
        let connection = self.connection()?;
        let row = connection
            .query_row(
                &format!(
                    "SELECT {SUMMARY_COLUMNS} FROM conversation_summaries \
                     WHERE conversation_id = ?1"
                ),
                params![session_id],
                Self::row_from_row,
            )
            .optional()?;
        let Some(row) = row else {
            return Ok(None);
        };
        let Some(session) = self.session_from_row(row) else {
            return Ok(None);
        };
        self.detail_from_session(&session)
    }

    fn session_detail_from_summary(&self, session: &Session) -> Result<Option<SessionDetail>> {
        self.detail_from_session(session)
    }
}

fn default_opencode_db_path() -> Option<PathBuf> {
    Some(
        dirs::home_dir()
            .unwrap_or_default()
            .join(".local/share/opencode/opencode.db"),
    )
}

fn tool_result_execution_times(message: &SessionMessage) -> (Option<i64>, Option<i64>) {
    let fallback = parse_timestamp_ms(&message.timestamp);
    let output = message
        .tool_output
        .as_ref()
        .and_then(|output| output.output.as_deref())
        .unwrap_or_default();
    let mut created = None;
    let mut completed = None;
    for line in output.lines() {
        let line = line.trim();
        if let Some(value) = line.strip_prefix("Created At:") {
            if let Some(parsed) = parse_timestamp_ms(value.trim()) {
                created = Some(parsed);
            }
        } else if let Some(value) = line.strip_prefix("Completed At:") {
            if let Some(parsed) = parse_timestamp_ms(value.trim()) {
                completed = Some(parsed);
            }
        }
    }
    (created.or(fallback), completed.or(fallback))
}

fn command_line_from_message(message: &SessionMessage) -> Option<&str> {
    let input = message.tool_input.as_ref()?;
    input
        .get("CommandLine")
        .or_else(|| input.get("command"))
        .and_then(Value::as_str)
}

fn command_mentions_opencode(command_line: &str) -> bool {
    command_line.to_ascii_lowercase().contains("opencode")
}

fn non_empty(value: &str) -> Option<String> {
    (!value.trim().is_empty()).then(|| value.to_owned())
}

fn parse_timestamp_ms(value: &str) -> Option<i64> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if let Ok(parsed) = DateTime::parse_from_rfc3339(value) {
        return Some(parsed.timestamp_millis());
    }
    if let Ok(parsed) = DateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S%.f%:z") {
        return Some(parsed.timestamp_millis());
    }
    if let Ok(parsed) = DateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S%.f%z") {
        return Some(parsed.timestamp_millis());
    }
    if let Ok(number) = value.parse::<i64>() {
        return Some(if number.abs() >= 10_000_000_000 {
            number
        } else {
            number.saturating_mul(1000)
        });
    }
    None
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) = (
                (bytes[index + 1] as char).to_digit(16),
                (bytes[index + 2] as char).to_digit(16),
            )
        {
            decoded.push(((high << 4) | low) as u8);
            index += 3;
            continue;
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn decode_file_uri(uri: &str) -> String {
    let uri = uri.trim();
    let stripped = if let Some(rest) = uri.strip_prefix("file://localhost/") {
        format!("/{rest}")
    } else if let Some(rest) = uri.strip_prefix("file://") {
        rest.to_owned()
    } else {
        uri.to_owned()
    };
    percent_decode(&stripped)
}

fn parse_workspace_uri(workspace_uris: &str) -> Option<PathBuf> {
    let workspace_uris = workspace_uris.trim();
    if workspace_uris.is_empty() {
        return None;
    }
    let uris = serde_json::from_str::<Vec<String>>(workspace_uris).ok()?;
    let first = uris.into_iter().find(|uri| !uri.trim().is_empty())?;
    let decoded = decode_file_uri(&first);
    (!decoded.trim().is_empty()).then(|| PathBuf::from(decoded))
}

fn extract_user_request(content: &str) -> String {
    const START: &str = "<USER_REQUEST>";
    const END: &str = "</USER_REQUEST>";
    if let Some(start) = content.find(START) {
        let rest = &content[start + START.len()..];
        if let Some(end) = rest.find(END) {
            return rest[..end].trim().to_owned();
        }
    }
    content.to_owned()
}

fn parse_media(value: Option<&Value>) -> Vec<SessionAttachment> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let uri = item.get("uri").and_then(Value::as_str)?.trim();
            if uri.is_empty() {
                return None;
            }
            let path = PathBuf::from(decode_file_uri(uri));
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| "attachment".to_owned());
            Some(SessionAttachment {
                name,
                mime_type: item
                    .get("mime_type")
                    .and_then(Value::as_str)
                    .filter(|mime| !mime.trim().is_empty())
                    .map(str::to_owned),
                embedded_fallback: None,
                source: AttachmentSource::LocalPath(path),
            })
        })
        .collect()
}

fn message_timestamp(record: &Value) -> (String, Option<i64>) {
    let value = record
        .get("timestamp")
        .or_else(|| record.get("created_at"))
        .or_else(|| record.get("time"));
    if let Some(text) = value.and_then(Value::as_str) {
        return (text.to_owned(), parse_timestamp_ms(text));
    }
    if let Some(number) = value.and_then(Value::as_i64) {
        let millis = if number.abs() >= 10_000_000_000 {
            number
        } else {
            number.saturating_mul(1000)
        };
        let timestamp = DateTime::<Utc>::from_timestamp_millis(millis)
            .map(|time| time.to_rfc3339())
            .unwrap_or_else(|| Utc::now().to_rfc3339());
        return (timestamp, Some(millis));
    }
    (Utc::now().to_rfc3339(), None)
}

fn model_name(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(model)) if !model.is_empty() => Some(model.clone()),
        Some(Value::Object(model)) => model
            .get("model")
            .or_else(|| model.get("id"))
            .or_else(|| model.get("name"))
            .and_then(Value::as_str)
            .filter(|model| !model.is_empty())
            .map(str::to_owned),
        _ => None,
    }
}

fn token_usage(record: &Value) -> Option<TokenUsage> {
    let output_tokens = record.get("output_tokens").and_then(Value::as_u64);
    let cache_read_tokens = record.get("cache_read_tokens").and_then(Value::as_u64);
    let cache_write_tokens = record.get("cache_write_tokens").and_then(Value::as_u64);
    // Antigravity reports uncached input separately from cache reads/writes.
    let input_tokens = record
        .get("input_tokens")
        .and_then(Value::as_u64)
        .map(|input| {
            input
                .saturating_add(cache_read_tokens.unwrap_or(0))
                .saturating_add(cache_write_tokens.unwrap_or(0))
        })
        .or_else(|| cache_read_tokens.filter(|cache| *cache > 0));
    if input_tokens.is_none()
        && output_tokens.is_none()
        && cache_read_tokens.is_none()
        && cache_write_tokens.is_none()
    {
        return None;
    }
    let total_tokens = record
        .get("total_tokens")
        .and_then(Value::as_u64)
        .or_else(|| {
            input_tokens
                .zip(output_tokens)
                .and_then(|(input, output)| input.checked_add(output))
        });
    Some(TokenUsage {
        input_tokens,
        output_tokens,
        total_tokens,
        cache_read_tokens,
    })
}

fn parse_stringified_value(value: &Value) -> Value {
    let Value::String(text) = value else {
        return value.clone();
    };
    serde_json::from_str::<Value>(text).unwrap_or_else(|_| value.clone())
}

fn parse_tool_args(value: Option<&Value>) -> Map<String, Value> {
    let parsed_object = match value {
        Some(Value::Object(map)) => Some(map.clone()),
        Some(Value::String(text)) => serde_json::from_str::<Map<String, Value>>(text).ok(),
        _ => None,
    };
    if let Some(map) = parsed_object {
        return map
            .into_iter()
            .map(|(key, value)| (key, parse_stringified_value(&value)))
            .collect();
    }
    match value {
        Some(Value::String(text)) if !text.trim().is_empty() => Map::from_iter([(
            "value".to_owned(),
            parse_stringified_value(&Value::String(text.clone())),
        )]),
        Some(value) if !value.is_null() => {
            Map::from_iter([("value".to_owned(), parse_stringified_value(value))])
        }
        _ => Map::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone as _;
    use rusqlite::params;
    use serde_json::json;
    use tempfile::tempdir;

    fn create_summary_db(root: &Path) {
        let connection = Connection::open(root.join("conversation_summaries.db")).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE conversation_summaries (\
                    conversation_id TEXT PRIMARY KEY,\
                    title TEXT,\
                    preview TEXT,\
                    step_count INTEGER,\
                    last_modified_time TEXT,\
                    workspace_uris TEXT,\
                    parent_conversation_id TEXT,\
                    agent_name TEXT,\
                    last_user_input_time TEXT\
                );",
            )
            .unwrap();
    }

    fn insert_summary(
        root: &Path,
        id: &str,
        title: &str,
        preview: &str,
        step_count: i64,
        last_modified_time: &str,
        workspace_uris: &str,
        parent_conversation_id: &str,
        agent_name: &str,
        last_user_input_time: &str,
    ) {
        let connection = Connection::open(root.join("conversation_summaries.db")).unwrap();
        connection
            .execute(
                "INSERT INTO conversation_summaries (\
                    conversation_id, title, preview, step_count, last_modified_time, \
                    workspace_uris, parent_conversation_id, agent_name, last_user_input_time\
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    id,
                    title,
                    preview,
                    step_count,
                    last_modified_time,
                    workspace_uris,
                    parent_conversation_id,
                    agent_name,
                    last_user_input_time
                ],
            )
            .unwrap();
    }

    fn write_transcript(root: &Path, id: &str, name: &str, lines: &[Value]) -> PathBuf {
        let path = root
            .join("brain")
            .join(id)
            .join(".system_generated")
            .join("logs")
            .join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let source = lines
            .iter()
            .map(|line| format!("{line}\n"))
            .collect::<String>();
        fs::write(&path, source).unwrap();
        path
    }

    #[test]
    fn availability_checks_database_or_brain_directory() {
        let temp = tempdir().unwrap();
        let provider = AntigravityProvider::with_root_dir(temp.path().to_path_buf());
        assert!(!provider.is_available());
        fs::create_dir_all(temp.path().join("brain")).unwrap();
        assert!(provider.is_available());
        let no_brain = tempdir().unwrap();
        let provider = AntigravityProvider::with_root_dir(no_brain.path().to_path_buf());
        assert!(!provider.is_available());
        fs::write(no_brain.path().join("conversation_summaries.db"), "").unwrap();
        assert!(provider.is_available());
    }

    #[test]
    fn missing_database_lists_no_sessions() {
        let temp = tempdir().unwrap();
        let provider = AntigravityProvider::with_root_dir(temp.path().to_path_buf());
        assert!(provider.sessions().unwrap().is_empty());
        assert!(provider.session_detail("missing").unwrap().is_none());
    }

    #[test]
    fn lists_sessions_with_metadata_fallbacks_and_sorting() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        create_summary_db(root);
        let workspace = r#"["file:///Users/foo/My%20Project"]"#;
        let full_path = write_transcript(
            root,
            "conv-main",
            "transcript_full.jsonl",
            &[json!({"type": "SYSTEM_MESSAGE", "content": "ignored"})],
        );
        let fallback_path = write_transcript(
            root,
            "conv-fallback",
            "transcript.jsonl",
            &[json!({"type": "CHECKPOINT"})],
        );
        insert_summary(
            root,
            "conv-main",
            "Fix the bug",
            "preview text",
            4,
            "2026-12-16 04:37:05.141827+00:00",
            workspace,
            "",
            "planner",
            "2026-12-16 04:00:00.000000+00:00",
        );
        insert_summary(
            root,
            "conv-fallback",
            "",
            "Preview title",
            2,
            "2026-12-16T05:00:00Z",
            workspace,
            "conv-main",
            "worker",
            "",
        );
        insert_summary(
            root,
            "conv-agent",
            "",
            "",
            1,
            "2026-12-16T03:00:00+00:00",
            "",
            "",
            "researcher",
            "2026-12-16T02:00:00Z",
        );
        insert_summary(
            root,
            "conv-project",
            "",
            "",
            1,
            "2026-12-16T01:00:00Z",
            r#"["file:///tmp/Project%20Name"]"#,
            "",
            "",
            "",
        );
        insert_summary(root, "conv-skipped", "", "", 0, "", "", "", "", "");
        insert_summary(
            root,
            "conv-null-fields",
            "Null fields",
            "",
            0,
            "2026-12-16T00:00:00Z",
            "",
            "",
            "",
            "",
        );

        let provider = AntigravityProvider::with_root_dir(root.to_path_buf());
        let sessions = provider.sessions().unwrap();
        let ids = sessions
            .iter()
            .map(|session| session.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            ids,
            vec![
                "conv-fallback",
                "conv-main",
                "conv-agent",
                "conv-project",
                "conv-null-fields"
            ]
        );

        let main = &sessions[1];
        assert_eq!(main.app_type, AppType::Antigravity);
        assert_eq!(main.file_name, "Fix the bug");
        assert_eq!(main.first_message, "Fix the bug");
        assert_eq!(main.last_message, "preview text");
        assert_eq!(main.file_path, full_path);
        assert_eq!(main.message_count, 4);
        assert_eq!(main.kind, SessionKind::Main);
        assert_eq!(main.parent_session_id, None);
        assert_eq!(main.agent_type.as_deref(), Some("planner"));
        assert_eq!(
            main.directory.as_deref(),
            Some(Path::new("/Users/foo/My Project"))
        );
        assert_eq!(
            main.created_at,
            Utc.with_ymd_and_hms(2026, 12, 16, 4, 0, 0)
                .unwrap()
                .timestamp_millis()
        );
        assert_eq!(
            main.updated_at,
            Utc.with_ymd_and_hms(2026, 12, 16, 4, 37, 5)
                .unwrap()
                .timestamp_millis()
                + 141
        );

        let child = &sessions[0];
        assert_eq!(child.first_message, "Preview title");
        assert_eq!(child.file_path, fallback_path);
        assert_eq!(child.kind, SessionKind::Subagent);
        assert_eq!(child.parent_session_id.as_deref(), Some("conv-main"));
        assert_eq!(child.agent_type.as_deref(), Some("worker"));
        assert_eq!(
            child.created_at,
            Utc.with_ymd_and_hms(2026, 12, 16, 5, 0, 0)
                .unwrap()
                .timestamp_millis()
        );

        assert_eq!(sessions[2].first_message, "researcher");
        assert_eq!(sessions[2].agent_type.as_deref(), Some("researcher"));
        assert_eq!(
            sessions[2].file_path,
            provider.preferred_transcript_path("conv-agent")
        );
        assert_eq!(sessions[3].first_message, "Project Name");
        assert_eq!(
            sessions[3].directory.as_deref(),
            Some(Path::new("/tmp/Project Name"))
        );
    }

    #[test]
    fn title_falls_back_to_conversation_id_when_all_other_fields_are_empty() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        create_summary_db(root);
        insert_summary(
            root,
            "conv-id-only",
            "",
            "",
            1,
            "2026-12-16T00:00:00Z",
            "",
            "",
            "",
            "",
        );
        let provider = AntigravityProvider::with_root_dir(root.to_path_buf());
        let sessions = provider.sessions().unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].first_message, "conv-id-only");
        assert_eq!(sessions[0].file_name, "conv-id-only");
    }

    #[test]
    fn parses_transcript_messages_tools_usage_attachments_and_errors() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        create_summary_db(root);
        insert_summary(
            root,
            "conv-detail",
            "Detail session",
            "",
            3,
            "2026-12-16 05:00:00+00:00",
            r#"["file:///Users/foo/demo"]"#,
            "",
            "planner",
            "2026-12-16 01:00:00+00:00",
        );
        let transcript_path = write_transcript(
            root,
            "conv-detail",
            "transcript_full.jsonl",
            &[
                json!({
                    "type": "USER_INPUT",
                    "content": "<USER_REQUEST>Fix the build</USER_REQUEST>",
                    "timestamp": "2026-12-16T04:00:00Z",
                    "media": [
                        {"mime_type": "image/png", "uri": "file:///Users/foo/Screen%20Shot.png"}
                    ]
                }),
                json!({
                    "type": "USER_INPUT",
                    "content": "plain content",
                    "timestamp": "2026-12-16T04:00:00.500Z"
                }),
                json!({
                    "type": "PLANNER_RESPONSE",
                    "content": "Let me check",
                    "thinking": "Thinking about it",
                    "model": "gemini-3-pro",
                    "input_tokens": 100,
                    "output_tokens": 20,
                    "cache_read_tokens": 50,
                    "timestamp": "2026-12-16T04:00:01Z",
                    "tool_calls": [
                        {
                            "name": "read_file",
                            "args": {
                                "path": "\"/tmp/a b\"",
                                "line": "12",
                                "flag": "true",
                                "normal": "plain"
                            }
                        },
                        {"name": "run_command", "args": {"command": "ls"}}
                    ]
                }),
                json!({
                    "type": "GENERIC",
                    "content": "file body",
                    "exit_code": 0,
                    "timestamp": "2026-12-16T04:00:02Z"
                }),
                json!({
                    "type": "GENERIC",
                    "content": "second output",
                    "timestamp": "2026-12-16T04:00:02.500Z"
                }),
                json!({
                    "type": "PLANNER_RESPONSE",
                    "content": "",
                    "thinking": "",
                    "model": "gemini-3-pro",
                    "input_tokens": 10,
                    "output_tokens": 5,
                    "cache_read_tokens": 1,
                    "timestamp": "2026-12-16T04:00:03Z",
                    "tool_calls": [{"name": "write_file", "args": {"path": "/tmp/out"}}]
                }),
                json!({
                    "type": "GENERIC",
                    "content": "command output",
                    "error": "command failed",
                    "exit_code": 2,
                    "timestamp": "2026-12-16T04:00:04Z"
                }),
                json!({
                    "type": "PLANNER_RESPONSE",
                    "content": "Done",
                    "thinking": "",
                    "model": "gemini-3-pro",
                    "input_tokens": 5,
                    "output_tokens": 2,
                    "cache_read_tokens": 0,
                    "timestamp": "2026-12-16T04:00:05Z",
                    "tool_calls": []
                }),
                json!({
                    "type": "ERROR_MESSAGE",
                    "error": "Something broke",
                    "timestamp": "2026-12-16T04:00:06Z"
                }),
                json!({"type": "SYSTEM_MESSAGE", "content": "hidden"}),
                json!({"type": "CHECKPOINT", "content": "hidden"}),
            ],
        );

        let provider = AntigravityProvider::with_root_dir(root.to_path_buf());
        let listed = provider.sessions().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].message_count, 3);

        let detail = provider.session_detail("conv-detail").unwrap().unwrap();
        assert_eq!(detail.session.file_path, transcript_path);
        assert_eq!(detail.session.message_count, 11);
        assert_eq!(
            detail.session.created_at,
            Utc.with_ymd_and_hms(2026, 12, 16, 4, 0, 0)
                .unwrap()
                .timestamp_millis()
        );
        assert_eq!(
            detail.session.updated_at,
            Utc.with_ymd_and_hms(2026, 12, 16, 5, 0, 0)
                .unwrap()
                .timestamp_millis()
        );
        assert_eq!(detail.messages.len(), 11);

        let user = &detail.messages[0];
        assert_eq!(user.message_type, MessageType::User);
        assert_eq!(user.content.as_deref(), Some("Fix the build"));
        assert_eq!(user.attachments.len(), 1);
        assert_eq!(user.attachments[0].name, "Screen Shot.png");
        assert_eq!(user.attachments[0].mime_type.as_deref(), Some("image/png"));
        assert_eq!(
            user.attachments[0].source,
            AttachmentSource::LocalPath(PathBuf::from("/Users/foo/Screen Shot.png"))
        );
        assert_eq!(detail.messages[1].content.as_deref(), Some("plain content"));

        let assistant = &detail.messages[2];
        assert_eq!(assistant.message_type, MessageType::Assistant);
        assert_eq!(assistant.content.as_deref(), Some("Let me check"));
        assert_eq!(
            assistant.reasoning_content.as_deref(),
            Some("Thinking about it")
        );
        assert_eq!(assistant.model.as_deref(), Some("gemini-3-pro"));
        let usage = assistant.usage.as_ref().unwrap();
        assert_eq!(usage.input_tokens, Some(150));
        assert_eq!(usage.output_tokens, Some(20));
        assert_eq!(usage.total_tokens, Some(170));
        assert_eq!(usage.cache_read_tokens, Some(50));
        assert_eq!(usage.cache_hit_rate(), Some(50.0 / 150.0 * 100.0));

        let tool_use = &detail.messages[3];
        assert_eq!(tool_use.message_type, MessageType::ToolUse);
        assert_eq!(tool_use.call_id.as_deref(), Some("step-0-tc-0"));
        assert_eq!(tool_use.tool_name.as_deref(), Some("read_file"));
        assert!(tool_use.usage.is_none());
        let input = tool_use.tool_input.as_ref().unwrap();
        assert_eq!(input["path"], json!("/tmp/a b"));
        assert_eq!(input["line"], json!(12));
        assert_eq!(input["flag"], json!(true));
        assert_eq!(input["normal"], json!("plain"));
        let second_tool_use = &detail.messages[4];
        assert_eq!(second_tool_use.call_id.as_deref(), Some("step-0-tc-1"));
        assert_eq!(second_tool_use.tool_name.as_deref(), Some("run_command"));
        assert_eq!(
            second_tool_use.tool_input.as_ref().unwrap()["command"],
            json!("ls")
        );

        let tool_result = &detail.messages[5];
        assert_eq!(tool_result.message_type, MessageType::ToolResult);
        assert_eq!(tool_result.call_id.as_deref(), Some("step-0-tc-0"));
        assert_eq!(tool_result.tool_name.as_deref(), Some("read_file"));
        let output = tool_result.tool_output.as_ref().unwrap();
        assert_eq!(output.output.as_deref(), Some("file body"));
        assert_eq!(output.preview, None);
        assert!(!output.truncated);
        assert_eq!(output.extra["exit_code"], json!(0));
        assert_eq!(tool_result.metadata["exit_code"], json!(0));

        let second_tool_result = &detail.messages[6];
        assert_eq!(second_tool_result.message_type, MessageType::ToolResult);
        assert_eq!(second_tool_result.call_id.as_deref(), Some("step-0-tc-1"));
        assert_eq!(second_tool_result.tool_name.as_deref(), Some("run_command"));
        assert_eq!(
            second_tool_result
                .tool_output
                .as_ref()
                .unwrap()
                .output
                .as_deref(),
            Some("second output")
        );

        let tool_only_step = &detail.messages[7];
        assert_eq!(tool_only_step.message_type, MessageType::ToolUse);
        assert_eq!(tool_only_step.call_id.as_deref(), Some("step-1-tc-0"));
        assert_eq!(tool_only_step.tool_name.as_deref(), Some("write_file"));
        let usage = tool_only_step.usage.as_ref().unwrap();
        assert_eq!(usage.input_tokens, Some(11));
        assert_eq!(usage.output_tokens, Some(5));
        assert_eq!(usage.total_tokens, Some(16));
        assert_eq!(usage.cache_read_tokens, Some(1));

        let failed_result = &detail.messages[8];
        assert_eq!(failed_result.message_type, MessageType::ToolResult);
        assert_eq!(failed_result.call_id.as_deref(), Some("step-1-tc-0"));
        assert_eq!(failed_result.tool_name.as_deref(), Some("write_file"));
        let output = failed_result.tool_output.as_ref().unwrap();
        assert_eq!(output.output.as_deref(), Some("command output"));
        assert_eq!(output.extra["exit_code"], json!(2));
        assert_eq!(output.extra["error"], json!("command failed"));
        assert_eq!(failed_result.metadata["error"], json!("command failed"));

        let final_assistant = &detail.messages[9];
        assert_eq!(final_assistant.message_type, MessageType::Assistant);
        assert_eq!(final_assistant.content.as_deref(), Some("Done"));
        assert_eq!(
            final_assistant.usage.as_ref().unwrap().total_tokens,
            Some(7)
        );

        let error = &detail.messages[10];
        assert_eq!(error.message_type, MessageType::System);
        assert_eq!(error.content.as_deref(), Some("Something broke"));

        let from_summary = provider
            .session_detail_from_summary(&listed[0])
            .unwrap()
            .unwrap();
        assert_eq!(from_summary.messages, detail.messages);
        assert_eq!(from_summary.session.message_count, 11);
        assert_eq!(from_summary.session.created_at, detail.session.created_at);
    }

    #[test]
    fn detail_falls_back_to_transcript_jsonl_and_handles_missing_transcripts() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        create_summary_db(root);
        insert_summary(
            root,
            "conv-fallback",
            "Fallback transcript",
            "",
            1,
            "2026-12-16T05:00:00Z",
            "",
            "",
            "",
            "",
        );
        write_transcript(
            root,
            "conv-fallback",
            "transcript.jsonl",
            &[
                json!({
                    "type": "USER_INPUT",
                    "content": "fallback prompt",
                    "timestamp": "2026-12-16 04:37:05.141827+00:00"
                }),
                json!({
                    "type": "PLANNER_RESPONSE",
                    "content": "fallback response",
                    "tool_calls": []
                }),
            ],
        );
        insert_summary(
            root,
            "conv-no-transcript",
            "No transcript",
            "",
            2,
            "2026-12-16T05:00:00Z",
            "",
            "",
            "",
            "",
        );

        let provider = AntigravityProvider::with_root_dir(root.to_path_buf());
        let detail = provider.session_detail("conv-fallback").unwrap().unwrap();
        assert_eq!(detail.messages.len(), 2);
        assert_eq!(
            detail.messages[0].content.as_deref(),
            Some("fallback prompt")
        );
        assert_eq!(
            detail.session.created_at,
            DateTime::parse_from_rfc3339("2026-12-16T04:37:05.141827Z")
                .unwrap()
                .timestamp_millis()
        );

        let missing = provider
            .session_detail("conv-no-transcript")
            .unwrap()
            .unwrap();
        assert!(missing.messages.is_empty());
        assert_eq!(missing.session.message_count, 0);
        assert_eq!(missing.session.first_message, "No transcript");
        assert!(provider.session_detail("does-not-exist").unwrap().is_none());
    }

    #[test]
    fn planner_response_with_thinking_and_tools_attaches_to_first_tool_use() {
        let source = [json!({
            "type": "PLANNER_RESPONSE",
            "content": "",
            "thinking": "Considering the next tool call",
            "model": "gemini-3-pro",
            "input_tokens": 40,
            "output_tokens": 8,
            "cache_read_tokens": 4,
            "timestamp": "2026-12-16T04:00:01Z",
            "tool_calls": [
                {"name": "read_file", "args": {"path": "/tmp/a"}},
                {"name": "run_command", "args": {"command": "ls"}}
            ]
        })
        .to_string()]
        .join("\n");

        let (messages, _) = AntigravityProvider::parse_transcript(&source);
        assert_eq!(messages.len(), 2);
        assert!(
            messages
                .iter()
                .all(|message| message.message_type != MessageType::Assistant)
        );

        let first_tool_use = &messages[0];
        assert_eq!(first_tool_use.message_type, MessageType::ToolUse);
        assert_eq!(first_tool_use.tool_name.as_deref(), Some("read_file"));
        assert_eq!(
            first_tool_use.reasoning_content.as_deref(),
            Some("Considering the next tool call")
        );
        let usage = first_tool_use.usage.as_ref().unwrap();
        assert_eq!(usage.input_tokens, Some(44));
        assert_eq!(usage.output_tokens, Some(8));
        assert_eq!(usage.total_tokens, Some(52));
        assert_eq!(usage.cache_read_tokens, Some(4));

        let second_tool_use = &messages[1];
        assert_eq!(second_tool_use.message_type, MessageType::ToolUse);
        assert_eq!(second_tool_use.tool_name.as_deref(), Some("run_command"));
        assert!(second_tool_use.reasoning_content.is_none());
        assert!(second_tool_use.usage.is_none());
    }

    #[test]
    fn parses_both_supported_timestamp_formats() {
        let utc = Utc.with_ymd_and_hms(2026, 12, 16, 4, 37, 5).unwrap();
        assert_eq!(
            parse_timestamp_ms("2026-12-16 04:37:05.141827+00:00"),
            Some(utc.timestamp_millis() + 141)
        );
        assert_eq!(
            parse_timestamp_ms("2026-12-16T04:37:05.141827Z"),
            Some(utc.timestamp_millis() + 141)
        );
        assert_eq!(parse_timestamp_ms(""), None);
        assert_eq!(parse_timestamp_ms("not a timestamp"), None);
    }

    fn create_linked_opencode_db(path: &Path, initial_timestamp: i64) -> i64 {
        let connection = Connection::open(path).unwrap();
        connection
            .execute_batch(
                r#"
            CREATE TABLE session_v2 (id TEXT PRIMARY KEY, directory TEXT, title TEXT, time_created INTEGER, time_updated INTEGER, time_archived INTEGER, parent_id TEXT);
            CREATE TABLE session_message (id TEXT, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, data TEXT);
            INSERT INTO session_v2 VALUES
                ('ses_explicit', '/tmp/project', 'Explicit session', 1000, 1001, NULL, NULL),
                ('ses_wrong_dir', '/tmp/other', 'Wrong dir', 1000000, 1000001, NULL, NULL),
                ('ses_late', '/tmp/project', 'Prompt matched', 1003000, 1003001, NULL, NULL),
                ('ses_early', '/tmp/project', 'No prompt match', 1002000, 1002001, NULL, NULL);
            INSERT INTO session_message VALUES
                ('m-explicit', 'ses_explicit', 'user', 1, 1000, '{"text":"ignored prompt"}'),
                ('m-wrong', 'ses_wrong_dir', 'user', 1, 1000000, '{"text":"Refactor parser cleanly"}'),
                ('m-late', 'ses_late', 'user', 1, 1003000, '{"text":"Refactor parser cleanly"}'),
                ('m-early', 'ses_early', 'user', 1, 1002000, '{"text":"different request"}');
            "#,
            )
            .unwrap();
        // Align the candidate timestamps with the transcript's tool timestamp.
        connection
            .execute(
                "UPDATE session_v2 SET time_created = time_created + ?1 - 1000000, \
                 time_updated = time_updated + ?1 - 1000000 \
                 WHERE id IN ('ses_wrong_dir', 'ses_late', 'ses_early')",
                params![initial_timestamp],
            )
            .unwrap();
        initial_timestamp
    }

    #[test]
    fn links_opencode_run_command_tool_uses_to_opencode_sessions() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        create_summary_db(root);
        insert_summary(
            root,
            "conv-linked",
            "Linked session",
            "",
            3,
            "2026-12-16T05:00:00Z",
            r#"["file:///tmp/project"]"#,
            "",
            "planner",
            "2026-12-16 04:00:00+00:00",
        );
        let prompt_timestamp = "2026-12-16T04:10:00Z";
        let prompt_ms = parse_timestamp_ms(prompt_timestamp).unwrap();
        let opencode_db = root.join("opencode.db");
        create_linked_opencode_db(&opencode_db, prompt_ms);
        write_transcript(
            root,
            "conv-linked",
            "transcript_full.jsonl",
            &[
                json!({
                    "type": "PLANNER_RESPONSE",
                    "content": "",
                    "timestamp": "2026-12-16T04:00:01Z",
                    "tool_calls": [{
                        "name": "run_command",
                        "args": {"CommandLine": "opencode run -s ses_explicit \"ignored prompt\""}
                    }]
                }),
                json!({
                    "type": "PLANNER_RESPONSE",
                    "content": "",
                    "timestamp": prompt_timestamp,
                    "tool_calls": [{
                        "name": "run_command",
                        "args": {"CommandLine": "opencode run --model gpt-5 \"Refactor parser\""}
                    }]
                }),
                json!({
                    "type": "PLANNER_RESPONSE",
                    "content": "",
                    "timestamp": "2026-12-16T04:20:00Z",
                    "tool_calls": [{
                        "name": "run_command",
                        "args": {"CommandLine": "opencode --help"}
                    }]
                }),
            ],
        );
        let provider = AntigravityProvider::with_root_dir(root.to_path_buf())
            .with_opencode_db_path(Some(opencode_db));
        let detail = provider.session_detail("conv-linked").unwrap().unwrap();
        assert_eq!(detail.messages.len(), 3);

        let explicit = detail.messages[0].linked_session.as_ref().unwrap();
        assert_eq!(explicit.app_type, AppType::OpenCode);
        assert_eq!(explicit.session_id, "ses_explicit");
        assert_eq!(explicit.title, "Explicit session");
        assert_eq!(explicit.message_count, Some(1));

        let matched = detail.messages[1].linked_session.as_ref().unwrap();
        assert_eq!(matched.session_id, "ses_late");
        assert_eq!(matched.title, "Prompt matched");
        assert_eq!(matched.message_count, Some(1));

        assert!(detail.messages[2].linked_session.is_none());

        let from_summary = provider
            .session_detail_from_summary(&provider.sessions().unwrap()[0])
            .unwrap()
            .unwrap();
        assert_eq!(
            from_summary.messages[0].linked_session,
            detail.messages[0].linked_session
        );
    }

    #[test]
    fn opcode_link_is_skipped_when_opencode_database_is_missing() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        create_summary_db(root);
        insert_summary(
            root,
            "conv-missing-db",
            "Missing DB",
            "",
            1,
            "2026-12-16T05:00:00Z",
            r#"["file:///tmp/project"]"#,
            "",
            "planner",
            "2026-12-16T04:00:00+00:00",
        );
        write_transcript(
            root,
            "conv-missing-db",
            "transcript_full.jsonl",
            &[json!({
                "type": "PLANNER_RESPONSE",
                "content": "",
                "timestamp": "2026-12-16T04:00:01Z",
                "tool_calls": [{
                    "name": "run_command",
                    "args": {"CommandLine": "opencode run \"hello\""}
                }]
            })],
        );
        let provider = AntigravityProvider::with_root_dir(root.to_path_buf())
            .with_opencode_db_path(Some(root.join("missing-opencode.db")));
        let detail = provider.session_detail("conv-missing-db").unwrap().unwrap();
        assert_eq!(detail.messages.len(), 1);
        assert!(detail.messages[0].linked_session.is_none());
    }
    fn write_pi_session(dir: &Path, id: &str, timestamp: &str, cwd: &str, prompt: &str) {
        let path = dir.join(format!("--tmp-project--/2026-12-16T04-00-00_{id}.jsonl"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let records = [
            json!({
                "type": "session",
                "id": id,
                "timestamp": timestamp,
                "cwd": cwd
            }),
            json!({
                "type": "message",
                "id": "u1",
                "parentId": null,
                "timestamp": timestamp,
                "message": {"role": "user", "content": prompt}
            }),
            json!({
                "type": "message",
                "id": "a1",
                "parentId": "u1",
                "timestamp": timestamp,
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "answer"}]
                }
            }),
        ];
        fs::write(
            path,
            records
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
    }

    #[test]
    fn links_pi_run_command_tool_uses_to_pi_sessions() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        create_summary_db(root);
        insert_summary(
            root,
            "conv-linked",
            "Linked session",
            "",
            4,
            "2026-12-16T05:00:00Z",
            r#"["file:///tmp/project"]"#,
            "",
            "planner",
            "2026-12-16 04:00:00+00:00",
        );
        let pi_sessions = root.join("pi-sessions");
        write_pi_session(
            &pi_sessions,
            "pi-explicit",
            "2026-12-16T03:00:00.000Z",
            "/tmp/project",
            "explicit prompt from args",
        );
        write_pi_session(
            &pi_sessions,
            "pi-prompt-match",
            "2026-12-16T04:10:01.000Z",
            "/tmp/project",
            "Implement the feature cleanly",
        );
        write_transcript(
            root,
            "conv-linked",
            "transcript_full.jsonl",
            &[
                json!({
                    "type": "PLANNER_RESPONSE",
                    "content": "",
                    "timestamp": "2026-12-16T04:00:01Z",
                    "tool_calls": [{
                        "name": "run_command",
                        "args": {"CommandLine": "pi --session pi-explicit"}
                    }]
                }),
                json!({
                    "type": "PLANNER_RESPONSE",
                    "content": "",
                    "timestamp": "2026-12-16T04:10:00Z",
                    "tool_calls": [{
                        "name": "run_command",
                        "args": {"CommandLine": "source ~/.zshrc 2>/dev/null || true\npi -p @/path/to/spec.md \"Implement the feature\""}
                    }]
                }),
                json!({
                    "type": "PLANNER_RESPONSE",
                    "content": "",
                    "timestamp": "2026-12-16T04:10:00Z",
                    "tool_calls": [{
                        "name": "run_command",
                        "args": {"CommandLine": "pi -p --no-session \"Implement the feature cleanly\""}
                    }]
                }),
                json!({
                    "type": "PLANNER_RESPONSE",
                    "content": "",
                    "timestamp": "2026-12-16T04:20:00Z",
                    "tool_calls": [{
                        "name": "run_command",
                        "args": {"CommandLine": "pi --help"}
                    }]
                }),
            ],
        );
        let provider = AntigravityProvider::with_root_dir(root.to_path_buf())
            .with_opencode_db_path(None)
            .with_pi_sessions_dir(Some(pi_sessions));
        let detail = provider.session_detail("conv-linked").unwrap().unwrap();
        assert_eq!(detail.messages.len(), 4);

        let explicit = detail.messages[0].linked_session.as_ref().unwrap();
        assert_eq!(explicit.app_type, AppType::Pi);
        assert_eq!(explicit.session_id, "pi-explicit");
        assert_eq!(explicit.title, "explicit prompt from args");
        assert_eq!(explicit.message_count, Some(2));

        let matched = detail.messages[1].linked_session.as_ref().unwrap();
        assert_eq!(matched.app_type, AppType::Pi);
        assert_eq!(matched.session_id, "pi-prompt-match");
        assert_eq!(matched.title, "Implement the feature cleanly");
        assert_eq!(matched.message_count, Some(2));

        assert!(detail.messages[2].linked_session.is_none());
        assert!(detail.messages[3].linked_session.is_none());

        let from_summary = provider
            .session_detail_from_summary(&provider.sessions().unwrap()[0])
            .unwrap()
            .unwrap();
        assert_eq!(from_summary.messages.len(), detail.messages.len());
        for (from_summary_message, detail_message) in
            from_summary.messages.iter().zip(&detail.messages)
        {
            assert_eq!(
                from_summary_message.linked_session,
                detail_message.linked_session
            );
        }
    }

    #[test]
    fn links_delayed_pi_run_using_tool_result_execution_times() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        create_summary_db(root);
        insert_summary(
            root,
            "conv-delayed-pi",
            "Delayed Pi",
            "",
            2,
            "2026-12-16T05:00:00Z",
            r#"["file:///tmp/project"]"#,
            "",
            "planner",
            "2026-12-16 04:00:00+00:00",
        );
        let pi_sessions = root.join("pi-sessions");
        write_pi_session(
            &pi_sessions,
            "pi-delayed",
            "2026-12-16T04:13:01.000Z",
            "/tmp/project",
            "Approve delayed feature",
        );
        write_transcript(
            root,
            "conv-delayed-pi",
            "transcript_full.jsonl",
            &[
                json!({
                    "type": "PLANNER_RESPONSE",
                    "content": "",
                    "timestamp": "2026-12-16T04:10:00Z",
                    "tool_calls": [{
                        "name": "run_command",
                        "args": {"CommandLine": "pi -p \"Approve delayed feature\""}
                    }]
                }),
                json!({
                    "type": "GENERIC",
                    "content": "Command output\nCreated At: 2026-12-16T04:13:00Z\nCompleted At: 2026-12-16T04:13:02Z",
                    "timestamp": "2026-12-16T04:10:02Z"
                }),
            ],
        );
        let provider = AntigravityProvider::with_root_dir(root.to_path_buf())
            .with_opencode_db_path(None)
            .with_pi_sessions_dir(Some(pi_sessions));
        let detail = provider.session_detail("conv-delayed-pi").unwrap().unwrap();
        let tool = detail
            .messages
            .iter()
            .find(|message| message.message_type == MessageType::ToolUse)
            .unwrap();
        assert_eq!(tool.tool_name.as_deref(), Some("run_command"));
        let linked = tool.linked_session.as_ref().unwrap();
        assert_eq!(linked.app_type, AppType::Pi);
        assert_eq!(linked.session_id, "pi-delayed");
    }

    #[test]
    fn pi_link_is_skipped_when_pi_sessions_dir_is_missing() {
        let temp = tempdir().unwrap();
        let root = temp.path();
        create_summary_db(root);
        insert_summary(
            root,
            "conv-missing-pi",
            "Missing Pi sessions",
            "",
            1,
            "2026-12-16T05:00:00Z",
            r#"["file:///tmp/project"]"#,
            "",
            "planner",
            "2026-12-16 04:00:00+00:00",
        );
        write_transcript(
            root,
            "conv-missing-pi",
            "transcript_full.jsonl",
            &[json!({
                "type": "PLANNER_RESPONSE",
                "content": "",
                "timestamp": "2026-12-16T04:00:01Z",
                "tool_calls": [{
                    "name": "run_command",
                    "args": {"CommandLine": "pi -p \"hello\""}
                }]
            })],
        );
        let provider = AntigravityProvider::with_root_dir(root.to_path_buf())
            .with_opencode_db_path(None)
            .with_pi_sessions_dir(Some(root.join("missing-pi-sessions")));
        let detail = provider.session_detail("conv-missing-pi").unwrap().unwrap();
        assert_eq!(detail.messages.len(), 1);
        assert!(detail.messages[0].linked_session.is_none());
    }
}
