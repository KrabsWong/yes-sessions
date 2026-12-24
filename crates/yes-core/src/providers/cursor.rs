use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
    time::UNIX_EPOCH,
};

use anyhow::{Context, Result};
use chrono::{DateTime, FixedOffset, Local, NaiveDateTime, SecondsFormat, TimeZone, Utc};
use regex::Regex;
use rusqlite::{Connection, OpenFlags, OptionalExtension as _, params, types::Value as SqlValue};
use serde_json::{Map, Value};
use walkdir::WalkDir;

use crate::{
    AppType, AttachmentSource, MessageType, Session, SessionAttachment, SessionDetail,
    SessionMessage,
    model::{SessionKind, TokenUsage, ToolOutput},
};

use super::SessionProvider;

const MAX_EDIT_DIFF_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone)]
pub struct CursorProvider {
    projects_roots: Vec<PathBuf>,
    host_sessions_root: Option<PathBuf>,
    state_db_paths: Vec<PathBuf>,
    logs_root: Option<PathBuf>,
    log_usage_cache: Arc<Mutex<Option<LogUsageCache>>>,
}

#[derive(Debug, Clone)]
struct LogUsageEvent {
    timestamp_ms: i64,
    timestamp: String,
    model: Option<String>,
    usage: TokenUsage,
}

#[derive(Debug, Clone)]
struct LogUsageCache {
    signature: Vec<(PathBuf, u64, i64)>,
    events: HashMap<String, Vec<LogUsageEvent>>,
}

#[derive(Debug, Clone, Default)]
struct DbMeta {
    id: String,
    title: Option<String>,
    subtitle: Option<String>,
    created_at: i64,
    updated_at: i64,
    model: Option<String>,
    directory: Option<PathBuf>,
    archived: bool,
    is_subagent: bool,
    agent_type: Option<String>,
    is_draft: bool,
    bubble_count: usize,
    context_tokens_used: Option<u64>,
    db_path: PathBuf,
}

impl DbMeta {
    fn new(id: &str, db_path: &Path) -> Self {
        Self {
            id: id.to_owned(),
            db_path: db_path.to_path_buf(),
            ..Default::default()
        }
    }

    fn merge_missing(&mut self, other: DbMeta) {
        if self.bubble_count == 0 && other.bubble_count > 0 {
            self.db_path = other.db_path;
        }
        if self.title.is_none() {
            self.title = other.title;
        }
        if self.subtitle.is_none() {
            self.subtitle = other.subtitle;
        }
        if self.model.is_none() {
            self.model = other.model;
        }
        if self.directory.is_none() {
            self.directory = other.directory;
        }
        if self.agent_type.is_none() {
            self.agent_type = other.agent_type;
        }
        if self.context_tokens_used.is_none() {
            self.context_tokens_used = other.context_tokens_used;
        }
        self.created_at = if self.created_at > 0 {
            if other.created_at > 0 {
                self.created_at.min(other.created_at)
            } else {
                self.created_at
            }
        } else {
            other.created_at
        };
        self.updated_at = self.updated_at.max(other.updated_at);
        self.archived |= other.archived;
        self.is_subagent |= other.is_subagent;
        self.is_draft |= other.is_draft;
        self.bubble_count = self.bubble_count.max(other.bubble_count);
    }
}

#[derive(Debug, Clone)]
struct TranscriptFile {
    id: String,
    path: PathBuf,
    project_encoded: String,
    modified: i64,
    kind: SessionKind,
    parent_session_id: Option<String>,
    agent_type: Option<String>,
}

#[derive(Debug, Default)]
struct TranscriptSummary {
    title: Option<String>,
    created_at: i64,
}

impl Default for CursorProvider {
    fn default() -> Self {
        let home = dirs::home_dir().unwrap_or_default();
        let data_dir =
            dirs::data_dir().unwrap_or_else(|| home.join("Library").join("Application Support"));
        let grok_home = std::env::var_os("GROK_HOME")
            .map(PathBuf::from)
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| home.join(".grok"));
        let agent_host_root = grok_home.join("agent-host-daemon");
        Self {
            projects_roots: vec![
                agent_host_root.join("projects"),
                home.join(".cursor").join("projects"),
            ],
            host_sessions_root: Some(agent_host_root.join("sessions")),
            state_db_paths: default_state_db_paths(),
            logs_root: Some(data_dir.join("Cursor").join("logs")),
            log_usage_cache: Arc::new(Mutex::new(None)),
        }
    }
}

fn default_state_db_paths() -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let data_dir =
        dirs::data_dir().unwrap_or_else(|| home.join("Library").join("Application Support"));
    let user_root = data_dir.join("Cursor").join("User");
    let mut paths = vec![user_root.join("globalStorage").join("state.vscdb")];
    let profiles = user_root.join("profiles");
    if let Ok(entries) = fs::read_dir(profiles) {
        let mut extra = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path().join("globalStorage").join("state.vscdb"))
            .filter(|path| path.is_file())
            .collect::<Vec<_>>();
        extra.sort();
        paths.extend(extra);
    }
    paths
}

impl CursorProvider {
    pub fn with_paths(projects_root: PathBuf, state_db_paths: Vec<PathBuf>) -> Self {
        Self {
            projects_roots: vec![projects_root],
            host_sessions_root: None,
            state_db_paths,
            logs_root: None,
            log_usage_cache: Arc::new(Mutex::new(None)),
        }
    }

    pub fn with_host_sessions_root(mut self, root: PathBuf) -> Self {
        self.host_sessions_root = Some(root);
        self
    }

    pub fn with_logs_root(mut self, logs_root: PathBuf) -> Self {
        self.logs_root = Some(logs_root);
        if let Ok(mut cache) = self.log_usage_cache.lock() {
            *cache = None;
        }
        self
    }

    fn log_usage_events(&self, session_id: &str) -> Vec<LogUsageEvent> {
        let Some(root) = self.logs_root.as_deref() else {
            return Vec::new();
        };
        let mut files = struct_log_files(root);
        files.sort();
        let signature = files
            .iter()
            .filter_map(|path| {
                let metadata = fs::metadata(path).ok()?;
                let modified = metadata
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                    .map(|duration| duration.as_millis() as i64)
                    .unwrap_or(0);
                Some((path.clone(), metadata.len(), modified))
            })
            .collect::<Vec<_>>();
        let Ok(mut cache) = self.log_usage_cache.lock() else {
            return Vec::new();
        };
        let refresh = cache
            .as_ref()
            .is_none_or(|cache: &LogUsageCache| cache.signature != signature);
        if refresh {
            let mut events = HashMap::<String, Vec<LogUsageEvent>>::new();
            for file in &files {
                for (conversation_id, event) in parse_structured_log_file(file) {
                    events.entry(conversation_id).or_default().push(event);
                }
            }
            for list in events.values_mut() {
                list.sort_by_key(|event| event.timestamp_ms);
            }
            *cache = Some(LogUsageCache { signature, events });
        }
        cache
            .as_ref()
            .and_then(|cache| cache.events.get(session_id))
            .cloned()
            .unwrap_or_default()
    }

    fn open_connection(path: &Path) -> Result<Connection> {
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("open Cursor database {}", path.display()))?;
        let _ = connection.busy_timeout(std::time::Duration::from_millis(200));
        Ok(connection)
    }

    fn transcript_files(&self) -> HashMap<String, TranscriptFile> {
        let mut files = HashMap::new();
        for root in &self.projects_roots {
            let Ok(projects) = fs::read_dir(root) else {
                continue;
            };
            for project in projects.filter_map(Result::ok) {
                if !project.file_type().is_ok_and(|kind| kind.is_dir()) {
                    continue;
                }
                let project_encoded = project.file_name().to_string_lossy().into_owned();
                if project_encoded.starts_with('.') {
                    continue;
                }
                let Ok(sessions) = fs::read_dir(project.path().join("agent-transcripts")) else {
                    continue;
                };
                for session_dir in sessions.filter_map(Result::ok) {
                    if !session_dir.file_type().is_ok_and(|kind| kind.is_dir()) {
                        continue;
                    }
                    let session_id = session_dir.file_name().to_string_lossy().into_owned();
                    let Ok(entries) = fs::read_dir(session_dir.path()) else {
                        continue;
                    };
                    for entry in entries.filter_map(Result::ok) {
                        let path = entry.path();
                        if path.is_file() {
                            insert_transcript_file(
                                &mut files,
                                path,
                                &project_encoded,
                                SessionKind::Main,
                                None,
                                None,
                            );
                        } else if path.is_dir()
                            && path.file_name().is_some_and(|name| name == "subagents")
                            && is_safe_session_id(&session_id)
                        {
                            let subagent_types = self.subagent_types_for_parent(&session_id);
                            let Ok(subagents) = fs::read_dir(&path) else {
                                continue;
                            };
                            for subagent in subagents.filter_map(Result::ok) {
                                insert_transcript_file(
                                    &mut files,
                                    subagent.path(),
                                    &project_encoded,
                                    SessionKind::Subagent,
                                    Some(&session_id),
                                    Some(&subagent_types),
                                );
                            }
                        }
                    }
                }
            }
        }
        files
    }

    fn host_metas(&self) -> HashMap<String, DbMeta> {
        let mut metas = HashMap::new();
        let Some(root) = self.host_sessions_root.as_deref() else {
            return metas;
        };
        let Ok(entries) = fs::read_dir(root) else {
            return metas;
        };
        for entry in entries.filter_map(Result::ok) {
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let id = entry.file_name().to_string_lossy().into_owned();
            if !is_safe_session_id(&id) {
                continue;
            }
            let meta_path = entry.path().join("meta.json");
            let Ok(text) = fs::read_to_string(&meta_path) else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let mut meta = DbMeta::new(&id, &meta_path);
            meta.title = non_empty_string(value.get("title"));
            if let Some(created_at) = value
                .get("createdAtMs")
                .and_then(value_i64)
                .filter(|timestamp| *timestamp > 0)
            {
                meta.created_at = created_at;
            }
            if let Some(updated_at) = value
                .get("updatedAtMs")
                .and_then(value_i64)
                .filter(|timestamp| *timestamp > 0)
            {
                meta.updated_at = updated_at;
            }
            meta.archived = value.get("isArchived").and_then(Value::as_bool) == Some(true);
            meta.directory = value
                .get("workspacePaths")
                .and_then(Value::as_array)
                .and_then(|paths| {
                    paths.iter().find_map(|path| {
                        path.as_str()
                            .map(str::trim)
                            .filter(|path| !path.is_empty())
                            .map(PathBuf::from)
                    })
                });
            metas.insert(id, meta);
        }
        metas
    }

    fn search_transcript_path(&self, path: &Path) -> Result<PathBuf> {
        for root in &self.projects_roots {
            if let Ok(found) = super::search_path(root, path) {
                return Ok(found);
            }
        }
        anyhow::bail!("Session file is outside its provider root")
    }

    fn subagent_types_for_parent(&self, parent_id: &str) -> HashMap<String, String> {
        let Some(root) = self.host_sessions_root.as_deref() else {
            return HashMap::new();
        };
        let db_path = root.join(parent_id).join("session.sqlite");
        if !db_path.is_file() {
            return HashMap::new();
        }
        let Ok(connection) = Self::open_connection(&db_path) else {
            return HashMap::new();
        };
        subagent_types_from_session_db(&connection)
    }

    fn session_from_meta(
        &self,
        meta: &DbMeta,
        transcript: Option<&TranscriptFile>,
        known_workspaces: &[PathBuf],
    ) -> Session {
        let summary = transcript
            .filter(|_| meta.bubble_count == 0)
            .map(|file| summarize_transcript(&file.path, file.modified));
        let title = meta
            .title
            .clone()
            .filter(|value| !value.trim().is_empty())
            .or_else(|| summary.as_ref().and_then(|item| item.title.clone()))
            .unwrap_or_else(|| meta.id.clone());
        let mut created_at = meta.created_at;
        let mut updated_at = meta.updated_at.max(meta.created_at);
        if created_at <= 0 {
            if let Some(summary) = summary.as_ref() {
                created_at = summary.created_at;
            }
        }
        if created_at <= 0 {
            created_at = transcript.map_or(0, |file| file.modified);
        }
        if updated_at <= 0 {
            updated_at = transcript.map_or(created_at, |file| file.modified.max(created_at));
        }
        let directory = meta.directory.clone().or_else(|| {
            transcript.and_then(|file| {
                resolve_workspace_directory(&file.project_encoded, known_workspaces)
            })
        });
        let has_db_messages = meta.bubble_count > 0;
        let file_path = if has_db_messages {
            meta.db_path.clone()
        } else if let Some(file) = transcript {
            file.path.clone()
        } else {
            meta.db_path.clone()
        };
        let last_message = meta
            .subtitle
            .clone()
            .filter(|value| !value.trim().is_empty())
            .or_else(|| summary.and_then(|item| item.title))
            .unwrap_or_default();
        let is_worktree = directory
            .as_deref()
            .is_some_and(crate::workspace::is_git_worktree);
        let kind = if meta.is_subagent
            || transcript.is_some_and(|file| file.kind == SessionKind::Subagent)
        {
            SessionKind::Subagent
        } else {
            SessionKind::Main
        };
        Session {
            id: meta.id.clone(),
            app_type: AppType::Cursor,
            file_name: title.clone(),
            file_path,
            created_at,
            updated_at,
            message_count: meta.bubble_count,
            first_message: title,
            last_message,
            directory,
            uuid: Some(meta.id.clone()),
            kind,
            parent_session_id: transcript.and_then(|file| file.parent_session_id.clone()),
            agent_type: meta
                .agent_type
                .clone()
                .or_else(|| transcript.and_then(|file| file.agent_type.clone())),
            archived: meta.archived,
            is_worktree,
        }
    }

    fn session_from_transcript_only(
        &self,
        transcript: &TranscriptFile,
        summary: &TranscriptSummary,
        known_workspaces: &[PathBuf],
    ) -> Session {
        let title = summary
            .title
            .clone()
            .unwrap_or_else(|| transcript.id.clone());
        let created_at = if summary.created_at > 0 {
            summary.created_at
        } else {
            transcript.modified
        };
        let updated_at = transcript.modified.max(created_at);
        let directory = resolve_workspace_directory(&transcript.project_encoded, known_workspaces);
        let is_worktree = directory
            .as_deref()
            .is_some_and(crate::workspace::is_git_worktree);
        Session {
            id: transcript.id.clone(),
            app_type: AppType::Cursor,
            file_name: title.clone(),
            file_path: transcript.path.clone(),
            created_at,
            updated_at,
            message_count: 0,
            first_message: title.clone(),
            last_message: title,
            directory,
            uuid: Some(transcript.id.clone()),
            kind: transcript.kind,
            parent_session_id: transcript.parent_session_id.clone(),
            agent_type: transcript.agent_type.clone(),
            archived: false,
            is_worktree,
        }
    }

    fn find_db_meta(&self, session_id: &str) -> Result<Option<DbMeta>> {
        let mut merged: Option<DbMeta> = None;
        for db_path in &self.state_db_paths {
            if !db_path.is_file() {
                continue;
            }
            let connection = Self::open_connection(db_path)?;
            let metas = load_db_metas_with_conn(&connection, db_path)?;
            if let Some(meta) = metas
                .into_iter()
                .find(|(id, _)| id == session_id)
                .map(|(_, meta)| meta)
            {
                match merged.as_mut() {
                    Some(existing) => existing.merge_missing(meta),
                    None => merged = Some(meta),
                }
            }
        }
        if let Some(meta) = self.host_metas().remove(session_id) {
            match merged.as_mut() {
                Some(existing) => existing.merge_missing(meta),
                None => merged = Some(meta),
            }
        }
        Ok(merged)
    }

    fn load_db_detail(
        &self,
        session_id: &str,
        base: Option<&Session>,
    ) -> Result<Option<SessionDetail>> {
        if !is_safe_session_id(session_id) {
            return Ok(None);
        }
        let transcripts = self.transcript_files();
        for db_path in &self.state_db_paths {
            if !db_path.is_file() {
                continue;
            }
            let connection = Self::open_connection(db_path)?;
            let mut metas = load_db_metas_with_conn(&connection, db_path)?;
            let Some(meta) = metas.remove(session_id) else {
                continue;
            };
            if meta.bubble_count == 0 {
                continue;
            }
            let ordered = load_ordered_bubbles(&connection, session_id)?;
            if ordered.is_empty() {
                continue;
            }
            let mut messages = messages_from_bubbles(&connection, &ordered, &meta)?;
            if messages.is_empty() {
                continue;
            }
            let log_events = self.log_usage_events(session_id);
            apply_log_usage_to_messages(&mut messages, &log_events);
            let mut session = if let Some(base) = base {
                let mut session = base.clone();
                if session.directory.is_none() {
                    session.directory = meta.directory.clone();
                }
                if session.created_at <= 0 {
                    session.created_at = meta.created_at;
                }
                if session.updated_at <= 0 {
                    session.updated_at = meta.updated_at;
                }
                session
            } else {
                let known = meta.directory.clone().into_iter().collect::<Vec<_>>();
                let transcript = transcripts.get(session_id);
                self.session_from_meta(&meta, transcript, &known)
            };
            session.message_count = messages.len();
            if session.created_at <= 0 {
                session.created_at = meta.created_at;
            }
            if session.updated_at <= 0 {
                session.updated_at = meta.updated_at.max(meta.created_at);
            }
            return Ok(Some(SessionDetail {
                subtree_usage: None,
                session,
                messages,
            }));
        }
        Ok(None)
    }

    fn ensure_allowed_db_path(&self, path: &Path) -> Result<()> {
        let canonical = path
            .canonicalize()
            .with_context(|| format!("resolve Cursor database {}", path.display()))?;
        let allowed = self.state_db_paths.iter().any(|allowed| {
            allowed == path
                || allowed
                    .canonicalize()
                    .ok()
                    .is_some_and(|candidate| candidate == canonical)
        });
        anyhow::ensure!(allowed, "Session file is outside its provider root");
        Ok(())
    }

    fn detail_from_transcript_path(
        &self,
        session: &Session,
        path: &Path,
    ) -> Result<Option<SessionDetail>> {
        let source = fs::read_to_string(path)
            .with_context(|| format!("read Cursor transcript {}", path.display()))?;
        let modified = file_modified_ms(path);
        let mut messages = parse_transcript(&source, modified);
        if messages.is_empty() {
            return Ok(None);
        }
        let log_events = self.log_usage_events(&session.id);
        apply_log_usage_to_messages(&mut messages, &log_events);
        let summary = summarize_transcript(path, modified);
        let mut session = session.clone();
        session.file_path = path.to_path_buf();
        session.message_count = messages.len();
        if session.created_at <= 0 {
            session.created_at = summary.created_at.max(modified);
        }
        if session.updated_at <= 0 {
            session.updated_at = modified.max(session.created_at);
        }
        Ok(Some(SessionDetail {
            subtree_usage: None,
            session,
            messages,
        }))
    }

    fn transcript_detail_by_id(&self, session_id: &str) -> Result<Option<SessionDetail>> {
        let transcripts = self.transcript_files();
        let Some(transcript) = transcripts.get(session_id) else {
            return Ok(None);
        };
        let meta = self.find_db_meta(session_id)?;
        let summary = summarize_transcript(&transcript.path, transcript.modified);
        let session = if let Some(meta) = &meta {
            let known: Vec<PathBuf> = meta.directory.clone().into_iter().collect();
            self.session_from_meta(meta, Some(transcript), &known)
        } else {
            self.session_from_transcript_only(transcript, &summary, &[])
        };
        let path = self.search_transcript_path(&transcript.path)?;
        self.detail_from_transcript_path(&session, &path)
    }
}

