use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use chrono::{TimeZone as _, Utc};
use rusqlite::{Connection, OpenFlags, OptionalExtension as _, params};
use serde_json::{Map, Value, json};

use crate::{
    AppType, LinkedSession, MessageType, Session, SessionDetail, SessionMessage,
    model::{SessionKind, TokenUsage, ToolOutput},
};

use super::SessionProvider;
use super::pi::{PiProvider, command_mentions_pi, find_linked_pi_session_in_window};

#[derive(Debug, Clone)]
pub struct OpenCodeProvider {
    database_path: PathBuf,
    include_archived: bool,
    pi_sessions_dir: Option<PathBuf>,
}

#[derive(Debug)]
struct SessionRow {
    id: String,
    project_id: Option<String>,
    directory: String,
    title: String,
    created_at: i64,
    updated_at: i64,
    message_count: usize,
    parent_id: Option<String>,
    archived: bool,
    agent: String,
}

impl Default for OpenCodeProvider {
    fn default() -> Self {
        Self {
            database_path: dirs::home_dir()
                .unwrap_or_default()
                .join(".local/share/opencode/opencode.db"),
            include_archived: false,
            pi_sessions_dir: Some(PiProvider::default_sessions_dir()),
        }
    }
}

impl OpenCodeProvider {
    pub fn with_database_path(database_path: PathBuf) -> Self {
        Self {
            database_path,
            include_archived: false,
            pi_sessions_dir: Some(PiProvider::default_sessions_dir()),
        }
    }

    pub fn with_include_archived(mut self, include_archived: bool) -> Self {
        self.include_archived = include_archived;
        self
    }

    pub fn with_pi_sessions_dir(mut self, path: Option<PathBuf>) -> Self {
        self.pi_sessions_dir = path;
        self
    }

    fn connection(&self) -> Result<Connection> {
        Connection::open_with_flags(&self.database_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("open OpenCode database {}", self.database_path.display()))
    }

    fn tables(connection: &Connection) -> Result<Vec<(&'static str, &'static str)>> {
        let mut tables = Vec::new();
        for (sessions, messages) in [("session_v2", "session_message"), ("session", "message")] {
            if connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
                [sessions],
                |row| row.get::<_, bool>(0),
            )? {
                tables.push((sessions, messages));
            }
        }
        Ok(tables)
    }

    fn worktree_directory(directory: &str) -> &str {
        directory.trim_end_matches('/')
    }

    fn has_column(connection: &Connection, table: &str, column: &str) -> bool {
        let Ok(mut statement) = connection.prepare(&format!("PRAGMA table_info({table})")) else {
            return false;
        };
        let Ok(columns) = statement.query_map([], |row| row.get::<_, String>(1)) else {
            return false;
        };
        columns.flatten().any(|name| name == column)
    }

    fn worktree_index(connection: &Connection) -> HashSet<(String, String)> {
        let exists = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'worktree')",
                [],
                |row| row.get::<_, bool>(0),
            )
            .unwrap_or(false);
        if !exists {
            return HashSet::new();
        }
        let mut index = HashSet::new();
        // OpenCode also records each project's main checkout in `worktree` (with an
        // empty strategy). Only exclude the main root via `project.worktree`, and
        // require the linked-worktree strategy so the synthetic `global` project
        // cannot be mistaken for a worktree.
        let has_projects = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'project')",
                [],
                |row| row.get::<_, bool>(0),
            )
            .unwrap_or(false);
        let query = if has_projects {
            "SELECT w.project_id, w.directory, COALESCE(w.strategy, ''), COALESCE(p.worktree, '') \
             FROM worktree w LEFT JOIN project p ON p.id = w.project_id"
        } else {
            "SELECT project_id, directory, COALESCE(strategy, ''), '' FROM worktree"
        };
        let Ok(mut statement) = connection.prepare(query) else {
            return index;
        };
        let Ok(rows) = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        }) else {
            return index;
        };
        for (project_id, directory, strategy, project_root) in rows.flatten() {
            let directory = Self::worktree_directory(&directory);
            let project_root = Self::worktree_directory(&project_root);
            if strategy != "git" || (!project_root.is_empty() && directory == project_root) {
                continue;
            }
            index.insert((project_id, directory.to_owned()));
        }
        index
    }

    pub(crate) fn is_v2_session(&self, session_id: &str) -> Result<bool> {
        let connection = self.connection()?;
        if !Self::tables(&connection)?
            .iter()
            .any(|(table, _)| *table == "session_v2")
        {
            return Ok(false);
        }
        Ok(connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM session_v2 WHERE id = ?1)",
            [session_id],
            |row| row.get(0),
        )?)
    }

    fn iso_time(timestamp: i64) -> String {
        Utc.timestamp_millis_opt(timestamp)
            .single()
            .unwrap_or_else(Utc::now)
            .to_rfc3339()
    }

    fn provider_name(value: Option<&Value>) -> Option<String> {
        value
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|provider| !provider.is_empty())
            .map(str::to_owned)
    }

    fn model_pair(value: Option<&Value>) -> (Option<String>, Option<String>) {
        let name = |model: &str| {
            let model = model.trim();
            (!model.is_empty()).then(|| model.to_owned())
        };
        match value {
            Some(Value::String(model)) => (name(model), None),
            Some(Value::Object(map)) => {
                let model = map
                    .get("modelID")
                    .or_else(|| map.get("model"))
                    .or_else(|| map.get("id"))
                    .and_then(Value::as_str)
                    .and_then(name);
                let provider = model.as_ref().and_then(|_| {
                    Self::provider_name(map.get("providerID").or_else(|| map.get("provider_id")))
                });
                (model, provider)
            }
            _ => (None, None),
        }
    }

    fn message_model(data: &Value) -> (Option<String>, Option<String>) {
        let (model, mut provider) =
            Self::model_pair(data.get("modelID").or_else(|| data.get("model")));
        // Message rows may store modelID and providerID as sibling fields.
        if model.is_some()
            && provider.is_none()
            && data.get("modelID").is_some_and(Value::is_string)
        {
            provider =
                Self::provider_name(data.get("providerID").or_else(|| data.get("provider_id")));
        }
        (model, provider)
    }

    fn token_usage(data: &Value) -> Option<TokenUsage> {
        let tokens = data.get("tokens")?;
        let input = tokens.get("input").and_then(Value::as_u64);
        let output = tokens.get("output").and_then(Value::as_u64);
        let reasoning = tokens.get("reasoning").and_then(Value::as_u64);
        let cache_read_tokens = tokens.pointer("/cache/read").and_then(Value::as_u64);
        let cache_write = tokens.pointer("/cache/write").and_then(Value::as_u64);
        let reported_total = tokens.get("total").and_then(Value::as_u64);
        // OpenCode initializes usage to zero before a request has completed.
        if ![
            input,
            output,
            reasoning,
            cache_read_tokens,
            cache_write,
            reported_total,
        ]
        .into_iter()
        .flatten()
        .any(|count| count > 0)
        {
            return None;
        }
        let add = |a: Option<u64>, b: Option<u64>| a?.checked_add(b?);
        // Stored input excludes cache reads/writes; stored output excludes reasoning.
        let input_tokens = add(add(input, cache_read_tokens), cache_write);
        let output_tokens = add(output, reasoning);
        Some(TokenUsage {
            input_tokens,
            output_tokens,
            total_tokens: reported_total.or_else(|| add(input_tokens, output_tokens)),
            cache_read_tokens,
        })
    }

    fn parse_message(
        data: &Value,
        parts: &[Value],
        timestamp: i64,
        inherited: Option<(String, Option<String>)>,
    ) -> Vec<SessionMessage> {
        let role = data
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("assistant");
        let usage = (role == "assistant")
            .then(|| Self::token_usage(data))
            .flatten();
        let (model, model_provider) = match Self::message_model(data) {
            (Some(model), provider) => (Some(model), provider),
            (None, _) => match inherited {
                Some((model, provider)) => (Some(model), provider),
                None => (None, None),
            },
        };
        let response_start = data
            .get("time")
            .and_then(|time| time.get("created"))
            .and_then(Value::as_i64);
        let response_end = data
            .get("time")
            .and_then(|time| time.get("completed").or_else(|| time.get("streamed")))
            .and_then(Value::as_i64);
        let mut content = Vec::new();
        let mut reasoning = Vec::new();
        let mut tool_parts = Vec::new();

        for part in parts {
            match part.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                        content.push(text.to_owned())
                    }
                }
                Some("reasoning") => {
                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                        reasoning.push(text.to_owned())
                    }
                }
                Some("tool") => tool_parts.push(part),
                _ => {}
            }
        }

        if role == "assistant" && !tool_parts.is_empty() {
            return tool_parts
                .into_iter()
                .enumerate()
                .map(|(index, tool)| {
                    let state = tool.get("state").and_then(Value::as_object);
                    let mut message = SessionMessage::text(
                        MessageType::ToolUse,
                        Self::iso_time(timestamp),
                        if index == 0 {
                            content.join("\n\n")
                        } else {
                            String::new()
                        },
                    );
                    message.tool_name = Some(
                        tool.get("tool")
                            .and_then(Value::as_str)
                            .unwrap_or("tool")
                            .to_owned(),
                    );
                    message.tool_input = state
                        .and_then(|value| value.get("input"))
                        .and_then(Value::as_object)
                        .cloned()
                        .or_else(|| Some(Map::new()));
                    message.tool_output = state
                        .and_then(|value| value.get("output").or_else(|| value.get("error")))
                        .map(|output| ToolOutput {
                            output: Some(if let Some(text) = output.as_str() {
                                text.to_owned()
                            } else {
                                serde_json::to_string_pretty(output).unwrap_or_default()
                            }),
                            preview: None,
                            truncated: false,
                            extra: Map::new(),
                        });
                    message.call_id = tool
                        .get("callID")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    message.reasoning_content =
                        (index == 0 && !reasoning.is_empty()).then(|| reasoning.join("\n\n"));
                    if let Some(state) = state {
                        if let Some(status) = state.get("status") {
                            message.metadata.insert("subtype".into(), status.clone());
                        }
                        if message.tool_name.as_deref() == Some("task") {
                            message.sub_agent_session_id = state
                                .get("metadata")
                                .and_then(|metadata| metadata.get("sessionId"))
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                        }
                    }
                    let part_time = tool.get("time").and_then(Value::as_object).or_else(|| {
                        state
                            .and_then(|state| state.get("time"))
                            .and_then(Value::as_object)
                    });
                    if let Some(time) = part_time {
                        let start = time
                            .get("start")
                            .or_else(|| time.get("created"))
                            .and_then(Value::as_i64);
                        let end = time
                            .get("end")
                            .or_else(|| time.get("completed"))
                            .and_then(Value::as_i64);
                        if let Some(start) = start {
                            message
                                .metadata
                                .insert(crate::timeline::META_START_MS.into(), json!(start));
                        }
                        if let Some(end) = end {
                            message
                                .metadata
                                .insert(crate::timeline::META_END_MS.into(), json!(end));
                        }
                        if let Some(ran) = time.get("ran").and_then(Value::as_i64) {
                            message
                                .metadata
                                .insert("opencode_tool_ran_ms".into(), json!(ran));
                        }
                    }
                    message.model = model.clone();
                    message.model_provider = model_provider.clone();
                    if index == 0 {
                        if let Some(start) = response_start {
                            message.metadata.insert(
                                crate::timeline::META_RESPONSE_START_MS.into(),
                                json!(start),
                            );
                        }
                        if let Some(end) = response_end {
                            message
                                .metadata
                                .insert(crate::timeline::META_RESPONSE_END_MS.into(), json!(end));
                        }
                        message.usage = usage.clone();
                        crate::attachments::normalize(
                            &mut message,
                            Some(&Value::Array(parts.to_vec())),
                        );
                    }
                    message
                })
                .collect();
        }

        let mut message = SessionMessage::text(
            if role == "user" {
                MessageType::User
            } else {
                MessageType::Assistant
            },
            Self::iso_time(timestamp),
            content.join("\n\n"),
        );
        message.reasoning_content = (!reasoning.is_empty()).then(|| reasoning.join("\n\n"));
        message.model = model;
        message.model_provider = model_provider;
        message.usage = usage;
        if role == "assistant" {
            if let Some(start) = response_start {
                message
                    .metadata
                    .insert(crate::timeline::META_START_MS.into(), json!(start));
            }
            if let Some(end) = response_end {
                message
                    .metadata
                    .insert(crate::timeline::META_END_MS.into(), json!(end));
            }
        }
        crate::attachments::normalize(&mut message, Some(&Value::Array(parts.to_vec())));
        vec![message]
    }

    fn base_session(&self, row: SessionRow, worktrees: &HashSet<(String, String)>) -> Session {
        let kind = if row.parent_id.is_some() {
            SessionKind::Subagent
        } else {
            SessionKind::Main
        };
        let directory = PathBuf::from(&row.directory);
        let normalized_directory = Self::worktree_directory(&row.directory);
        let is_worktree = row.project_id.as_deref().is_some_and(|project_id| {
            worktrees.contains(&(project_id.to_owned(), normalized_directory.to_owned()))
        }) || crate::workspace::is_git_worktree(&directory);
        // Keep the session role visible for subagents; older databases may lack the column.
        let (title, parsed_agent) = if kind == SessionKind::Subagent {
            row.title
                .strip_suffix(" subagent)")
                .and_then(|title| title.rsplit_once(" (@"))
                .map(|(title, role)| (title.to_owned(), Some(role.to_owned())))
                .unwrap_or_else(|| (row.title.clone(), None))
        } else {
            (row.title.clone(), None)
        };
        let agent_type = if kind == SessionKind::Subagent {
            let column_agent = row.agent.trim();
            (!column_agent.is_empty())
                .then(|| column_agent.to_owned())
                .or(parsed_agent)
        } else {
            None
        };
        Session {
            id: row.id,
            app_type: AppType::OpenCode,
            file_name: title.clone(),
            file_path: self.database_path.clone(),
            created_at: row.created_at,
            updated_at: row.updated_at,
            message_count: row.message_count,
            first_message: title,
            last_message: String::new(),
            directory: Some(directory),
            uuid: None,
            kind,
            parent_session_id: row.parent_id,
            agent_type,
            archived: row.archived,
            is_worktree,
        }
    }
}

