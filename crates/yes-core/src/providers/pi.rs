use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde_json::{Map, Value};
use walkdir::WalkDir;

use super::SessionProvider;
use crate::{
    AppType, AttachmentSource, LinkedSession, MessageType, Session, SessionAttachment,
    SessionDetail, SessionMessage,
    model::{SessionKind, TokenUsage, ToolOutput},
    usage::{UsageEvent, apply_usage_events},
};

const SUMMARY_BYTES: u64 = 256 * 1024;
const TITLE_LIMIT: usize = 200;

#[derive(Debug, Clone)]
pub struct PiProvider {
    sessions_dir: PathBuf,
}

impl Default for PiProvider {
    fn default() -> Self {
        Self {
            sessions_dir: Self::default_sessions_dir(),
        }
    }
}

fn resolve_sessions_dir_with(env_override: Option<PathBuf>, agent_dir: &Path) -> PathBuf {
    if let Some(dir) = env_override {
        return dir;
    }
    if let Ok(text) = fs::read_to_string(agent_dir.join("settings.json"))
        && let Ok(value) = serde_json::from_str::<Value>(&text)
        && let Some(dir) = value
            .get("sessionDir")
            .and_then(Value::as_str)
            .filter(|dir| !dir.is_empty())
    {
        return expand_tilde(dir);
    }
    agent_dir.join("sessions")
}

fn expand_tilde(value: &str) -> PathBuf {
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    if value == "~" {
        home
    } else if let Some(rest) = value.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(value)
    }
}

impl PiProvider {
    pub(crate) fn default_sessions_dir() -> PathBuf {
        let env_override = std::env::var_os("PI_CODING_AGENT_SESSION_DIR")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from);
        let agent_dir = std::env::var_os("PI_CODING_AGENT_DIR")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                dirs::home_dir()
                    .unwrap_or_else(|| PathBuf::from("."))
                    .join(".pi/agent")
            });
        resolve_sessions_dir_with(env_override, &agent_dir)
    }

    pub fn with_sessions_dir(sessions_dir: PathBuf) -> Self {
        Self { sessions_dir }
    }

    /// Lightweight fingerprint of the default sessions root and its depth-1
    /// workspace directories. Used to notice newly created live sessions
    /// without reading any session files.
    pub fn default_sessions_dir_fingerprint()
    -> Option<Vec<(PathBuf, Option<std::time::SystemTime>)>> {
        sessions_dir_fingerprint(&Self::default_sessions_dir())
    }

    fn session_files(&self) -> Vec<PathBuf> {
        let Ok(root) = self.sessions_dir.canonicalize() else {
            return Vec::new();
        };
        let mut files = WalkDir::new(&self.sessions_dir)
            .follow_links(false)
            .max_depth(4)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_file() && !entry.path_is_symlink())
            .filter(|entry| entry.path().extension().and_then(|ext| ext.to_str()) == Some("jsonl"))
            .filter_map(|entry| {
                let path = entry.into_path();
                let canonical = path.canonicalize().ok()?;
                canonical.starts_with(&root).then_some(canonical)
            })
            .collect::<Vec<_>>();
        files.sort();
        files.dedup();
        files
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

    fn header_for_path(path: &Path) -> Option<Value> {
        let mut bytes = Vec::new();
        fs::File::open(path)
            .ok()?
            .take(SUMMARY_BYTES)
            .read_to_end(&mut bytes)
            .ok()?;
        bytes
            .split(|byte| *byte == b'\n')
            .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
            .find(|value| is_session_header(value))
    }

    fn summary_records(path: &Path) -> Option<Vec<Value>> {
        let mut file = fs::File::open(path).ok()?;
        let size = file.metadata().map(|metadata| metadata.len()).unwrap_or(0);
        let mut head = Vec::new();
        (&mut file)
            .take(SUMMARY_BYTES)
            .read_to_end(&mut head)
            .ok()?;
        let mut records = head
            .split(|byte| *byte == b'\n')
            .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
            .collect::<Vec<_>>();
        if size > SUMMARY_BYTES && file.seek(SeekFrom::Start(size - SUMMARY_BYTES)).is_ok() {
            let mut tail = Vec::new();
            if (&mut file)
                .take(SUMMARY_BYTES)
                .read_to_end(&mut tail)
                .is_ok()
            {
                records.extend(
                    tail.split(|byte| *byte == b'\n')
                        .skip(1)
                        .filter_map(|line| serde_json::from_slice::<Value>(line).ok()),
                );
            }
        }
        Some(records)
    }

    fn full_records(path: &Path) -> Option<Vec<Value>> {
        let bytes = fs::read(path).ok()?;
        Some(
            bytes
                .split(|byte| *byte == b'\n')
                .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
                .collect(),
        )
    }

    fn summary_from_path(&self, path: &Path) -> Option<Session> {
        let records = Self::summary_records(path)?;
        let header = records
            .iter()
            .find(|value| is_session_header(value))
            .cloned();
        let entries = records
            .iter()
            .filter(|value| !is_session_header(value))
            .collect::<Vec<_>>();
        build_summary(path, header.as_ref(), &entries)
    }

    fn detail_from_path(&self, path: &Path) -> Option<SessionDetail> {
        let records = Self::full_records(path)?;
        let header = records
            .iter()
            .find(|value| is_session_header(value))
            .cloned();
        let entries = records
            .into_iter()
            .filter(|value| !is_session_header(value))
            .collect::<Vec<_>>();
        let active = active_entries(&entries);
        let header_timestamp = header
            .as_ref()
            .and_then(|header| header.get("timestamp"))
            .and_then(Value::as_str);
        let parsed = parse_entries(&active, header_timestamp);
        let latest_name = parsed
            .latest_name
            .clone()
            .or_else(|| latest_session_info_name(entries.iter().rev()));
        let entry_refs = entries.iter().collect::<Vec<_>>();
        let session = build_session(
            path,
            header.as_ref(),
            &entry_refs,
            latest_name,
            &parsed.messages,
        )?;
        Some(SessionDetail {
            subtree_usage: None,
            session,
            messages: parsed.messages,
        })
    }
}

impl SessionProvider for PiProvider {
    fn app_type(&self) -> AppType {
        AppType::Pi
    }

    fn is_available(&self) -> bool {
        self.sessions_dir.is_dir()
    }

    fn sessions(&self) -> Result<Vec<Session>> {
        let mut by_id: HashMap<String, Session> = HashMap::new();
        for path in self.session_files() {
            let Some(session) = self.summary_from_path(&path) else {
                continue;
            };
            match by_id.entry(session.id.clone()) {
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    if session.updated_at >= entry.get().updated_at {
                        entry.insert(session);
                    }
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(session);
                }
            }
        }
        let mut sessions = by_id.into_values().collect::<Vec<_>>();
        sessions.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        Ok(sessions)
    }

    fn session_detail(&self, session_id: &str) -> Result<Option<SessionDetail>> {
        let mut best: Option<SessionDetail> = None;
        for path in self.session_files() {
            let header = Self::header_for_path(&path);
            if header_id(header.as_ref(), &path).as_deref() != Some(session_id) {
                continue;
            }
            let Some(detail) = self.detail_from_path(&path) else {
                continue;
            };
            if best
                .as_ref()
                .is_none_or(|current| detail.session.updated_at >= current.session.updated_at)
            {
                best = Some(detail);
            }
        }
        Ok(best)
    }

    fn session_detail_for_search(&self, session: &Session) -> Result<Option<SessionDetail>> {
        self.session_detail_from_summary(session)
    }

    fn session_detail_from_summary(&self, session: &Session) -> Result<Option<SessionDetail>> {
        let path = super::search_path(&self.sessions_dir, &session.file_path)?;
        let detail = self.detail_from_path(&path);
        anyhow::ensure!(
            detail
                .as_ref()
                .is_none_or(|detail| detail.session.id == session.id),
            "Session file does not match its ID"
        );
        Ok(detail)
    }
}

fn sessions_dir_fingerprint(root: &Path) -> Option<Vec<(PathBuf, Option<std::time::SystemTime>)>> {
    let metadata = fs::metadata(root).ok()?;
    if !metadata.is_dir() {
        return None;
    }
    let mut fingerprints = vec![(root.to_path_buf(), metadata.modified().ok())];
    let entries = fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_dir() {
            fingerprints.push((path, metadata.modified().ok()));
        }
    }
    fingerprints.sort_by(|left, right| left.0.cmp(&right.0));
    Some(fingerprints)
}

fn is_session_header(value: &Value) -> bool {
    value.get("type").and_then(Value::as_str) == Some("session")
}

fn header_id(header: Option<&Value>, path: &Path) -> Option<String> {
    if let Some(id) = header
        .and_then(|header| header.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        return Some(id.to_owned());
    }
    let stem = path.file_stem()?.to_str()?;
    if let Some((_, id)) = stem.rsplit_once('_')
        && !id.is_empty()
    {
        return Some(id.to_owned());
    }
    Some(stem.to_owned())
}

fn parse_ms(value: Option<&Value>) -> Option<i64> {
    value
        .and_then(Value::as_str)
        .and_then(|value| DateTime::parse_from_rfc3339(value.trim()).ok())
        .map(|date| date.timestamp_millis())
}

fn entry_timestamp(entry: &Value, fallback: Option<&str>) -> String {
    entry
        .get("timestamp")
        .and_then(Value::as_str)
        .filter(|timestamp| !timestamp.is_empty())
        .or_else(|| fallback.filter(|timestamp| !timestamp.is_empty()))
        .map(str::to_owned)
        .unwrap_or_else(|| Utc::now().to_rfc3339())
}

fn non_empty_str(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn truncate_title(value: String) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(TITLE_LIMIT)
        .collect()
}

fn session_info_name(entry: &Value) -> Option<String> {
    entry
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(|name| truncate_title(name.to_owned()))
}

fn latest_session_info_name<'a>(entries: impl Iterator<Item = &'a Value>) -> Option<String> {
    entries
        .filter(|entry| entry.get("type").and_then(Value::as_str) == Some("session_info"))
        .find_map(session_info_name)
}

fn active_entries(entries: &[Value]) -> Vec<&Value> {
    let has_ids = entries
        .iter()
        .any(|entry| entry.get("id").and_then(Value::as_str).is_some());
    if !has_ids {
        return entries.iter().collect();
    }
    let mut by_id = HashMap::new();
    for (index, entry) in entries.iter().enumerate() {
        if let Some(id) = entry.get("id").and_then(Value::as_str) {
            by_id.insert(id, index);
        }
    }
    let Some(last) = entries
        .iter()
        .rposition(|entry| entry.get("id").and_then(Value::as_str).is_some())
    else {
        return entries.iter().collect();
    };
    let mut current = Some(last);
    let mut chain = Vec::new();
    let mut seen = HashSet::new();
    while let Some(index) = current {
        let entry = &entries[index];
        let Some(id) = entry.get("id").and_then(Value::as_str) else {
            break;
        };
        if !seen.insert(id) {
            break;
        }
        chain.push(entry);
        current = entry
            .get("parentId")
            .and_then(Value::as_str)
            .and_then(|parent| by_id.get(parent).copied());
    }
    chain.reverse();
    chain
}

fn build_summary(path: &Path, header: Option<&Value>, entries: &[&Value]) -> Option<Session> {
    let header_timestamp = header
        .and_then(|header| header.get("timestamp"))
        .and_then(Value::as_str);
    let parsed = parse_entries(entries, header_timestamp);
    build_session(path, header, entries, parsed.latest_name, &parsed.messages)
}

fn build_session(
    path: &Path,
    header: Option<&Value>,
    entries: &[&Value],
    latest_name: Option<String>,
    messages: &[SessionMessage],
) -> Option<Session> {
    let first_message = latest_name
        .or_else(|| first_user_preview(messages))
        .map(truncate_title)
        .unwrap_or_default();
    if first_message.trim().is_empty() {
        return None;
    }
    let last_message = messages
        .iter()
        .rev()
        .map(message_preview)
        .find(|preview| !preview.trim().is_empty())
        .map(truncate_title)
        .unwrap_or_default();
    let directory = header
        .and_then(|header| header.get("cwd"))
        .and_then(Value::as_str)
        .filter(|cwd| !cwd.is_empty())
        .map(PathBuf::from);
    let (created_fallback, modified_fallback) = PiProvider::file_times(path);
    let created_fallback = if created_fallback > 0 {
        created_fallback
    } else {
        modified_fallback
    };
    let created_at =
        parse_ms(header.and_then(|header| header.get("timestamp"))).unwrap_or(created_fallback);
    let updated_at = entries
        .iter()
        .filter_map(|entry| parse_ms(entry.get("timestamp")))
        .max()
        .unwrap_or(modified_fallback);
    Some(Session {
        id: header_id(header, path)?,
        app_type: AppType::Pi,
        file_name: path.file_name()?.to_str()?.to_owned(),
        file_path: path.to_path_buf(),
        created_at,
        updated_at,
        message_count: messages.len(),
        first_message,
        last_message,
        directory: directory.clone(),
        uuid: None,
        kind: SessionKind::Main,
        parent_session_id: None,
        agent_type: None,
        archived: false,
        is_worktree: directory
            .as_deref()
            .is_some_and(crate::workspace::is_git_worktree),
    })
}