impl SessionProvider for CursorProvider {
    fn app_type(&self) -> AppType {
        AppType::Cursor
    }

    fn is_available(&self) -> bool {
        self.projects_roots.iter().any(|root| root.is_dir())
            || self.state_db_paths.iter().any(|path| path.is_file())
    }

    fn sessions(&self) -> Result<Vec<Session>> {
        let mut metas: HashMap<String, DbMeta> = HashMap::new();
        for db_path in &self.state_db_paths {
            if !db_path.is_file() {
                continue;
            }
            let connection = Self::open_connection(db_path)?;
            let db_metas = load_db_metas_with_conn(&connection, db_path)?;
            for (id, meta) in db_metas {
                match metas.get_mut(&id) {
                    Some(existing) => existing.merge_missing(meta),
                    None => {
                        metas.insert(id, meta);
                    }
                }
            }
        }
        for (id, meta) in self.host_metas() {
            match metas.get_mut(&id) {
                Some(existing) => existing.merge_missing(meta),
                None => {
                    metas.insert(id, meta);
                }
            }
        }
        let transcripts = self.transcript_files();
        let known_workspaces = metas
            .values()
            .filter_map(|meta| meta.directory.clone())
            .collect::<Vec<_>>();
        let mut sessions = Vec::new();
        let mut seen = HashSet::new();
        for meta in metas.values() {
            if meta.is_draft || is_draft_id(&meta.id) {
                continue;
            }
            let transcript = transcripts.get(&meta.id);
            if meta.bubble_count == 0 && transcript.is_none() {
                continue;
            }
            sessions.push(self.session_from_meta(meta, transcript, &known_workspaces));
            seen.insert(meta.id.clone());
        }
        for transcript in transcripts.values() {
            if seen.contains(&transcript.id) {
                continue;
            }
            let summary = summarize_transcript(&transcript.path, transcript.modified);
            sessions.push(self.session_from_transcript_only(
                transcript,
                &summary,
                &known_workspaces,
            ));
        }
        sessions.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        Ok(sessions)
    }

    fn session_detail(&self, session_id: &str) -> Result<Option<SessionDetail>> {
        if !is_safe_session_id(session_id) {
            return Ok(None);
        }
        if let Some(detail) = self.load_db_detail(session_id, None)? {
            return Ok(Some(detail));
        }
        self.transcript_detail_by_id(session_id)
    }

    fn session_detail_for_search(&self, session: &Session) -> Result<Option<SessionDetail>> {
        self.session_detail_from_summary(session)
    }

    fn session_detail_from_summary(&self, session: &Session) -> Result<Option<SessionDetail>> {
        anyhow::ensure!(
            session.app_type == AppType::Cursor,
            "Session does not belong to Cursor"
        );
        if session
            .file_path
            .extension()
            .is_some_and(|extension| extension == "jsonl")
        {
            let path = self.search_transcript_path(&session.file_path)?;
            anyhow::ensure!(
                path.file_stem().and_then(|stem| stem.to_str()) == Some(session.id.as_str()),
                "Session path does not match its ID or provider"
            );
            return self.detail_from_transcript_path(session, &path);
        }
        self.ensure_allowed_db_path(&session.file_path)?;
        self.load_db_detail(&session.id, Some(session))
    }
}

fn insert_transcript_file(
    files: &mut HashMap<String, TranscriptFile>,
    path: PathBuf,
    project_encoded: &str,
    kind: SessionKind,
    parent_session_id: Option<&str>,
    subagent_types: Option<&HashMap<String, String>>,
) {
    if !path.is_file() || path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
        return;
    }
    let Some(id) = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map(str::to_owned)
    else {
        return;
    };
    if !is_safe_session_id(&id) {
        return;
    }
    let modified = file_modified_ms(&path);
    let agent_type = subagent_types.and_then(|types| types.get(&id)).cloned();
    let candidate = TranscriptFile {
        id: id.clone(),
        path,
        project_encoded: project_encoded.to_owned(),
        modified,
        kind,
        parent_session_id: parent_session_id.map(str::to_owned),
        agent_type,
    };
    match files.get(&id) {
        Some(existing) if existing.modified >= modified => {}
        _ => {
            files.insert(id, candidate);
        }
    }
}

static SUBAGENT_AGENT_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"Agent ID:\s*([0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12})",
    )
    .expect("valid subagent agent ID pattern")
});

fn subagent_types_from_session_db(connection: &Connection) -> HashMap<String, String> {
    let mut calls = HashMap::<String, String>::new();
    let mut agent_ids = HashMap::<String, String>::new();
    let Ok(mut statement) =
        connection.prepare("SELECT value FROM cursorDiskKV WHERE key LIKE 'agentKv:blob:%'")
    else {
        return HashMap::new();
    };
    let Ok(rows) = statement.query_map([], |row| row.get::<_, SqlValue>(0)) else {
        return HashMap::new();
    };
    for raw in rows.flatten() {
        let bytes = match raw {
            SqlValue::Blob(bytes) => bytes,
            SqlValue::Text(text) => text.into_bytes(),
            _ => continue,
        };
        if !bytes.starts_with(b"{") {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        let Some(content) = value.get("content").and_then(Value::as_array) else {
            continue;
        };
        match value.get("role").and_then(Value::as_str) {
            Some("assistant") => {
                for item in content {
                    if item.get("type").and_then(Value::as_str) != Some("tool-call") {
                        continue;
                    }
                    let Some(call_id) = item.get("toolCallId").and_then(Value::as_str) else {
                        continue;
                    };
                    let Some(args) = item.get("args") else {
                        continue;
                    };
                    let agent_type = args
                        .get("subagent_type")
                        .and_then(Value::as_str)
                        .or_else(|| {
                            args.pointer("/arguments/subagent_type")
                                .and_then(Value::as_str)
                        })
                        .map(str::trim)
                        .filter(|agent_type| !agent_type.is_empty());
                    if let Some(agent_type) = agent_type {
                        calls.insert(call_id.to_owned(), agent_type.to_owned());
                    }
                }
            }
            Some("tool") => {
                for item in content {
                    if item.get("type").and_then(Value::as_str) != Some("tool-result") {
                        continue;
                    }
                    let Some(call_id) = item.get("toolCallId").and_then(Value::as_str) else {
                        continue;
                    };
                    let Some(result) = item.get("result").and_then(Value::as_str) else {
                        continue;
                    };
                    let Some(captures) = SUBAGENT_AGENT_ID.captures(result) else {
                        continue;
                    };
                    let Some(agent_id) = captures.get(1) else {
                        continue;
                    };
                    agent_ids.insert(call_id.to_owned(), agent_id.as_str().to_owned());
                }
            }
            _ => {}
        }
    }
    agent_ids
        .into_iter()
        .filter_map(|(call_id, agent_id)| {
            calls
                .get(&call_id)
                .map(|agent_type| (agent_id, agent_type.clone()))
        })
        .collect()
}

fn is_safe_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 256
        && id != "."
        && id != ".."
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
}

fn is_draft_id(id: &str) -> bool {
    id == "empty-state-draft" || id.starts_with("draft-")
}

fn prefix_bounds(prefix: &str) -> (String, String) {
    debug_assert!(prefix.ends_with(':'));
    let mut upper = prefix.to_owned();
    upper.pop();
    upper.push(';');
    (prefix.to_owned(), upper)
}

fn has_table(connection: &Connection, table: &str) -> Result<bool> {
    let exists: i64 = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        params![table],
        |row| row.get(0),
    )?;
    Ok(exists != 0)
}

fn value_i64(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_u64().and_then(|number| i64::try_from(number).ok()))
        .or_else(|| value.as_f64().map(|number| number as i64))
        .or_else(|| {
            value
                .as_str()
                .and_then(|text| text.trim().parse::<i64>().ok())
        })
}

fn value_u64(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_i64().and_then(|number| u64::try_from(number).ok()))
        .or_else(|| value.as_f64().map(|number| number.max(0.0) as u64))
}