impl SessionProvider for OpenCodeProvider {
    fn app_type(&self) -> AppType {
        AppType::OpenCode
    }
    fn is_available(&self) -> bool {
        self.database_path.exists()
    }

    fn sessions(&self) -> Result<Vec<Session>> {
        let connection = self.connection()?;
        let tables = Self::tables(&connection)?;
        let worktrees = Self::worktree_index(&connection);
        let has_v2 = tables.iter().any(|(table, _)| *table == "session_v2");
        let mut sessions = Vec::new();
        for (table, messages) in tables {
            // A migrated row is authoritative even when archived in v2.
            let exclude_migrated = if table == "session" && has_v2 {
                "AND NOT EXISTS (SELECT 1 FROM session_v2 v WHERE v.id = s.id)"
            } else {
                ""
            };
            let project_id = if Self::has_column(&connection, table, "project_id") {
                "s.project_id"
            } else {
                "NULL"
            };
            let agent_column = if Self::has_column(&connection, table, "agent") {
                "COALESCE(s.agent, '')"
            } else {
                "''"
            };
            let mut statement = connection.prepare(&format!(
                "SELECT s.id, s.directory, COALESCE(s.title, ''), s.time_created, s.time_updated, \
                 (SELECT COUNT(*) FROM {messages} m WHERE m.session_id = s.id), s.parent_id, \
                 (s.time_archived IS NOT NULL), {project_id}, {agent_column} \
                 FROM {table} s WHERE (?1 OR s.time_archived IS NULL) {exclude_migrated}"
            ))?;
            let rows = statement.query_map(params![self.include_archived], |row| {
                Ok(SessionRow {
                    id: row.get(0)?,
                    directory: row.get(1)?,
                    title: row.get(2)?,
                    created_at: row.get(3)?,
                    updated_at: row.get(4)?,
                    message_count: row.get::<_, i64>(5)? as usize,
                    parent_id: row.get(6)?,
                    archived: row.get(7)?,
                    project_id: row.get(8)?,
                    agent: row.get(9)?,
                })
            })?;
            for row in rows {
                sessions.push(self.base_session(row?, &worktrees));
            }
        }
        sessions.sort_by_key(|session| std::cmp::Reverse(session.updated_at));
        Ok(sessions)
    }

    fn session_detail(&self, session_id: &str) -> Result<Option<SessionDetail>> {
        let connection = self.connection()?;
        let worktrees = Self::worktree_index(&connection);
        for (table, _) in Self::tables(&connection)? {
            let project_id = if Self::has_column(&connection, table, "project_id") {
                "project_id"
            } else {
                "NULL"
            };
            let agent_column = if Self::has_column(&connection, table, "agent") {
                "COALESCE(agent, '')"
            } else {
                "''"
            };
            let row = connection.query_row(
                &format!("SELECT id, directory, COALESCE(title, ''), time_created, time_updated, parent_id, \
                 (time_archived IS NOT NULL), {project_id}, {agent_column} FROM {table} WHERE id = ?1"),
                params![session_id],
                |row| Ok(SessionRow {
                    id: row.get(0)?, directory: row.get(1)?, title: row.get(2)?,
                    created_at: row.get(3)?, updated_at: row.get(4)?,
                    message_count: 0, parent_id: row.get(5)?, archived: row.get(6)?,
                    project_id: row.get(7)?, agent: row.get(8)?,
                }),
            ).optional()?;
            let Some(row) = row else { continue };
            let mut messages = if table == "session_v2" {
                Self::v2_messages(&connection, session_id)?
            } else {
                Self::legacy_messages(&connection, session_id)?
            };
            let mut children =
                connection.prepare(&format!("SELECT id FROM {table} WHERE parent_id = ?1"))?;
            let child_ids = children
                .query_map(params![session_id], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<std::collections::HashSet<_>>>()?;
            for message in &mut messages {
                if message
                    .sub_agent_session_id
                    .as_ref()
                    .is_some_and(|id| !child_ids.contains(id))
                {
                    message.sub_agent_session_id = None;
                }
            }
            let mut session = self.base_session(row, &worktrees);
            self.link_pi_sessions(&mut messages, session.directory.as_deref());
            session.message_count = messages.len();
            session.last_message = messages
                .last()
                .and_then(|message| message.content.clone())
                .unwrap_or_default();
            return Ok(Some(SessionDetail {
                subtree_usage: None,
                session,
                messages,
            }));
        }
        Ok(None)
    }
}

impl OpenCodeProvider {
    fn link_pi_sessions(&self, messages: &mut [SessionMessage], session_directory: Option<&Path>) {
        let Some(pi_sessions_dir) = self.pi_sessions_dir.as_deref() else {
            return;
        };
        let has_candidate = messages
            .iter()
            .any(|message| shell_command_line(message).is_some_and(command_mentions_pi));
        if !has_candidate || !pi_sessions_dir.is_dir() {
            return;
        }
        let pi_sessions = PiProvider::with_sessions_dir(pi_sessions_dir.to_path_buf())
            .sessions()
            .unwrap_or_default();
        for message in messages {
            if message.message_type != MessageType::ToolUse || message.linked_session.is_some() {
                continue;
            }
            let Some(command_line) = shell_command_line(message) else {
                continue;
            };
            if !command_mentions_pi(command_line) {
                continue;
            }
            let Some(start_ms) = metadata_i64(message, crate::timeline::META_START_MS)
                .or_else(|| parse_rfc3339_ms(&message.timestamp))
            else {
                continue;
            };
            let anchor_ms = metadata_i64(message, "opencode_tool_ran_ms").unwrap_or(start_ms);
            let end_ms = metadata_i64(message, crate::timeline::META_END_MS);
            let workspace = effective_pi_workspace(message.tool_input.as_ref(), session_directory);
            message.linked_session = find_linked_pi_session_in_window(
                &pi_sessions,
                command_line,
                workspace.as_deref(),
                start_ms,
                anchor_ms,
                end_ms,
            );
        }
    }