fn first_user_preview(messages: &[SessionMessage]) -> Option<String> {
    messages
        .iter()
        .filter(|message| message.message_type == MessageType::User)
        .find_map(|message| {
            if let Some(text) = message
                .content
                .as_deref()
                .filter(|text| !text.trim().is_empty())
            {
                let preview = crate::attachments::user_preview(&sanitize_user_preview(text));
                if !preview.trim().is_empty() {
                    return Some(preview);
                }
            }
            let names = message
                .attachments
                .iter()
                .map(|attachment| attachment.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            (!names.trim().is_empty()).then_some(names)
        })
}

#[derive(Debug)]
struct LeadingFileBlock {
    path: String,
    body: String,
}

#[derive(Debug)]
struct LeadingFileBlocks {
    blocks: Vec<LeadingFileBlock>,
    remaining: String,
}

fn valid_file_block_path(path: &str) -> bool {
    !path.is_empty() && !path.contains('\0') && Path::new(path).is_absolute()
}

fn local_file_attachment(path: &str) -> Option<SessionAttachment> {
    if !valid_file_block_path(path) {
        return None;
    }
    let path_buf = PathBuf::from(path);
    let name = path_buf.file_name()?.to_string_lossy().into_owned();
    Some(SessionAttachment {
        name,
        mime_type: None,
        embedded_fallback: None,
        source: AttachmentSource::LocalPath(path_buf),
    })
}

// Pi prepends `<file name="...">...</file>` blocks for @file arguments. Only
// recognize valid blocks at the very start so ordinary prose stays untouched.
fn parse_leading_file_blocks(text: &str) -> Option<LeadingFileBlocks> {
    let mut rest = text;
    let mut blocks = Vec::new();
    loop {
        let trimmed = rest.trim_start();
        let Some(after_open) = trimmed.strip_prefix("<file name=\"") else {
            break;
        };
        let Some((path, after_path)) = after_open.split_once("\">") else {
            if let Some((path, after_quote)) = after_open.split_once('"')
                && valid_file_block_path(path)
            {
                blocks.push(LeadingFileBlock {
                    path: path.to_owned(),
                    body: after_quote
                        .strip_prefix('>')
                        .unwrap_or(after_quote)
                        .to_owned(),
                });
                rest = "";
            }
            break;
        };
        if !valid_file_block_path(path) {
            break;
        }
        if let Some((body, after_close)) = after_path.split_once("</file>") {
            blocks.push(LeadingFileBlock {
                path: path.to_owned(),
                body: body.to_owned(),
            });
            rest = after_close;
        } else {
            // The closing tag may be absent when a summary prefix is truncated.
            blocks.push(LeadingFileBlock {
                path: path.to_owned(),
                body: after_path.to_owned(),
            });
            rest = "";
            break;
        }
    }
    if blocks.is_empty() {
        return None;
    }
    Some(LeadingFileBlocks {
        blocks,
        remaining: rest.trim_start().to_owned(),
    })
}

fn sanitize_user_preview(text: &str) -> String {
    let trimmed = text.trim_start();
    if !trimmed.starts_with("<file name=\"") {
        return text.to_owned();
    }
    if let Some(parsed) = parse_leading_file_blocks(trimmed) {
        if !parsed.remaining.trim().is_empty() {
            return parsed.remaining;
        }
        return parsed
            .blocks
            .first()
            .and_then(|block| local_file_attachment(&block.path))
            .map(|attachment| attachment.name)
            .unwrap_or_default();
    }
    // A truncated opening tag can still expose its absolute path in the prefix.
    if let Some(after_open) = trimmed.strip_prefix("<file name=\"") {
        let path = after_open
            .split_once('"')
            .map(|(path, _)| path)
            .unwrap_or(after_open);
        if let Some(attachment) = local_file_attachment(path) {
            return attachment.name;
        }
    }
    String::new()
}

fn apply_leading_file_blocks(
    parsed: &mut SessionMessage,
    original_text: &str,
    files: LeadingFileBlocks,
) {
    let mut extracted = Vec::new();
    let mut context_parts = Vec::new();
    for block in &files.blocks {
        if let Some(attachment) = local_file_attachment(&block.path) {
            crate::attachments::add_unique(&mut extracted, attachment);
        }
        let body = block.body.trim();
        if !body.is_empty() {
            context_parts.push(format!("<file name=\"{}\">\n{body}\n</file>", block.path));
        }
    }
    let embedded_images = parsed
        .attachments
        .iter()
        .filter(|item| item.is_image() && matches!(item.source, AttachmentSource::DataUrl(_)))
        .cloned()
        .collect::<Vec<_>>();
    let local_image_count = extracted.iter().filter(|item| item.is_image()).count();
    if !embedded_images.is_empty() && local_image_count == embedded_images.len() {
        for (item, embedded) in extracted
            .iter_mut()
            .filter(|item| item.is_image())
            .zip(&embedded_images)
        {
            if let AttachmentSource::DataUrl(url) = &embedded.source {
                item.embedded_fallback = Some(url.clone());
            }
            if item.mime_type.is_none() {
                item.mime_type = embedded.mime_type.clone();
            }
        }
        parsed
            .attachments
            .retain(|item| !embedded_images.contains(item));
    }
    for item in extracted {
        crate::attachments::add_unique(&mut parsed.attachments, item);
    }
    parsed.metadata.insert(
        "original_user_content".into(),
        serde_json::json!(original_text),
    );
    if !context_parts.is_empty() {
        parsed.metadata.insert(
            "user_context".into(),
            serde_json::json!(context_parts.join("\n\n")),
        );
    }
    parsed.content = if files.remaining.trim().is_empty() {
        None
    } else {
        Some(files.remaining.trim().to_owned())
    };
}

fn message_preview(message: &SessionMessage) -> String {
    if let Some(text) = message
        .content
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        return text.to_owned();
    }
    if let Some(output) = message
        .tool_output
        .as_ref()
        .and_then(|output| output.output.as_deref())
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        return output.to_owned();
    }
    if !message.attachments.is_empty() {
        return message
            .attachments
            .iter()
            .map(|attachment| attachment.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
    }
    if let Some(reasoning) = message
        .reasoning_content
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        return reasoning.to_owned();
    }
    message.tool_name.clone().unwrap_or_default()
}

struct ModelState {
    model: Option<String>,
    provider: Option<String>,
}

struct ParsedConversation {
    messages: Vec<SessionMessage>,
    latest_name: Option<String>,
}

fn parse_entries(entries: &[&Value], header_timestamp: Option<&str>) -> ParsedConversation {
    let mut state = ModelState {
        model: None,
        provider: None,
    };
    let mut messages = Vec::new();
    let mut latest_name = None;
    for entry in entries {
        let kind = entry
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let timestamp = entry_timestamp(entry, header_timestamp);
        match kind {
            "message" => {
                let Some(message) = entry.get("message") else {
                    continue;
                };
                match message.get("role").and_then(Value::as_str) {
                    Some("system") => {}
                    Some("user") => {
                        if let Some(message) = parse_user_message(message, timestamp) {
                            messages.push(message);
                        }
                    }
                    Some("assistant") => {
                        messages.extend(parse_assistant_message(
                            entry, message, timestamp, &mut state,
                        ));
                    }
                    Some("toolResult") => {
                        if let Some(message) = parse_tool_result(message, timestamp, &state) {
                            messages.push(message);
                        }
                    }
                    Some("bashExecution") => {
                        messages.extend(parse_bash_execution(entry, message, timestamp));
                    }
                    Some("custom") => {
                        if let Some(message) = parse_custom_entry(message, timestamp) {
                            messages.push(message);
                        }
                    }
                    _ => {}
                }
            }
            "model_change" => {
                if let Some(model) = non_empty_str(entry.get("modelId")) {
                    state.model = Some(model);
                }
                if let Some(provider) = non_empty_str(entry.get("provider")) {
                    state.provider = Some(provider);
                }
            }
            "thinking_level_change" | "label" | "context_edit" | "custom" => {}
            "session_info" => {
                if let Some(name) = session_info_name(entry) {
                    latest_name = Some(name);
                }
            }
            "custom_message" => {
                if let Some(message) = parse_custom_entry(entry, timestamp) {
                    messages.push(message);
                }
            }
            "compaction" | "branch_summary" => {
                messages.push(parse_compaction(entry, timestamp, &state));
            }
            "usage" => {
                if let Some(message) = parse_standalone_usage(entry, timestamp, &state) {
                    messages.push(message);
                }
            }
            _ => {}
        }
    }
    ParsedConversation {
        messages,
        latest_name,
    }
}

fn image_attachment(block: &Value) -> Option<SessionAttachment> {
    let data = block.get("data").and_then(Value::as_str)?;
    let mime = block
        .get("mimeType")
        .or_else(|| block.get("mime_type"))
        .and_then(Value::as_str)
        .filter(|mime| !mime.is_empty())
        .unwrap_or("image/png");
    let extension = match mime {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => mime
            .split_once('/')
            .map(|(_, extension)| extension)
            .filter(|extension| {
                !extension.is_empty() && extension.bytes().all(|byte| byte.is_ascii_alphanumeric())
            })
            .unwrap_or("png"),
    };
    Some(SessionAttachment {
        name: format!("attachment.{extension}"),
        mime_type: Some(mime.to_owned()),
        embedded_fallback: None,
        source: AttachmentSource::DataUrl(format!("data:{mime};base64,{data}")),
    })
}

fn extract_content(content: &Value, separator: &str) -> (String, Vec<SessionAttachment>) {
    match content {
        Value::String(text) => (text.clone(), Vec::new()),
        Value::Array(blocks) => {
            let mut texts = Vec::new();
            let mut attachments = Vec::new();
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(text) = block.get("text").and_then(Value::as_str)
                            && !text.is_empty()
                        {
                            texts.push(text.to_owned());
                        }
                    }
                    Some("image") => {
                        if let Some(attachment) = image_attachment(block) {
                            attachments.push(attachment);
                        }
                    }
                    _ => {}
                }
            }
            (texts.join(separator), attachments)
        }
        _ => (String::new(), Vec::new()),
    }
}

fn parse_user_message(message: &Value, timestamp: String) -> Option<SessionMessage> {
    let content = message.get("content")?;
    let (text, attachments) = extract_content(content, "\n\n");
    let original_text = text.clone();
    let mut parsed = SessionMessage::text(MessageType::User, timestamp, text);
    parsed.attachments = attachments;
    crate::attachments::normalize(&mut parsed, None);
    if let Some(current) = parsed.content.clone()
        && let Some(files) = parse_leading_file_blocks(&current)
    {
        apply_leading_file_blocks(&mut parsed, &original_text, files);
    }
    let empty_text = parsed
        .content
        .as_deref()
        .is_none_or(|text| text.trim().is_empty());
    let has_context = parsed
        .metadata
        .get("user_context")
        .and_then(Value::as_str)
        .is_some_and(|text| !text.trim().is_empty());
    if empty_text && parsed.attachments.is_empty() && !has_context {
        return None;
    }
    if empty_text {
        parsed.content = None;
    }
    Some(parsed)
}

fn attach_model(message: &mut SessionMessage, model: &Option<String>, provider: &Option<String>) {
    message.model = model.clone();
    message.model_provider = provider.clone();
}