fn non_empty_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn workspace_dir_from_value(value: &Value) -> Option<PathBuf> {
    for pointer in [
        "/workspaceIdentifier/uri/fsPath",
        "/workspaceIdentifier/uri/path",
        "/agentLocation/environment/uri/fsPath",
        "/agentLocation/environment/uri/path",
    ] {
        if let Some(path) = value
            .pointer(pointer)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|path| !path.is_empty())
        {
            return Some(PathBuf::from(path));
        }
    }
    value
        .pointer("/trackedGitRepos/0/repoPath")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
}

fn apply_composer_data(meta: &mut DbMeta, value: &Value) {
    if let Some(title) = non_empty_string(value.get("name")) {
        meta.title = Some(title);
    }
    if let Some(subtitle) = non_empty_string(value.get("subtitle")) {
        meta.subtitle = Some(subtitle);
    }
    if let Some(created_at) = value
        .get("createdAt")
        .and_then(value_i64)
        .filter(|time| *time > 0)
    {
        meta.created_at = if meta.created_at > 0 {
            meta.created_at.min(created_at)
        } else {
            created_at
        };
    }
    if let Some(updated_at) = value
        .get("lastUpdatedAt")
        .and_then(value_i64)
        .filter(|time| *time > 0)
    {
        meta.updated_at = meta.updated_at.max(updated_at);
    }
    if let Some(config) = value.get("modelConfig") {
        let model_name = config
            .get("modelName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|model| !model.is_empty() && !model.eq_ignore_ascii_case("default"));
        let selected = config
            .get("selectedModels")
            .and_then(Value::as_array)
            .and_then(|models| models.first())
            .and_then(|model| model.get("modelId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|model| !model.is_empty() && !model.eq_ignore_ascii_case("default"));
        if let Some(model) = model_name.or(selected) {
            meta.model = Some(model.to_owned());
        }
    }
    let context_tokens_used = value
        .get("contextTokensUsed")
        .and_then(value_u64)
        .filter(|tokens| *tokens > 0)
        .or_else(|| {
            value
                .pointer("/promptTokenBreakdown/totalUsedTokens")
                .and_then(value_u64)
                .filter(|tokens| *tokens > 0)
        });
    if let Some(tokens) = context_tokens_used {
        meta.context_tokens_used = Some(tokens);
    }
    if meta.directory.is_none() {
        meta.directory = workspace_dir_from_value(value);
    }
    if value.get("isDraft").and_then(Value::as_bool) == Some(true) {
        meta.is_draft = true;
    }
    if value.get("isArchived").and_then(Value::as_bool) == Some(true) {
        meta.archived = true;
    }
}

fn apply_header_head(meta: &mut DbMeta, head: &Value) {
    if let Some(title) = non_empty_string(head.get("name")) {
        meta.title = Some(title);
    }
    if let Some(subtitle) = non_empty_string(head.get("subtitle")) {
        meta.subtitle = Some(subtitle);
    }
    if let Some(created_at) = head
        .get("createdAt")
        .and_then(value_i64)
        .filter(|time| *time > 0)
    {
        meta.created_at = if meta.created_at > 0 {
            meta.created_at.min(created_at)
        } else {
            created_at
        };
    }
    if let Some(updated_at) = head
        .get("lastUpdatedAt")
        .and_then(value_i64)
        .filter(|time| *time > 0)
    {
        meta.updated_at = meta.updated_at.max(updated_at);
    }
    if meta.directory.is_none() {
        meta.directory = workspace_dir_from_value(head);
    }
    if head.get("isDraft").and_then(Value::as_bool) == Some(true) {
        meta.is_draft = true;
    }
    if head.get("isArchived").and_then(Value::as_bool) == Some(true) {
        meta.archived = true;
    }
}

fn load_db_metas_with_conn(
    connection: &Connection,
    db_path: &Path,
) -> Result<HashMap<String, DbMeta>> {
    let mut metas = HashMap::<String, DbMeta>::new();
    if has_table(connection, "cursorDiskKV")? {
        {
            let (lower, upper) = prefix_bounds("composerData:");
            let mut statement = connection.prepare(
                "SELECT key, CAST(value AS TEXT) FROM cursorDiskKV \
                 WHERE key >= ?1 AND key < ?2",
            )?;
            let rows = statement.query_map(params![lower, upper], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })?;
            for row in rows {
                let (key, value) = row?;
                let Some(id) = key.strip_prefix("composerData:") else {
                    continue;
                };
                if !is_safe_session_id(id) {
                    continue;
                }
                let Some(value) = value else {
                    continue;
                };
                let Ok(parsed) = serde_json::from_str::<Value>(&value) else {
                    continue;
                };
                let meta = metas
                    .entry(id.to_owned())
                    .or_insert_with(|| DbMeta::new(id, db_path));
                apply_composer_data(meta, &parsed);
            }
        }
        {
            let (lower, upper) = prefix_bounds("bubbleId:");
            let mut statement =
                connection.prepare("SELECT key FROM cursorDiskKV WHERE key >= ?1 AND key < ?2")?;
            let rows = statement.query_map(params![lower, upper], |row| row.get::<_, String>(0))?;
            for row in rows {
                let key = row?;
                let Some(rest) = key.strip_prefix("bubbleId:") else {
                    continue;
                };
                let Some((id, _)) = rest.split_once(':') else {
                    continue;
                };
                if !is_safe_session_id(id) {
                    continue;
                }
                let meta = metas
                    .entry(id.to_owned())
                    .or_insert_with(|| DbMeta::new(id, db_path));
                meta.bubble_count += 1;
            }
        }
    }
    if has_table(connection, "composerHeaders")? {
        let prepared = connection.prepare(
            "SELECT composerId, COALESCE(workspaceId, ''), COALESCE(createdAt, 0), \
             COALESCE(lastUpdatedAt, 0), COALESCE(isArchived, 0), COALESCE(isSubagent, 0), \
             COALESCE(subagentTypeName, ''), COALESCE(value, '') FROM composerHeaders",
        );
        if let Ok(mut statement) = prepared {
            let rows = statement.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                ))
            });
            if let Ok(rows) = rows {
                for row in rows {
                    let Ok((
                        id,
                        _workspace_id,
                        created_at,
                        last_updated_at,
                        is_archived,
                        is_subagent,
                        subagent_type,
                        value,
                    )) = row
                    else {
                        continue;
                    };
                    if !is_safe_session_id(&id) {
                        continue;
                    }
                    let meta = metas
                        .entry(id.clone())
                        .or_insert_with(|| DbMeta::new(&id, db_path));
                    if created_at > 0 {
                        meta.created_at = if meta.created_at > 0 {
                            meta.created_at.min(created_at)
                        } else {
                            created_at
                        };
                    }
                    if last_updated_at > 0 {
                        meta.updated_at = meta.updated_at.max(last_updated_at);
                    }
                    if is_archived != 0 {
                        meta.archived = true;
                    }
                    if is_subagent != 0 {
                        meta.is_subagent = true;
                    }
                    let subagent_type = subagent_type.trim();
                    if !subagent_type.is_empty() {
                        meta.agent_type = Some(subagent_type.to_owned());
                    }
                    if let Ok(head) = serde_json::from_str::<Value>(&value) {
                        apply_header_head(meta, &head);
                    }
                }
            }
        }
    }
    Ok(metas)
}

fn load_conv_headers(connection: &Connection, session_id: &str) -> Result<Vec<String>> {
    let prefix = format!("composerConvHeaders:{session_id}:");
    let (lower, upper) = prefix_bounds(&prefix);
    let mut statement = connection.prepare(
        "SELECT CAST(value AS TEXT) FROM cursorDiskKV \
         WHERE key >= ?1 AND key < ?2 ORDER BY key",
    )?;
    let rows = statement.query_map(params![lower, upper], |row| row.get::<_, Option<String>>(0))?;
    let mut headers = Vec::new();
    for row in rows {
        let Some(text) = row? else {
            continue;
        };
        let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        for item in items {
            if let Some(id) = item
                .get("bubbleId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
            {
                headers.push(id.to_owned());
            }
        }
    }
    Ok(headers)
}

fn load_ordered_bubbles(connection: &Connection, session_id: &str) -> Result<Vec<(String, Value)>> {
    let prefix = format!("bubbleId:{session_id}:");
    let (lower, upper) = prefix_bounds(&prefix);
    let mut statement = connection.prepare(
        "SELECT key, CAST(value AS TEXT) FROM cursorDiskKV \
         WHERE key >= ?1 AND key < ?2 ORDER BY rowid",
    )?;
    let rows = statement.query_map(params![lower, upper], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
    })?;
    let mut values = HashMap::<String, Value>::new();
    let mut insertion_order = Vec::<String>::new();
    for row in rows {
        let (key, text) = row?;
        let Some(text) = text else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let suffix = key.strip_prefix(&prefix).unwrap_or(&key).to_owned();
        let bubble_id = value
            .get("bubbleId")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or(suffix);
        if !values.contains_key(&bubble_id) {
            insertion_order.push(bubble_id.clone());
        }
        values.insert(bubble_id, value);
    }
    let headers = load_conv_headers(connection, session_id)?;
    let mut ordered = Vec::new();
    let mut used = HashSet::new();
    for header_id in headers {
        if used.insert(header_id.clone()) {
            if let Some(value) = values.get(&header_id) {
                ordered.push((header_id, value.clone()));
            }
        }
    }
    for bubble_id in insertion_order {
        if used.insert(bubble_id.clone()) {
            if let Some(value) = values.get(&bubble_id) {
                ordered.push((bubble_id, value.clone()));
            }
        }
    }
    Ok(ordered)
}

fn parse_json_field(value: Option<&Value>) -> Option<Value> {
    match value? {
        Value::String(text) => serde_json::from_str::<Value>(text).ok(),
        other => Some(other.clone()),
    }
}

fn bubble_timestamp(bubble: &Value) -> Option<String> {
    if let Some(timestamp) = bubble
        .get("createdAt")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|timestamp| !timestamp.is_empty())
    {
        return Some(timestamp.to_owned());
    }
    for key in ["startedAtMs", "completedAtMs"] {
        if let Some(timestamp) = bubble
            .get(key)
            .and_then(value_i64)
            .filter(|timestamp| *timestamp > 0)
        {
            return Some(format_timestamp_ms(timestamp));
        }
    }
    None
}

fn bubble_started_timestamp(bubble: &Value) -> Option<String> {
    if let Some(timestamp) = bubble
        .get("startedAtMs")
        .and_then(value_i64)
        .filter(|timestamp| *timestamp > 0)
    {
        return Some(format_timestamp_ms(timestamp));
    }
    bubble_timestamp(bubble)
}

fn bubble_completed_timestamp(bubble: &Value) -> Option<String> {
    if let Some(timestamp) = bubble
        .get("completedAtMs")
        .and_then(value_i64)
        .filter(|timestamp| *timestamp > 0)
    {
        return Some(format_timestamp_ms(timestamp));
    }
    bubble_timestamp(bubble)
}

fn bubble_text(bubble: &Value) -> String {
    if let Some(text) = bubble
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        return text.to_owned();
    }
    bubble
        .get("richText")
        .map(rich_text_plain)
        .unwrap_or_default()
}

fn rich_text_plain(value: &Value) -> String {
    let parsed;
    let root = match value {
        Value::String(text) => match serde_json::from_str::<Value>(text) {
            Ok(value) => {
                parsed = value;
                &parsed
            }
            Err(_) => return text.trim().to_owned(),
        },
        other => other,
    };
    let mut output = String::new();
    collect_rich_text(root, &mut output);
    output.trim().to_owned()
}

fn collect_rich_text(node: &Value, output: &mut String) {
    if let Some(text) = node.get("text").and_then(Value::as_str) {
        output.push_str(text);
    }
    if node.get("type").and_then(Value::as_str) == Some("mentionNode") {
        if let Some(attrs) = node.get("attrs") {
            for key in ["rawText", "plainText", "label"] {
                if let Some(text) = attrs.get(key).and_then(Value::as_str) {
                    if !text.is_empty() {
                        output.push_str(text);
                        break;
                    }
                }
            }
        }
    }
    if let Some(children) = node.get("children").and_then(Value::as_array) {
        for child in children {
            collect_rich_text(child, output);
        }
    }
    if matches!(
        node.get("type").and_then(Value::as_str),
        Some("paragraph" | "heading" | "listitem" | "code")
    ) {
        output.push('\n');
    }
    if node.get("type").and_then(Value::as_str) == Some("linebreak") {
        output.push('\n');
    }
}

fn bubble_thinking(bubble: &Value) -> Option<String> {
    match bubble.get("thinking") {
        Some(Value::String(text)) => {
            let text = text.trim();
            (!text.is_empty()).then(|| text.to_owned())
        }
        Some(Value::Object(map)) => non_empty_string(map.get("text")),
        _ => None,
    }
}

fn bubble_model(bubble: &Value) -> Option<String> {
    non_empty_string(bubble.pointer("/modelInfo/modelName"))
        .or_else(|| non_empty_string(bubble.get("modelName")))
}

fn bubble_usage(bubble: &Value) -> Option<TokenUsage> {
    let counts = bubble.get("tokenCount")?.as_object()?;
    let input = counts.get("inputTokens").and_then(value_u64).unwrap_or(0);
    let output = counts.get("outputTokens").and_then(value_u64).unwrap_or(0);
    if input == 0 && output == 0 {
        return None;
    }
    Some(TokenUsage {
        input_tokens: Some(input),
        output_tokens: Some(output),
        total_tokens: Some(input.saturating_add(output)),
        cache_read_tokens: counts
            .get("cacheReadTokens")
            .or_else(|| counts.get("cache_read_tokens"))
            .and_then(value_u64),
    })
}

fn context_usage_from_tokens(tokens: u64) -> TokenUsage {
    TokenUsage {
        input_tokens: Some(tokens),
        output_tokens: None,
        total_tokens: Some(tokens),
        cache_read_tokens: None,
    }
}