    fn legacy_messages(connection: &Connection, session_id: &str) -> Result<Vec<SessionMessage>> {
        let mut parts_statement = connection.prepare(
            "SELECT data FROM part WHERE session_id = ?1 AND message_id = ?2 ORDER BY time_created ASC",
        )?;
        let mut message_statement = connection.prepare(
            "SELECT id, time_created, data FROM message WHERE session_id = ?1 ORDER BY time_created ASC",
        )?;
        let message_rows = message_statement.query_map(params![session_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;

        let mut current: Option<(String, Option<String>)> = None;
        let mut messages = Vec::new();
        for result in message_rows {
            let (message_id, timestamp, data_source) = result?;
            let data: Value = serde_json::from_str(&data_source).unwrap_or(Value::Null);
            let (model, provider) = Self::message_model(&data);
            if let Some(model) = model {
                current = Some((model, provider));
            }
            let part_rows = parts_statement.query_map(params![session_id, message_id], |row| {
                row.get::<_, String>(0)
            })?;
            let parts = part_rows
                .filter_map(Result::ok)
                .filter_map(|source| serde_json::from_str(&source).ok())
                .collect::<Vec<Value>>();
            let mut parsed = Self::parse_message(&data, &parts, timestamp, current.clone());
            for message in &mut parsed {
                if message.message_type != MessageType::User {
                    message
                        .metadata
                        .insert("response_id".into(), serde_json::json!(message_id));
                }
            }
            messages.extend(parsed);
        }

        Ok(messages)
    }

    fn v2_messages(connection: &Connection, session_id: &str) -> Result<Vec<SessionMessage>> {
        let has_parts = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'session_part')",
            [],
            |row| row.get::<_, bool>(0),
        )?;
        let mut parts_statement = has_parts
            .then(|| {
                connection.prepare(
                    "SELECT data FROM session_part WHERE session_id = ?1 AND message_id = ?2 ORDER BY ordinal ASC",
                )
            })
            .transpose()?;
        let mut statement = connection.prepare(
            "SELECT id, type, time_created, data FROM session_message WHERE session_id = ?1 ORDER BY seq ASC",
        )?;
        let rows = statement.query_map([session_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        let mut messages = Vec::new();
        let mut model: Option<(String, Option<String>)> = None;
        for row in rows {
            let (message_id, kind, timestamp, source) = row?;
            let mut data: Value = serde_json::from_str(&source)?;
            let (next_model, next_provider) = Self::model_pair(data.get("model"));
            if let Some(next_model) = next_model {
                model = Some((next_model, next_provider));
            }
            if let Some(parts_statement) = parts_statement.as_mut() {
                let has_inline_content = data
                    .get("content")
                    .and_then(Value::as_array)
                    .is_some_and(|content| !content.is_empty());
                if !has_inline_content {
                    let part_rows = parts_statement
                        .query_map(params![session_id, message_id], |row| {
                            row.get::<_, String>(0)
                        })?;
                    let parts = part_rows
                        .filter_map(Result::ok)
                        .filter_map(|part_source| serde_json::from_str(&part_source).ok())
                        .collect::<Vec<Value>>();
                    if !parts.is_empty()
                        && let Some(object) = data.as_object_mut()
                    {
                        object.insert("content".into(), Value::Array(parts));
                    }
                }
            }
            messages.extend(Self::parse_v2_message(
                &kind,
                &data,
                timestamp,
                model.clone(),
            ));
        }
        Ok(messages)
    }

    fn parse_v2_message(
        kind: &str,
        data: &Value,
        timestamp: i64,
        model: Option<(String, Option<String>)>,
    ) -> Vec<SessionMessage> {
        if matches!(kind, "synthetic" | "compaction") {
            let raw_content = data
                .get(if kind == "compaction" {
                    "summary"
                } else {
                    "text"
                })
                .and_then(Value::as_str)
                .unwrap_or_default();
            let mut metadata = Map::new();
            let mut sub_agent_session_id = None;
            if let Some(source_metadata) = data.get("metadata").and_then(Value::as_object) {
                for key in ["source", "state", "agent", "signal"] {
                    if let Some(value) = source_metadata
                        .get(key)
                        .and_then(Value::as_str)
                        .filter(|value| !value.is_empty())
                    {
                        metadata.insert(key.into(), json!(value));
                    }
                }
                if let Some(exit) = source_metadata.get("exit").and_then(Value::as_i64) {
                    metadata.insert("exit_code".into(), json!(exit));
                }
                if let Some(child_id) = source_metadata
                    .get("childID")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                {
                    sub_agent_session_id = Some(child_id.to_owned());
                }
            }
            let mut content = raw_content.to_owned();
            if kind == "synthetic" {
                if let Some((attributes, body)) =
                    strip_outer_xml_tag(raw_content, "background-result")
                {
                    let attributes = parse_xml_attributes(attributes);
                    if let Some(description) =
                        xml_attribute(&attributes, "description").filter(|value| !value.is_empty())
                    {
                        metadata.insert("description".into(), json!(description));
                    }
                    if !metadata.contains_key("state")
                        && let Some(state) =
                            xml_attribute(&attributes, "state").filter(|value| !value.is_empty())
                    {
                        metadata.insert("state".into(), json!(state));
                    }
                    if sub_agent_session_id.is_none()
                        && let Some(session_id) = xml_attribute(&attributes, "sessionID")
                            .filter(|value| !value.is_empty())
                    {
                        sub_agent_session_id = Some(session_id.to_owned());
                    }
                    if let Some(wrapper_kind) =
                        xml_attribute(&attributes, "kind").filter(|value| !value.is_empty())
                    {
                        metadata.insert("kind".into(), json!(wrapper_kind));
                    }
                    content = body;
                } else if let Some((attributes, body)) = strip_outer_xml_tag(raw_content, "shell") {
                    let attributes = parse_xml_attributes(attributes);
                    if let Some(command) =
                        xml_attribute(&attributes, "command").filter(|value| !value.is_empty())
                    {
                        metadata.insert("command".into(), json!(command));
                    }
                    if !metadata.contains_key("state")
                        && let Some(state) =
                            xml_attribute(&attributes, "state").filter(|value| !value.is_empty())
                    {
                        metadata.insert("state".into(), json!(state));
                    }
                    content = body;
                }
            }
            let mut message =
                SessionMessage::text(MessageType::System, Self::iso_time(timestamp), content);
            message.metadata = metadata;
            message.metadata.insert("subtype".into(), json!(kind));
            message.sub_agent_session_id = sub_agent_session_id;
            return vec![message];
        }
        if !matches!(kind, "user" | "assistant") {
            return Vec::new();
        }
        let mut parts = if kind == "user" {
            vec![
                json!({"type":"text", "text":data.get("text").and_then(Value::as_str).unwrap_or_default()}),
            ]
        } else {
            data.get("content")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        };
        let mut tool_files = Vec::new();
        for part in &mut parts {
            if part.get("type").and_then(Value::as_str) == Some("tool") {
                part["tool"] = part.get("name").cloned().unwrap_or(Value::Null);
                part["callID"] = part.get("id").cloned().unwrap_or(Value::Null);
                let mut files = Vec::new();
                if let Some(state) = part.get_mut("state").and_then(Value::as_object_mut) {
                    if let Some(content) = state.get("content").and_then(Value::as_array) {
                        for file in content
                            .iter()
                            .filter(|part| part.get("type").and_then(Value::as_str) == Some("file"))
                        {
                            files.push(json!({"type":"file", "mime":file.get("mime"), "url":file.get("uri")}));
                        }
                        let output = content
                            .iter()
                            .filter_map(|part| part.get("text").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join("\n\n");
                        if !output.is_empty() {
                            state.insert("output".into(), json!(output));
                        }
                    }
                }
                tool_files.push(Value::Array(files));
            }
        }
        if let Some(files) = data.get("files").and_then(Value::as_array) {
            for file in files {
                let mime = file
                    .get("mime")
                    .and_then(Value::as_str)
                    .unwrap_or("application/octet-stream");
                // V2 inline files store raw base64, not a URL.
                let url = file
                    .get("data")
                    .and_then(Value::as_str)
                    .map(|data| format!("data:{mime};base64,{data}"));
                parts.push(
                    json!({"type":"file", "filename":file.get("name"), "mime":mime, "url":url}),
                );
            }
        }
        let mut messages = Self::parse_message(
            &json!({"role":kind, "tokens":data.get("tokens"), "time":data.get("time")}),
            &parts,
            timestamp,
            model,
        );
        for (message, files) in messages.iter_mut().zip(&tool_files) {
            crate::attachments::normalize(message, Some(files));
        }
        messages
    }
}

fn shell_command_line(message: &SessionMessage) -> Option<&str> {
    if message.message_type != MessageType::ToolUse {
        return None;
    }
    let tool_name = message.tool_name.as_deref()?;
    if !["shell", "bash", "run_command"]
        .iter()
        .any(|name| tool_name.eq_ignore_ascii_case(name))
    {
        return None;
    }
    let input = message.tool_input.as_ref()?;
    input
        .get("command")
        .and_then(Value::as_str)
        .filter(|command| !command.trim().is_empty())
        .or_else(|| {
            input
                .get("CommandLine")
                .and_then(Value::as_str)
                .filter(|command| !command.trim().is_empty())
        })
}

fn metadata_i64(message: &SessionMessage, key: &str) -> Option<i64> {
    message.metadata.get(key).and_then(Value::as_i64)
}

fn parse_rfc3339_ms(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value.trim())
        .ok()
        .map(|parsed| parsed.timestamp_millis())
}

fn effective_pi_workspace(
    input: Option<&Map<String, Value>>,
    session_directory: Option<&Path>,
) -> Option<String> {
    let explicit = input.and_then(|input| {
        ["workdir", "cwd"].into_iter().find_map(|key| {
            input
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|path| !path.is_empty())
        })
    });
    if let Some(path) = explicit {
        let path = PathBuf::from(path);
        let resolved = if path.is_relative() {
            session_directory
                .filter(|directory| !directory.as_os_str().is_empty())
                .map(|directory| directory.join(&path))
                .unwrap_or(path)
        } else {
            path
        };
        return Some(resolved.to_string_lossy().into_owned());
    }
    session_directory
        .filter(|directory| !directory.as_os_str().is_empty())
        .map(|directory| directory.to_string_lossy().into_owned())
}

fn strip_outer_xml_tag<'a>(source: &'a str, tag: &str) -> Option<(&'a str, String)> {
    let trimmed = source.trim();
    let rest = trimmed.strip_prefix('<')?.strip_prefix(tag)?;
    if !rest
        .chars()
        .next()
        .is_some_and(|ch| ch == '>' || ch.is_whitespace())
    {
        return None;
    }
    let opening_end = rest.find('>')?;
    let attributes = &rest[..opening_end];
    let inner = &rest[opening_end + 1..];
    let closing = format!("</{tag}>");
    let body = inner.trim_end().strip_suffix(&closing).unwrap_or(inner);
    Some((
        attributes,
        body.trim_matches(|ch| matches!(ch, '\n' | '\r')).to_owned(),
    ))
}

fn parse_xml_attributes(source: &str) -> Vec<(&str, String)> {
    let mut attributes = Vec::new();
    let mut rest = source.trim();
    while !rest.is_empty() {
        let Some(equals) = rest.find('=') else {
            break;
        };
        let key = rest[..equals].trim();
        let after = rest[equals + 1..].trim_start();
        let Some(quote) = after.chars().next().filter(|ch| matches!(ch, '"' | '\'')) else {
            break;
        };
        let value_start = &after[quote.len_utf8()..];
        let Some(end) = value_start.find(quote) else {
            break;
        };
        if !key.is_empty() {
            attributes.push((key, decode_xml_entities(&value_start[..end])));
        }
        rest = &value_start[end + quote.len_utf8()..];
    }
    attributes
}

fn xml_attribute<'a>(attributes: &'a [(&str, String)], key: &str) -> Option<&'a str> {
    attributes
        .iter()
        .find(|(name, _)| *name == key)
        .map(|(_, value)| value.as_str())
}