fn parse_assistant_message(
    entry: &Value,
    message: &Value,
    timestamp: String,
    state: &mut ModelState,
) -> Vec<SessionMessage> {
    let explicit_provider = non_empty_str(message.get("provider"));
    let explicit_model = non_empty_str(message.get("model"));
    let response_model = non_empty_str(message.get("responseModel"));
    let provider = explicit_provider.clone().or_else(|| state.provider.clone());
    let model = explicit_model
        .clone()
        .or(response_model.clone())
        .or_else(|| state.model.clone());
    if explicit_provider.is_some() {
        state.provider = explicit_provider;
    }
    if explicit_model.is_some() {
        state.model = explicit_model;
    } else if response_model.is_some() {
        state.model = response_model;
    }
    let mut messages = Vec::new();
    let mut has_text = false;
    if let Some(content) = message.get("content") {
        match content {
            Value::String(text) => {
                if !text.trim().is_empty() {
                    has_text = true;
                    let mut parsed =
                        SessionMessage::text(MessageType::Assistant, timestamp.clone(), text);
                    attach_model(&mut parsed, &model, &provider);
                    messages.push(parsed);
                }
            }
            Value::Array(blocks) => {
                for block in blocks {
                    match block.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            let text = block
                                .get("text")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            if text.trim().is_empty() {
                                continue;
                            }
                            has_text = true;
                            let mut parsed = SessionMessage::text(
                                MessageType::Assistant,
                                timestamp.clone(),
                                text,
                            );
                            attach_model(&mut parsed, &model, &provider);
                            messages.push(parsed);
                        }
                        Some("thinking") => {
                            let thinking = block
                                .get("thinking")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            if thinking.trim().is_empty() {
                                continue;
                            }
                            let redacted =
                                block.get("redacted").and_then(Value::as_bool) == Some(true);
                            let mut parsed =
                                SessionMessage::text(MessageType::Assistant, timestamp.clone(), "");
                            if redacted {
                                parsed.redacted_content = Some(thinking.to_owned());
                            } else {
                                parsed.reasoning_content = Some(thinking.to_owned());
                            }
                            attach_model(&mut parsed, &model, &provider);
                            messages.push(parsed);
                        }
                        Some("toolCall") => {
                            let name = block
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            let call_id = block
                                .get("id")
                                .and_then(Value::as_str)
                                .filter(|id| !id.is_empty())
                                .map(str::to_owned);
                            let tool_input =
                                block
                                    .get("arguments")
                                    .and_then(|arguments| match arguments {
                                        Value::Object(object) => Some(object.clone()),
                                        Value::String(text) => serde_json::from_str::<Value>(text)
                                            .ok()
                                            .and_then(|value| value.as_object().cloned()),
                                        _ => None,
                                    });
                            let mut parsed =
                                SessionMessage::text(MessageType::ToolUse, timestamp.clone(), "");
                            parsed.tool_name = (!name.is_empty()).then_some(name);
                            parsed.call_id = call_id;
                            parsed.tool_input = tool_input;
                            attach_model(&mut parsed, &model, &provider);
                            messages.push(parsed);
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    let stop_error = message.get("stopReason").and_then(Value::as_str) == Some("error");
    if stop_error
        && !has_text
        && let Some(error_message) = non_empty_str(message.get("errorMessage"))
    {
        let mut parsed =
            SessionMessage::text(MessageType::Assistant, timestamp.clone(), error_message);
        attach_model(&mut parsed, &model, &provider);
        parsed
            .metadata
            .insert("subtype".into(), Value::String("error".into()));
        messages.push(parsed);
    }
    if let Some(usage) = message.get("usage").and_then(pi_token_usage) {
        if messages.is_empty() {
            let mut parsed = SessionMessage::text(MessageType::Assistant, timestamp.clone(), "");
            attach_model(&mut parsed, &model, &provider);
            messages.push(parsed);
        }
        let last_index = messages.len().saturating_sub(1);
        for parsed in &mut messages[..last_index] {
            apply_usage_events(parsed, &[]);
        }
        let last = &mut messages[last_index];
        let event_model = last.model.clone();
        apply_usage_events(
            last,
            &[UsageEvent {
                timestamp: entry
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .filter(|timestamp| !timestamp.is_empty())
                    .map(str::to_owned),
                model: event_model,
                usage,
            }],
        );
    }
    messages
}

fn pi_token_usage(usage: &Value) -> Option<TokenUsage> {
    let count = |name: &str| usage.get(name).and_then(Value::as_u64);
    let uncached_input = count("input");
    let cache_read = count("cacheRead");
    let cache_write = count("cacheWrite");
    let output = count("output");
    let reasoning = count("reasoning");
    let reported_total = count("totalTokens");
    if ![
        uncached_input,
        cache_read,
        cache_write,
        output,
        reasoning,
        reported_total,
    ]
    .into_iter()
    .flatten()
    .any(|value| value > 0)
    {
        return None;
    }
    let input_tokens = uncached_input.and_then(|input| {
        let mut total = input;
        for extra in [cache_read.unwrap_or(0), cache_write.unwrap_or(0)] {
            total = total.checked_add(extra)?;
        }
        Some(total)
    });
    let total_tokens =
        reported_total.or_else(|| input_tokens.and_then(|input| input.checked_add(output?)));
    Some(TokenUsage {
        input_tokens,
        output_tokens: output,
        total_tokens,
        cache_read_tokens: cache_read,
    })
}

fn parse_tool_result(
    message: &Value,
    timestamp: String,
    state: &ModelState,
) -> Option<SessionMessage> {
    let (text, attachments) = message
        .get("content")
        .map(|content| extract_content(content, "\n"))
        .unwrap_or_default();
    let mut parsed = SessionMessage::text(MessageType::ToolResult, timestamp.clone(), "");
    parsed.call_id = non_empty_str(message.get("toolCallId"));
    parsed.tool_name = non_empty_str(message.get("toolName"));
    parsed.attachments = attachments;
    parsed.tool_output = Some(ToolOutput {
        output: Some(text),
        preview: None,
        truncated: false,
        extra: Map::new(),
    });
    if message.get("isError").and_then(Value::as_bool) == Some(true) {
        parsed
            .metadata
            .insert("subtype".into(), Value::String("error".into()));
    }
    if let Some(usage) = message.get("usage").and_then(pi_token_usage) {
        let model = non_empty_str(message.get("model")).or_else(|| state.model.clone());
        apply_usage_events(
            &mut parsed,
            &[UsageEvent {
                timestamp: Some(timestamp),
                model,
                usage,
            }],
        );
    }
    Some(parsed)
}

fn parse_bash_execution(entry: &Value, message: &Value, timestamp: String) -> Vec<SessionMessage> {
    let command = message
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let output = message
        .get("output")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let exit_code = message.get("exitCode").and_then(Value::as_i64);
    let cancelled = message.get("cancelled").and_then(Value::as_bool) == Some(true);
    let truncated = message.get("truncated").and_then(Value::as_bool) == Some(true);
    let call_id = entry
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            message
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
        });
    let mut tool_use = SessionMessage::text(MessageType::ToolUse, timestamp.clone(), "");
    tool_use.tool_name = Some("bash".into());
    tool_use.call_id = call_id.clone();
    let mut input = Map::new();
    input.insert("command".into(), Value::String(command.to_owned()));
    tool_use.tool_input = Some(input);
    let mut result = SessionMessage::text(MessageType::ToolResult, timestamp, "");
    result.tool_name = Some("bash".into());
    result.call_id = call_id;
    result.tool_output = Some(ToolOutput {
        output: Some(output.to_owned()),
        preview: None,
        truncated,
        extra: Map::new(),
    });
    if cancelled || exit_code != Some(0) {
        result
            .metadata
            .insert("subtype".into(), Value::String("error".into()));
    }
    vec![tool_use, result]
}

fn parse_compaction(entry: &Value, timestamp: String, state: &ModelState) -> SessionMessage {
    let summary = entry
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut parsed = SessionMessage::text(MessageType::System, timestamp.clone(), summary);
    parsed
        .metadata
        .insert("subtype".into(), Value::String("compaction".into()));
    if let Some(usage) = entry.get("usage").and_then(pi_token_usage) {
        let model = non_empty_str(entry.get("model")).or_else(|| state.model.clone());
        apply_usage_events(
            &mut parsed,
            &[UsageEvent {
                timestamp: Some(timestamp),
                model,
                usage,
            }],
        );
    }
    parsed
}

fn parse_custom_entry(entry: &Value, timestamp: String) -> Option<SessionMessage> {
    if entry.get("display").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    let (text, attachments) = entry
        .get("content")
        .map(|content| extract_content(content, "\n\n"))
        .unwrap_or_default();
    if text.trim().is_empty() && attachments.is_empty() {
        return None;
    }
    let mut parsed = SessionMessage::text(MessageType::System, timestamp, text);
    parsed.attachments = attachments;
    parsed
        .metadata
        .insert("subtype".into(), Value::String("synthetic".into()));
    if let Some(custom_type) = non_empty_str(entry.get("customType")) {
        parsed
            .metadata
            .insert("customType".into(), Value::String(custom_type));
    }
    Some(parsed)
}

fn parse_standalone_usage(
    entry: &Value,
    timestamp: String,
    state: &ModelState,
) -> Option<SessionMessage> {
    let usage = pi_token_usage(entry.get("usage")?)?;
    let model = non_empty_str(entry.get("model")).or_else(|| state.model.clone());
    let provider = non_empty_str(entry.get("provider")).or_else(|| state.provider.clone());
    let mut parsed = SessionMessage::text(MessageType::Assistant, timestamp.clone(), "");
    parsed.model = model.clone();
    parsed.model_provider = provider;
    apply_usage_events(
        &mut parsed,
        &[UsageEvent {
            timestamp: Some(timestamp),
            model,
            usage,
        }],
    );
    Some(parsed)
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ParsedPiRun {
    session_id: Option<String>,
    name: Option<String>,
    prompt: Option<String>,
    file_args: Vec<String>,
    continue_session: bool,
    print_mode: bool,
    has_stdin_input: bool,
    working_dir: Option<String>,
}

const PI_REJECT_FLAGS: &[&str] = &[
    "--help",
    "-h",
    "--version",
    "-v",
    "--list-models",
    "--export",
    "--no-session",
];

const PI_UTILITY_SUBCOMMANDS: &[&str] = &[
    "install",
    "remove",
    "uninstall",
    "update",
    "list",
    "config",
    "auth",
    "mcp",
];

const PI_VALUE_FLAGS: &[&str] = &[
    "--session",
    "--session-id",
    "--session-dir",
    "-n",
    "--name",
    "--provider",
    "--model",
    "--api-key",
    "--system-prompt",
    "--append-system-prompt",
    "--mode",
    "--fork",
    "--agent-dir",
    "--models",
    "--tools",
    "-t",
    "--exclude-tools",
    "-xt",
    "--thinking",
    "--extension",
    "-e",
    "--skill",
    "--prompt-template",
    "--theme",
    "--use-theme",
    "--tui-mode",
];

#[derive(Debug, Default)]
struct ShellToken {
    value: String,
    quoted: bool,
}

#[derive(Debug, Default)]
struct ShellSegment {
    tokens: Vec<ShellToken>,
    piped_from_previous: bool,
}

fn flush_pi_token(
    tokens: &mut Vec<ShellToken>,
    current: &mut String,
    in_token: &mut bool,
    quoted: &mut bool,
) {
    if *in_token {
        tokens.push(ShellToken {
            value: std::mem::take(current),
            quoted: std::mem::take(quoted),
        });
        *in_token = false;
    }
}

fn flush_pi_segment(segments: &mut Vec<ShellSegment>, tokens: &mut Vec<ShellToken>, piped: bool) {
    if !tokens.is_empty() {
        segments.push(ShellSegment {
            tokens: std::mem::take(tokens),
            piped_from_previous: piped,
        });
    }
}

fn split_shell_segments(command_line: &str) -> Vec<ShellSegment> {
    let mut segments = Vec::new();
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quoted = false;
    let mut next_piped = false;
    let mut chars = command_line.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\'' | '"' => {
                in_token = true;
                quoted = true;
                let quote = ch;
                while let Some(next) = chars.next() {
                    if next == quote {
                        break;
                    }
                    if quote == '"' && next == '\\' {
                        if let Some(escaped) = chars.next() {
                            current.push(escaped);
                        }
                    } else {
                        current.push(next);
                    }
                }
            }
            '\\' => {
                in_token = true;
                quoted = true;
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            ';' | '\n' => {
                flush_pi_token(&mut tokens, &mut current, &mut in_token, &mut quoted);
                flush_pi_segment(&mut segments, &mut tokens, next_piped);
                next_piped = false;
            }
            '&' => {
                if chars.peek() == Some(&'&') {
                    chars.next();
                    flush_pi_token(&mut tokens, &mut current, &mut in_token, &mut quoted);
                    flush_pi_segment(&mut segments, &mut tokens, next_piped);
                    next_piped = false;
                } else if chars.peek() == Some(&'>')
                    || current.ends_with('>')
                    || current.ends_with('<')
                {
                    in_token = true;
                    current.push(ch);
                } else {
                    flush_pi_token(&mut tokens, &mut current, &mut in_token, &mut quoted);
                    flush_pi_segment(&mut segments, &mut tokens, next_piped);
                    next_piped = false;
                }
            }
            '|' => {
                let mut is_pipe = true;
                if chars.peek() == Some(&'|') {
                    chars.next();
                    is_pipe = false;
                } else if chars.peek() == Some(&'&') {
                    chars.next();
                }
                flush_pi_token(&mut tokens, &mut current, &mut in_token, &mut quoted);
                flush_pi_segment(&mut segments, &mut tokens, next_piped);
                next_piped = is_pipe;
            }
            ch if ch.is_whitespace() => {
                flush_pi_token(&mut tokens, &mut current, &mut in_token, &mut quoted);
            }
            ch => {
                in_token = true;
                current.push(ch);
            }
        }
    }
    flush_pi_token(&mut tokens, &mut current, &mut in_token, &mut quoted);
    flush_pi_segment(&mut segments, &mut tokens, next_piped);
    segments
}

fn is_env_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    !first.is_ascii_digit()
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn is_pi_command(token: &str) -> bool {
    Path::new(token).file_name().and_then(|name| name.to_str()) == Some("pi")
}

fn is_env_command(token: &str) -> bool {
    Path::new(token).file_name().and_then(|name| name.to_str()) == Some("env")
}

fn segment_pi_args(segment: &[ShellToken]) -> Option<&[ShellToken]> {
    let mut index = 0;
    while index < segment.len() && is_env_assignment(&segment[index].value) {
        index += 1;
    }
    if segment
        .get(index)
        .is_some_and(|token| is_env_command(&token.value))
    {
        index += 1;
        while index < segment.len() {
            let token = &segment[index].value;
            if token == "--" {
                index += 1;
                break;
            }
            if is_env_assignment(token) {
                index += 1;
                continue;
            }
            if !token.starts_with('-') || token == "-" {
                break;
            }
            match token.as_str() {
                "-u" | "--unset" | "-C" | "--chdir" | "-S" | "--split-string" => {
                    index += 2;
                }
                _ if token.starts_with("--unset=")
                    || token.starts_with("--chdir=")
                    || token.starts_with("--split-string=") =>
                {
                    index += 1;
                }
                _ => index += 1,
            }
        }
    }
    let command = segment.get(index)?;
    if !is_pi_command(&command.value) {
        return None;
    }
    Some(&segment[index + 1..])
}

pub(crate) fn command_mentions_pi(command_line: &str) -> bool {
    split_shell_segments(command_line)
        .iter()
        .any(|segment| segment_pi_args(&segment.tokens).is_some())
}

fn cd_target(tokens: &[ShellToken]) -> Option<String> {
    let mut index = 0;
    while index < tokens.len() && is_env_assignment(&tokens[index].value) {
        index += 1;
    }
    if tokens.get(index).map(|token| token.value.as_str()) != Some("cd") {
        return None;
    }
    index += 1;
    while let Some(token) = tokens.get(index) {
        if token.value == "--" {
            index += 1;
            continue;
        }
        if token.value == "-" {
            return None;
        }
        if token.value.starts_with('-') {
            index += 1;
            continue;
        }
        let expanded = expand_tilde(&token.value);
        return Some(expanded.to_string_lossy().into_owned());
    }
    None
}

fn redirection_parts(token: &str) -> Option<(usize, &'static str)> {
    if token.starts_with("&>>") {
        return Some((0, "&>>"));
    }
    if token.starts_with("&>") {
        return Some((0, "&>"));
    }
    let bytes = token.as_bytes();
    let mut prefix = 0;
    while prefix < bytes.len() && bytes[prefix].is_ascii_digit() {
        prefix += 1;
    }
    let rest = &token[prefix..];
    for operator in ["<<<", "<<-", "<<", "<>", "<&", ">>", ">|", ">&", ">", "<"] {
        if rest.starts_with(operator) {
            return Some((prefix, operator));
        }
    }
    None
}

fn strip_pi_redirections(args: &[ShellToken]) -> (Vec<String>, bool) {
    let mut cleaned = Vec::with_capacity(args.len());
    let mut has_input = false;
    let mut index = 0;
    while index < args.len() {
        let token = &args[index];
        if !token.quoted
            && let Some((prefix, operator)) = redirection_parts(&token.value)
        {
            if operator.starts_with('<') {
                has_input = true;
            }
            let attached = &token.value[prefix + operator.len()..];
            let consumes_next = attached.is_empty();
            index += 1;
            if consumes_next && index < args.len() {
                index += 1;
            }
            continue;
        }
        cleaned.push(token.value.clone());
        index += 1;
    }
    (cleaned, has_input)
}
fn non_empty_owned(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn collapse_whitespace(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn parse_pi_args(args: &[ShellToken], piped_input: bool) -> Option<ParsedPiRun> {
    let (cleaned_args, redirected_input) = strip_pi_redirections(args);
    let args = cleaned_args.as_slice();
    let has_stdin_input = piped_input || redirected_input;
    let mut parsed = ParsedPiRun {
        has_stdin_input,
        ..ParsedPiRun::default()
    };
    let mut prompt_parts = Vec::new();
    let mut index = 0;
    let mut end_of_options = false;
    let mut first_positional_seen = false;
    while index < args.len() {
        let token = &args[index];
        if !end_of_options && token == "--" {
            end_of_options = true;
            index += 1;
            continue;
        }
        if !end_of_options && token.starts_with('-') && token != "-" {
            if let Some((flag, value)) = token.split_once('=')
                && flag.starts_with('-')
            {
                if PI_REJECT_FLAGS.contains(&flag) {
                    return None;
                }
                match flag {
                    "--session" | "--session-id" => {
                        parsed.session_id = non_empty_owned(value);
                    }
                    "-n" | "--name" => {
                        parsed.name = non_empty_owned(value);
                    }
                    "--session-dir" => {}
                    _ => {}
                }
                index += 1;
                continue;
            }
            if PI_REJECT_FLAGS.contains(&token.as_str()) {
                return None;
            }
            match token.as_str() {
                "-c" | "--continue" => parsed.continue_session = true,
                "-p" | "--print" => parsed.print_mode = true,
                "--session" | "--session-id" => {
                    if let Some(value) = args.get(index + 1) {
                        parsed.session_id = non_empty_owned(value);
                    }
                    index += 1;
                }
                "-n" | "--name" => {
                    if let Some(value) = args.get(index + 1) {
                        parsed.name = non_empty_owned(value);
                    }
                    index += 1;
                }
                flag if PI_VALUE_FLAGS.contains(&flag) => {
                    index += 1;
                }
                _ => {}
            }
            index += 1;
            continue;
        }
        if !first_positional_seen {
            first_positional_seen = true;
            if PI_UTILITY_SUBCOMMANDS.contains(&token.as_str()) {
                return None;
            }
        }
        if let Some(file) = token.strip_prefix('@') {
            if !file.trim().is_empty() {
                parsed.file_args.push(file.to_owned());
            }
        } else if !token.is_empty() {
            prompt_parts.push(token.clone());
        }
        index += 1;
    }
    let prompt = collapse_whitespace(&prompt_parts.join(" "));
    parsed.prompt = (!prompt.is_empty()).then_some(prompt);
    let print_with_stdin = parsed.print_mode && parsed.has_stdin_input;
    if parsed.session_id.is_none()
        && parsed.name.is_none()
        && parsed.prompt.is_none()
        && parsed.file_args.is_empty()
        && !parsed.continue_session
        && !print_with_stdin
    {
        return None;
    }
    Some(parsed)
}

fn parse_pi_run(command_line: &str) -> Option<ParsedPiRun> {
    let mut working_dir = None;
    for segment in split_shell_segments(command_line) {
        if let Some(dir) = cd_target(&segment.tokens) {
            working_dir = Some(if Path::new(&dir).is_absolute() {
                dir
            } else if let Some(prev) = working_dir {
                Path::new(&prev).join(&dir).to_string_lossy().into_owned()
            } else {
                dir
            });
            continue;
        }
        let Some(args) = segment_pi_args(&segment.tokens) else {
            continue;
        };
        if let Some(mut parsed) = parse_pi_args(args, segment.piped_from_previous) {
            if parsed.working_dir.is_none() {
                parsed.working_dir = working_dir.clone();
            }
            return Some(parsed);
        }
    }
    None
}

/// Returns whether any tool-use message has an unlinked shell command that
/// invokes a real Pi session (excluding informational or `--no-session` calls).
pub fn has_unlinked_pi_command(messages: &[SessionMessage]) -> bool {
    messages.iter().any(|message| {
        message.message_type == MessageType::ToolUse
            && message.linked_session.is_none()
            && message.tool_name.as_deref().is_some_and(|name| {
                ["run_command", "shell", "bash"]
                    .iter()
                    .any(|candidate| name.eq_ignore_ascii_case(candidate))
            })
            && message
                .tool_input
                .as_ref()
                .and_then(|input| {
                    input
                        .get("CommandLine")
                        .and_then(Value::as_str)
                        .filter(|command| !command.trim().is_empty())
                        .or_else(|| input.get("command").and_then(Value::as_str))
                })
                .is_some_and(|command| parse_pi_run(command).is_some())
    })
}

fn linked_session_from_pi(session: &Session) -> LinkedSession {
    LinkedSession {
        app_type: AppType::Pi,
        session_id: session.id.clone(),
        title: session.first_message.clone(),
        message_count: Some(session.message_count),
    }
}

fn session_file_matches(session: &Session, id: &str) -> bool {
    let path = Path::new(id);
    if session.file_path == path {
        return true;
    }
    matches!(
        (session.file_path.canonicalize(), path.canonicalize()),
        (Ok(left), Ok(right)) if left == right
    )
}

fn find_pi_session_by_id<'a>(sessions: &'a [Session], id: &str) -> Option<&'a Session> {
    if let Some(session) = sessions
        .iter()
        .find(|session| session.id == id || session_file_matches(session, id))
    {
        return Some(session);
    }
    if id.len() < 6 {
        return None;
    }
    sessions
        .iter()
        .filter(|session| session.id.starts_with(id))
        .max_by(|left, right| {
            left.updated_at
                .cmp(&right.updated_at)
                .then_with(|| left.created_at.cmp(&right.created_at))
        })
}

fn pi_prompt_prefix_matches(prompt: &str, first_message: &str) -> bool {
    let prompt = collapse_whitespace(prompt);
    let first_message = collapse_whitespace(first_message);
    if prompt.is_empty() || first_message.is_empty() {
        return false;
    }
    first_message.starts_with(&prompt) || prompt.starts_with(&first_message)
}

fn pi_file_arg_matches(first_message: &str, file_args: &[String]) -> bool {
    let first_message = first_message.trim();
    if first_message.is_empty() {
        return false;
    }
    file_args.iter().any(|arg| {
        let basename = Path::new(arg)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(arg.as_str());
        !basename.is_empty() && basename == first_message
    })
}

fn pi_workspace_matches(directory: &Path, workspace_path: &str) -> bool {
    let directory_text = directory.to_string_lossy();
    let directory_text = directory_text.trim().trim_end_matches('/');
    let workspace_text = workspace_path.trim().trim_end_matches('/');
    if directory_text == workspace_text {
        return true;
    }
    matches!(
        (
            directory.canonicalize(),
            Path::new(workspace_path.trim()).canonicalize()
        ),
        (Ok(directory), Ok(workspace)) if directory == workspace
    )
}

#[allow(dead_code)]
pub(crate) fn find_linked_pi_session(
    sessions: &[Session],
    command_line: &str,
    workspace_path: Option<&str>,
    timestamp_ms: i64,
) -> Option<LinkedSession> {
    find_linked_pi_session_in_window(
        sessions,
        command_line,
        workspace_path,
        timestamp_ms,
        timestamp_ms,
        None,
    )
}

pub(crate) fn find_linked_pi_session_in_window(
    sessions: &[Session],
    command_line: &str,
    workspace_path: Option<&str>,
    start_ms: i64,
    anchor_ms: i64,
    end_ms: Option<i64>,
) -> Option<LinkedSession> {
    let parsed = parse_pi_run(command_line)?;
    if let Some(session_id) = parsed.session_id.as_deref() {
        return find_pi_session_by_id(sessions, session_id).map(linked_session_from_pi);
    }

    let window_start = start_ms.min(anchor_ms).saturating_sub(5_000);
    let window_end = end_ms
        .unwrap_or(anchor_ms)
        .max(anchor_ms)
        .max(start_ms)
        .saturating_add(180_000);
    let resolved_working_dir = parsed.working_dir.as_deref().map(|dir| {
        let path = PathBuf::from(dir);
        if path.is_absolute() {
            path
        } else if let Some(workspace) = workspace_path.filter(|path| !path.trim().is_empty()) {
            Path::new(workspace).join(path)
        } else {
            path
        }
    });
    let resolved_working_dir = resolved_working_dir.map(|path| path.to_string_lossy().into_owned());
    let workspace = resolved_working_dir
        .as_deref()
        .or(workspace_path)
        .map(str::trim)
        .filter(|path| !path.is_empty());
    let mut best: Option<(&Session, bool, bool, u64)> = None;
    for session in sessions {
        let in_window = if parsed.continue_session {
            (session.updated_at >= window_start && session.updated_at <= window_end)
                || (session.created_at >= window_start && session.created_at <= window_end)
        } else {
            session.created_at >= window_start && session.created_at <= window_end
        };
        if !in_window {
            continue;
        }
        if let Some(workspace) = workspace {
            let Some(directory) = session.directory.as_deref() else {
                continue;
            };
            if !pi_workspace_matches(directory, workspace) {
                continue;
            }
        }
        let name_matches = parsed
            .name
            .as_deref()
            .is_some_and(|name| name.trim() == session.first_message.trim());
        let prompt_matches = parsed
            .prompt
            .as_deref()
            .is_some_and(|prompt| pi_prompt_prefix_matches(prompt, &session.first_message))
            || (!parsed.file_args.is_empty()
                && pi_file_arg_matches(&session.first_message, &parsed.file_args));
        let distance = if parsed.continue_session {
            session.updated_at.abs_diff(anchor_ms)
        } else {
            session.created_at.abs_diff(anchor_ms)
        };
        let better = match &best {
            None => true,
            Some((_, best_name, best_prompt, best_distance)) => {
                (name_matches, prompt_matches) > (*best_name, *best_prompt)
                    || ((name_matches, prompt_matches) == (*best_name, *best_prompt)
                        && distance < *best_distance)
            }
        };
        if better {
            best = Some((session, name_matches, prompt_matches, distance));
        }
    }
    let (session, _, _, _) = best?;
    Some(linked_session_from_pi(session))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::MessageType;
    use serde_json::json;
    use tempfile::tempdir;

    fn write_session(root: &Path, relative: &str, lines: &[Value]) -> PathBuf {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let body = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&path, body).unwrap();
        path
    }

    fn message_entry(
        id: &str,
        parent: Option<&str>,
        timestamp: &str,
        role: &str,
        content: Value,
    ) -> Value {
        json!({
            "type": "message",
            "id": id,
            "parentId": parent,
            "timestamp": timestamp,
            "message": {
                "role": role,
                "content": content
            }
        })
    }

    fn session_with_user_content(
        temp: &tempfile::TempDir,
        id: &str,
        content: Value,
    ) -> (PiProvider, PathBuf) {
        let sessions = temp.path().join("sessions");
        let path = write_session(
            &sessions,
            &format!("--tmp-project--/2026-01-01T00-00-00_{id}.jsonl"),
            &[
                json!({
                    "type": "session",
                    "id": id,
                    "timestamp": "2026-01-01T00:00:00.000Z",
                    "cwd": "/tmp/project"
                }),
                message_entry("u1", None, "2026-01-01T00:00:01.000Z", "user", content),
                json!({
                    "type": "message",
                    "id": "a1",
                    "parentId": "u1",
                    "timestamp": "2026-01-01T00:00:02.000Z",
                    "message": {
                        "role": "assistant",
                        "content": [{"type": "text", "text": "answer"}]
                    }
                }),
            ],
        );
        (PiProvider::with_sessions_dir(sessions), path)
    }

    #[test]
    fn resolves_agent_sessions_dir_from_env_settings_and_default() {
        let temp = tempdir().unwrap();
        let agent = temp.path().join("agent");
        fs::create_dir_all(&agent).unwrap();
        let custom = temp.path().join("custom-sessions");
        assert_eq!(
            resolve_sessions_dir_with(Some(custom.clone()), &agent),
            custom
        );
        assert_eq!(
            resolve_sessions_dir_with(None, &agent),
            agent.join("sessions")
        );

        fs::write(
            agent.join("settings.json"),
            r#"{"sessionDir":"~/pi-sessions"}"#,
        )
        .unwrap();
        assert_eq!(
            resolve_sessions_dir_with(None, &agent),
            dirs::home_dir().unwrap().join("pi-sessions")
        );

        let absolute = temp.path().join("absolute-sessions");
        fs::write(
            agent.join("settings.json"),
            format!(r#"{{"sessionDir":"{}"}}"#, absolute.display()),
        )
        .unwrap();
        assert_eq!(resolve_sessions_dir_with(None, &agent), absolute);

        fs::write(agent.join("settings.json"), r#"{"sessionDir":""}"#).unwrap();
        assert_eq!(
            resolve_sessions_dir_with(None, &agent),
            agent.join("sessions")
        );
        fs::remove_file(agent.join("settings.json")).unwrap();
        assert_eq!(
            resolve_sessions_dir_with(None, &agent),
            agent.join("sessions")
        );
    }

    #[test]
    fn lists_sessions_with_bounded_discovery_dedupe_and_worktree_metadata() {
        let temp = tempdir().unwrap();
        let sessions = temp.path().join("agent/sessions");
        let provider = PiProvider::with_sessions_dir(sessions.clone());
        assert!(!provider.is_available());
        fs::create_dir_all(&sessions).unwrap();
        assert!(provider.is_available());

        write_session(
            &sessions,
            "--tmp-project--/2026-01-01T00-00-00_a.jsonl",
            &[
                json!({
                    "type": "session",
                    "id": "a",
                    "timestamp": "2026-01-01T00:00:00.000Z",
                    "cwd": "/tmp/project"
                }),
                message_entry(
                    "u1",
                    None,
                    "2026-01-01T00:00:01.000Z",
                    "user",
                    json!("first question"),
                ),
                json!({
                    "type": "message",
                    "id": "r1",
                    "parentId": "u1",
                    "timestamp": "2026-01-01T00:00:02.000Z",
                    "message": {"role": "assistant", "content": [{"type": "text", "text": "answer"}]}
                }),
            ],
        );

        let main_git = temp.path().join("main/.git/worktrees/wt");
        fs::create_dir_all(&main_git).unwrap();
        fs::write(main_git.join("commondir"), "../..").unwrap();
        let worktree = temp.path().join("wt");
        fs::create_dir_all(&worktree).unwrap();
        fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", main_git.display()),
        )
        .unwrap();
        write_session(
            &sessions,
            "--tmp-wt--/2026-02-01T00-00-00_b.jsonl",
            &[
                json!({
                    "type": "session",
                    "id": "b",
                    "timestamp": "2026-02-01T00:00:00.000Z",
                    "cwd": worktree
                }),
                message_entry(
                    "u1",
                    None,
                    "2026-02-01T00:00:01.000Z",
                    "user",
                    json!([
                        {"type": "text", "text": "newer question"},
                        {"type": "image", "data": "aGVsbG8=", "mimeType": "image/png"}
                    ]),
                ),
                json!({
                    "type": "message",
                    "id": "a1",
                    "parentId": "u1",
                    "timestamp": "2026-02-01T00:00:02.000Z",
                    "message": {"role": "assistant", "content": [{"type": "text", "text": "newer answer"}]}
                }),
                json!({
                    "type": "session_info",
                    "id": "si",
                    "parentId": "a1",
                    "timestamp": "2026-02-01T00:00:03.000Z",
                    "name": "Renamed title"
                }),
            ],
        );

        // Duplicate ID: the newer file must win.
        write_session(
            &sessions,
            "--tmp-project--/2026-01-05T00-00-00_a.jsonl",
            &[
                json!({
                    "type": "session",
                    "id": "a",
                    "timestamp": "2026-01-05T00:00:00.000Z",
                    "cwd": "/tmp/project"
                }),
                message_entry(
                    "u1",
                    None,
                    "2026-01-05T00:00:01.000Z",
                    "user",
                    json!("duplicate newer"),
                ),
            ],
        );

        // Ignored extensions, invalid JSON, external symlinks, and JSONL beyond max depth.
        write_session(
            &sessions,
            "ignored.txt",
            &[json!({"type": "session", "id": "txt"})],
        );
        fs::write(sessions.join("broken.jsonl"), "{not json\n").unwrap();
        let outside = write_session(
            temp.path(),
            "outside/escape.jsonl",
            &[
                json!({"type": "session", "id": "external", "timestamp": "2026-03-01T00:00:00.000Z"}),
                message_entry(
                    "u1",
                    None,
                    "2026-03-01T00:00:01.000Z",
                    "user",
                    json!("outside"),
                ),
            ],
        );
        std::os::unix::fs::symlink(&outside, sessions.join("link.jsonl")).unwrap();
        let deep = format!("a/b/c/d/{}/2026-03-01T00-00-00_deep.jsonl", "e");
        write_session(
            &sessions,
            &deep,
            &[
                json!({"type": "session", "id": "deep"}),
                message_entry(
                    "u1",
                    None,
                    "2026-03-01T00:00:01.000Z",
                    "user",
                    json!("too deep"),
                ),
            ],
        );

        let sessions = provider.sessions().unwrap();
        assert_eq!(
            sessions
                .iter()
                .map(|session| session.id.as_str())
                .collect::<Vec<_>>(),
            vec!["b", "a"]
        );
        let newer = &sessions[0];
        assert_eq!(newer.app_type, AppType::Pi);
        assert_eq!(newer.first_message, "Renamed title");
        assert_eq!(newer.last_message, "newer answer");
        assert_eq!(newer.message_count, 2);
        assert_eq!(newer.directory.as_deref(), Some(worktree.as_path()));
        assert!(newer.is_worktree);
        assert_eq!(
            newer.created_at,
            parse_ms(Some(&json!("2026-02-01T00:00:00.000Z"))).unwrap()
        );
        assert_eq!(
            newer.updated_at,
            parse_ms(Some(&json!("2026-02-01T00:00:03.000Z"))).unwrap()
        );

        let deduped = &sessions[1];
        assert_eq!(deduped.first_message, "duplicate newer");
        assert_eq!(
            provider
                .session_detail("a")
                .unwrap()
                .unwrap()
                .session
                .first_message,
            "duplicate newer"
        );

        assert!(provider.session_detail("external").unwrap().is_none());
        assert!(provider.session_detail("missing").unwrap().is_none());
        let mut bad = newer.clone();
        bad.file_path = outside;
        assert!(provider.session_detail_from_summary(&bad).is_err());
        assert!(provider.session_detail_for_search(&bad).is_err());
    }

    #[test]
    fn parses_full_format_usage_and_active_branch() {
        let temp = tempdir().unwrap();
        let sessions = temp.path().join("sessions");
        let provider = PiProvider::with_sessions_dir(sessions.clone());
        let path = write_session(
            &sessions,
            "--tmp-project--/2026-01-01T00-00-00_session-1.jsonl",
            &[
                json!({
                    "type": "session",
                    "version": 3,
                    "id": "session-1",
                    "timestamp": "2026-01-01T00:00:00.000Z",
                    "cwd": "/tmp/project",
                    "parentSession": "/tmp/parent.jsonl"
                }),
                json!({
                    "type": "session_info",
                    "id": "si1",
                    "parentId": null,
                    "timestamp": "2026-01-01T00:00:00.500Z",
                    "name": "Initial"
                }),
                message_entry(
                    "u1",
                    Some("si1"),
                    "2026-01-01T00:00:01.000Z",
                    "user",
                    json!("root question"),
                ),
                message_entry(
                    "dead",
                    Some("u1"),
                    "2026-01-01T00:00:01.500Z",
                    "assistant",
                    json!([{"type": "text", "text": "dead branch"}]),
                ),
                json!({
                    "type": "session_info",
                    "id": "si_dead",
                    "parentId": "dead",
                    "timestamp": "2026-01-01T00:00:01.600Z",
                    "name": "Wrong title"
                }),
                json!({
                    "type": "message",
                    "id": "a1",
                    "parentId": "u1",
                    "timestamp": "2026-01-01T00:00:02.000Z",
                    "message": {
                        "role": "assistant",
                        "model": "old-model",
                        "provider": "old-provider",
                        "content": [
                            {"type": "thinking", "thinking": "plan"},
                            {"type": "text", "text": "Answer from old"},
                            {"type": "toolCall", "id": "call-1", "name": "edit", "arguments": {"path": "/tmp/a.rs", "edits": [{"oldText": "a", "newText": "b"}]}}
                        ],
                        "usage": {"input": 100, "output": 20, "cacheRead": 50, "cacheWrite": 10, "reasoning": 5, "totalTokens": 180},
                        "stopReason": "stop"
                    }
                }),
                json!({
                    "type": "message",
                    "id": "r1",
                    "parentId": "a1",
                    "timestamp": "2026-01-01T00:00:03.000Z",
                    "message": {
                        "role": "toolResult",
                        "toolCallId": "call-1",
                        "toolName": "edit",
                        "content": [
                            {"type": "text", "text": "ok"},
                            {"type": "image", "data": "aGVsbG8=", "mimeType": "image/jpeg"}
                        ],
                        "isError": true,
                        "usage": {"input": 10, "output": 5, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 15}
                    }
                }),
                json!({
                    "type": "model_change",
                    "id": "m1",
                    "parentId": "r1",
                    "timestamp": "2026-01-01T00:00:04.000Z",
                    "modelId": "new-model",
                    "provider": "new-provider"
                }),
                json!({
                    "type": "message",
                    "id": "u2",
                    "parentId": "m1",
                    "timestamp": "2026-01-01T00:00:05.000Z",
                    "message": {
                        "role": "user",
                        "content": [{"type": "image", "data": "d2Vi", "mimeType": "image/webp"}]
                    }
                }),
                json!({
                    "type": "message",
                    "id": "a2",
                    "parentId": "u2",
                    "timestamp": "2026-01-01T00:00:06.000Z",
                    "message": {
                        "role": "assistant",
                        "content": [{"type": "thinking", "thinking": "secret", "redacted": true}],
                        "stopReason": "error",
                        "errorMessage": "boom",
                        "usage": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0}
                    }
                }),
                json!({
                    "type": "compaction",
                    "id": "cmp",
                    "parentId": "a2",
                    "timestamp": "2026-01-01T00:00:07.000Z",
                    "summary": "compressed",
                    "usage": {"input": 40, "output": 10, "cacheRead": 20, "cacheWrite": 0, "totalTokens": 70}
                }),
                json!({
                    "type": "branch_summary",
                    "id": "bs",
                    "parentId": "cmp",
                    "timestamp": "2026-01-01T00:00:08.000Z",
                    "summary": "branch note",
                    "usage": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0}
                }),
                json!({
                    "type": "session_info",
                    "id": "si2",
                    "parentId": "bs",
                    "timestamp": "2026-01-01T00:00:08.500Z",
                    "name": "Renamed"
                }),
                json!({
                    "type": "custom_message",
                    "id": "cm",
                    "parentId": "si2",
                    "timestamp": "2026-01-01T00:00:09.000Z",
                    "customType": "my-ext",
                    "content": "custom shown",
                    "display": true
                }),
                json!({
                    "type": "custom_message",
                    "id": "cm2",
                    "parentId": "cm",
                    "timestamp": "2026-01-01T00:00:09.100Z",
                    "customType": "hidden-ext",
                    "content": "hidden custom",
                    "display": false
                }),
                json!({
                    "type": "custom",
                    "id": "c1",
                    "parentId": "cm2",
                    "timestamp": "2026-01-01T00:00:09.200Z",
                    "customType": "state",
                    "data": {"x": 1}
                }),
                json!({
                    "type": "label",
                    "id": "l1",
                    "parentId": "c1",
                    "timestamp": "2026-01-01T00:00:09.300Z",
                    "targetId": "u1",
                    "label": "checkpoint"
                }),
                json!({
                    "type": "context_edit",
                    "id": "ce",
                    "parentId": "l1",
                    "timestamp": "2026-01-01T00:00:09.400Z"
                }),
                json!({
                    "type": "usage",
                    "id": "us",
                    "parentId": "ce",
                    "timestamp": "2026-01-01T00:00:10.000Z",
                    "provider": "usage-provider",
                    "model": "usage-model",
                    "usage": {"input": 5, "output": 2, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 7}
                }),
            ],
        );

        let detail = provider.session_detail("session-1").unwrap().unwrap();
        assert_eq!(detail.session.file_path, path.canonicalize().unwrap());
        assert_eq!(detail.session.first_message, "Renamed");
        assert_eq!(detail.session.last_message, "custom shown");
        assert_eq!(detail.session.message_count, 12);
        assert_eq!(
            detail.session.directory.as_deref(),
            Some(Path::new("/tmp/project"))
        );
        assert!(!detail.session.is_worktree);
        assert_eq!(
            detail.session.created_at,
            parse_ms(Some(&json!("2026-01-01T00:00:00.000Z"))).unwrap()
        );
        assert_eq!(
            detail.session.updated_at,
            parse_ms(Some(&json!("2026-01-01T00:00:10.000Z"))).unwrap()
        );

        let messages = &detail.messages;
        assert_eq!(messages.len(), 12);
        assert_eq!(messages[0].message_type, MessageType::User);
        assert_eq!(messages[0].content.as_deref(), Some("root question"));

        assert_eq!(messages[1].message_type, MessageType::Assistant);
        assert_eq!(messages[1].reasoning_content.as_deref(), Some("plan"));
        assert_eq!(messages[1].model.as_deref(), Some("old-model"));
        assert_eq!(messages[1].model_provider.as_deref(), Some("old-provider"));
        assert!(messages[1].usage.is_none());
        assert_eq!(messages[1].metadata.get("usage_events"), Some(&json!([])));

        assert_eq!(messages[2].content.as_deref(), Some("Answer from old"));
        assert_eq!(messages[2].model.as_deref(), Some("old-model"));

        let tool_use = &messages[3];
        assert_eq!(tool_use.message_type, MessageType::ToolUse);
        assert_eq!(tool_use.tool_name.as_deref(), Some("edit"));
        assert_eq!(tool_use.call_id.as_deref(), Some("call-1"));
        assert_eq!(
            tool_use.tool_input.as_ref().unwrap().get("path"),
            Some(&json!("/tmp/a.rs"))
        );
        let usage = tool_use.usage.as_ref().unwrap();
        assert_eq!(usage.input_tokens, Some(160));
        assert_eq!(usage.output_tokens, Some(20));
        assert_eq!(usage.cache_read_tokens, Some(50));
        assert_eq!(usage.total_tokens, Some(180));
        assert_eq!(usage.cache_hit_rate(), Some(50.0 / 160.0 * 100.0));
        let events = tool_use.metadata.get("usage_events").unwrap();
        assert_eq!(events.as_array().unwrap().len(), 1);
        assert_eq!(events[0]["model"], json!("old-model"));

        let tool_result = &messages[4];
        assert_eq!(tool_result.message_type, MessageType::ToolResult);
        assert_eq!(tool_result.call_id.as_deref(), Some("call-1"));
        assert_eq!(tool_result.tool_name.as_deref(), Some("edit"));
        assert_eq!(
            tool_result.tool_output.as_ref().unwrap().output.as_deref(),
            Some("ok")
        );
        assert_eq!(tool_result.metadata.get("subtype"), Some(&json!("error")));
        assert_eq!(tool_result.attachments.len(), 1);
        assert_eq!(tool_result.attachments[0].name, "attachment.jpg");
        assert_eq!(
            tool_result.attachments[0].mime_type.as_deref(),
            Some("image/jpeg")
        );
        assert_eq!(
            tool_result.attachments[0].source,
            AttachmentSource::DataUrl("data:image/jpeg;base64,aGVsbG8=".into())
        );
        let nested = tool_result.usage.as_ref().unwrap();
        assert_eq!(nested.input_tokens, Some(10));
        assert_eq!(nested.output_tokens, Some(5));
        assert_eq!(nested.cache_read_tokens, Some(0));
        assert_eq!(nested.total_tokens, Some(15));
        assert_eq!(
            tool_result.metadata["usage_events"][0]["model"],
            json!("old-model")
        );

        let image_message = &messages[5];
        assert_eq!(image_message.message_type, MessageType::User);
        assert!(image_message.content.is_none());
        assert_eq!(image_message.attachments.len(), 1);
        assert_eq!(image_message.attachments[0].name, "attachment.webp");
        assert_eq!(
            image_message.attachments[0].source,
            AttachmentSource::DataUrl("data:image/webp;base64,d2Vi".into())
        );

        assert_eq!(messages[6].message_type, MessageType::Assistant);
        assert_eq!(messages[6].redacted_content.as_deref(), Some("secret"));
        assert!(messages[6].reasoning_content.is_none());
        assert_eq!(messages[6].model.as_deref(), Some("new-model"));
        assert_eq!(messages[6].model_provider.as_deref(), Some("new-provider"));
        assert!(messages[6].usage.is_none());

        let error = &messages[7];
        assert_eq!(error.message_type, MessageType::Assistant);
        assert_eq!(error.content.as_deref(), Some("boom"));
        assert_eq!(error.metadata.get("subtype"), Some(&json!("error")));
        assert_eq!(error.model.as_deref(), Some("new-model"));
        assert_eq!(error.model_provider.as_deref(), Some("new-provider"));
        assert!(error.usage.is_none());

        let compaction = &messages[8];
        assert_eq!(compaction.message_type, MessageType::System);
        assert_eq!(compaction.content.as_deref(), Some("compressed"));
        assert_eq!(
            compaction.metadata.get("subtype"),
            Some(&json!("compaction"))
        );
        let usage = compaction.usage.as_ref().unwrap();
        assert_eq!(usage.input_tokens, Some(60));
        assert_eq!(usage.output_tokens, Some(10));
        assert_eq!(usage.cache_read_tokens, Some(20));
        assert_eq!(usage.total_tokens, Some(70));
        assert_eq!(
            compaction.metadata["usage_events"][0]["model"],
            json!("new-model")
        );

        let branch = &messages[9];
        assert_eq!(branch.message_type, MessageType::System);
        assert_eq!(branch.content.as_deref(), Some("branch note"));
        assert_eq!(branch.metadata.get("subtype"), Some(&json!("compaction")));
        assert!(branch.usage.is_none());

        let custom = &messages[10];
        assert_eq!(custom.message_type, MessageType::System);
        assert_eq!(custom.content.as_deref(), Some("custom shown"));
        assert_eq!(custom.metadata.get("subtype"), Some(&json!("synthetic")));
        assert_eq!(custom.metadata.get("customType"), Some(&json!("my-ext")));

        let standalone = &messages[11];
        assert_eq!(standalone.message_type, MessageType::Assistant);
        assert_eq!(standalone.model.as_deref(), Some("usage-model"));
        assert_eq!(standalone.model_provider.as_deref(), Some("usage-provider"));
        let usage = standalone.usage.as_ref().unwrap();
        assert_eq!(usage.input_tokens, Some(5));
        assert_eq!(usage.output_tokens, Some(2));
        assert_eq!(usage.total_tokens, Some(7));
        assert_eq!(
            standalone.metadata["usage_events"][0]["model"],
            json!("usage-model")
        );

        assert!(messages.iter().all(|message| {
            !message
                .content
                .as_deref()
                .unwrap_or_default()
                .contains("dead")
        }));
        assert!(
            messages
                .iter()
                .all(|message| message.content.as_deref() != Some("hidden custom"))
        );
    }

    #[test]
    fn handles_legacy_linear_sessions_and_parent_cycles() {
        let temp = tempdir().unwrap();
        let sessions = temp.path().join("sessions");
        let provider = PiProvider::with_sessions_dir(sessions.clone());

        write_session(
            &sessions,
            "2026-01-01T00-00-00_legacy-id.jsonl",
            &[
                json!({
                    "type": "session",
                    "timestamp": "2026-01-01T00:00:00.000Z",
                    "cwd": "/tmp/legacy"
                }),
                json!({
                    "type": "message",
                    "timestamp": "2026-01-01T00:00:01.000Z",
                    "message": {"role": "user", "content": "legacy question"}
                }),
                json!({
                    "type": "message",
                    "timestamp": "2026-01-01T00:00:02.000Z",
                    "message": {"role": "assistant", "content": [{"type": "text", "text": "legacy answer"}]}
                }),
            ],
        );
        write_session(
            &sessions,
            "cycle.jsonl",
            &[
                json!({
                    "type": "session",
                    "id": "cycle",
                    "timestamp": "2026-01-02T00:00:00.000Z",
                    "cwd": "/tmp/cycle"
                }),
                message_entry(
                    "a",
                    Some("b"),
                    "2026-01-02T00:00:01.000Z",
                    "user",
                    json!("cycle a"),
                ),
                message_entry(
                    "b",
                    Some("a"),
                    "2026-01-02T00:00:02.000Z",
                    "assistant",
                    json!([{"type": "text", "text": "cycle b"}]),
                ),
            ],
        );

        let legacy = provider.session_detail("legacy-id").unwrap().unwrap();
        assert_eq!(legacy.session.first_message, "legacy question");
        assert_eq!(legacy.session.last_message, "legacy answer");
        assert_eq!(
            legacy
                .messages
                .iter()
                .map(|message| message.content.as_deref().unwrap_or_default())
                .collect::<Vec<_>>(),
            vec!["legacy question", "legacy answer"]
        );

        let cycle = provider.session_detail("cycle").unwrap().unwrap();
        assert_eq!(
            cycle
                .messages
                .iter()
                .map(|message| message.content.as_deref().unwrap_or_default())
                .collect::<Vec<_>>(),
            vec!["cycle a", "cycle b"]
        );
        assert_eq!(provider.sessions().unwrap().len(), 2);
    }

    #[test]
    fn summary_reads_head_and_tail_without_full_parse() {
        let temp = tempdir().unwrap();
        let sessions = temp.path().join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let provider = PiProvider::with_sessions_dir(sessions.clone());
        let path = sessions.join("large.jsonl");
        let header = json!({
            "type": "session",
            "id": "large",
            "timestamp": "2026-01-01T00:00:00.000Z",
            "cwd": "/tmp/large"
        });
        let early = message_entry(
            "u1",
            None,
            "2026-01-01T00:00:01.000Z",
            "user",
            json!("early question"),
        );
        let late = message_entry(
            "u2",
            Some("u1"),
            "2026-01-01T00:00:03.000Z",
            "user",
            json!("late question"),
        );
        let giant = json!({
            "type": "message",
            "id": "big",
            "parentId": "u1",
            "timestamp": "2026-01-01T00:00:02.000Z",
            "message": {"role": "user", "content": "x".repeat(600_000)}
        });
        fs::write(
            &path,
            format!("{}\n{}\n{}\n{}\n", header, early, giant, late),
        )
        .unwrap();
        assert!(fs::metadata(&path).unwrap().len() > 512 * 1024);

        let sessions = provider.sessions().unwrap();
        assert_eq!(sessions.len(), 1);
        let session = &sessions[0];
        assert_eq!(session.id, "large");
        assert_eq!(session.first_message, "early question");
        assert_eq!(session.last_message, "late question");
        assert_eq!(session.message_count, 2);
        assert_eq!(
            session.updated_at,
            parse_ms(Some(&json!("2026-01-01T00:00:03.000Z"))).unwrap()
        );
    }

    #[test]
    fn extracts_leading_file_blocks_into_attachments_and_context() {
        let temp = tempdir().unwrap();
        let original = "<file name=\"/tmp/notes.txt\">\nfirst file\nline two\n</file>\n<file name=\"/tmp/photo.png\"></file>\nExplain this request\nthen wrap up";
        let (provider, _) = session_with_user_content(
            &temp,
            "files-multi",
            json!([
                {"type": "text", "text": original},
                {"type": "image", "data": "cG5n", "mimeType": "image/png"}
            ]),
        );
        let detail = provider.session_detail("files-multi").unwrap().unwrap();
        assert_eq!(
            detail.session.first_message,
            "Explain this request then wrap up"
        );
        assert_eq!(detail.session.last_message, "answer");
        let message = &detail.messages[0];
        assert_eq!(
            message.content.as_deref(),
            Some("Explain this request\nthen wrap up")
        );
        assert_eq!(message.metadata["original_user_content"], json!(original));
        let context = message.metadata["user_context"].as_str().unwrap();
        assert!(context.contains("/tmp/notes.txt"));
        assert!(context.contains("first file\nline two"));
        assert_eq!(message.attachments.len(), 2);
        let notes = message
            .attachments
            .iter()
            .find(|attachment| attachment.name == "notes.txt")
            .unwrap();
        assert_eq!(
            notes.source,
            AttachmentSource::LocalPath(PathBuf::from("/tmp/notes.txt"))
        );
        let photo = message
            .attachments
            .iter()
            .find(|attachment| attachment.name == "photo.png")
            .unwrap();
        assert_eq!(
            photo.source,
            AttachmentSource::LocalPath(PathBuf::from("/tmp/photo.png"))
        );
        assert_eq!(photo.mime_type.as_deref(), Some("image/png"));
        assert_eq!(
            photo.embedded_fallback.as_deref(),
            Some("data:image/png;base64,cG5n")
        );

        let (single_provider, _) = session_with_user_content(
            &temp,
            "files-single",
            json!([{
                "type": "text",
                "text": "<file name=\"/tmp/single.md\">\nhello\n</file>\nSingle prompt"
            }]),
        );
        let single = single_provider
            .session_detail("files-single")
            .unwrap()
            .unwrap();
        assert_eq!(single.session.first_message, "Single prompt");
        assert_eq!(single.messages[0].attachments.len(), 1);
        assert_eq!(
            single.messages[0].attachments[0].source,
            AttachmentSource::LocalPath(PathBuf::from("/tmp/single.md"))
        );
        assert!(
            single.messages[0].metadata["user_context"]
                .as_str()
                .unwrap()
                .contains("hello")
        );
    }

    #[test]
    fn file_only_user_message_uses_clean_attachment_title() {
        let temp = tempdir().unwrap();
        let original = "<file name=\"/tmp/spec.md\">\n# Spec\nbody text\n</file>\n";
        let (provider, _) = session_with_user_content(&temp, "files-only", json!(original));
        let detail = provider.session_detail("files-only").unwrap().unwrap();
        assert_eq!(detail.session.first_message, "spec.md");
        assert!(!detail.session.first_message.contains("<file"));
        let message = &detail.messages[0];
        assert!(message.content.is_none());
        assert_eq!(message.attachments.len(), 1);
        assert_eq!(message.attachments[0].name, "spec.md");
        assert_eq!(
            message.attachments[0].source,
            AttachmentSource::LocalPath(PathBuf::from("/tmp/spec.md"))
        );
        let context = message.metadata["user_context"].as_str().unwrap();
        assert!(context.contains("/tmp/spec.md"));
        assert!(context.contains("# Spec"));
        assert!(context.contains("body text"));
        assert_eq!(message.metadata["original_user_content"], json!(original));
    }

    #[test]
    fn unclosed_leading_file_block_does_not_leak_into_title() {
        let temp = tempdir().unwrap();
        let truncated = format!(
            "<file name=\"/tmp/huge.log\">\n{}",
            "partial body\n".repeat(50)
        );
        let (provider, _) = session_with_user_content(&temp, "files-unclosed", json!(truncated));
        let sessions = provider.sessions().unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].first_message, "huge.log");
        assert!(!sessions[0].first_message.contains("<file"));
        let detail = provider.session_detail("files-unclosed").unwrap().unwrap();
        assert!(detail.messages[0].content.is_none());
        assert_eq!(detail.messages[0].attachments.len(), 1);
        assert_eq!(
            detail.messages[0].attachments[0].source,
            AttachmentSource::LocalPath(PathBuf::from("/tmp/huge.log"))
        );
        assert!(
            detail.messages[0].metadata["user_context"]
                .as_str()
                .unwrap()
                .contains("partial body")
        );

        let preview = first_user_preview(&[SessionMessage::text(
            MessageType::User,
            String::new(),
            "<file name=\"/tmp/truncated.txt\">\nbody without closing tag",
        )]);
        assert_eq!(preview.as_deref(), Some("truncated.txt"));
        assert!(!preview.unwrap().contains("<file"));
    }

    #[test]
    fn preserves_inline_file_tags_in_ordinary_prose() {
        let temp = tempdir().unwrap();
        let original = "Please inspect <file name=\"/tmp/inline.txt\">inline body</file> before continuing\nand keep this line";
        let (provider, _) = session_with_user_content(&temp, "prose-file-tag", json!(original));
        let detail = provider.session_detail("prose-file-tag").unwrap().unwrap();
        let message = &detail.messages[0];
        assert_eq!(message.content.as_deref(), Some(original));
        assert!(message.attachments.is_empty());
        assert!(message.metadata.get("user_context").is_none());
        assert!(message.metadata.get("original_user_content").is_none());
        assert_eq!(
            detail.session.first_message,
            "Please inspect <file name=\"/tmp/inline.txt\">inline body</file> before continuing and keep this line"
        );
    }

    #[test]
    fn normalizes_multiline_first_and_last_messages() {
        let temp = tempdir().unwrap();
        let sessions = temp.path().join("sessions");
        let provider = PiProvider::with_sessions_dir(sessions.clone());
        write_session(
            &sessions,
            "multiline.jsonl",
            &[
                json!({
                    "type": "session",
                    "id": "multiline",
                    "timestamp": "2026-01-01T00:00:00.000Z",
                    "cwd": "/tmp/project"
                }),
                message_entry(
                    "u1",
                    None,
                    "2026-01-01T00:00:01.000Z",
                    "user",
                    json!("first line\nsecond line\r\nthird line"),
                ),
                json!({
                    "type": "message",
                    "id": "a1",
                    "parentId": "u1",
                    "timestamp": "2026-01-01T00:00:02.000Z",
                    "message": {
                        "role": "assistant",
                        "content": [{"type": "text", "text": "reply line one\r\nreply line two"}]
                    }
                }),
            ],
        );
        let detail = provider.session_detail("multiline").unwrap().unwrap();
        assert_eq!(
            detail.session.first_message,
            "first line second line third line"
        );
        assert_eq!(detail.session.last_message, "reply line one reply line two");
        assert!(!detail.session.first_message.contains(['\n', '\r']));
        assert!(!detail.session.last_message.contains(['\n', '\r']));
        assert_eq!(
            detail.messages[0].content.as_deref(),
            Some("first line\nsecond line\r\nthird line")
        );
    }
}