fn context_window_usage(bubble: &Value) -> Option<TokenUsage> {
    let tokens = bubble
        .pointer("/contextWindowStatusAtCreation/tokensUsed")
        .and_then(value_u64)
        .filter(|tokens| *tokens > 0)?;
    Some(context_usage_from_tokens(tokens))
}

fn parse_cursor_attachments(bubble: &Value) -> Vec<SessionAttachment> {
    let Some(images) = bubble.get("images").and_then(Value::as_array) else {
        return Vec::new();
    };
    images.iter().filter_map(parse_cursor_attachment).collect()
}

fn parse_cursor_attachment(item: &Value) -> Option<SessionAttachment> {
    if let Some(text) = item.as_str().map(str::trim).filter(|text| !text.is_empty()) {
        if let Some(rest) = text.strip_prefix("data:") {
            let mime = rest
                .split_once(';')
                .map(|(mime, _)| mime.to_owned())
                .filter(|mime| !mime.is_empty());
            return Some(SessionAttachment {
                name: "image".into(),
                mime_type: mime,
                embedded_fallback: None,
                source: AttachmentSource::DataUrl(text.to_owned()),
            });
        }
        if text.starts_with("http://") || text.starts_with("https://") {
            return Some(SessionAttachment {
                name: text
                    .rsplit('/')
                    .next()
                    .filter(|name| !name.is_empty())
                    .unwrap_or("image")
                    .to_owned(),
                mime_type: None,
                embedded_fallback: None,
                source: AttachmentSource::RemoteUrl(text.to_owned()),
            });
        }
        return Some(attachment_from_path(PathBuf::from(text), None));
    }
    let object = item.as_object()?;
    let mime_type = non_empty_string(
        object
            .get("mimeType")
            .or_else(|| object.get("mime_type"))
            .or_else(|| object.get("contentType")),
    );
    if let Some(data) = object
        .get("data")
        .or_else(|| object.get("base64"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|data| !data.is_empty())
    {
        let data_url = if data.starts_with("data:") {
            data.to_owned()
        } else {
            format!(
                "data:{};base64,{}",
                mime_type.as_deref().unwrap_or("image/png"),
                data
            )
        };
        let name = non_empty_string(
            object
                .get("name")
                .or_else(|| object.get("fileName"))
                .or_else(|| object.get("filename")),
        )
        .unwrap_or_else(|| "image".into());
        return Some(SessionAttachment {
            name,
            mime_type,
            embedded_fallback: None,
            source: AttachmentSource::DataUrl(data_url),
        });
    }
    for key in ["uri", "path", "filePath", "fsPath"] {
        if let Some(path) = non_empty_string(object.get(key)) {
            if path.starts_with("http://") || path.starts_with("https://") {
                return Some(SessionAttachment {
                    name: path
                        .rsplit('/')
                        .next()
                        .filter(|name| !name.is_empty())
                        .unwrap_or("image")
                        .to_owned(),
                    mime_type,
                    embedded_fallback: None,
                    source: AttachmentSource::RemoteUrl(path),
                });
            }
            let path = path.strip_prefix("file://").unwrap_or(&path);
            return Some(attachment_from_path(
                PathBuf::from(percent_decode(path)),
                mime_type,
            ));
        }
    }
    None
}

fn attachment_from_path(path: PathBuf, mime_type: Option<String>) -> SessionAttachment {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "image".into());
    SessionAttachment {
        name,
        mime_type,
        embedded_fallback: None,
        source: AttachmentSource::LocalPath(path),
    }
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

fn tool_params(tf: &Map<String, Value>) -> Map<String, Value> {
    for key in ["params", "rawArgs"] {
        if let Some(value) = tf.get(key) {
            match value {
                Value::String(text) => {
                    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(text) {
                        return map;
                    }
                }
                Value::Object(map) => return map.clone(),
                _ => {}
            }
        }
    }
    Map::new()
}

fn normalize_cursor_tool(
    connection: &Connection,
    content_cache: &mut HashMap<String, Option<String>>,
    raw_name: &str,
    tf: &Map<String, Value>,
) -> (String, Map<String, Value>) {
    let params = tool_params(tf);
    match raw_name {
        "run_terminal_command_v2" => {
            let mut input = Map::new();
            if let Some(command) = params.get("command") {
                input.insert("command".into(), command.clone());
            }
            if let Some(cwd) = params
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|cwd| !cwd.is_empty())
            {
                input.insert("cwd".into(), Value::String(cwd.to_owned()));
            }
            ("bash".into(), input)
        }
        "read_file_v2" => {
            let mut input = Map::new();
            if let Some(path) = [
                "targetFile",
                "effectiveUri",
                "path",
                "filePath",
                "file_path",
            ]
            .iter()
            .find_map(|key| non_empty_string(params.get(*key)))
            {
                input.insert("file_path".into(), Value::String(path));
            }
            if let Some(offset) = params.get("offset").or_else(|| params.get("startLine")) {
                input.insert("offset".into(), offset.clone());
            }
            ("read".into(), input)
        }
        "edit_file_v2" => {
            let mut input = Map::new();
            if let Some(path) = [
                "relativeWorkspacePath",
                "targetFile",
                "effectiveUri",
                "path",
                "filePath",
                "file_path",
            ]
            .iter()
            .find_map(|key| non_empty_string(params.get(*key)))
            {
                input.insert("file_path".into(), Value::String(path));
            }
            if let Some(Value::Object(result)) = parse_json_field(tf.get("result")) {
                if let Some(after_id) = result.get("afterContentId").and_then(Value::as_str) {
                    if let Some(after) = load_composer_content(connection, content_cache, after_id)
                    {
                        let before = match result.get("beforeContentId").and_then(Value::as_str) {
                            Some(before_id) => {
                                load_composer_content(connection, content_cache, before_id)
                            }
                            None => Some(String::new()),
                        };
                        if let Some(before) = before {
                            input.insert("old_string".into(), Value::String(before));
                            input.insert("new_string".into(), Value::String(after));
                        }
                    }
                }
            }
            ("edit_file".into(), input)
        }
        "ripgrep_raw_search" => {
            let mut input = params;
            input.remove("toolCallId");
            ("grep".into(), input)
        }
        "glob_file_search" => {
            let mut input = Map::new();
            if let Some(pattern) = params
                .get("globPattern")
                .or_else(|| params.get("glob_pattern"))
                .or_else(|| params.get("pattern"))
            {
                input.insert("pattern".into(), pattern.clone());
            }
            if let Some(path) = params
                .get("targetDirectory")
                .or_else(|| params.get("path"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|path| !path.is_empty() && *path != ".")
            {
                input.insert("path".into(), Value::String(path.to_owned()));
            }
            ("glob".into(), input)
        }
        "ask_question" => {
            let mut input = Map::new();
            let title = non_empty_string(params.get("title"));
            if let Some(title) = title.clone() {
                input.insert("title".into(), Value::String(title));
            }
            if let Some(questions) = params.get("questions").and_then(Value::as_array) {
                let mut normalized = Vec::new();
                for question in questions {
                    let Some(question) = question.as_object() else {
                        continue;
                    };
                    let mut item = Map::new();
                    if let Some(prompt) = non_empty_string(
                        question.get("prompt").or_else(|| question.get("question")),
                    ) {
                        item.insert("question".into(), Value::String(prompt));
                    }
                    if let Some(header) =
                        non_empty_string(question.get("header").or_else(|| question.get("title")))
                            .or_else(|| title.clone())
                    {
                        item.insert("header".into(), Value::String(header));
                    }
                    if let Some(multi) = question
                        .get("multiSelect")
                        .or_else(|| question.get("multi_select"))
                        .and_then(Value::as_bool)
                    {
                        item.insert("multiSelect".into(), Value::Bool(multi));
                    }
                    if let Some(options) = question.get("options").and_then(Value::as_array) {
                        let options = options
                            .iter()
                            .filter_map(|option| {
                                let option = option.as_object()?;
                                let label = non_empty_string(option.get("label"))?;
                                let mut normalized = Map::new();
                                normalized.insert("label".into(), Value::String(label));
                                if let Some(description) =
                                    non_empty_string(option.get("description"))
                                {
                                    normalized
                                        .insert("description".into(), Value::String(description));
                                }
                                Some(Value::Object(normalized))
                            })
                            .collect::<Vec<_>>();
                        item.insert("options".into(), Value::Array(options));
                    }
                    if !item.is_empty() {
                        normalized.push(Value::Object(item));
                    }
                }
                input.insert("questions".into(), Value::Array(normalized));
            }
            ("AskQuestion".into(), input)
        }
        _ => (raw_name.to_owned(), params),
    }
}

fn load_composer_content(
    connection: &Connection,
    cache: &mut HashMap<String, Option<String>>,
    content_id: &str,
) -> Option<String> {
    if let Some(cached) = cache.get(content_id) {
        return cached.clone();
    }
    let key = if content_id.starts_with("composer.content.") {
        content_id.to_owned()
    } else {
        format!("composer.content.{content_id}")
    };
    let value = connection
        .query_row(
            "SELECT CAST(value AS TEXT) FROM cursorDiskKV WHERE key = ?1",
            params![key],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .ok()
        .flatten()
        .flatten()
        .filter(|content| content.len() <= MAX_EDIT_DIFF_BYTES)
        .map(|content| {
            let trimmed = content.trim();
            if trimmed.starts_with('"') && trimmed.ends_with('"') {
                serde_json::from_str::<String>(trimmed).unwrap_or(content)
            } else {
                content
            }
        });
    cache.insert(content_id.to_owned(), value.clone());
    value
}

fn cursor_tool_failed(tf: &Map<String, Value>) -> bool {
    if let Some(status) = tf.get("status").and_then(Value::as_str) {
        if matches!(
            status.to_ascii_lowercase().as_str(),
            "error" | "failed" | "failure" | "cancelled" | "canceled"
        ) {
            return true;
        }
    }
    if let Some(Value::Object(result)) = parse_json_field(tf.get("result")) {
        if result.get("error").is_some_and(|error| !error.is_null()) {
            return true;
        }
        if result.get("rejected").and_then(Value::as_bool) == Some(true) {
            return true;
        }
    }
    if let Some(additional) = tf.get("additionalData").and_then(Value::as_object) {
        if additional
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|status| status.eq_ignore_ascii_case("error"))
        {
            return true;
        }
    }
    false
}

fn cursor_tool_output(tf: &Map<String, Value>) -> Option<String> {
    let parsed =
        tf.get("result")
            .filter(|value| !value.is_null())
            .map(|value| match value {
                Value::String(text) => serde_json::from_str::<Value>(text)
                    .unwrap_or_else(|_| Value::String(text.clone())),
                other => other.clone(),
            });
    let output = match parsed {
        Some(Value::String(text)) => Some(text),
        Some(Value::Object(map)) => {
            let mut output = None;
            if let Some(text) = map.get("output").and_then(Value::as_str) {
                output = Some(text.to_owned());
            } else if let Some(text) = map.get("error").and_then(Value::as_str) {
                output = Some(text.to_owned());
            } else if let Some(items) = map.get("content").and_then(Value::as_array) {
                let texts = items
                    .iter()
                    .filter(|item| item.get("type").and_then(Value::as_str) == Some("text"))
                    .filter_map(|item| item.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>();
                if !texts.is_empty() {
                    output = Some(texts.join("\n"));
                }
            }
            if output.is_none() && !map.is_empty() {
                output = serde_json::to_string_pretty(&Value::Object(map)).ok();
            }
            output
        }
        Some(other) => serde_json::to_string_pretty(&other).ok(),
        None => tf
            .get("additionalData")
            .and_then(Value::as_object)
            .filter(|additional| {
                additional
                    .keys()
                    .any(|key| !matches!(key.as_str(), "status" | "startedAtMs" | "completedAtMs"))
            })
            .and_then(|additional| {
                serde_json::to_string_pretty(&Value::Object(additional.clone())).ok()
            }),
    };
    output.filter(|text| !text.is_empty())
}

fn flush_pending_reasoning(
    messages: &mut Vec<SessionMessage>,
    pending: &mut String,
    pending_timestamp: &mut Option<String>,
    fallback_timestamp: &str,
    model: Option<&str>,
) {
    if pending.is_empty() {
        return;
    }
    let timestamp = pending_timestamp
        .take()
        .unwrap_or_else(|| fallback_timestamp.to_owned());
    let mut message = SessionMessage::text(MessageType::Assistant, timestamp, "");
    message.content = None;
    message.reasoning_content = Some(std::mem::take(pending));
    message.model = model.map(str::to_owned);
    messages.push(message);
}

fn messages_from_bubbles(
    connection: &Connection,
    ordered: &[(String, Value)],
    meta: &DbMeta,
) -> Result<Vec<SessionMessage>> {
    let mut messages = Vec::new();
    let mut pending_reasoning = String::new();
    let mut pending_reasoning_timestamp: Option<String> = None;
    let mut pending_context_usage: Option<TokenUsage> = None;
    let mut content_cache = HashMap::<String, Option<String>>::new();
    let fallback_timestamp = format_timestamp_ms(meta.updated_at.max(meta.created_at));
    for (bubble_id, bubble) in ordered {
        let timestamp = bubble_timestamp(bubble).unwrap_or_else(|| fallback_timestamp.clone());
        match bubble.get("type").and_then(Value::as_i64) {
            Some(1) => {
                flush_pending_reasoning(
                    &mut messages,
                    &mut pending_reasoning,
                    &mut pending_reasoning_timestamp,
                    &timestamp,
                    meta.model.as_deref(),
                );
                pending_context_usage = context_window_usage(bubble);
                let text = bubble_text(bubble);
                let attachments = parse_cursor_attachments(bubble);
                if !text.is_empty() || !attachments.is_empty() {
                    let mut message = SessionMessage::text(MessageType::User, timestamp, text);
                    message.attachments = attachments;
                    message.model = bubble_model(bubble).or_else(|| meta.model.clone());
                    messages.push(message);
                }
            }
            Some(2) => {
                let model = bubble_model(bubble).or_else(|| meta.model.clone());
                if let Some(thinking) = bubble_thinking(bubble) {
                    if !pending_reasoning.is_empty() {
                        pending_reasoning.push_str("\n\n");
                    }
                    pending_reasoning.push_str(&thinking);
                    pending_reasoning_timestamp = Some(timestamp.clone());
                }
                let text = bubble_text(bubble);
                if !text.is_empty() {
                    let mut message = SessionMessage::text(
                        MessageType::Assistant,
                        timestamp.clone(),
                        normalize_cursor_markdown(&text),
                    );
                    message.model = model.clone();
                    message.usage = bubble_usage(bubble);
                    if message.usage.is_none() {
                        if let Some(usage) = pending_context_usage.take() {
                            message.usage = Some(usage);
                        }
                    } else {
                        pending_context_usage = None;
                    }
                    if !pending_reasoning.is_empty() {
                        message.reasoning_content = Some(std::mem::take(&mut pending_reasoning));
                        pending_reasoning_timestamp = None;
                    }
                    messages.push(message);
                }
                if let Some(tool) = bubble.get("toolFormerData").and_then(Value::as_object) {
                    let raw_name = tool
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|name| !name.is_empty())
                        .unwrap_or("tool");
                    let (tool_name, tool_input) =
                        normalize_cursor_tool(connection, &mut content_cache, raw_name, tool);
                    let call_id = tool
                        .get("toolCallId")
                        .and_then(Value::as_str)
                        .filter(|id| !id.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("cursor-{bubble_id}"));
                    let failed = cursor_tool_failed(tool);
                    let use_timestamp =
                        bubble_started_timestamp(bubble).unwrap_or_else(|| timestamp.clone());
                    let mut use_message =
                        SessionMessage::text(MessageType::ToolUse, use_timestamp, "");
                    use_message.content = None;
                    use_message.tool_name = Some(tool_name.clone());
                    use_message.tool_input = Some(tool_input);
                    use_message.call_id = Some(call_id.clone());
                    use_message.model = model.clone();
                    use_message
                        .metadata
                        .insert("cursorTool".into(), Value::String(raw_name.to_owned()));
                    if !pending_reasoning.is_empty() {
                        use_message.reasoning_content =
                            Some(std::mem::take(&mut pending_reasoning));
                        pending_reasoning_timestamp = None;
                    }
                    if failed {
                        use_message
                            .metadata
                            .insert("subtype".into(), Value::String("error".into()));
                    }
                    messages.push(use_message);
                    if let Some(output) = cursor_tool_output(tool) {
                        let result_timestamp =
                            bubble_completed_timestamp(bubble).unwrap_or_else(|| timestamp.clone());
                        let mut result_message =
                            SessionMessage::text(MessageType::ToolResult, result_timestamp, "");
                        result_message.content = None;
                        result_message.tool_name = Some(tool_name);
                        result_message.call_id = Some(call_id);
                        result_message.model = model;
                        result_message.tool_output = Some(ToolOutput {
                            output: Some(output),
                            preview: None,
                            truncated: false,
                            extra: Map::new(),
                        });
                        if failed {
                            result_message
                                .metadata
                                .insert("subtype".into(), Value::String("error".into()));
                        }
                        if let Some(Value::Object(result)) = parse_json_field(tool.get("result")) {
                            for key in ["exitCode", "rejected"] {
                                if let Some(value) = result.get(key) {
                                    result_message
                                        .metadata
                                        .insert(key.to_owned(), value.clone());
                                }
                            }
                        }
                        messages.push(result_message);
                    }
                }
            }
            _ => {}
        }
    }
    flush_pending_reasoning(
        &mut messages,
        &mut pending_reasoning,
        &mut pending_reasoning_timestamp,
        &fallback_timestamp,
        meta.model.as_deref(),
    );
    if !messages.iter().any(|message| message.usage.is_some()) {
        if let Some(tokens) = meta.context_tokens_used {
            if let Some(message) = messages
                .iter_mut()
                .rev()
                .find(|message| message.message_type == MessageType::Assistant)
            {
                message.usage = Some(context_usage_from_tokens(tokens));
            }
        }
    }
    Ok(messages)
}

fn struct_log_files(root: &Path) -> Vec<PathBuf> {
    WalkDir::new(root)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| entry.into_path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.starts_with("Cursor Structured Logs") && name.ends_with(".log")
                })
        })
        .collect()
}