fn decode_xml_entities(value: &str) -> String {
    value
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

#[derive(Debug, Default)]
struct ParsedOpenCodeRun {
    session_id: Option<String>,
    title: Option<String>,
    prompt: Option<String>,
}

#[derive(Debug)]
struct LinkedSessionRow {
    id: String,
    directory: String,
    title: String,
    time_created: i64,
    message_count: Option<usize>,
}

pub(crate) fn open_linked_db(
    path: &Path,
) -> Option<(Connection, Vec<(&'static str, &'static str)>)> {
    if !path.is_file() {
        return None;
    }
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    let tables = OpenCodeProvider::tables(&connection).ok()?;
    if tables.is_empty() {
        return None;
    }
    Some((connection, tables))
}

fn split_command_line(command_line: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut chars = command_line.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\'' | '"' => {
                in_token = true;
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
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            ch if ch.is_whitespace() => {
                if in_token {
                    tokens.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            ch => {
                in_token = true;
                current.push(ch);
            }
        }
    }
    if in_token {
        tokens.push(current);
    }
    tokens
}

fn non_empty_owned(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn parse_opencode_run(command_line: &str) -> Option<ParsedOpenCodeRun> {
    let tokens = split_command_line(command_line);
    let opencode_index = tokens.iter().position(|token| {
        Path::new(token).file_name().and_then(|name| name.to_str()) == Some("opencode")
    })?;
    let mut index = opencode_index + 1;
    while index < tokens.len() && tokens[index].starts_with('-') {
        index += 1;
    }
    if tokens.get(index).map(String::as_str) != Some("run") {
        return None;
    }
    index += 1;

    let mut parsed = ParsedOpenCodeRun::default();
    let mut prompt_parts = Vec::new();
    while index < tokens.len() {
        let token = &tokens[index];
        if token == "--" {
            prompt_parts.extend(tokens[index + 1..].iter().cloned());
            break;
        }
        if let Some((flag, value)) = token.split_once('=')
            && flag.starts_with('-')
        {
            match flag {
                "-s" | "--session" => parsed.session_id = non_empty_owned(value),
                "--title" => parsed.title = non_empty_owned(value),
                _ => {}
            }
            index += 1;
            continue;
        }
        match token.as_str() {
            "-s" | "--session" => {
                index += 1;
                if let Some(value) = tokens.get(index) {
                    parsed.session_id = non_empty_owned(value);
                }
            }
            "--title" => {
                index += 1;
                if let Some(value) = tokens.get(index) {
                    parsed.title = non_empty_owned(value);
                }
            }
            "-m" | "--model" | "--dir" | "--format" | "--agent" | "--port" | "-f" | "--file" => {
                index += 1;
            }
            token if token.starts_with('-') => {}
            _ => prompt_parts.push(token.clone()),
        }
        index += 1;
    }
    let prompt = prompt_parts.join(" ");
    parsed.prompt = non_empty_owned(&prompt);
    Some(parsed)
}

fn paths_equal(left: &str, right: &str) -> bool {
    left.trim_end_matches('/') == right.trim_end_matches('/')
}

fn row_from_linked_query(row: &rusqlite::Row<'_>) -> rusqlite::Result<LinkedSessionRow> {
    let message_count = row.get::<_, i64>(4)?;
    Ok(LinkedSessionRow {
        id: row.get(0)?,
        directory: row.get(1)?,
        title: row.get(2)?,
        time_created: row.get(3)?,
        message_count: (message_count >= 0).then_some(message_count as usize),
    })
}

fn find_session_by_id(
    conn: &Connection,
    tables: &[(&str, &str)],
    session_id: &str,
) -> Option<LinkedSessionRow> {
    for (table, messages) in tables {
        let row = conn
            .query_row(
                &format!(
                    "SELECT s.id, COALESCE(s.directory, ''), COALESCE(s.title, ''), s.time_created, \
                     (SELECT COUNT(*) FROM {messages} m WHERE m.session_id = s.id) \
                     FROM {table} s WHERE s.id = ?1 LIMIT 1"
                ),
                params![session_id],
                row_from_linked_query,
            )
            .optional()
            .ok()
            .flatten();
        if row.is_some() {
            return row;
        }
    }
    None
}

fn candidate_sessions(
    conn: &Connection,
    tables: &[(&str, &str)],
    timestamp_ms: i64,
) -> Vec<LinkedSessionRow> {
    let start = timestamp_ms.saturating_sub(5000);
    let end = timestamp_ms.saturating_add(180_000);
    let mut candidates = Vec::new();
    for (table, messages) in tables {
        let Ok(mut statement) = conn.prepare(&format!(
            "SELECT s.id, COALESCE(s.directory, ''), COALESCE(s.title, ''), s.time_created, \
             (SELECT COUNT(*) FROM {messages} m WHERE m.session_id = s.id) \
             FROM {table} s WHERE s.time_created BETWEEN ?1 AND ?2"
        )) else {
            continue;
        };
        let Ok(rows) = statement.query_map(params![start, end], row_from_linked_query) else {
            continue;
        };
        candidates.extend(rows.flatten());
    }
    candidates
}

fn json_message_text(data: &Value) -> Option<String> {
    if let Some(text) = data.get("text").and_then(Value::as_str)
        && !text.trim().is_empty()
    {
        return Some(text.to_owned());
    }
    let content = data.get("content")?.as_array()?;
    let text = content
        .iter()
        .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n\n");
    (!text.trim().is_empty()).then_some(text)
}

fn first_user_message_text(
    conn: &Connection,
    sessions_table: &str,
    session_id: &str,
) -> Option<String> {
    if sessions_table == "session_v2" {
        let row = conn
            .query_row(
                "SELECT id, data FROM session_message \
                 WHERE session_id = ?1 AND type = 'user' ORDER BY seq ASC LIMIT 1",
                params![session_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()
            .ok()
            .flatten()?;
        let (message_id, source) = row;
        let data: Value = serde_json::from_str(&source).unwrap_or(Value::Null);
        if let Some(text) = json_message_text(&data) {
            return Some(text);
        }
        let mut statement = conn
            .prepare(
                "SELECT data FROM session_part \
                 WHERE session_id = ?1 AND message_id = ?2 ORDER BY ordinal ASC",
            )
            .ok()?;
        let rows = statement
            .query_map(params![session_id, message_id], |row| {
                row.get::<_, String>(0)
            })
            .ok()?;
        let mut parts = Vec::new();
        for source in rows.flatten() {
            let part: Value = serde_json::from_str(&source).unwrap_or(Value::Null);
            if part.get("type").and_then(Value::as_str) == Some("text")
                && let Some(text) = part.get("text").and_then(Value::as_str)
                && !text.trim().is_empty()
            {
                parts.push(text.to_owned());
            }
        }
        return (!parts.is_empty()).then(|| parts.join("\n\n"));
    }

    let mut statement = conn
        .prepare("SELECT id, data FROM message WHERE session_id = ?1 ORDER BY time_created ASC")
        .ok()?;
    let rows = statement
        .query_map(params![session_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .ok()?;
    for row in rows.flatten() {
        let (message_id, source) = row;
        let data: Value = serde_json::from_str(&source).unwrap_or(Value::Null);
        if data.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let mut parts = Vec::new();
        if let Ok(mut part_statement) = conn.prepare(
            "SELECT data FROM part WHERE session_id = ?1 AND message_id = ?2 ORDER BY time_created ASC",
        ) && let Ok(part_rows) = part_statement
            .query_map(params![session_id, message_id], |row| row.get::<_, String>(0))
        {
            for part_source in part_rows.flatten() {
                let part: Value = serde_json::from_str(&part_source).unwrap_or(Value::Null);
                if part.get("type").and_then(Value::as_str) == Some("text")
                    && let Some(text) = part.get("text").and_then(Value::as_str)
                    && !text.trim().is_empty()
                {
                    parts.push(text.to_owned());
                }
            }
        }
        if parts.is_empty()
            && let Some(text) = json_message_text(&data)
        {
            return Some(text);
        }
        if !parts.is_empty() {
            return Some(parts.join("\n\n"));
        }
    }
    None
}

fn prompt_prefix_matches(prompt: &str, first_user_message: &str) -> bool {
    let prompt = prompt.trim();
    let first_user_message = first_user_message.trim();
    if prompt.is_empty() || first_user_message.is_empty() {
        return false;
    }
    first_user_message.starts_with(prompt) || prompt.starts_with(first_user_message)
}

pub(crate) fn find_linked_opencode_session_with_conn(
    conn: &Connection,
    tables: &[(&str, &str)],
    command_line: &str,
    workspace_path: Option<&str>,
    timestamp_ms: i64,
) -> Option<LinkedSession> {
    let parsed = parse_opencode_run(command_line)?;
    if let Some(session_id) = parsed.session_id.as_deref() {
        let row = find_session_by_id(conn, tables, session_id)?;
        return Some(LinkedSession {
            app_type: AppType::OpenCode,
            session_id: row.id,
            title: row.title,
            message_count: row.message_count,
        });
    }

    let mut candidates = candidate_sessions(conn, tables, timestamp_ms);
    if let Some(workspace_path) = workspace_path
        && !workspace_path.trim().is_empty()
    {
        candidates.retain(|row| paths_equal(&row.directory, workspace_path));
    }
    let mut best: Option<(LinkedSessionRow, bool, bool, u64)> = None;
    for row in candidates {
        let title_matches = parsed
            .title
            .as_deref()
            .is_some_and(|title| row.title == title);
        let prompt_matches = parsed.prompt.as_deref().is_some_and(|prompt| {
            tables.iter().any(|(sessions, _)| {
                first_user_message_text(conn, sessions, &row.id)
                    .is_some_and(|text| prompt_prefix_matches(prompt, &text))
            })
        });
        let distance = row.time_created.abs_diff(timestamp_ms);
        let better = match &best {
            None => true,
            Some((_, best_title, best_prompt, best_distance)) => {
                (title_matches, prompt_matches) > (*best_title, *best_prompt)
                    || ((title_matches, prompt_matches) == (*best_title, *best_prompt)
                        && distance < *best_distance)
            }
        };
        if better {
            best = Some((row, title_matches, prompt_matches, distance));
        }
    }
    let (row, _, _, _) = best?;
    Some(LinkedSession {
        app_type: AppType::OpenCode,
        session_id: row.id,
        title: row.title,
        message_count: row.message_count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn normalizes_usage_without_counting_tool_parts_twice() {
        let tokens =
            json!({"input":100,"output":20,"reasoning":30,"cache":{"read":800,"write":100}});
        let messages = OpenCodeProvider::parse_message(
            &json!({"role":"assistant","tokens":tokens}),
            &[
                json!({"type":"tool","tool":"read","callID":"one"}),
                json!({"type":"tool","tool":"read","callID":"two"}),
                json!({"type":"step-finish","tokens":tokens}),
            ],
            1,
            None,
        );
        let usage = messages[0].usage.as_ref().unwrap();
        assert_eq!(usage.input_tokens, Some(1000));
        assert_eq!(usage.output_tokens, Some(50));
        assert_eq!(usage.total_tokens, Some(1050));
        assert_eq!(usage.cache_read_tokens, Some(800));
        assert_eq!(usage.cache_hit_rate(), Some(80.0));
        assert!(messages[1].usage.is_none());
        assert_eq!(
            TokenUsage::aggregate(messages.iter().filter_map(|message| message.usage.as_ref())),
            Some(usage.clone())
        );
        let user =
            OpenCodeProvider::parse_message(&json!({"role":"user","tokens":tokens}), &[], 1, None);
        assert!(user[0].usage.is_none());
    }

    #[test]
    fn captures_message_and_tool_timing_metadata() {
        let messages = OpenCodeProvider::parse_v2_message(
            "assistant",
            &json!({
                "time": {"created": 1_000, "completed": 5_000},
                "tokens": {"input": 10, "output": 5},
                "content": [
                    {"type": "reasoning", "text": "Thinking"},
                    {"type": "tool", "id": "call-1", "name": "read",
                     "state": {"status": "completed", "input": {"path": "a"}, "time": {"start": 2_000, "end": 3_500, "ran": 2_800}}}
                ]
            }),
            1_000,
            None,
        );
        assert_eq!(messages.len(), 1);
        let tool = &messages[0];
        assert_eq!(tool.metadata["timeline_response_start_ms"], json!(1_000));
        assert_eq!(tool.metadata["timeline_response_end_ms"], json!(5_000));
        assert_eq!(tool.metadata["timeline_start_ms"], json!(2_000));
        assert_eq!(tool.metadata["timeline_end_ms"], json!(3_500));
        assert_eq!(tool.metadata["opencode_tool_ran_ms"], json!(2_800));
        assert_eq!(tool.metadata["subtype"], json!("completed"));
    }

    #[test]
    fn v2_reads_usage_for_text_and_tool_responses() {
        for content in [
            json!([{"type":"text","text":"Done"}]),
            json!([{"type":"tool","name":"read","id":"one"},{"type":"tool","name":"read","id":"two"}]),
        ] {
            let messages = OpenCodeProvider::parse_v2_message(
                "assistant",
                &json!({"content":content,"tokens":{"input":205,"output":138,"reasoning":12,"cache":{"read":62848,"write":0}}}),
                1,
                None,
            );
            let usage = messages[0].usage.as_ref().unwrap();
            assert_eq!(usage.input_tokens, Some(63053));
            assert_eq!(usage.output_tokens, Some(150));
            assert_eq!(usage.total_tokens, Some(63203));
            assert!(messages[1..].iter().all(|message| message.usage.is_none()));
        }
    }

    #[test]
    fn usage_preserves_unknown_fields_and_ignores_initial_zero_values() {
        for data in [
            json!({}),
            json!({"tokens":{}}),
            json!({"tokens":{"input":0,"output":0,"reasoning":0,"cache":{"read":0,"write":0}}}),
        ] {
            assert!(OpenCodeProvider::token_usage(&data).is_none());
        }
        let usage = OpenCodeProvider::token_usage(
            &json!({"tokens":{"input":100,"output":10,"reasoning":0,"total":150}}),
        )
        .unwrap();
        assert_eq!(usage.input_tokens, None);
        assert_eq!(usage.output_tokens, Some(10));
        assert_eq!(usage.total_tokens, Some(150));
        assert_eq!(usage.cache_read_tokens, None);
        assert_eq!(usage.cache_hit_rate(), None);
        let usage = OpenCodeProvider::token_usage(&json!({"tokens":{"input":u64::MAX,"output":-1,"reasoning":0,"cache":{"read":1,"write":0}}})).unwrap();
        assert_eq!(usage.input_tokens, None);
        assert_eq!(usage.output_tokens, None);
        assert_eq!(usage.total_tokens, None);
    }

    #[test]
    fn discovers_v2_sessions_without_duplicates_and_reads_messages_in_sequence() {
        let path = std::env::temp_dir().join(format!("yes-opencode-v2-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let connection = Connection::open(&path).unwrap();
        connection.execute_batch(r#"
            CREATE TABLE session (id TEXT PRIMARY KEY, directory TEXT, title TEXT, time_created INTEGER, time_updated INTEGER, time_archived INTEGER, parent_id TEXT);
            CREATE TABLE message (id TEXT, session_id TEXT, time_created INTEGER, data TEXT);
            CREATE TABLE part (session_id TEXT, message_id TEXT, time_created INTEGER, data TEXT);
            CREATE TABLE session_v2 (id TEXT PRIMARY KEY, directory TEXT, title TEXT, time_created INTEGER, time_updated INTEGER, time_archived INTEGER, parent_id TEXT);
            CREATE TABLE session_message (id TEXT, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, data TEXT);
            INSERT INTO session VALUES ('migrated','/tmp','Old title',1,2,NULL,NULL),
                ('legacy','/tmp','Legacy only',1,2,NULL,NULL), ('archived','/tmp','Old active row',1,2,NULL,NULL);
            INSERT INTO message VALUES ('legacy-message','legacy',1,'{"role":"user"}');
            INSERT INTO part VALUES ('legacy','legacy-message',1,'{"type":"text","text":"Legacy text"}');
            INSERT INTO session_v2 VALUES ('migrated','/tmp','New title',1,3,NULL,NULL),
                ('new','/tmp',NULL,4,5,NULL,NULL), ('child','/tmp','Inspect (@explore subagent)',4,5,NULL,'new'),
                ('archived','/tmp','Archived in v2',1,3,4,NULL);
            INSERT INTO session_message VALUES ('migrated-message','migrated','user',1,1,'{"text":"Migrated text"}'),
                ('assistant','new','assistant',2,10,'{"model":{"id":"v2-model"},"content":[{"type":"reasoning","text":"Thinking"},{"type":"tool","id":"call-1","name":"task","state":{"status":"completed","input":{"description":"Inspect"},"content":[{"type":"text","text":"Tool result"}],"metadata":{"sessionId":"child"}}}]}'),
                ('user','new','user',1,20,'{"text":"New prompt"}'),
                ('system','new','synthetic',3,30,'{"text":"System context"}');
        "#).unwrap();
        let provider = OpenCodeProvider::with_database_path(path.clone());
        let sessions = provider.sessions().unwrap();
        assert_eq!(sessions.len(), 4);
        assert!(
            sessions
                .windows(2)
                .all(|pair| pair[0].updated_at >= pair[1].updated_at)
        );
        assert!(!sessions.iter().any(|session| session.id == "archived"));
        assert!(sessions.iter().all(|session| !session.archived));
        assert_eq!(
            sessions
                .iter()
                .find(|session| session.id == "migrated")
                .unwrap()
                .first_message,
            "New title"
        );
        assert_eq!(
            sessions
                .iter()
                .find(|session| session.id == "new")
                .unwrap()
                .message_count,
            3
        );
        assert!(provider.is_v2_session("migrated").unwrap());
        assert!(!provider.is_v2_session("legacy").unwrap());
        assert!(!provider.is_v2_session("missing").unwrap());
        let detail = provider.session_detail("new").unwrap().unwrap();
        assert_eq!(detail.messages.len(), 3);
        assert_eq!(detail.messages[0].message_type, MessageType::User);
        assert_eq!(detail.messages[0].content.as_deref(), Some("New prompt"));
        let tool = &detail.messages[1];
        assert_eq!(tool.model.as_deref(), Some("v2-model"));
        assert_eq!(tool.reasoning_content.as_deref(), Some("Thinking"));
        assert_eq!(tool.tool_name.as_deref(), Some("task"));
        assert_eq!(tool.call_id.as_deref(), Some("call-1"));
        assert_eq!(tool.tool_input.as_ref().unwrap()["description"], "Inspect");
        assert_eq!(
            tool.tool_output.as_ref().unwrap().output.as_deref(),
            Some("Tool result")
        );
        assert_eq!(tool.sub_agent_session_id.as_deref(), Some("child"));
        assert_eq!(detail.messages[2].message_type, MessageType::System);
        assert_eq!(
            provider
                .session_detail("migrated")
                .unwrap()
                .unwrap()
                .messages[0]
                .content
                .as_deref(),
            Some("Migrated text")
        );
        assert_eq!(
            provider.session_detail("legacy").unwrap().unwrap().messages[0]
                .content
                .as_deref(),
            Some("Legacy text")
        );
        assert!(provider.session_detail("missing").unwrap().is_none());
        let stats = provider.stats().unwrap();
        assert_eq!(stats.total_sessions, 4);
        assert_eq!(stats.total_messages, 5);
        assert_eq!(stats.first_session_date, Some(1));
        assert_eq!(stats.last_session_date, Some(5));
        connection
            .execute_batch("DROP TABLE session; DROP TABLE message; DROP TABLE part;")
            .unwrap();
        assert_eq!(provider.sessions().unwrap().len(), 3);
        assert_eq!(provider.stats().unwrap().total_messages, 4);
        assert!(provider.session_detail("new").unwrap().is_some());
        drop(connection);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn optionally_includes_archived_v2_sessions_with_an_archived_flag() {
        let path =
            std::env::temp_dir().join(format!("yes-opencode-archived-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                r#"
            CREATE TABLE session (id TEXT PRIMARY KEY, directory TEXT, title TEXT, time_created INTEGER, time_updated INTEGER, time_archived INTEGER, parent_id TEXT);
            CREATE TABLE message (id TEXT, session_id TEXT, time_created INTEGER, data TEXT);
            CREATE TABLE part (session_id TEXT, message_id TEXT, time_created INTEGER, data TEXT);
            CREATE TABLE session_v2 (id TEXT PRIMARY KEY, directory TEXT, title TEXT, time_created INTEGER, time_updated INTEGER, time_archived INTEGER, parent_id TEXT);
            CREATE TABLE session_message (id TEXT, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, data TEXT);
            INSERT INTO session VALUES ('active','/tmp','Still active',1,2,NULL,NULL);
            INSERT INTO session_v2 VALUES ('archived','/tmp','Archived in v2',1,3,4,NULL),
                ('active','/tmp','Still active',1,3,NULL,NULL);
            INSERT INTO session_message VALUES ('archived-user','archived','user',1,1,'{"text":"Old prompt"}');
        "#,
            )
            .unwrap();
        let provider =
            OpenCodeProvider::with_database_path(path.clone()).with_include_archived(true);
        let sessions = provider.sessions().unwrap();
        assert_eq!(sessions.len(), 2);
        let archived = sessions
            .iter()
            .filter(|session| session.id == "archived")
            .collect::<Vec<_>>();
        assert_eq!(archived.len(), 1);
        assert!(archived[0].archived);
        assert!(
            !sessions
                .iter()
                .find(|session| session.id == "active")
                .unwrap()
                .archived
        );
        assert_eq!(
            provider
                .session_detail("archived")
                .unwrap()
                .unwrap()
                .messages[0]
                .content
                .as_deref(),
            Some("Old prompt")
        );
        drop(connection);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn marks_sessions_in_deleted_worktree_directories() {
        let root =
            std::env::temp_dir().join(format!("yes-opencode-worktree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("opencode.db");
        let worktree = root.join("deleted-worktree");
        let repository = root.join("main-repository");
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                r#"
            CREATE TABLE session_v2 (id TEXT PRIMARY KEY, project_id TEXT, directory TEXT, title TEXT, time_created INTEGER, time_updated INTEGER, time_archived INTEGER, parent_id TEXT);
            CREATE TABLE session_message (id TEXT, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, data TEXT);
            CREATE TABLE project (id TEXT PRIMARY KEY, worktree TEXT);
            CREATE TABLE worktree (project_id TEXT, directory TEXT, strategy TEXT);
            "#,
            )
            .unwrap();
        for (id, root) in [
            ("project-1", &repository),
            ("project-2", &root.join("other-repository")),
        ] {
            connection
                .execute(
                    "INSERT INTO project VALUES (?1, ?2)",
                    params![id, root.display().to_string()],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO worktree VALUES (?1, ?2, '')",
                    params![id, root.display().to_string()],
                )
                .unwrap();
        }
        connection
            .execute(
                "INSERT INTO worktree VALUES (?1, ?2, 'git')",
                params!["project-1", format!("{}/", worktree.display())],
            )
            .unwrap();
        for (id, project_id, directory, title, updated) in [
            (
                "worktree-session",
                "project-1",
                &worktree,
                "Worktree task",
                3,
            ),
            ("main-session", "project-1", &repository, "Main task", 2),
            ("other-project", "project-2", &worktree, "Other task", 1),
        ] {
            connection
                .execute(
                    "INSERT INTO session_v2 VALUES (?1, ?2, ?3, ?4, ?5, ?5, NULL, NULL)",
                    params![
                        id,
                        project_id,
                        directory.display().to_string(),
                        title,
                        updated
                    ],
                )
                .unwrap();
        }
        connection
            .execute_batch(
                r#"
            INSERT INTO session_message VALUES
                ('m1', 'worktree-session', 'user', 1, 1, '{"text":"Worktree prompt"}'),
                ('m2', 'main-session', 'user', 1, 1, '{"text":"Main prompt"}'),
                ('m3', 'other-project', 'user', 1, 1, '{"text":"Other prompt"}');
            "#,
            )
            .unwrap();
        drop(connection);

        assert!(!worktree.exists());
        let provider = OpenCodeProvider::with_database_path(path);
        let sessions = provider.sessions().unwrap();
        let session = |id: &str| {
            sessions
                .iter()
                .find(|session| session.id == id)
                .unwrap()
                .clone()
        };
        assert!(session("worktree-session").is_worktree);
        assert!(!session("main-session").is_worktree);
        assert!(!session("other-project").is_worktree);
        let detail = provider
            .session_detail("worktree-session")
            .unwrap()
            .unwrap();
        assert!(detail.session.is_worktree);
        assert_eq!(
            detail.session.directory.as_deref(),
            Some(worktree.as_path())
        );
        assert_eq!(
            detail.messages[0].content.as_deref(),
            Some("Worktree prompt")
        );
        assert!(
            !provider
                .session_detail("main-session")
                .unwrap()
                .unwrap()
                .session
                .is_worktree
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn v2_preserves_attachments_errors_and_system_messages() {
        let user = OpenCodeProvider::parse_v2_message(
            "user",
            &json!({
                "text":"See image", "files":[{"name":"image.png", "mime":"image/png", "data":"aGVsbG8=", "source":{"type":"inline"}}]
            }),
            1,
            None,
        );
        assert_eq!(user[0].attachments.len(), 1);
        assert_eq!(user[0].attachments[0].name, "image.png");
        assert_eq!(
            user[0].attachments[0].source,
            crate::AttachmentSource::DataUrl("data:image/png;base64,aGVsbG8=".into())
        );
        let messages = OpenCodeProvider::parse_v2_message(
            "assistant",
            &json!({"content":[
                {"type":"text", "text":"Checking"},
                {"type":"tool", "id":"one", "name":"read", "state":{"status":"completed", "input":{}, "content":[{"type":"text", "text":"Output"}]}},
                {"type":"tool", "id":"two", "name":"read", "state":{"status":"error", "input":{}, "content":[{"type":"file", "mime":"image/png", "uri":"data:image/png;base64,aGVsbG8="}], "error":{"type":"Error", "message":"Cannot read"}}}
            ]}),
            2,
            Some(("model".into(), None)),
        );
        assert_eq!(messages.len(), 2);
        assert!(messages[0].attachments.is_empty());
        assert_eq!(messages[1].attachments.len(), 1);
        assert_eq!(messages[0].content.as_deref(), Some("Checking"));
        assert_eq!(messages[1].content.as_deref(), Some(""));
        assert!(
            messages[1]
                .tool_output
                .as_ref()
                .unwrap()
                .output
                .as_ref()
                .unwrap()
                .contains("Cannot read")
        );
        let summary = OpenCodeProvider::parse_v2_message(
            "compaction",
            &json!({"summary":"Earlier work", "status":"completed"}),
            3,
            None,
        );
        assert_eq!(summary[0].message_type, MessageType::System);
        assert_eq!(summary[0].content.as_deref(), Some("Earlier work"));
        assert!(OpenCodeProvider::parse_v2_message("future-event", &json!({}), 4, None).is_empty());
    }

    #[test]
    fn v2_parses_synthetic_subagent_background_results_and_validates_child_ids() {
        let parsed = OpenCodeProvider::parse_v2_message(
            "synthetic",
            &json!({
                "text": "\n<background-result description=\"Inspect &amp; report\" state=\"completed\" sessionID=\"wrapper-child\" kind=\"subagent\">\n# Report\n\nDone\n</background-result>\n",
                "metadata": {
                    "source": "subagent",
                    "state": "failed",
                    "agent": "General",
                    "childID": "metadata-child"
                }
            }),
            1,
            None,
        );
        assert_eq!(parsed.len(), 1);
        let message = &parsed[0];
        assert_eq!(message.message_type, MessageType::System);
        assert_eq!(message.content.as_deref(), Some("# Report\n\nDone"));
        assert_eq!(message.metadata["subtype"], "synthetic");
        assert_eq!(message.metadata["source"], "subagent");
        assert_eq!(message.metadata["state"], "failed");
        assert_eq!(message.metadata["agent"], "General");
        assert_eq!(message.metadata["description"], "Inspect & report");
        assert_eq!(message.metadata["kind"], "subagent");
        assert_eq!(
            message.sub_agent_session_id.as_deref(),
            Some("metadata-child")
        );

        let wrapper_fallback = OpenCodeProvider::parse_v2_message(
            "synthetic",
            &json!({
                "text": "<background-result description='Fallback' state='running' sessionID='wrapper-child'>\nBody\n</background-result>"
            }),
            1,
            None,
        );
        assert_eq!(wrapper_fallback[0].content.as_deref(), Some("Body"));
        assert_eq!(wrapper_fallback[0].metadata["state"], "running");
        assert_eq!(
            wrapper_fallback[0].sub_agent_session_id.as_deref(),
            Some("wrapper-child")
        );

        let path = std::env::temp_dir().join(format!(
            "yes-opencode-v2-child-validation-{}.db",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                r#"
            CREATE TABLE session_v2 (id TEXT PRIMARY KEY, directory TEXT, title TEXT, time_created INTEGER, time_updated INTEGER, time_archived INTEGER, parent_id TEXT);
            CREATE TABLE session_message (id TEXT, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, data TEXT);
            INSERT INTO session_v2 VALUES ('parent','/tmp','Parent',1,2,NULL,NULL),
                ('child','/tmp','Child (@explore subagent)',1,2,NULL,'parent');
            INSERT INTO session_message VALUES
                ('valid','parent','synthetic',1,1,'{"text":"<background-result sessionID=\"child\">ok</background-result>","metadata":{"source":"subagent"}}'),
                ('unknown','parent','synthetic',2,2,'{"text":"<background-result sessionID=\"other\">no</background-result>","metadata":{"source":"subagent","childID":"missing"}}');
        "#,
            )
            .unwrap();
        drop(connection);
        let provider = OpenCodeProvider::with_database_path(path.clone());
        let detail = provider.session_detail("parent").unwrap().unwrap();
        assert_eq!(
            detail.messages[0].sub_agent_session_id.as_deref(),
            Some("child")
        );
        assert!(detail.messages[1].sub_agent_session_id.is_none());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn v2_parses_synthetic_shell_background_commands() {
        let parsed = OpenCodeProvider::parse_v2_message(
            "synthetic",
            &json!({
                "text": "\n<shell command=\"cargo test &amp;&amp; echo ok\" state=\"completed\">\nall tests passed\n</shell>\n",
                "metadata": {"source": "shell", "exit": 0, "signal": "SIGTERM"}
            }),
            2,
            None,
        );
        assert_eq!(parsed.len(), 1);
        let message = &parsed[0];
        assert_eq!(message.message_type, MessageType::System);
        assert_eq!(message.content.as_deref(), Some("all tests passed"));
        assert_eq!(message.metadata["subtype"], "synthetic");
        assert_eq!(message.metadata["source"], "shell");
        assert_eq!(message.metadata["command"], "cargo test && echo ok");
        assert_eq!(message.metadata["state"], "completed");
        assert_eq!(message.metadata["exit_code"], 0);
        assert_eq!(message.metadata["signal"], "SIGTERM");

        let nonzero = OpenCodeProvider::parse_v2_message(
            "synthetic",
            &json!({
                "text": "<shell command=\"false\" state=\"failed\">\nboom\n</shell>",
                "metadata": {"source": "shell", "exit": 1}
            }),
            3,
            None,
        );
        assert_eq!(nonzero[0].content.as_deref(), Some("boom"));
        assert_eq!(nonzero[0].metadata["exit_code"], 1);
        assert_eq!(nonzero[0].metadata["state"], "failed");
    }

    #[test]
    fn v2_parses_compaction_and_plain_synthetic_messages() {
        let compaction = OpenCodeProvider::parse_v2_message(
            "compaction",
            &json!({"summary": "# Summary\n\nEarlier work", "status": "completed"}),
            4,
            None,
        );
        assert_eq!(compaction.len(), 1);
        assert_eq!(compaction[0].message_type, MessageType::System);
        assert_eq!(
            compaction[0].content.as_deref(),
            Some("# Summary\n\nEarlier work")
        );
        assert_eq!(compaction[0].metadata["subtype"], "compaction");

        let synthetic = OpenCodeProvider::parse_v2_message(
            "synthetic",
            &json!({"text": "Injected context only"}),
            5,
            None,
        );
        assert_eq!(synthetic.len(), 1);
        assert_eq!(synthetic[0].message_type, MessageType::System);
        assert_eq!(
            synthetic[0].content.as_deref(),
            Some("Injected context only")
        );
        assert_eq!(synthetic[0].metadata["subtype"], "synthetic");
        assert!(synthetic[0].metadata.get("source").is_none());
        assert!(synthetic[0].sub_agent_session_id.is_none());
    }

    #[test]
    fn groups_children_and_links_only_existing_child_sessions() {
        let path = std::env::temp_dir().join(format!("yes-opencode-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let connection = Connection::open(&path).unwrap();
        connection.execute_batch(r#"CREATE TABLE session (id TEXT, directory TEXT, title TEXT, time_created INTEGER, time_updated INTEGER, time_archived INTEGER, parent_id TEXT);
            CREATE TABLE message (id TEXT, session_id TEXT, time_created INTEGER, data TEXT);
            CREATE TABLE part (session_id TEXT, message_id TEXT, time_created INTEGER, data TEXT);
            INSERT INTO session VALUES ('parent','/tmp','Project overview',1,2,NULL,NULL),
                ('child','/tmp','Inspect rendering (@explore subagent)',1,2,NULL,'parent'),
                ('other','/tmp','Another session',1,2,NULL,NULL);
            INSERT INTO message VALUES ('message','parent',1,'{"role":"assistant","modelID":"actual-model"}');"#).unwrap();
        for (index, target) in ["child", "missing", "other"].iter().enumerate() {
            let part = json!({"type":"tool","tool":"task","callID":target,"state":{
                "status":"completed","input":{"description":"Inspect rendering"},
                "output":"Done","metadata":{"sessionId":target}
            }});
            connection
                .execute(
                    "INSERT INTO part VALUES ('parent','message',?1,?2)",
                    params![index as i64, part.to_string()],
                )
                .unwrap();
        }
        drop(connection);
        let provider = OpenCodeProvider::with_database_path(path.clone());
        assert!(!provider.is_v2_session("parent").unwrap());
        let sessions = provider.sessions().unwrap();
        let child = sessions
            .iter()
            .find(|session| session.id == "child")
            .unwrap();
        assert_eq!(child.kind, SessionKind::Subagent);
        assert_eq!(child.parent_session_id.as_deref(), Some("parent"));
        assert_eq!(child.first_message, "Inspect rendering");
        assert_eq!(child.agent_type.as_deref(), Some("explore"));
        let detail = provider.session_detail("parent").unwrap().unwrap();
        assert_eq!(detail.messages.len(), 3);
        assert_eq!(
            detail.messages[0].sub_agent_session_id.as_deref(),
            Some("child")
        );
        assert!(
            detail.messages[1..]
                .iter()
                .all(|message| message.sub_agent_session_id.is_none())
        );
        assert!(
            detail
                .messages
                .iter()
                .all(|message| message.model.as_deref() == Some("actual-model"))
        );
        assert_eq!(detail.messages[0].metadata["subtype"], "completed");
        let detail = provider.session_detail("child").unwrap().unwrap();
        assert_eq!(detail.session.parent_session_id, child.parent_session_id);
        assert_eq!(detail.session.first_message, child.first_message);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn preserves_every_tool_call_and_output_without_duplicating_prose() {
        let messages = OpenCodeProvider::parse_message(
            &json!({"role": "assistant"}),
            &[
                json!({"type": "text", "text": "Checking files"}),
                json!({"type": "reasoning", "text": "Need both files"}),
                json!({"type": "tool", "tool": "read", "callID": "one", "state": {"input": {"path": "a"}, "output": "first result"}}),
                json!({"type": "tool", "tool": "read", "callID": "two", "state": {"input": {"path": "b"}, "output": {"ok": true}}}),
            ],
            1,
            Some(("model".into(), None)),
        );
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].call_id.as_deref(), Some("one"));
        assert_eq!(messages[1].call_id.as_deref(), Some("two"));
        assert_eq!(messages[1].tool_input.as_ref().unwrap()["path"], "b");
        assert_eq!(
            messages[0].tool_output.as_ref().unwrap().output.as_deref(),
            Some("first result")
        );
        assert_eq!(
            serde_json::from_str::<Value>(
                messages[1]
                    .tool_output
                    .as_ref()
                    .unwrap()
                    .output
                    .as_ref()
                    .unwrap()
            )
            .unwrap(),
            json!({"ok": true})
        );
        assert_eq!(messages[0].content.as_deref(), Some("Checking files"));
        assert_eq!(
            messages[0].reasoning_content.as_deref(),
            Some("Need both files")
        );
        assert!(
            messages[1]
                .content
                .as_deref()
                .unwrap_or_default()
                .is_empty()
        );
        assert!(messages[1].reasoning_content.is_none());
        assert!(
            messages
                .iter()
                .all(|message| message.model.as_deref() == Some("model"))
        );
        let user = OpenCodeProvider::parse_message(
            &json!({"role": "user"}),
            &[json!({"type": "text", "text": "hello"})],
            1,
            None,
        );
        assert_eq!(user.len(), 1);
        assert_eq!(user[0].message_type, MessageType::User);
        assert_eq!(user[0].content.as_deref(), Some("hello"));
    }

    #[test]
    fn accepts_both_opencode_model_shapes() {
        assert_eq!(
            OpenCodeProvider::model_pair(Some(&json!("claude-4"))),
            (Some("claude-4".into()), None)
        );
        assert_eq!(
            OpenCodeProvider::model_pair(Some(&json!({"providerID":"x", "modelID":"gpt-5"}))),
            (Some("gpt-5".into()), Some("x".into()))
        );
        assert_eq!(
            OpenCodeProvider::model_pair(Some(&json!({"provider_id":"y", "id":"gpt-6"}))),
            (Some("gpt-6".into()), Some("y".into()))
        );
        assert_eq!(
            OpenCodeProvider::message_model(&json!({"model":{"providerID":"z","modelID":"gpt-7"}})),
            (Some("gpt-7".into()), Some("z".into()))
        );
        assert_eq!(
            OpenCodeProvider::message_model(&json!({"model":"gpt-8"})),
            (Some("gpt-8".into()), None)
        );
        assert_eq!(
            OpenCodeProvider::model_pair(Some(&json!({"providerID":"x","modelID":"  gpt-9  "}))),
            (Some("gpt-9".into()), Some("x".into()))
        );
        assert_eq!(
            OpenCodeProvider::model_pair(Some(&json!({"providerID":"x","modelID":"   "}))),
            (None, None)
        );
        assert_eq!(
            OpenCodeProvider::model_pair(Some(&json!("   "))),
            (None, None)
        );
        assert_eq!(
            OpenCodeProvider::message_model(&json!({"modelID":"   ","providerID":"x"})),
            (None, None)
        );
    }

    #[test]
    fn legacy_messages_inherit_model_provider_and_reset_on_string_model() {
        let path = std::env::temp_dir().join(format!(
            "yes-opencode-v1-provider-{}.db",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                r#"
            CREATE TABLE session (id TEXT PRIMARY KEY, directory TEXT, title TEXT, time_created INTEGER, time_updated INTEGER, time_archived INTEGER, parent_id TEXT);
            CREATE TABLE message (id TEXT, session_id TEXT, time_created INTEGER, data TEXT);
            CREATE TABLE part (session_id TEXT, message_id TEXT, time_created INTEGER, data TEXT);
            INSERT INTO session VALUES ('ses', '/tmp', 'Provider', 1, 2, NULL, NULL);
            INSERT INTO message VALUES
                ('m1', 'ses', 1, '{"role":"assistant","modelID":"gpt-5","providerID":"x"}'),
                ('m2', 'ses', 2, '{"role":"assistant"}'),
                ('m3', 'ses', 3, '{"role":"assistant","model":{"providerID":"y","modelID":"gpt-6"}}'),
                ('m4', 'ses', 4, '{"role":"assistant","modelID":"gpt-7"}'),
                ('m5', 'ses', 5, '{"role":"assistant"}');
        "#,
            )
            .unwrap();
        drop(connection);
        let provider = OpenCodeProvider::with_database_path(path.clone());
        let messages = provider.session_detail("ses").unwrap().unwrap().messages;
        let pairs = messages
            .iter()
            .map(|message| (message.model.as_deref(), message.model_provider.as_deref()))
            .collect::<Vec<_>>();
        assert_eq!(
            pairs,
            vec![
                (Some("gpt-5"), Some("x")),
                (Some("gpt-5"), Some("x")),
                (Some("gpt-6"), Some("y")),
                (Some("gpt-7"), None),
                (Some("gpt-7"), None),
            ]
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn v2_messages_inherit_model_provider_and_reset_when_missing() {
        let path = std::env::temp_dir().join(format!(
            "yes-opencode-v2-provider-{}.db",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                r#"
            CREATE TABLE session_v2 (id TEXT PRIMARY KEY, directory TEXT, title TEXT, time_created INTEGER, time_updated INTEGER, time_archived INTEGER, parent_id TEXT);
            CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, data TEXT);
            INSERT INTO session_v2 VALUES ('ses', '/tmp', 'Provider', 1, 2, NULL, NULL);
            INSERT INTO session_message VALUES
                ('u1', 'ses', 'user', 1, 1, '{"text":"hello"}'),
                ('a1', 'ses', 'assistant', 2, 2, '{"model":{"id":"gpt-5","providerID":"x"},"content":[{"type":"text","text":"one"}]}'),
                ('u2', 'ses', 'user', 3, 3, '{"text":"next"}'),
                ('a2', 'ses', 'assistant', 4, 4, '{"model":{"id":"gpt-6"},"content":[{"type":"text","text":"two"}]}'),
                ('u3', 'ses', 'user', 5, 5, '{"text":"after"}');
        "#,
            )
            .unwrap();
        drop(connection);
        let provider = OpenCodeProvider::with_database_path(path.clone());
        let messages = provider.session_detail("ses").unwrap().unwrap().messages;
        let pairs = messages
            .iter()
            .map(|message| (message.model.as_deref(), message.model_provider.as_deref()))
            .collect::<Vec<_>>();
        assert_eq!(
            pairs,
            vec![
                (None, None),
                (Some("gpt-5"), Some("x")),
                (Some("gpt-5"), Some("x")),
                (Some("gpt-6"), None),
                (Some("gpt-6"), None),
            ]
        );
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn file_parts_preserve_images_and_other_resources() {
        let messages = OpenCodeProvider::parse_message(
            &json!({"role":"user"}),
            &[
                json!({"type":"file","mime":"image/png","filename":"image.png","url":"file:///tmp/image.png"}),
                json!({"type":"file","mime":"application/pdf","filename":"doc.pdf","url":"file:///tmp/doc.pdf"}),
            ],
            0,
            None,
        );
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].attachments.len(), 2);
    }
    #[test]
    fn tool_messages_keep_file_parts_even_with_source_metadata() {
        let messages = OpenCodeProvider::parse_message(
            &json!({"role":"assistant"}),
            &[
                json!({"type":"tool","tool":"read","state":{"status":"completed"}}),
                json!({"type":"file","mime":"application/pdf","filename":"doc.pdf","url":"file:///tmp/doc.pdf","source":{"type":"file","path":"doc.pdf"}}),
            ],
            0,
            None,
        );
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].attachments.len(), 1);
    }

    #[test]
    fn v2_reads_externalized_session_parts() {
        let path =
            std::env::temp_dir().join(format!("yes-opencode-v2-parts-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                r#"
            CREATE TABLE session_v2 (id TEXT PRIMARY KEY, directory TEXT, title TEXT, time_created INTEGER, time_updated INTEGER, time_archived INTEGER, parent_id TEXT);
            CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, data TEXT);
            CREATE TABLE session_part (message_id TEXT NOT NULL, session_id TEXT NOT NULL, ordinal INTEGER NOT NULL, type TEXT NOT NULL, call_id TEXT, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL);
            INSERT INTO session_v2 VALUES ('ses-1', '/tmp', 'External parts', 1, 2, NULL, NULL);
            INSERT INTO session_message VALUES
                ('msg-user', 'ses-1', 'user', 1, 10, '{"text":"Hello"}'),
                ('msg-step', 'ses-1', 'assistant', 2, 20, '{"model":{"id":"deepseek-v4.1-flash"},"content":[],"tokens":{"input":100,"output":20,"reasoning":5,"cache":{"read":50,"write":0}}}'),
                ('msg-final', 'ses-1', 'assistant', 3, 30, '{"model":{"id":"deepseek-v4.1-flash"},"content":[],"tokens":{"input":200,"output":30,"reasoning":0,"cache":{"read":0,"write":0}}}');
            INSERT INTO session_part VALUES
                ('msg-step', 'ses-1', 1, 'tool', 'call-1', 22, 23, '{"type":"tool","id":"call-1","name":"read","state":{"status":"completed","input":{"path":"a.txt"},"content":[{"type":"text","text":"file body"}]}}'),
                ('msg-step', 'ses-1', 0, 'reasoning', NULL, 21, 21, '{"type":"reasoning","text":"Need to read"}'),
                ('msg-final', 'ses-1', 0, 'reasoning', NULL, 31, 31, '{"type":"reasoning","text":"Done thinking"}'),
                ('msg-final', 'ses-1', 1, 'text', NULL, 32, 32, '{"type":"text","text":"Final answer"}');
        "#,
            )
            .unwrap();
        let provider = OpenCodeProvider::with_database_path(path.clone());
        let detail = provider.session_detail("ses-1").unwrap().unwrap();
        assert_eq!(detail.messages.len(), 3);
        assert_eq!(detail.messages[0].message_type, MessageType::User);
        assert_eq!(detail.messages[0].content.as_deref(), Some("Hello"));
        assert_eq!(detail.messages[1].message_type, MessageType::ToolUse);
        assert_eq!(
            detail.messages[1].reasoning_content.as_deref(),
            Some("Need to read")
        );
        assert_eq!(detail.messages[1].tool_name.as_deref(), Some("read"));
        assert_eq!(
            detail.messages[1]
                .tool_output
                .as_ref()
                .and_then(|out| out.output.as_deref()),
            Some("file body")
        );
        assert_eq!(detail.messages[2].message_type, MessageType::Assistant);
        assert_eq!(
            detail.messages[2].reasoning_content.as_deref(),
            Some("Done thinking")
        );
        assert_eq!(detail.messages[2].content.as_deref(), Some("Final answer"));
        assert_eq!(detail.session.last_message, "Final answer");
        drop(connection);
        std::fs::remove_file(path).unwrap();
    }

    fn linked_session_db() -> (
        tempfile::TempDir,
        Connection,
        Vec<(&'static str, &'static str)>,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let connection = Connection::open(temp.path().join("opencode.db")).unwrap();
        connection
            .execute_batch(
                r#"
            CREATE TABLE session (id TEXT PRIMARY KEY, directory TEXT, title TEXT, time_created INTEGER, time_updated INTEGER, time_archived INTEGER, parent_id TEXT);
            CREATE TABLE message (id TEXT, session_id TEXT, time_created INTEGER, data TEXT);
            CREATE TABLE part (session_id TEXT, message_id TEXT, time_created INTEGER, data TEXT);
            CREATE TABLE session_v2 (id TEXT PRIMARY KEY, directory TEXT, title TEXT, time_created INTEGER, time_updated INTEGER, time_archived INTEGER, parent_id TEXT);
            CREATE TABLE session_message (id TEXT, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, data TEXT);
            "#,
            )
            .unwrap();
        let tables = OpenCodeProvider::tables(&connection).unwrap();
        (temp, connection, tables)
    }

    #[test]
    fn linked_session_resolves_explicit_session_flag() {
        let (_temp, connection, tables) = linked_session_db();
        connection
            .execute_batch(
                r#"
            INSERT INTO session_v2 VALUES
                ('ses_explicit', '/tmp/project', 'Explicit title', 1, 2, NULL, NULL),
                ('ses_other', '/tmp/project', 'Other title', 100000, 100001, NULL, NULL);
            INSERT INTO session_message VALUES
                ('msg-1', 'ses_explicit', 'user', 1, 1, '{"text":"do the thing"}'),
                ('msg-2', 'ses_explicit', 'assistant', 2, 2, '{"content":[{"type":"text","text":"done"}]}'),
                ('msg-3', 'ses_other', 'user', 1, 100000, '{"text":"do the thing"}');
            "#,
            )
            .unwrap();
        let linked = find_linked_opencode_session_with_conn(
            &connection,
            &tables,
            "opencode run -s ses_explicit \"do the thing\"",
            Some("/tmp/somewhere-else"),
            100_000,
        )
        .unwrap();
        assert_eq!(linked.app_type, AppType::OpenCode);
        assert_eq!(linked.session_id, "ses_explicit");
        assert_eq!(linked.title, "Explicit title");
        assert_eq!(linked.message_count, Some(2));

        let linked = find_linked_opencode_session_with_conn(
            &connection,
            &tables,
            "opencode run --session=ses_other --title \"Ignored title\" \"do the thing\"",
            None,
            0,
        )
        .unwrap();
        assert_eq!(linked.session_id, "ses_other");
        assert_eq!(linked.message_count, Some(1));
    }

    #[test]
    fn linked_session_resolves_timestamp_directory_and_prompt_match() {
        let (_temp, connection, tables) = linked_session_db();
        connection
            .execute_batch(
                r#"
            INSERT INTO session_v2 VALUES
                ('ses_wrong_dir', '/tmp/other', 'Deploy', 100000, 100001, NULL, NULL),
                ('ses_closer', '/tmp/project', 'Something else', 101000, 101001, NULL, NULL),
                ('ses_prompt', '/tmp/project', 'Untitled', 105000, 105001, NULL, NULL),
                ('ses_too_old', '/tmp/project', 'Deploy', 1, 2, NULL, NULL);
            INSERT INTO session_message VALUES
                ('m1', 'ses_wrong_dir', 'user', 1, 100000, '{"text":"Please deploy the app now"}'),
                ('m2', 'ses_closer', 'user', 1, 101000, '{"text":"unrelated request"}'),
                ('m3', 'ses_prompt', 'user', 1, 105000, '{"text":"Please deploy the app now"}'),
                ('m4', 'ses_too_old', 'user', 1, 1, '{"text":"Please deploy the app now"}');
            "#,
            )
            .unwrap();
        let linked = find_linked_opencode_session_with_conn(
            &connection,
            &tables,
            "opencode run -m gpt-5 --dir /tmp/project --format json \"Please deploy the app\"",
            Some("/tmp/project/"),
            100_000,
        )
        .unwrap();
        assert_eq!(linked.session_id, "ses_prompt");
        assert_eq!(linked.title, "Untitled");
        assert_eq!(linked.message_count, Some(1));

        let linked = find_linked_opencode_session_with_conn(
            &connection,
            &tables,
            "opencode run --title \"Something else\" \"unrelated\"",
            Some("/tmp/project"),
            100_000,
        )
        .unwrap();
        assert_eq!(linked.session_id, "ses_closer");
    }

    #[test]
    fn linked_session_ignores_non_run_commands_and_missing_db() {
        let (_temp, connection, tables) = linked_session_db();
        connection
            .execute_batch(
                r#"
            INSERT INTO session_v2 VALUES
                ('ses_1', '/tmp/project', 'Title', 100000, 100001, NULL, NULL);
            INSERT INTO session_message VALUES
                ('m1', 'ses_1', 'user', 1, 100000, '{"text":"hello"}');
            "#,
            )
            .unwrap();
        for command in [
            "opencode --help",
            "opencode --version",
            "opencode models",
            "ls -la",
        ] {
            assert!(
                find_linked_opencode_session_with_conn(
                    &connection,
                    &tables,
                    command,
                    None,
                    100_000,
                )
                .is_none(),
                "expected no link for {command}"
            );
        }
        let missing = tempfile::tempdir()
            .unwrap()
            .path()
            .join("missing-opencode.db");
        assert!(open_linked_db(&missing).is_none());
    }

    fn write_linked_pi_session(dir: &Path, id: &str, timestamp: &str, cwd: &str, prompt: &str) {
        let path = dir.join(format!("--tmp-project--/2026-01-01T00-00-00_{id}.jsonl"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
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
        std::fs::write(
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
    fn v2_links_pi_shell_tools_to_pi_sessions() {
        let temp = tempfile::tempdir().unwrap();
        let database_path = temp.path().join("opencode.db");
        let pi_sessions = temp.path().join("pi-sessions");
        let tool_ms = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:10.000Z")
            .unwrap()
            .timestamp_millis();
        write_linked_pi_session(
            &pi_sessions,
            "pi-v2",
            "2026-01-01T00:00:11.000Z",
            "/tmp/opencode-v2",
            "V2 linked prompt",
        );
        let connection = Connection::open(&database_path).unwrap();
        connection
            .execute_batch(
                r#"
            CREATE TABLE session (id TEXT PRIMARY KEY, directory TEXT, title TEXT, time_created INTEGER, time_updated INTEGER, time_archived INTEGER, parent_id TEXT);
            CREATE TABLE message (id TEXT, session_id TEXT, time_created INTEGER, data TEXT);
            CREATE TABLE part (session_id TEXT, message_id TEXT, time_created INTEGER, data TEXT);
            CREATE TABLE session_v2 (id TEXT PRIMARY KEY, directory TEXT, title TEXT, time_created INTEGER, time_updated INTEGER, time_archived INTEGER, parent_id TEXT);
            CREATE TABLE session_message (id TEXT, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, data TEXT);
            "#,
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO session_v2 VALUES (?1, ?2, ?3, ?4, ?5, NULL, NULL)",
                params![
                    "ses_v2",
                    "/tmp/opencode-v2",
                    "V2 task",
                    tool_ms - 10_000,
                    tool_ms
                ],
            )
            .unwrap();
        let data = json!({
            "content": [{
                "type": "tool",
                "id": "call-v2",
                "name": "shell",
                "state": {
                    "status": "completed",
                    "input": {"CommandLine": "pi -p --model foo \"V2 linked prompt\""},
                    "time": {"start": tool_ms, "end": tool_ms + 5_000, "ran": tool_ms + 1_000}
                }
            }]
        });
        connection
            .execute(
                "INSERT INTO session_message VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    "msg-v2",
                    "ses_v2",
                    "assistant",
                    1,
                    tool_ms,
                    data.to_string()
                ],
            )
            .unwrap();
        drop(connection);

        let provider = OpenCodeProvider::with_database_path(database_path)
            .with_pi_sessions_dir(Some(pi_sessions));
        let detail = provider.session_detail("ses_v2").unwrap().unwrap();
        let tool = detail
            .messages
            .iter()
            .find(|message| message.message_type == MessageType::ToolUse)
            .unwrap();
        assert_eq!(
            tool.metadata["opencode_tool_ran_ms"],
            json!(tool_ms + 1_000)
        );
        let linked = tool.linked_session.as_ref().unwrap();
        assert_eq!(linked.app_type, AppType::Pi);
        assert_eq!(linked.session_id, "pi-v2");
        assert_eq!(linked.title, "V2 linked prompt");
    }

    #[test]
    fn legacy_links_pi_shell_tools_with_relative_cwd() {
        let temp = tempfile::tempdir().unwrap();
        let database_path = temp.path().join("opencode.db");
        let pi_sessions = temp.path().join("pi-sessions");
        let tool_ms = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:10.000Z")
            .unwrap()
            .timestamp_millis();
        write_linked_pi_session(
            &pi_sessions,
            "pi-legacy",
            "2026-01-01T00:00:10.500Z",
            "/tmp/opencode-legacy/subdir",
            "Legacy linked prompt",
        );
        let connection = Connection::open(&database_path).unwrap();
        connection
            .execute_batch(
                r#"
            CREATE TABLE session (id TEXT PRIMARY KEY, directory TEXT, title TEXT, time_created INTEGER, time_updated INTEGER, time_archived INTEGER, parent_id TEXT);
            CREATE TABLE message (id TEXT, session_id TEXT, time_created INTEGER, data TEXT);
            CREATE TABLE part (session_id TEXT, message_id TEXT, time_created INTEGER, data TEXT);
            CREATE TABLE session_v2 (id TEXT PRIMARY KEY, directory TEXT, title TEXT, time_created INTEGER, time_updated INTEGER, time_archived INTEGER, parent_id TEXT);
            CREATE TABLE session_message (id TEXT, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, data TEXT);
            "#,
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO session VALUES (?1, ?2, ?3, ?4, ?5, NULL, NULL)",
                params![
                    "ses_legacy",
                    "/tmp/opencode-legacy",
                    "Legacy task",
                    tool_ms - 10_000,
                    tool_ms
                ],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO message VALUES (?1, ?2, ?3, ?4)",
                params![
                    "msg-legacy",
                    "ses_legacy",
                    tool_ms,
                    json!({"role": "assistant"}).to_string()
                ],
            )
            .unwrap();
        let part = json!({
            "type": "tool",
            "tool": "bash",
            "callID": "call-legacy",
            "state": {
                "status": "completed",
                "input": {
                    "command": "pi -p --model foo \"Legacy linked prompt\"",
                    "cwd": "subdir"
                },
                "time": {"start": tool_ms, "end": tool_ms + 2_000}
            }
        });
        connection
            .execute(
                "INSERT INTO part VALUES (?1, ?2, ?3, ?4)",
                params!["ses_legacy", "msg-legacy", tool_ms, part.to_string()],
            )
            .unwrap();
        drop(connection);

        let provider = OpenCodeProvider::with_database_path(database_path.clone())
            .with_pi_sessions_dir(Some(pi_sessions));
        let detail = provider.session_detail("ses_legacy").unwrap().unwrap();
        let tool = detail
            .messages
            .iter()
            .find(|message| message.message_type == MessageType::ToolUse)
            .unwrap();
        let linked = tool.linked_session.as_ref().unwrap();
        assert_eq!(linked.app_type, AppType::Pi);
        assert_eq!(linked.session_id, "pi-legacy");
        assert_eq!(linked.title, "Legacy linked prompt");

        let missing_dir_provider = OpenCodeProvider::with_database_path(database_path)
            .with_pi_sessions_dir(Some(temp.path().join("missing-pi-sessions")));
        let unlinked = missing_dir_provider
            .session_detail("ses_legacy")
            .unwrap()
            .unwrap();
        assert!(
            unlinked
                .messages
                .iter()
                .all(|message| message.linked_session.is_none())
        );
    }

    #[test]
    fn session_agent_column_supplies_subagent_type_without_title_suffix() {
        let path =
            std::env::temp_dir().join(format!("yes-opencode-agent-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                r#"
            CREATE TABLE session_v2 (
                id TEXT PRIMARY KEY, directory TEXT, title TEXT, time_created INTEGER,
                time_updated INTEGER, time_archived INTEGER, parent_id TEXT, agent TEXT
            );
            CREATE TABLE session_message (
                id TEXT, session_id TEXT, type TEXT, seq INTEGER, time_created INTEGER, data TEXT
            );
            INSERT INTO session_v2 VALUES
                ('parent', '/tmp', 'Main', 1, 2, NULL, NULL, 'build'),
                ('child', '/tmp', 'Inspect layout', 1, 2, NULL, 'parent', 'explorer');
            "#,
            )
            .unwrap();
        drop(connection);
        let provider = OpenCodeProvider::with_database_path(path.clone());
        let sessions = provider.sessions().unwrap();
        let child = sessions
            .iter()
            .find(|session| session.id == "child")
            .unwrap();
        assert_eq!(child.first_message, "Inspect layout");
        assert_eq!(child.agent_type.as_deref(), Some("explorer"));
        let main = sessions
            .iter()
            .find(|session| session.id == "parent")
            .unwrap();
        assert_eq!(main.agent_type, None);
        let _ = std::fs::remove_file(&path);
    }
}