#[cfg(test)]
mod extra_tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    #[test]
    fn parses_bash_execution_mixed_user_content_and_string_assistant() {
        let temp = tempdir().unwrap();
        let sessions = temp.path().join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let records = [
            json!({
                "type": "session",
                "id": "bash-test",
                "timestamp": "2026-01-01T00:00:00.000Z",
                "cwd": "/tmp/bash"
            }),
            json!({
                "type": "message",
                "id": "u1",
                "parentId": null,
                "timestamp": "2026-01-01T00:00:01.000Z",
                "message": {
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "line one"},
                        {"type": "text", "text": "line two"},
                        {"type": "image", "data": "cG5n", "mimeType": "image/png"}
                    ]
                }
            }),
            json!({
                "type": "message",
                "id": "a1",
                "parentId": "u1",
                "timestamp": "2026-01-01T00:00:02.000Z",
                "message": {"role": "assistant", "content": "plain string reply"}
            }),
            json!({
                "type": "message",
                "id": "be1",
                "parentId": "a1",
                "timestamp": "2026-01-01T00:00:03.000Z",
                "message": {
                    "role": "bashExecution",
                    "command": "ls -la",
                    "output": "a\nb",
                    "exitCode": 0,
                    "cancelled": false,
                    "truncated": true
                }
            }),
            json!({
                "type": "message",
                "id": "be2",
                "parentId": "be1",
                "timestamp": "2026-01-01T00:00:04.000Z",
                "message": {
                    "role": "bashExecution",
                    "command": "false",
                    "output": "oops",
                    "exitCode": 2,
                    "cancelled": false,
                    "truncated": false
                }
            }),
            json!({
                "type": "message",
                "id": "be3",
                "parentId": "be2",
                "timestamp": "2026-01-01T00:00:05.000Z",
                "message": {
                    "role": "bashExecution",
                    "command": "sleep 10",
                    "output": "",
                    "exitCode": 0,
                    "cancelled": true,
                    "truncated": false
                }
            }),
        ];
        fs::write(
            sessions.join("session.jsonl"),
            records
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        let provider = PiProvider::with_sessions_dir(sessions);
        let detail = provider.session_detail("bash-test").unwrap().unwrap();
        assert_eq!(detail.session.first_message, "line one line two");
        let messages = &detail.messages;
        assert_eq!(messages.len(), 8);

        assert_eq!(messages[0].content.as_deref(), Some("line one\n\nline two"));
        assert_eq!(messages[0].attachments.len(), 1);
        assert_eq!(messages[0].attachments[0].name, "attachment.png");
        assert_eq!(
            messages[0].attachments[0].source,
            AttachmentSource::DataUrl("data:image/png;base64,cG5n".into())
        );
        assert_eq!(messages[1].content.as_deref(), Some("plain string reply"));

        assert_eq!(messages[2].message_type, MessageType::ToolUse);
        assert_eq!(messages[2].tool_name.as_deref(), Some("bash"));
        assert_eq!(messages[2].call_id.as_deref(), Some("be1"));
        assert_eq!(
            messages[2].tool_input.as_ref().unwrap().get("command"),
            Some(&json!("ls -la"))
        );
        assert_eq!(messages[3].message_type, MessageType::ToolResult);
        assert_eq!(messages[3].call_id.as_deref(), Some("be1"));
        let output = messages[3].tool_output.as_ref().unwrap();
        assert_eq!(output.output.as_deref(), Some("a\nb"));
        assert!(output.truncated);
        assert!(messages[3].metadata.get("subtype").is_none());

        assert_eq!(messages[5].call_id.as_deref(), Some("be2"));
        assert_eq!(messages[5].metadata.get("subtype"), Some(&json!("error")));
        assert_eq!(messages[7].call_id.as_deref(), Some("be3"));
        assert_eq!(messages[7].metadata.get("subtype"), Some(&json!("error")));
    }
    #[test]
    fn parses_multiline_and_chained_pi_commands() {
        let parsed = parse_pi_run(
            "source ~/.zshrc 2>/dev/null || true\n\
             pi -p --model tencent-token-plan/deepseek-v4.1-flash-1214 @/path/to/spec.md \"Implement the feature\"",
        )
        .unwrap();
        assert_eq!(parsed.prompt.as_deref(), Some("Implement the feature"));
        assert_eq!(parsed.file_args, vec!["/path/to/spec.md"]);
        assert_eq!(parsed.session_id, None);
        assert_eq!(parsed.name, None);
        assert!(!parsed.continue_session);

        let chained = parse_pi_run(
            "cd /tmp/repo && TENCENT_TOKEN_PLAN_API_KEY=secret pi -p --model foo \"Fix   bug\"",
        )
        .unwrap();
        assert_eq!(chained.prompt.as_deref(), Some("Fix bug"));
        assert!(chained.file_args.is_empty());

        let after_separator = parse_pi_run("pi -p -- --not-a-flag").unwrap();
        assert_eq!(after_separator.prompt.as_deref(), Some("--not-a-flag"));
    }

    #[test]
    fn parses_pi_flags_and_rejects_non_session_invocations() {
        let session = parse_pi_run("pi --session ses-123").unwrap();
        assert_eq!(session.session_id.as_deref(), Some("ses-123"));
        let session_eq = parse_pi_run("pi --session-id=ses-456").unwrap();
        assert_eq!(session_eq.session_id.as_deref(), Some("ses-456"));
        let named = parse_pi_run("pi --name \"My Session\"").unwrap();
        assert_eq!(named.name.as_deref(), Some("My Session"));
        let continued = parse_pi_run("pi -c").unwrap();
        assert!(continued.continue_session);
        let continued_long = parse_pi_run("pi --continue --session-dir /tmp/pi").unwrap();
        assert!(continued_long.continue_session);

        assert!(parse_pi_run("pi -p --model foo").is_none());
        for command in [
            "pi --no-session \"hello\"",
            "pi --help",
            "pi -h",
            "pi --version",
            "pi -v",
            "pi --list-models",
            "pi --export session.jsonl",
            "pi auth check",
            "pi config",
            "pi mcp list",
            "which pi",
            "echo pi",
            "git checkout -b feature/pi-session-support",
        ] {
            assert!(parse_pi_run(command).is_none(), "should reject: {command}");
        }

        assert!(command_mentions_pi("source ~/.zshrc\npi -p hi"));
        assert!(command_mentions_pi("pi --help"));
        assert!(!command_mentions_pi("which pi"));
        assert!(!command_mentions_pi("echo pi"));
        assert!(!command_mentions_pi(
            "git checkout -b feature/pi-session-support"
        ));
    }

    fn test_pi_session(
        id: &str,
        first_message: &str,
        directory: &str,
        created_at: i64,
        updated_at: i64,
    ) -> Session {
        Session {
            id: id.to_owned(),
            app_type: AppType::Pi,
            file_name: format!("{id}.jsonl"),
            file_path: PathBuf::from(format!("/tmp/{id}.jsonl")),
            created_at,
            updated_at,
            message_count: 3,
            first_message: first_message.to_owned(),
            last_message: String::new(),
            directory: Some(PathBuf::from(directory)),
            uuid: None,
            kind: SessionKind::Main,
            parent_session_id: None,
            agent_type: None,
            archived: false,
            is_worktree: false,
        }
    }

    #[test]
    fn matches_pi_sessions_by_workspace_time_prompt_name_and_ids() {
        let base = 1_760_000_000_000i64;
        let sessions = vec![
            test_pi_session(
                "session-abcdef",
                "Implement the feature cleanly",
                "/tmp/project",
                base,
                base,
            ),
            test_pi_session(
                "wrong-workspace",
                "Implement the feature cleanly",
                "/tmp/other",
                base + 1_000,
                base + 1_000,
            ),
            test_pi_session(
                "early-session",
                "Implement the feature cleanly",
                "/tmp/project",
                base - 10_000,
                base - 10_000,
            ),
            test_pi_session(
                "mismatch-session",
                "Something else",
                "/tmp/project",
                base + 2_000,
                base + 2_000,
            ),
            test_pi_session(
                "named-session",
                "Named Title",
                "/tmp/project",
                base + 3_000,
                base + 3_000,
            ),
            test_pi_session(
                "file-session",
                "spec.md",
                "/tmp/project",
                base + 500,
                base + 500,
            ),
            test_pi_session(
                "continue-session",
                "Continue this conversation",
                "/tmp/project",
                base - 1_000_000,
                base + 50_000,
            ),
        ];

        let matched = find_linked_pi_session(
            &sessions,
            "pi -p \"Implement the feature\"",
            Some("/tmp/project/"),
            base,
        )
        .unwrap();
        assert_eq!(matched.app_type, AppType::Pi);
        assert_eq!(matched.session_id, "session-abcdef");
        assert_eq!(matched.title, "Implement the feature cleanly");
        assert_eq!(matched.message_count, Some(3));

        let by_path = find_linked_pi_session(
            &sessions,
            "pi --session /tmp/session-abcdef.jsonl",
            Some("/tmp/other"),
            base + 10_000_000,
        )
        .unwrap();
        assert_eq!(by_path.session_id, "session-abcdef");

        let by_prefix =
            find_linked_pi_session(&sessions, "pi --session session-", None, base).unwrap();
        assert_eq!(by_prefix.session_id, "session-abcdef");

        let by_explicit =
            find_linked_pi_session(&sessions, "pi --session-id=named-session", None, 0).unwrap();
        assert_eq!(by_explicit.session_id, "named-session");

        assert!(
            find_linked_pi_session(
                &sessions,
                "pi --session missing-id \"Implement the feature\"",
                Some("/tmp/project"),
                base,
            )
            .is_none()
        );

        let by_name = find_linked_pi_session(
            &sessions,
            "pi --name \"Named Title\"",
            Some("/tmp/project"),
            base,
        )
        .unwrap();
        assert_eq!(by_name.session_id, "named-session");

        let by_file = find_linked_pi_session(
            &sessions,
            "pi @/path/to/spec.md",
            Some("/tmp/project"),
            base,
        )
        .unwrap();
        assert_eq!(by_file.session_id, "file-session");

        let by_continue = find_linked_pi_session(
            &sessions,
            "pi -c \"Continue this conversation\"",
            Some("/tmp/project"),
            base,
        )
        .unwrap();
        assert_eq!(by_continue.session_id, "continue-session");

        let by_file_with_prompt = find_linked_pi_session(
            &sessions,
            "pi -p @/path/to/spec.md \"Summarize this\"",
            Some("/tmp/project"),
            base,
        )
        .unwrap();
        assert_eq!(by_file_with_prompt.session_id, "file-session");

        assert!(
            find_linked_pi_session(
                &sessions,
                "pi -p \"Implement the feature\"",
                Some("/tmp/project"),
                base + 200_000,
            )
            .is_none()
        );
    }

    #[test]
    fn parses_shell_prefixes_cd_redirections_and_piped_print_mode() {
        let env_prefix =
            parse_pi_run("FOO=1 env -u BAR pi --session ses-1 -p --model foo \"Hello\"").unwrap();
        assert_eq!(env_prefix.session_id.as_deref(), Some("ses-1"));
        assert_eq!(env_prefix.prompt.as_deref(), Some("Hello"));
        assert!(env_prefix.print_mode);

        let changed_dir = parse_pi_run("cd -P /tmp/repo && pi -p --model foo \"Run\"").unwrap();
        assert_eq!(changed_dir.working_dir.as_deref(), Some("/tmp/repo"));

        let background = parse_pi_run("sleep 1 & pi -p --model foo \"After\"").unwrap();
        assert_eq!(background.prompt.as_deref(), Some("After"));

        let redirects =
            parse_pi_run("pi -p --model foo -- \"Build it\" > /tmp/out 2>/tmp/err").unwrap();
        assert_eq!(redirects.prompt.as_deref(), Some("Build it"));
        assert!(!redirects.has_stdin_input);

        let output_redirect = parse_pi_run("pi -p --model foo \"Build it\" &>/tmp/all").unwrap();
        assert_eq!(output_redirect.prompt.as_deref(), Some("Build it"));
        assert!(!output_redirect.has_stdin_input);

        let piped = parse_pi_run("printf hi | pi -p --model foo").unwrap();
        assert!(piped.print_mode);
        assert!(piped.has_stdin_input);
        assert!(piped.prompt.is_none());

        let redirected = parse_pi_run("pi -p --model foo < input.txt").unwrap();
        assert!(redirected.has_stdin_input);

        let heredoc = parse_pi_run("pi -p --model foo <<EOF").unwrap();
        assert!(heredoc.has_stdin_input);

        assert!(parse_pi_run("echo hi || pi -p --model foo").is_none());
        assert!(parse_pi_run("echo hi && pi -p --model foo").is_none());
    }

    #[test]
    fn keeps_quoted_redirection_like_prompts_and_consumes_quoted_targets() {
        let angle_prompt = parse_pi_run("pi -p \"<task> do X\"").unwrap();
        assert_eq!(angle_prompt.prompt.as_deref(), Some("<task> do X"));
        assert!(!angle_prompt.has_stdin_input);

        let output_like_prompt = parse_pi_run("pi -p \"> quote\"").unwrap();
        assert_eq!(output_like_prompt.prompt.as_deref(), Some("> quote"));
        assert!(!output_like_prompt.has_stdin_input);

        let quoted_target = parse_pi_run("pi -p \"Build it\" > \"out file.log\"").unwrap();
        assert_eq!(quoted_target.prompt.as_deref(), Some("Build it"));
        assert!(!quoted_target.has_stdin_input);

        let quoted_input = parse_pi_run("pi -p \"Build it\" < \"in file.log\"").unwrap();
        assert_eq!(quoted_input.prompt.as_deref(), Some("Build it"));
        assert!(quoted_input.has_stdin_input);
    }

    #[test]
    fn chains_relative_cd_directories() {
        let chained = parse_pi_run("cd /tmp/repo && cd sub && pi -p \"hello\"").unwrap();
        assert_eq!(chained.working_dir.as_deref(), Some("/tmp/repo/sub"));
        assert_eq!(chained.prompt.as_deref(), Some("hello"));

        let absolute = parse_pi_run("cd /tmp/repo && cd /tmp/other && pi -p \"hello\"").unwrap();
        assert_eq!(absolute.working_dir.as_deref(), Some("/tmp/other"));
    }

    #[test]
    fn window_links_delayed_cd_and_canonical_workspace_sessions() {
        let base = 1_760_000_000_000i64;
        let sessions = vec![
            test_pi_session(
                "session-abcdef",
                "Implement the feature cleanly",
                "/tmp/project",
                base,
                base,
            ),
            test_pi_session(
                "wrong-workspace",
                "Implement the feature cleanly",
                "/tmp/other",
                base + 1_000,
                base + 1_000,
            ),
        ];
        let delayed = find_linked_pi_session_in_window(
            &sessions,
            "pi -p \"Implement the feature\"",
            Some("/tmp/project"),
            base,
            base + 200_000,
            None,
        )
        .unwrap();
        assert_eq!(delayed.session_id, "session-abcdef");

        let cd_absolute = find_linked_pi_session_in_window(
            &sessions,
            "cd /tmp/other && pi -p \"Implement the feature\"",
            Some("/tmp/project"),
            base,
            base,
            None,
        )
        .unwrap();
        assert_eq!(cd_absolute.session_id, "wrong-workspace");

        let scoped = vec![
            test_pi_session("root-session", "Scope prompt", "/tmp/project", base, base),
            test_pi_session(
                "sub-session",
                "Scope prompt",
                "/tmp/project/sub",
                base,
                base,
            ),
        ];
        let cd_relative = find_linked_pi_session(
            &scoped,
            "cd sub && pi -p \"Scope prompt\"",
            Some("/tmp/project"),
            base,
        )
        .unwrap();
        assert_eq!(cd_relative.session_id, "sub-session");

        let temp = tempdir().unwrap();
        let canonical = temp.path().canonicalize().unwrap();
        let canonical_sessions = vec![test_pi_session(
            "canonical-session",
            "Canonical prompt",
            canonical.to_str().unwrap(),
            base,
            base,
        )];
        let matched = find_linked_pi_session(
            &canonical_sessions,
            "pi -p \"Canonical prompt\"",
            Some(temp.path().to_str().unwrap()),
            base,
        )
        .unwrap();
        assert_eq!(matched.session_id, "canonical-session");
    }

    #[test]
    fn detects_unlinked_pi_commands_in_tool_uses() {
        let tool_input = json!({"CommandLine": "pi -p \"hello\""})
            .as_object()
            .cloned();
        let mut linked = SessionMessage::text(MessageType::ToolUse, "", "");
        linked.tool_name = Some("run_command".into());
        linked.tool_input = tool_input.clone();
        linked.linked_session = Some(LinkedSession {
            app_type: AppType::Pi,
            session_id: "pi-1".into(),
            title: "hello".into(),
            message_count: Some(1),
        });
        assert!(!has_unlinked_pi_command(&[linked]));

        for input in [
            json!({"CommandLine": "pi --help"}),
            json!({"command": "pi --no-session \"hello\""}),
        ] {
            let mut message = SessionMessage::text(MessageType::ToolUse, "", "");
            message.tool_name = Some("run_command".into());
            message.tool_input = input.as_object().cloned();
            assert!(!has_unlinked_pi_command(&[message]));
        }

        let mut unlinked = SessionMessage::text(MessageType::ToolUse, "", "");
        unlinked.tool_name = Some("BASH".into());
        unlinked.tool_input = json!({"command": "cd sub && pi -p \"hello\""})
            .as_object()
            .cloned();
        assert!(has_unlinked_pi_command(&[unlinked]));

        let mut result = SessionMessage::text(MessageType::ToolResult, "", "");
        result.tool_name = Some("bash".into());
        result.tool_input = tool_input;
        assert!(!has_unlinked_pi_command(&[result]));
    }

    #[test]
    fn fingerprints_pi_sessions_root_and_depth_one_directories() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("sessions");
        assert!(sessions_dir_fingerprint(&root).is_none());

        std::fs::create_dir_all(root.join("a/nested")).unwrap();
        std::fs::create_dir_all(root.join("b")).unwrap();
        std::fs::write(root.join("file.jsonl"), "{}").unwrap();
        let fingerprint = sessions_dir_fingerprint(&root).unwrap();
        let paths = fingerprint
            .iter()
            .map(|(path, _)| path.clone())
            .collect::<Vec<_>>();
        assert!(paths.contains(&root));
        assert!(paths.contains(&root.join("a")));
        assert!(paths.contains(&root.join("b")));
        assert!(!paths.contains(&root.join("a/nested")));
        assert!(!paths.contains(&root.join("file.jsonl")));
        let mut sorted = paths.clone();
        sorted.sort();
        assert_eq!(paths, sorted);
    }
}