fn extract_json_string_value(line: &str, key: &str) -> Option<String> {
    let start = line.find(key)? + key.len();
    let rest = &line[start..];
    let end = rest.find('"')?;
    Some(rest[..end].to_owned())
}

fn extract_json_u64_value(line: &str, key: &str) -> Option<u64> {
    let start = line.find(key)? + key.len();
    let rest = line[start..].trim_start();
    if let Some(rest) = rest.strip_prefix('"') {
        let end = rest.find('"')?;
        rest[..end].parse().ok()
    } else {
        let end = rest
            .find(|ch: char| !ch.is_ascii_digit())
            .unwrap_or(rest.len());
        rest[..end].parse().ok()
    }
}

fn parse_log_line_timestamp(line: &str) -> Option<i64> {
    for (length, format) in [(23, "%Y-%m-%d %H:%M:%S%.3f"), (19, "%Y-%m-%d %H:%M:%S")] {
        let Some(prefix) = line.get(..length) else {
            continue;
        };
        let Ok(naive) = NaiveDateTime::parse_from_str(prefix, format) else {
            continue;
        };
        let Some(local) = Local.from_local_datetime(&naive).single() else {
            continue;
        };
        return Some(local.timestamp_millis());
    }
    None
}

fn parse_structured_log_file(path: &Path) -> Vec<(String, LogUsageEvent)> {
    let Ok(file) = fs::File::open(path) else {
        return Vec::new();
    };
    let mut current_conversation: Option<String> = None;
    let mut events = Vec::new();
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        if let Some(conversation_id) = extract_json_string_value(&line, "\"conversationId\":\"") {
            let conversation_id = conversation_id.trim();
            if is_safe_session_id(conversation_id) {
                current_conversation = Some(conversation_id.to_owned());
            }
        }
        if !line.contains("Setting token details for client token ring") {
            continue;
        }
        let Some(conversation_id) = current_conversation.clone() else {
            continue;
        };
        let Some(timestamp_ms) = parse_log_line_timestamp(&line) else {
            continue;
        };
        let input_tokens = extract_json_u64_value(&line, "\"inputTokens\":").unwrap_or(0);
        let output_tokens = extract_json_u64_value(&line, "\"outputTokens\":").unwrap_or(0);
        if input_tokens == 0 && output_tokens == 0 {
            continue;
        }
        let cache_read_tokens = extract_json_u64_value(&line, "\"cacheReadTokens\":");
        let model = extract_json_string_value(&line, "\"modelName\":\"")
            .filter(|model| !model.trim().is_empty());
        events.push((
            conversation_id,
            LogUsageEvent {
                timestamp_ms,
                timestamp: format_timestamp_ms(timestamp_ms),
                model,
                usage: TokenUsage {
                    input_tokens: Some(input_tokens),
                    output_tokens: Some(output_tokens),
                    total_tokens: Some(input_tokens.saturating_add(output_tokens)),
                    cache_read_tokens,
                },
            },
        ));
    }
    events
}

fn parse_rfc3339_ms(timestamp: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(timestamp)
        .ok()
        .map(|time| time.timestamp_millis())
}

fn apply_log_usage_to_messages(messages: &mut [SessionMessage], events: &[LogUsageEvent]) {
    if events.is_empty() {
        return;
    }
    let user_turns = messages
        .iter()
        .enumerate()
        .filter(|(_, message)| message.message_type == MessageType::User)
        .filter_map(|(index, message)| {
            parse_rfc3339_ms(&message.timestamp).map(|timestamp| (index, timestamp))
        })
        .collect::<Vec<_>>();
    let Some(&(first_user_index, _)) = user_turns.first() else {
        return;
    };
    let mut turn_events = HashMap::<usize, Vec<crate::usage::UsageEvent>>::new();
    for event in events {
        let turn_index = user_turns
            .iter()
            .take_while(|(_, timestamp)| *timestamp <= event.timestamp_ms)
            .last()
            .map(|(index, _)| *index)
            .unwrap_or(first_user_index);
        turn_events
            .entry(turn_index)
            .or_default()
            .push(crate::usage::UsageEvent {
                timestamp: Some(event.timestamp.clone()),
                model: event.model.clone(),
                usage: event.usage.clone(),
            });
    }
    let mut suppressed = HashSet::new();
    for (position, (user_index, _)) in user_turns.iter().enumerate() {
        let end = user_turns
            .get(position + 1)
            .map_or(messages.len(), |(index, _)| *index);
        let assistant_indices = (user_index + 1..end)
            .filter(|index| messages[*index].message_type == MessageType::Assistant)
            .collect::<Vec<_>>();
        if let Some(events_for_turn) = turn_events.get(user_index) {
            let target = assistant_indices
                .last()
                .copied()
                .or_else(|| (user_index + 1..end).last());
            let Some(target) = target else {
                continue;
            };
            for index in user_index + 1..end {
                if index != target {
                    messages[index].usage = None;
                    suppressed.insert(index);
                }
            }
            messages[target].usage = None;
            messages[target].metadata.remove("usage_events");
            messages[target]
                .metadata
                .insert("usage_events".into(), Value::Array(Vec::new()));
            crate::usage::apply_usage_events(&mut messages[target], events_for_turn);
        } else {
            let keep = assistant_indices
                .iter()
                .copied()
                .find(|index| messages[*index].usage.is_some());
            if let Some(keep) = keep {
                messages[keep].metadata.remove("usage_events");
                for &index in &assistant_indices {
                    if index != keep {
                        messages[index].usage = None;
                        suppressed.insert(index);
                    }
                }
            } else {
                for &index in &assistant_indices {
                    suppressed.insert(index);
                }
            }
        }
    }
    for index in suppressed {
        messages[index].usage = None;
        messages[index]
            .metadata
            .insert("usage_events".into(), Value::Array(Vec::new()));
    }
}

fn file_modified_ms(path: &Path) -> i64 {
    fs::metadata(path)
        .ok()
        .and_then(|metadata| metadata.modified().ok())
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn format_timestamp_ms(timestamp: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(timestamp)
        .map(|time| time.to_rfc3339_opts(SecondsFormat::Millis, true))
        .unwrap_or_default()
}

fn summarize_transcript(path: &Path, modified: i64) -> TranscriptSummary {
    let mut summary = TranscriptSummary {
        title: None,
        created_at: modified,
    };
    let Ok(file) = fs::File::open(path) else {
        return summary;
    };
    for line in BufReader::new(file).lines().take(500).map_while(Result::ok) {
        let Ok(record) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if record.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let content = record
            .pointer("/message/content")
            .or_else(|| record.get("content"));
        let Some(content) = content else {
            continue;
        };
        let raw = transcript_text_content(content);
        let (query, timestamp) = extract_user_query_and_timestamp(&raw);
        if timestamp.is_some_and(|timestamp| timestamp > 0) {
            summary.created_at = timestamp.unwrap();
        }
        if !query.trim().is_empty() {
            summary.title = Some(title_from_query(&query));
            break;
        }
    }
    summary
}

fn parse_transcript(source: &str, fallback_ms: i64) -> Vec<SessionMessage> {
    let fallback_timestamp = format_timestamp_ms(fallback_ms);
    let mut current_timestamp = fallback_timestamp.clone();
    let mut messages = Vec::new();
    let mut tool_index = 0usize;
    for line in source.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(role) = record.get("role").and_then(Value::as_str) else {
            continue;
        };
        let content = record
            .pointer("/message/content")
            .or_else(|| record.get("content"));
        match role {
            "user" => {
                let mut text_parts = Vec::new();
                let mut results = Vec::new();
                match content {
                    Some(Value::String(text)) => text_parts.push(text.clone()),
                    Some(Value::Array(items)) => {
                        for item in items {
                            match item.get("type").and_then(Value::as_str) {
                                Some("text") => {
                                    if let Some(text) = item.get("text").and_then(Value::as_str) {
                                        text_parts.push(text.to_owned());
                                    }
                                }
                                Some("tool_result") => {
                                    if let Some(message) =
                                        transcript_tool_result_message(item, &current_timestamp)
                                    {
                                        results.push(message);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
                let raw = text_parts.join("\n\n");
                let (query, timestamp) = extract_user_query_and_timestamp(&raw);
                if let Some(timestamp) = timestamp.filter(|timestamp| *timestamp > 0) {
                    current_timestamp = format_timestamp_ms(timestamp);
                }
                if !query.is_empty() {
                    messages.push(SessionMessage::text(
                        MessageType::User,
                        current_timestamp.clone(),
                        query,
                    ));
                }
                messages.extend(results);
            }
            "assistant" => {
                let mut text = String::new();
                let mut pending_reasoning = String::new();
                let mut pending_reasoning_timestamp = None;
                let flush_text =
                    |messages: &mut Vec<SessionMessage>,
                     text: &mut String,
                     pending_reasoning: &mut String,
                     pending_reasoning_timestamp: &mut Option<String>| {
                        if text.trim().is_empty() {
                            text.clear();
                            return;
                        }
                        let mut message = SessionMessage::text(
                            MessageType::Assistant,
                            current_timestamp.clone(),
                            normalize_cursor_markdown(text.trim()),
                        );
                        if !pending_reasoning.is_empty() {
                            message.reasoning_content = Some(std::mem::take(pending_reasoning));
                            *pending_reasoning_timestamp = None;
                        }
                        messages.push(message);
                        text.clear();
                    };
                if let Some(Value::Array(items)) = content {
                    for item in items {
                        match item.get("type").and_then(Value::as_str) {
                            Some("text") => {
                                if let Some(value) = item.get("text").and_then(Value::as_str) {
                                    let value = value.trim();
                                    if !value.is_empty() {
                                        if !text.is_empty() {
                                            text.push_str("\n\n");
                                        }
                                        text.push_str(value);
                                    }
                                }
                            }
                            Some("thinking" | "reasoning") => {
                                let value = item
                                    .get("text")
                                    .or_else(|| item.get("thinking"))
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|value| !value.is_empty());
                                if let Some(value) = value {
                                    if !pending_reasoning.is_empty() {
                                        pending_reasoning.push_str("\n\n");
                                    }
                                    pending_reasoning.push_str(value);
                                    pending_reasoning_timestamp = Some(current_timestamp.clone());
                                }
                            }
                            Some("tool_use") => {
                                flush_text(
                                    &mut messages,
                                    &mut text,
                                    &mut pending_reasoning,
                                    &mut pending_reasoning_timestamp,
                                );
                                let raw_name = item
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .filter(|name| !name.is_empty())
                                    .unwrap_or("tool");
                                let (tool_name, tool_input) =
                                    normalize_transcript_tool(raw_name, item.get("input"));
                                let call_id = item
                                    .get("id")
                                    .or_else(|| item.get("tool_use_id"))
                                    .or_else(|| item.get("tool_call_id"))
                                    .and_then(Value::as_str)
                                    .filter(|id| !id.is_empty())
                                    .map(str::to_owned)
                                    .unwrap_or_else(|| format!("transcript-tool-{tool_index}"));
                                tool_index += 1;
                                let mut message = SessionMessage::text(
                                    MessageType::ToolUse,
                                    current_timestamp.clone(),
                                    "",
                                );
                                message.content = None;
                                message.tool_name = Some(tool_name);
                                message.tool_input = Some(tool_input);
                                message.call_id = Some(call_id);
                                message.metadata.insert(
                                    "cursorTool".into(),
                                    Value::String(raw_name.to_owned()),
                                );
                                if !pending_reasoning.is_empty() {
                                    message.reasoning_content =
                                        Some(std::mem::take(&mut pending_reasoning));
                                    pending_reasoning_timestamp = None;
                                }
                                messages.push(message);
                            }
                            Some("tool_result") => {
                                flush_text(
                                    &mut messages,
                                    &mut text,
                                    &mut pending_reasoning,
                                    &mut pending_reasoning_timestamp,
                                );
                                if let Some(message) =
                                    transcript_tool_result_message(item, &current_timestamp)
                                {
                                    messages.push(message);
                                }
                            }
                            _ => {}
                        }
                    }
                    flush_text(
                        &mut messages,
                        &mut text,
                        &mut pending_reasoning,
                        &mut pending_reasoning_timestamp,
                    );
                } else if let Some(Value::String(text)) = content {
                    let (query, _) = extract_user_query_and_timestamp(text);
                    if !query.is_empty() {
                        messages.push(SessionMessage::text(
                            MessageType::Assistant,
                            current_timestamp.clone(),
                            normalize_cursor_markdown(&query),
                        ));
                    }
                }
                flush_pending_reasoning(
                    &mut messages,
                    &mut pending_reasoning,
                    &mut pending_reasoning_timestamp,
                    &current_timestamp,
                    None,
                );
            }
            _ => {}
        }
    }
    messages
}

fn transcript_text_content(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .filter(|item| item.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => String::new(),
    }
}

fn extract_user_query_and_timestamp(raw: &str) -> (String, Option<i64>) {
    let mut text = raw.trim().to_owned();
    let mut timestamp = None;
    if let Some(start) = text.find("<timestamp>") {
        let after = start + "<timestamp>".len();
        if let Some(relative_end) = text[after..].find("</timestamp>") {
            let tag = &text[after..after + relative_end];
            timestamp = parse_cursor_timestamp_tag(tag);
            let end = after + relative_end + "</timestamp>".len();
            text = format!("{}{}", &text[..start], &text[end..]);
        }
    }
    if let Some(start) = text.find("<user_query>") {
        let after = start + "<user_query>".len();
        if let Some(relative_end) = text[after..].find("</user_query>") {
            text = text[after..after + relative_end].trim().to_owned();
        }
    }
    (text.trim().to_owned(), timestamp)
}

fn parse_cursor_timestamp_tag(tag: &str) -> Option<i64> {
    let tag = tag.trim();
    let (body, timezone) = tag.rsplit_once(" (UTC")?;
    let timezone = timezone.trim_end_matches(')').trim();
    let sign = if timezone.starts_with('-') { -1 } else { 1 };
    let timezone = timezone.trim_start_matches(['+', '-']);
    let (hours, minutes) = match timezone.split_once(':') {
        Some((hours, minutes)) => (hours.parse::<i32>().ok()?, minutes.parse::<i32>().ok()?),
        None => (timezone.parse::<i32>().ok()?, 0),
    };
    let offset = FixedOffset::east_opt(sign * (hours * 3600 + minutes * 60))?;
    let (_, date_part) = body.split_once(',')?;
    let date_part = date_part.trim();
    for format in ["%b %d, %Y, %I:%M %p", "%b %e, %Y, %I:%M %p"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(date_part, format) {
            if let Some(time) = offset.from_local_datetime(&naive).single() {
                return Some(time.timestamp_millis());
            }
        }
    }
    None
}

fn title_from_query(query: &str) -> String {
    let collapsed = query.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let prefix = chars.by_ref().take(80).collect::<String>();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn normalize_transcript_tool(name: &str, input: Option<&Value>) -> (String, Map<String, Value>) {
    let mut map = match input {
        Some(Value::Object(map)) => map.clone(),
        Some(Value::Null) | None => Map::new(),
        Some(other) => {
            let mut map = Map::new();
            map.insert("input".into(), other.clone());
            map
        }
    };
    match name.to_ascii_lowercase().as_str() {
        "shell" => ("bash".into(), map),
        "read" => {
            if let Some(path) = map.remove("path") {
                map.entry("file_path").or_insert(path);
            }
            ("read".into(), map)
        }
        "edit" => {
            if let Some(path) = map.remove("path") {
                map.entry("file_path").or_insert(path);
            }
            ("edit".into(), map)
        }
        "write" => {
            if let Some(path) = map.remove("path") {
                map.entry("file_path").or_insert(path);
            }
            ("write".into(), map)
        }
        "grep" => ("grep".into(), map),
        "glob" => {
            let mut output = Map::new();
            if let Some(pattern) = map
                .remove("glob_pattern")
                .or_else(|| map.remove("globPattern"))
                .or_else(|| map.remove("pattern"))
            {
                output.insert("pattern".into(), pattern);
            }
            if let Some(path) = map.remove("path").or_else(|| map.remove("targetDirectory")) {
                output.insert("path".into(), path);
            }
            for (key, value) in map {
                output.entry(key).or_insert(value);
            }
            ("glob".into(), output)
        }
        _ => (name.to_owned(), map),
    }
}

fn transcript_tool_result_message(item: &Value, timestamp: &str) -> Option<SessionMessage> {
    let content = item.get("content").or_else(|| item.get("result"));
    let output = match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(items)) => {
            let text = items
                .iter()
                .filter_map(|item| {
                    item.get("text")
                        .and_then(Value::as_str)
                        .or_else(|| item.as_str())
                })
                .collect::<Vec<_>>()
                .join("\n");
            if text.is_empty() {
                serde_json::to_string_pretty(&Value::Array(items.clone())).ok()?
            } else {
                text
            }
        }
        Some(value) if !value.is_null() => serde_json::to_string_pretty(value).ok()?,
        _ => return None,
    };
    if output.is_empty() {
        return None;
    }
    let call_id = item
        .get("tool_use_id")
        .or_else(|| item.get("tool_call_id"))
        .or_else(|| item.get("toolCallId"))
        .or_else(|| item.get("id"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    let mut message = SessionMessage::text(MessageType::ToolResult, timestamp.to_owned(), "");
    message.content = None;
    message.call_id = call_id;
    message.tool_name = item
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .map(|name| normalize_transcript_tool(name, None).0);
    message.tool_output = Some(ToolOutput {
        output: Some(output),
        preview: None,
        truncated: false,
        extra: Map::new(),
    });
    if item
        .get("is_error")
        .or_else(|| item.get("isError"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        message
            .metadata
            .insert("subtype".into(), Value::String("error".into()));
    }
    Some(message)
}

fn normalize_cursor_markdown(text: &str) -> String {
    if !text.contains("```") {
        return text.to_owned();
    }
    let mut output = String::with_capacity(text.len() + 64);
    for line in text.lines() {
        if let Some((ticks, start, end, path)) = parse_cursor_code_citation(line) {
            let line_range = if start == end {
                format!("L{start}")
            } else {
                format!("L{start}–L{end}")
            };
            output.push_str(&format!("`{path}` · {line_range}\n\n{ticks}"));
            if let Some(language) = language_for_path(path) {
                output.push_str(language);
            }
            output.push('\n');
        } else {
            output.push_str(line);
            output.push('\n');
        }
    }
    if !text.ends_with('\n') {
        output.pop();
    }
    output
}

fn parse_cursor_code_citation(line: &str) -> Option<(&str, u32, u32, &str)> {
    let trimmed = line.trim_start();
    let ticks_len = trimmed.chars().take_while(|ch| *ch == '`').count();
    if ticks_len < 3 {
        return None;
    }
    let ticks = &trimmed[..ticks_len];
    let info = trimmed[ticks_len..].trim();
    let (start, rest) = info.split_once(':')?;
    if start.is_empty() || !start.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    let (end, path) = rest.split_once(':')?;
    if end.is_empty() || !end.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    let path = path.trim();
    if path.is_empty() {
        return None;
    }
    Some((ticks, start.parse().ok()?, end.parse().ok()?, path))
}

fn language_for_path(path: &str) -> Option<&'static str> {
    let file_name = path.rsplit('/').next().unwrap_or(path);
    let extension = file_name.rsplit_once('.').map(|(_, extension)| extension)?;
    Some(match extension.to_ascii_lowercase().as_str() {
        "kt" | "kts" => "kotlin",
        "rs" => "rust",
        "py" => "python",
        "ts" => "typescript",
        "tsx" => "tsx",
        "js" | "mjs" | "cjs" => "javascript",
        "jsx" => "jsx",
        "java" => "java",
        "swift" => "swift",
        "go" => "go",
        "rb" => "ruby",
        "php" => "php",
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hpp" => "cpp",
        "json" => "json",
        "md" => "markdown",
        "sh" | "bash" | "zsh" => "bash",
        "yaml" | "yml" => "yaml",
        "toml" => "toml",
        "xml" => "xml",
        "html" | "htm" => "html",
        "css" => "css",
        "sql" => "sql",
        _ => return None,
    })
}

fn encode_workspace(path: &Path) -> String {
    path.to_string_lossy()
        .trim_start_matches('/')
        .replace(['/', '\\', ':'], "-")
}

fn resolve_workspace_directory(encoded: &str, known: &[PathBuf]) -> Option<PathBuf> {
    if encoded.is_empty() || encoded == "empty-window" {
        return None;
    }
    for path in known {
        if encode_workspace(path) == encoded {
            return Some(path.clone());
        }
    }
    if let Some(path) = decode_existing_path(encoded) {
        return Some(path);
    }
    Some(PathBuf::from(format!("/{}", encoded.replace('-', "/"))))
}

fn decode_existing_path(encoded: &str) -> Option<PathBuf> {
    let parts = encoded.split('-').collect::<Vec<_>>();
    if parts
        .iter()
        .any(|part| part.is_empty() || *part == "." || *part == ".." || part.contains('/'))
    {
        return None;
    }
    decode_path_segments(Path::new("/"), &parts)
}

fn decode_path_segments(prefix: &Path, parts: &[&str]) -> Option<PathBuf> {
    if parts.is_empty() {
        return prefix.is_dir().then(|| prefix.to_path_buf());
    }
    for end in (1..=parts.len()).rev() {
        let segment = parts[..end].join("-");
        if segment == "." || segment == ".." {
            continue;
        }
        let candidate = prefix.join(&segment);
        if candidate.is_dir() {
            if let Some(found) = decode_path_segments(&candidate, &parts[end..]) {
                return Some(found);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;
    use tempfile::TempDir;

    fn create_db(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let connection = Connection::open(path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE composerHeaders (
                    composerId TEXT PRIMARY KEY,
                    workspaceId TEXT,
                    createdAt INTEGER,
                    lastUpdatedAt INTEGER,
                    isArchived INTEGER,
                    isSubagent INTEGER,
                    recency INTEGER,
                    checkpointAt INTEGER,
                    subagentTypeName TEXT,
                    value TEXT
                );
                CREATE TABLE cursorDiskKV (key TEXT PRIMARY KEY, value BLOB);",
            )
            .unwrap();
    }

    fn insert_header(
        connection: &Connection,
        id: &str,
        workspace: &str,
        name: &str,
        created_at: i64,
        updated_at: i64,
        is_draft: bool,
    ) {
        let head = serde_json::json!({
            "type": "head",
            "composerId": id,
            "name": name,
            "createdAt": created_at,
            "lastUpdatedAt": updated_at,
            "subtitle": "Edited demo.rs",
            "isDraft": is_draft,
            "workspaceIdentifier": {
                "uri": {
                    "fsPath": workspace,
                    "path": workspace
                }
            }
        });
        connection
            .execute(
                "INSERT INTO composerHeaders (composerId, workspaceId, createdAt, lastUpdatedAt, isArchived, isSubagent, recency, checkpointAt, subagentTypeName, value)
                 VALUES (?1, 'ws', ?2, ?3, 0, 0, ?3, NULL, '', ?4)",
                params![id, created_at, updated_at, head.to_string()],
            )
            .unwrap();
    }

    fn insert_kv(connection: &Connection, key: &str, value: &Value) {
        connection
            .execute(
                "INSERT INTO cursorDiskKV (key, value) VALUES (?1, ?2)",
                params![key, value.to_string()],
            )
            .unwrap();
    }

    fn fixture() -> (TempDir, CursorProvider) {
        let temp = tempfile::tempdir().unwrap();
        let projects_root = temp.path().join(".cursor/projects");
        let db_path = temp.path().join("Cursor/User/globalStorage/state.vscdb");
        create_db(&db_path);
        let connection = Connection::open(&db_path).unwrap();
        let session_id = "906a9dda-401d-41d4-a985-1624bd7b5a48";
        let workspace = "/tmp/yes-cursor-demo";
        let created = 1_796_783_388_977i64;
        let updated = 1_796_809_657_407i64;
        insert_header(
            &connection,
            session_id,
            workspace,
            "Codebuddy workflow exploration",
            created,
            updated,
            false,
        );
        insert_kv(
            &connection,
            &format!("composerData:{session_id}"),
            &serde_json::json!({
                "composerId": session_id,
                "name": "Codebuddy workflow exploration",
                "subtitle": "Edited demo.rs",
                "createdAt": created,
                "lastUpdatedAt": updated,
                "modelConfig": {"modelName": "gemini-4-neon"},
                "workspaceIdentifier": {"uri": {"fsPath": workspace}}
            }),
        );
        let user_id = "user-bubble";
        let thinking_id = "assistant-bubble/s:0";
        let tool_id = "assistant-bubble/t:0_tool_1";
        let answer_id = "assistant-bubble";
        insert_kv(
            &connection,
            &format!("composerConvHeaders:{session_id}:000000"),
            &serde_json::json!([
                {"bubbleId": user_id, "type": 1},
                {"bubbleId": thinking_id, "type": 2},
                {"bubbleId": tool_id, "type": 2},
                {"bubbleId": answer_id, "type": 2}
            ]),
        );
        insert_kv(
            &connection,
            &format!("bubbleId:{session_id}:{user_id}"),
            &serde_json::json!({
                "type": 1,
                "bubbleId": user_id,
                "text": "please inspect the project",
                "createdAt": "2026-12-09T02:29:49.337Z"
            }),
        );
        insert_kv(
            &connection,
            &format!("bubbleId:{session_id}:{thinking_id}"),
            &serde_json::json!({
                "type": 2,
                "bubbleId": thinking_id,
                "thinking": {"text": "I should check the files first."},
                "createdAt": "2026-12-09T02:29:49.400Z"
            }),
        );
        insert_kv(
            &connection,
            &format!("bubbleId:{session_id}:{tool_id}"),
            &serde_json::json!({
                "type": 2,
                "bubbleId": tool_id,
                "createdAt": "2026-12-09T02:29:50.000Z",
                "startedAtMs": 1796783390000i64,
                "completedAtMs": 1796783390500i64,
                "toolFormerData": {
                    "toolCallId": "1_tool_1",
                    "name": "run_terminal_command_v2",
                    "status": "completed",
                    "params": "{\"command\":\"echo hi\",\"cwd\":\"\"}",
                    "result": "{\"output\":\"hi\\n\",\"exitCode\":0}"
                }
            }),
        );
        insert_kv(
            &connection,
            &format!("bubbleId:{session_id}:{answer_id}"),
            &serde_json::json!({
                "type": 2,
                "bubbleId": answer_id,
                "text": "All done.",
                "createdAt": "2026-12-09T02:29:51.000Z",
                "tokenCount": {"inputTokens": 12, "outputTokens": 4}
            }),
        );
        // A draft session without messages should never appear.
        insert_header(
            &connection,
            "empty-state-draft",
            "",
            "",
            created,
            updated,
            true,
        );
        insert_kv(
            &connection,
            "composerData:empty-state-draft",
            &serde_json::json!({"composerId": "empty-state-draft", "isDraft": true}),
        );

        let transcript_id = "11111111-2222-4333-8444-555555555555";
        let transcript_dir = projects_root
            .join("Users-krabswang-demo-project")
            .join("agent-transcripts")
            .join(transcript_id);
        fs::create_dir_all(&transcript_dir).unwrap();
        let transcript = serde_json::json!({
            "role": "user",
            "message": {"content": [{"type": "text", "text": "<timestamp>Tuesday, Dec 8, 2026, 12:39 PM (UTC+8)</timestamp>\n<user_query>\nFix the animation\n</user_query>"}]}
        });
        let assistant = serde_json::json!({
            "role": "assistant",
            "message": {"content": [
                {"type": "text", "text": "Let me read it."},
                {"type": "tool_use", "name": "Read", "input": {"path": "src/animation.kt"}}
            ]}
        });
        let done = serde_json::json!({
            "role": "assistant",
            "message": {"content": [{"type": "text", "text": "Fixed."}]}
        });
        fs::write(
            transcript_dir.join(format!("{transcript_id}.jsonl")),
            format!("{transcript}\n{assistant}\n{done}\n"),
        )
        .unwrap();

        let provider = CursorProvider::with_paths(projects_root, vec![db_path]);
        (temp, provider)
    }

    #[test]
    fn lists_db_and_transcript_sessions_without_drafts() {
        let (_temp, provider) = fixture();
        let sessions = provider.sessions().unwrap();
        assert_eq!(sessions.len(), 2);
        assert!(
            sessions
                .iter()
                .all(|session| session.app_type == AppType::Cursor)
        );
        let db_session = sessions
            .iter()
            .find(|session| session.id == "906a9dda-401d-41d4-a985-1624bd7b5a48")
            .unwrap();
        assert_eq!(db_session.first_message, "Codebuddy workflow exploration");
        assert_eq!(db_session.message_count, 4);
        assert_eq!(
            db_session.directory.as_deref(),
            Some(Path::new("/tmp/yes-cursor-demo"))
        );
        let transcript_session = sessions
            .iter()
            .find(|session| session.id == "11111111-2222-4333-8444-555555555555")
            .unwrap();
        assert_eq!(transcript_session.first_message, "Fix the animation");
        assert_eq!(
            transcript_session
                .file_path
                .extension()
                .and_then(|ext| ext.to_str()),
            Some("jsonl")
        );
    }

    #[test]
    fn normalizes_cursor_code_citations_into_markdown_blocks() {
        let source = "Intro\n```961:962:dir/LuckyBagDetailApp.kt\n    val x = 1\n```\n```7:7:script.unknown\nrun\n```";
        let output = normalize_cursor_markdown(source);
        assert_eq!(
            output,
            "Intro\n`dir/LuckyBagDetailApp.kt` · L961–L962\n\n```kotlin\n    val x = 1\n```\n`script.unknown` · L7\n\n```\nrun\n```"
        );
        assert_eq!(
            normalize_cursor_markdown("plain ``` code"),
            "plain ``` code"
        );
    }

    #[test]
    fn parses_db_messages_thinking_tools_and_usage() {
        let (_temp, provider) = fixture();
        let detail = provider
            .session_detail("906a9dda-401d-41d4-a985-1624bd7b5a48")
            .unwrap()
            .unwrap();
        assert_eq!(detail.messages.len(), 4);
        assert_eq!(detail.messages[0].message_type, MessageType::User);
        assert_eq!(
            detail.messages[0].content.as_deref(),
            Some("please inspect the project")
        );
        assert_eq!(detail.messages[1].message_type, MessageType::ToolUse);
        assert_eq!(detail.messages[1].tool_name.as_deref(), Some("bash"));
        assert_eq!(
            detail.messages[1]
                .tool_input
                .as_ref()
                .and_then(|input| input.get("command"))
                .and_then(Value::as_str),
            Some("echo hi")
        );
        assert_eq!(
            detail.messages[1].reasoning_content.as_deref(),
            Some("I should check the files first.")
        );
        assert_eq!(detail.messages[2].message_type, MessageType::ToolResult);
        assert_eq!(
            detail.messages[2]
                .tool_output
                .as_ref()
                .and_then(|output| output.output.as_deref()),
            Some("hi\n")
        );
        assert_eq!(detail.messages[3].message_type, MessageType::Assistant);
        assert_eq!(detail.messages[3].content.as_deref(), Some("All done."));
        assert_eq!(detail.messages[3].model.as_deref(), Some("gemini-4-neon"));
        assert_eq!(
            detail.messages[3]
                .usage
                .as_ref()
                .and_then(|usage| usage.total_tokens),
            Some(16)
        );
        assert_eq!(detail.session.message_count, 4);
    }

    #[test]
    fn derives_usage_from_context_window_snapshots_and_final_context() {
        let temp = tempfile::tempdir().unwrap();
        let projects_root = temp.path().join(".cursor/projects");
        let db_path = temp.path().join("state.vscdb");
        create_db(&db_path);
        let connection = Connection::open(&db_path).unwrap();
        let created = 1_700_000_000_000i64;
        let snapshot_session = "44444444-4444-4444-8444-444444444444";
        insert_header(
            &connection,
            snapshot_session,
            "/tmp/demo",
            "Snapshot",
            created,
            created + 10,
            false,
        );
        insert_kv(
            &connection,
            &format!("composerData:{snapshot_session}"),
            &serde_json::json!({
                "composerId": snapshot_session,
                "name": "Snapshot",
                "createdAt": created,
                "lastUpdatedAt": created + 10,
                "contextTokensUsed": 1500,
                "modelConfig": {"modelName": "gemini-4-neon"}
            }),
        );
        let user_one = "u1";
        let answer_one = "a1";
        let user_two = "u2";
        let answer_two = "a2";
        insert_kv(
            &connection,
            &format!("composerConvHeaders:{snapshot_session}:000000"),
            &serde_json::json!([
                {"bubbleId": user_one, "type": 1},
                {"bubbleId": answer_one, "type": 2},
                {"bubbleId": user_two, "type": 1},
                {"bubbleId": answer_two, "type": 2}
            ]),
        );
        for (bubble_id, value) in [
            (
                user_one,
                serde_json::json!({"type": 1, "bubbleId": user_one, "text": "first", "createdAt": "2026-12-09T02:00:00.000Z"}),
            ),
            (
                answer_one,
                serde_json::json!({"type": 2, "bubbleId": answer_one, "text": "first reply", "createdAt": "2026-12-09T02:00:01.000Z"}),
            ),
            (
                user_two,
                serde_json::json!({
                    "type": 1,
                    "bubbleId": user_two,
                    "text": "second",
                    "createdAt": "2026-12-09T02:01:00.000Z",
                    "contextWindowStatusAtCreation": {"tokensUsed": 900, "tokenLimit": 300000}
                }),
            ),
            (
                answer_two,
                serde_json::json!({"type": 2, "bubbleId": answer_two, "text": "second reply", "createdAt": "2026-12-09T02:01:01.000Z"}),
            ),
        ] {
            insert_kv(
                &connection,
                &format!("bubbleId:{snapshot_session}:{bubble_id}"),
                &value,
            );
        }

        let fallback_session = "55555555-5555-4555-8555-555555555555";
        insert_header(
            &connection,
            fallback_session,
            "/tmp/demo",
            "Fallback",
            created,
            created + 10,
            false,
        );
        insert_kv(
            &connection,
            &format!("composerData:{fallback_session}"),
            &serde_json::json!({
                "composerId": fallback_session,
                "name": "Fallback",
                "createdAt": created,
                "lastUpdatedAt": created + 10,
                "contextTokensUsed": 777,
                "modelConfig": {"modelName": "gemini-4-neon"}
            }),
        );
        let fallback_user = "fu";
        let fallback_answer = "fa";
        insert_kv(
            &connection,
            &format!("composerConvHeaders:{fallback_session}:000000"),
            &serde_json::json!([
                {"bubbleId": fallback_user, "type": 1},
                {"bubbleId": fallback_answer, "type": 2}
            ]),
        );
        insert_kv(
            &connection,
            &format!("bubbleId:{fallback_session}:{fallback_user}"),
            &serde_json::json!({"type": 1, "bubbleId": fallback_user, "text": "only turn", "createdAt": "2026-12-09T02:00:00.000Z"}),
        );
        insert_kv(
            &connection,
            &format!("bubbleId:{fallback_session}:{fallback_answer}"),
            &serde_json::json!({"type": 2, "bubbleId": fallback_answer, "text": "only reply", "createdAt": "2026-12-09T02:00:01.000Z"}),
        );

        let provider = CursorProvider::with_paths(projects_root, vec![db_path]);
        let snapshot = provider.session_detail(snapshot_session).unwrap().unwrap();
        let replies = snapshot
            .messages
            .iter()
            .filter(|message| message.message_type == MessageType::Assistant)
            .collect::<Vec<_>>();
        assert_eq!(replies.len(), 2);
        assert!(replies[0].usage.is_none());
        let usage = replies[1].usage.as_ref().unwrap();
        assert_eq!(usage.input_tokens, Some(900));
        assert_eq!(usage.output_tokens, None);
        assert_eq!(usage.total_tokens, Some(900));
        assert_eq!(usage.cache_read_tokens, None);

        let fallback = provider.session_detail(fallback_session).unwrap().unwrap();
        let answer = fallback
            .messages
            .iter()
            .find(|message| message.message_type == MessageType::Assistant)
            .unwrap();
        let usage = answer.usage.as_ref().unwrap();
        assert_eq!(usage.input_tokens, Some(777));
        assert_eq!(usage.total_tokens, Some(777));
        assert_eq!(usage.output_tokens, None);
    }

    #[test]
    fn prefers_structured_log_usage_for_output_and_cache() {
        let temp = tempfile::tempdir().unwrap();
        let projects_root = temp.path().join(".cursor/projects");
        let logs_root = temp.path().join("Cursor/logs");
        let db_path = temp.path().join("state.vscdb");
        create_db(&db_path);
        let connection = Connection::open(&db_path).unwrap();
        let id = "66666666-6666-4666-8666-666666666666";
        let created = 1_700_000_000_000i64;
        insert_header(
            &connection,
            id,
            "/tmp/demo",
            "Log usage",
            created,
            created + 10,
            false,
        );
        insert_kv(
            &connection,
            &format!("composerData:{id}"),
            &serde_json::json!({
                "composerId": id,
                "name": "Log usage",
                "createdAt": created,
                "lastUpdatedAt": created + 10,
                "contextTokensUsed": 900,
                "modelConfig": {"modelName": "gemini-4-neon"}
            }),
        );
        let user_id = "log-user";
        let answer_id = "log-answer";
        insert_kv(
            &connection,
            &format!("composerConvHeaders:{id}:000000"),
            &serde_json::json!([
                {"bubbleId": user_id, "type": 1},
                {"bubbleId": answer_id, "type": 2}
            ]),
        );
        insert_kv(
            &connection,
            &format!("bubbleId:{id}:{user_id}"),
            &serde_json::json!({
                "type": 1,
                "bubbleId": user_id,
                "text": "question",
                "createdAt": "2026-12-08T00:00:00.000Z",
                "contextWindowStatusAtCreation": {"tokensUsed": 500, "tokenLimit": 300000}
            }),
        );
        insert_kv(
            &connection,
            &format!("bubbleId:{id}:{answer_id}"),
            &serde_json::json!({
                "type": 2,
                "bubbleId": answer_id,
                "text": "answer",
                "createdAt": "2026-12-08T01:00:00.000Z"
            }),
        );
        let log_dir = logs_root.join("20261209T101539").join("window1/exthost");
        fs::create_dir_all(&log_dir).unwrap();
        let log_path =
            log_dir.join("Cursor Structured Logs.workspaceId-test.20261209T101541_9346bc9b.log");
        let log = [
            format!(
                "2026-12-09 10:29:58.362 [info] {{\"level\":\"debug\",\"key\":\"agent_exec\",\"message\":\"context\",\"metadata\":{{\"conversationId\":\"{id}\"}}}}"
            ),
            "2026-12-09 10:29:58.371 [debug] {\"level\":\"debug\",\"key\":\"agent_exec\",\"message\":\"Setting token details for client token ring\",\"metadata\":{\"modelName\":\"gemini-4-neon\",\"usedTokens\":\"19395\",\"inputTokens\":\"18820\",\"outputTokens\":\"575\",\"cacheReadTokens\":\"6872\",\"cacheWriteTokens\":\"0\"}}".to_owned(),
        ]
        .join("\n");
        fs::write(log_path, log).unwrap();

        let provider =
            CursorProvider::with_paths(projects_root, vec![db_path]).with_logs_root(logs_root);
        let detail = provider.session_detail(id).unwrap().unwrap();
        let answer = detail
            .messages
            .iter()
            .find(|message| message.message_type == MessageType::Assistant)
            .unwrap();
        let usage = answer.usage.as_ref().unwrap();
        assert_eq!(usage.input_tokens, Some(18820));
        assert_eq!(usage.output_tokens, Some(575));
        assert_eq!(usage.total_tokens, Some(19395));
        assert_eq!(usage.cache_read_tokens, Some(6872));
        let records = crate::usage::records(&detail);
        assert_eq!(records.len(), 1);
        let record_usage = records[0].usage.as_ref().unwrap();
        assert_eq!(record_usage.output_tokens, Some(575));
        assert_eq!(record_usage.cache_read_tokens, Some(6872));
    }

    #[test]
    fn resolves_edit_content_into_old_and_new_strings() {
        let temp = tempfile::tempdir().unwrap();
        let projects_root = temp.path().join(".cursor/projects");
        let db_path = temp.path().join("state.vscdb");
        create_db(&db_path);
        let connection = Connection::open(&db_path).unwrap();
        let id = "22222222-2222-4222-8222-222222222222";
        let created = 1_700_000_000_000i64;
        insert_header(
            &connection,
            id,
            "/tmp/demo",
            "Edit",
            created,
            created + 10,
            false,
        );
        insert_kv(
            &connection,
            &format!("composerData:{id}"),
            &serde_json::json!({"composerId": id, "name": "Edit", "createdAt": created, "lastUpdatedAt": created + 10}),
        );
        let bubble_id = "tool-bubble";
        insert_kv(
            &connection,
            &format!("composerConvHeaders:{id}:000000"),
            &serde_json::json!([{"bubbleId": bubble_id, "type": 2}]),
        );
        insert_kv(
            &connection,
            &format!("bubbleId:{id}:{bubble_id}"),
            &serde_json::json!({
                "type": 2,
                "bubbleId": bubble_id,
                "createdAt": "2026-12-09T02:29:50.000Z",
                "toolFormerData": {
                    "toolCallId": "tool-1",
                    "name": "edit_file_v2",
                    "status": "completed",
                    "params": "{\"relativeWorkspacePath\":\"/tmp/demo/a.rs\"}",
                    "result": "{\"beforeContentId\":\"composer.content.before\",\"afterContentId\":\"composer.content.after\"}"
                }
            }),
        );
        insert_kv(
            &connection,
            "composer.content.before",
            &Value::String("old line\n".into()),
        );
        insert_kv(
            &connection,
            "composer.content.after",
            &Value::String("new line\n".into()),
        );
        let provider = CursorProvider::with_paths(projects_root, vec![db_path]);
        let detail = provider.session_detail(id).unwrap().unwrap();
        let tool = detail
            .messages
            .iter()
            .find(|message| message.message_type == MessageType::ToolUse)
            .unwrap();
        assert_eq!(tool.tool_name.as_deref(), Some("edit_file"));
        let input = tool.tool_input.as_ref().unwrap();
        assert_eq!(
            input.get("file_path").and_then(Value::as_str),
            Some("/tmp/demo/a.rs")
        );
        assert_eq!(
            input.get("old_string").and_then(Value::as_str),
            Some("old line\n")
        );
        assert_eq!(
            input.get("new_string").and_then(Value::as_str),
            Some("new line\n")
        );
    }

    #[test]
    fn parses_transcript_fallback_messages_and_boundaries() {
        let (_temp, provider) = fixture();
        let session = provider
            .sessions()
            .unwrap()
            .into_iter()
            .find(|session| session.id == "11111111-2222-4333-8444-555555555555")
            .unwrap();
        let detail = provider
            .session_detail_from_summary(&session)
            .unwrap()
            .unwrap();
        assert_eq!(detail.messages.len(), 4);
        assert_eq!(detail.messages[0].message_type, MessageType::User);
        assert_eq!(
            detail.messages[0].content.as_deref(),
            Some("Fix the animation")
        );
        assert_eq!(
            detail.messages[0].timestamp,
            format_timestamp_ms(
                parse_cursor_timestamp_tag("Tuesday, Dec 8, 2026, 12:39 PM (UTC+8)").unwrap()
            )
        );
        assert_eq!(detail.messages[1].message_type, MessageType::Assistant);
        assert_eq!(detail.messages[2].message_type, MessageType::ToolUse);
        assert_eq!(detail.messages[2].tool_name.as_deref(), Some("read"));
        assert_eq!(
            detail.messages[2]
                .tool_input
                .as_ref()
                .and_then(|input| input.get("file_path"))
                .and_then(Value::as_str),
            Some("src/animation.kt")
        );
        assert_eq!(detail.messages[3].message_type, MessageType::Assistant);
        assert_eq!(detail.messages[3].content.as_deref(), Some("Fixed."));

        let mut invalid = session.clone();
        invalid.file_path = std::path::PathBuf::from("/tmp/outside.jsonl");
        assert!(provider.session_detail_from_summary(&invalid).is_err());

        let db_session = provider
            .sessions()
            .unwrap()
            .into_iter()
            .find(|session| session.id == "906a9dda-401d-41d4-a985-1624bd7b5a48")
            .unwrap();
        let mut invalid_db = db_session.clone();
        invalid_db.file_path = std::path::PathBuf::from("/tmp/outside.vscdb");
        assert!(provider.session_detail_from_summary(&invalid_db).is_err());
    }

    #[test]
    fn falls_back_to_transcript_when_database_is_absent() {
        let temp = tempfile::tempdir().unwrap();
        let projects_root = temp.path().join("projects");
        let id = "33333333-3333-4333-8333-333333333333";
        let dir = projects_root
            .join("Users-demo-project")
            .join("agent-transcripts")
            .join(id);
        fs::create_dir_all(&dir).unwrap();
        let record = serde_json::json!({
            "role": "user",
            "message": {"content": [{"type": "text", "text": "<user_query>Hello there</user_query>"}]}
        });
        fs::write(dir.join(format!("{id}.jsonl")), format!("{record}\n")).unwrap();
        let provider = CursorProvider::with_paths(projects_root.clone(), vec![]);
        let sessions = provider.sessions().unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].first_message, "Hello there");
        assert_eq!(sessions[0].app_type, AppType::Cursor);
        assert!(provider.is_available());
        let detail = provider.session_detail(id).unwrap().unwrap();
        assert_eq!(detail.messages.len(), 1);
        assert_eq!(detail.messages[0].content.as_deref(), Some("Hello there"));
    }

    #[test]
    fn reads_grok_agent_host_sessions_with_meta_and_subagents() {
        let temp = tempfile::tempdir().unwrap();
        let projects_root = temp.path().join(".grok/agent-host-daemon/projects");
        let sessions_root = temp.path().join(".grok/agent-host-daemon/sessions");
        let parent_id = "44444444-4444-4444-8444-444444444444";
        let child_id = "55555555-5555-4555-8555-555555555555";
        let workspace = "/tmp/yes-grok-demo";
        let project_dir = projects_root
            .join("tmp-yes-grok-demo")
            .join("agent-transcripts");
        let parent_dir = project_dir.join(parent_id);
        fs::create_dir_all(parent_dir.join("subagents")).unwrap();
        let record = |query: &str| {
            serde_json::json!({
                "role": "user",
                "message": {"content": [{"type": "text", "text": format!("<user_query>{query}</user_query>")}]}
            })
            .to_string()
        };
        fs::write(
            parent_dir.join(format!("{parent_id}.jsonl")),
            format!("{}\n", record("Parent question")),
        )
        .unwrap();
        fs::write(
            parent_dir
                .join("subagents")
                .join(format!("{child_id}.jsonl")),
            format!("{}\n", record("Child question")),
        )
        .unwrap();

        let parent_meta_dir = sessions_root.join(parent_id);
        fs::create_dir_all(&parent_meta_dir).unwrap();
        let connection = Connection::open(parent_meta_dir.join("session.sqlite")).unwrap();
        connection
            .execute_batch("CREATE TABLE cursorDiskKV (key TEXT PRIMARY KEY, value BLOB);")
            .unwrap();
        let call = serde_json::json!({
            "role": "assistant",
            "content": [{
                "type": "tool-call",
                "toolCallId": "call-1",
                "toolName": "CallDynamicTool",
                "args": {
                    "toolName": "Task",
                    "arguments": {"subagent_type": "explorer"}
                }
            }]
        });
        let result = serde_json::json!({
            "role": "tool",
            "content": [{
                "type": "tool-result",
                "toolCallId": "call-1",
                "toolName": "CallDynamicTool",
                "result": format!("This is the output of the subagent.\n\nAgent ID: {child_id} (can be used with resume)")
            }]
        });
        for (key, value) in [("call", call), ("result", result)] {
            connection
                .execute(
                    "INSERT INTO cursorDiskKV (key, value) VALUES (?1, ?2)",
                    params![
                        format!("agentKv:blob:{key}"),
                        serde_json::to_vec(&value).unwrap()
                    ],
                )
                .unwrap();
        }
        drop(connection);
        fs::write(
            parent_meta_dir.join("meta.json"),
            serde_json::json!({
                "sessionId": parent_id,
                "title": "Grok Build session",
                "createdAtMs": 1_795_000_000_000i64,
                "updatedAtMs": 1_795_000_100_000i64,
                "isArchived": false,
                "workspacePaths": [workspace]
            })
            .to_string(),
        )
        .unwrap();
        let child_meta_dir = sessions_root.join(child_id);
        fs::create_dir_all(&child_meta_dir).unwrap();
        fs::write(
            child_meta_dir.join("meta.json"),
            serde_json::json!({
                "sessionId": child_id,
                "createdAtMs": 1_795_000_010_000i64,
                "updatedAtMs": 1_795_000_020_000i64,
                "workspacePaths": [workspace]
            })
            .to_string(),
        )
        .unwrap();

        let provider = CursorProvider::with_paths(projects_root, vec![])
            .with_host_sessions_root(sessions_root);
        let sessions = provider.sessions().unwrap();
        assert_eq!(sessions.len(), 2);
        let parent = sessions
            .iter()
            .find(|session| session.id == parent_id)
            .unwrap();
        assert_eq!(parent.first_message, "Grok Build session");
        assert_eq!(parent.created_at, 1_795_000_000_000);
        assert_eq!(parent.updated_at, 1_795_000_100_000);
        assert_eq!(parent.directory.as_deref(), Some(Path::new(workspace)));
        assert_eq!(parent.kind, SessionKind::Main);
        let child = sessions
            .iter()
            .find(|session| session.id == child_id)
            .unwrap();
        assert_eq!(child.first_message, "Child question");
        assert_eq!(child.kind, SessionKind::Subagent);
        assert_eq!(child.parent_session_id.as_deref(), Some(parent_id));
        assert_eq!(child.agent_type.as_deref(), Some("explorer"));
        let detail = provider.session_detail(parent_id).unwrap().unwrap();
        assert_eq!(detail.messages.len(), 1);
        assert_eq!(
            detail.messages[0].content.as_deref(),
            Some("Parent question")
        );
        let child_detail = provider.session_detail(child_id).unwrap().unwrap();
        assert_eq!(child_detail.messages.len(), 1);
        assert_eq!(
            child_detail.messages[0].content.as_deref(),
            Some("Child question")
        );
    }
}
