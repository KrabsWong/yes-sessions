//! Chronological activity model for a session and its linked sub-agent sessions.

use std::collections::{HashMap, HashSet};

use chrono::DateTime;

use crate::AppType;
use crate::model::{MessageType, SessionDetail, SessionMessage, TokenUsage};

pub(crate) const META_START_MS: &str = "timeline_start_ms";
pub(crate) const META_END_MS: &str = "timeline_end_ms";
pub(crate) const META_RESPONSE_START_MS: &str = "timeline_response_start_ms";
pub(crate) const META_RESPONSE_END_MS: &str = "timeline_response_end_ms";

const PREVIEW_CHARS: usize = 160;
const PREVIEW_LINE_CHARS: usize = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TimelineStepKind {
    User,
    Assistant,
    Tool,
    Subagent,
    System,
}

/// One logical event in the timeline. Tool calls combine their use and result message.
#[derive(Debug, Clone, PartialEq)]
pub struct TimelineStep {
    pub kind: TimelineStepKind,
    /// Session that owns the source message.
    pub session_id: String,
    /// Tool name or system subtype; role-like steps leave this empty.
    pub title: Option<String>,
    pub summary: Option<String>,
    pub model: Option<String>,
    pub model_provider: Option<String>,
    pub start_ms: Option<i64>,
    pub end_ms: Option<i64>,
    pub duration_ms: Option<u64>,
    pub tokens: Option<TokenUsage>,
    pub message_index: Option<usize>,
    pub failed: bool,
    pub child_session_id: Option<String>,
    pub children: Vec<TimelineGroup>,
}

impl TimelineStep {
    pub fn is_instant(&self) -> bool {
        matches!(self.kind, TimelineStepKind::User | TimelineStepKind::System)
    }

    /// Lightweight copy for detail views: keeps step metadata and child summaries
    /// without duplicating nested step trees.
    pub fn selection_copy(&self) -> Self {
        Self {
            kind: self.kind,
            session_id: self.session_id.clone(),
            title: self.title.clone(),
            summary: self.summary.clone(),
            model: self.model.clone(),
            model_provider: self.model_provider.clone(),
            start_ms: self.start_ms,
            end_ms: self.end_ms,
            duration_ms: self.duration_ms,
            tokens: self.tokens.clone(),
            message_index: self.message_index,
            failed: self.failed,
            child_session_id: self.child_session_id.clone(),
            children: self
                .children
                .iter()
                .map(|group| TimelineGroup {
                    session_id: group.session_id.clone(),
                    title: group.title.clone(),
                    app_type: group.app_type,
                    agent_type: group.agent_type.clone(),
                    steps: Vec::new(),
                    tokens: group.tokens.clone(),
                    start_ms: group.start_ms,
                    end_ms: group.end_ms,
                    step_count: group.step_count,
                    tool_count: group.tool_count,
                    subagent_count: group.subagent_count,
                    missing_children: Vec::new(),
                })
                .collect(),
        }
    }
}

/// A linked sub-agent session rendered underneath its spawn step.
#[derive(Debug, Clone, PartialEq)]
pub struct TimelineGroup {
    pub session_id: String,
    pub title: String,
    pub app_type: AppType,
    pub agent_type: Option<String>,
    pub steps: Vec<TimelineStep>,
    pub tokens: Option<TokenUsage>,
    pub start_ms: Option<i64>,
    pub end_ms: Option<i64>,
    pub step_count: usize,
    pub tool_count: usize,
    pub subagent_count: usize,
    pub missing_children: Vec<String>,
}

/// Complete timeline of a session tree.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionTimeline {
    pub steps: Vec<TimelineStep>,
    pub start_ms: Option<i64>,
    pub end_ms: Option<i64>,
    pub total_duration_ms: Option<u64>,
    pub tokens: Option<TokenUsage>,
    pub step_count: usize,
    pub tool_count: usize,
    pub subagent_count: usize,
    pub missing_children: Vec<String>,
}

/// Build a timeline from the root detail and any already loaded descendant details.
pub fn build_timeline<'a>(
    root: &'a SessionDetail,
    descendants: impl IntoIterator<Item = &'a SessionDetail>,
) -> SessionTimeline {
    let descendants = descendants.into_iter().collect::<Vec<_>>();
    let by_id = build_detail_index(root, &descendants);
    let mut visited = HashSet::from([root.session.id.clone()]);
    if let Some(uuid) = root.session.uuid.as_deref() {
        visited.insert(uuid.to_owned());
    }
    let mut missing_children = Vec::new();
    let steps = build_steps(root, &by_id, &mut visited, &mut missing_children);
    let (start_ms, end_ms, step_count, tool_count, subagent_count, tokens) = describe_steps(&steps);
    let total_duration_ms = duration_between(start_ms, end_ms);
    SessionTimeline {
        steps,
        start_ms,
        end_ms,
        total_duration_ms,
        tokens,
        step_count,
        tool_count,
        subagent_count,
        missing_children,
    }
}

fn build_detail_index<'a>(
    root: &'a SessionDetail,
    descendants: &[&'a SessionDetail],
) -> HashMap<String, &'a SessionDetail> {
    let mut index = HashMap::new();
    for detail in descendants {
        index.entry(detail.session.id.clone()).or_insert(*detail);
        if let Some(uuid) = detail.session.uuid.as_deref() {
            index.entry(uuid.to_owned()).or_insert(*detail);
        }
    }
    // A root id must never resolve back to itself as a child.
    index.remove(&root.session.id);
    if let Some(uuid) = root.session.uuid.as_deref() {
        index.remove(uuid);
    }
    index
}

fn build_group<'a>(
    detail: &'a SessionDetail,
    by_id: &HashMap<String, &'a SessionDetail>,
    visited: &mut HashSet<String>,
    missing_children: &mut Vec<String>,
) -> TimelineGroup {
    let mut group_visited = visited.clone();
    group_visited.insert(detail.session.id.clone());
    if let Some(uuid) = detail.session.uuid.as_deref() {
        group_visited.insert(uuid.to_owned());
    }
    let mut group_missing = Vec::new();
    let steps = build_steps(detail, by_id, &mut group_visited, &mut group_missing);
    for id in &group_missing {
        if !missing_children.contains(id) {
            missing_children.push(id.clone());
        }
    }
    let (start_ms, end_ms, step_count, tool_count, subagent_count, tokens) = describe_steps(&steps);
    let start_ms = start_ms.or(non_zero(detail.session.created_at));
    let end_ms = end_ms.or(non_zero(detail.session.updated_at));
    let title = if detail.session.first_message.trim().is_empty() {
        detail.session.file_name.clone()
    } else {
        truncate_text(&detail.session.first_message, PREVIEW_LINE_CHARS)
    };
    TimelineGroup {
        session_id: detail.session.id.clone(),
        title,
        app_type: detail.session.app_type,
        agent_type: detail.session.agent_type.clone(),
        steps,
        tokens,
        start_ms,
        end_ms,
        step_count,
        tool_count,
        subagent_count,
        missing_children: group_missing,
    }
}

fn non_zero(value: i64) -> Option<i64> {
    (value > 0).then_some(value)
}

fn model_and_provider(
    model: Option<&str>,
    provider: Option<&str>,
) -> (Option<String>, Option<String>) {
    let Some(model) = model.filter(|model| !model.trim().is_empty()) else {
        return (None, None);
    };
    let provider = provider
        .map(str::trim)
        .filter(|provider| !provider.is_empty())
        .map(str::to_owned);
    (Some(model.to_owned()), provider)
}

fn build_steps<'a>(
    detail: &'a SessionDetail,
    by_id: &HashMap<String, &'a SessionDetail>,
    visited: &mut HashSet<String>,
    missing_children: &mut Vec<String>,
) -> Vec<TimelineStep> {
    let messages = &detail.messages;
    let pairing = pair_tools(messages);
    let mut steps = Vec::new();
    let mut cursor_ms: Option<i64> = None;
    let mut assistant_response: Option<(String, usize)> = None;

    for (index, message) in messages.iter().enumerate() {
        match message.message_type {
            MessageType::User => {
                assistant_response = None;
                let timestamp = message_time_ms(message);
                let (model, model_provider) =
                    model_and_provider(message.model.as_deref(), message.model_provider.as_deref());
                let step = TimelineStep {
                    kind: TimelineStepKind::User,
                    session_id: detail.session.id.clone(),
                    title: None,
                    summary: message_preview(message),
                    model,
                    model_provider,
                    start_ms: timestamp,
                    end_ms: timestamp,
                    duration_ms: timestamp.map(|_| 0),
                    tokens: message.usage.clone(),
                    message_index: Some(index),
                    failed: false,
                    child_session_id: None,
                    children: Vec::new(),
                };
                cursor_ms = max_time(cursor_ms, timestamp);
                steps.push(step);
            }
            MessageType::System => {
                assistant_response = None;
                let timestamp = message_time_ms(message);
                if let Some(child_id) = child_session_id(message) {
                    let step = build_subagent_step(
                        &detail.session.id,
                        index,
                        Some(message),
                        None,
                        Some(&child_id),
                        by_id,
                        visited,
                        missing_children,
                    );
                    cursor_ms = max_time(cursor_ms, step.end_ms.or(step.start_ms));
                    steps.push(step);
                } else {
                    let (model, model_provider) = model_and_provider(
                        message.model.as_deref(),
                        message.model_provider.as_deref(),
                    );
                    let step = TimelineStep {
                        kind: TimelineStepKind::System,
                        session_id: detail.session.id.clone(),
                        title: system_title(message),
                        summary: message_preview(message),
                        model,
                        model_provider,
                        start_ms: timestamp,
                        end_ms: timestamp,
                        duration_ms: timestamp.map(|_| 0),
                        tokens: message.usage.clone(),
                        message_index: Some(index),
                        failed: message_failed(message),
                        child_session_id: None,
                        children: Vec::new(),
                    };
                    cursor_ms = max_time(cursor_ms, timestamp);
                    steps.push(step);
                }
            }
            MessageType::Assistant => {
                let response_id = response_id(message).map(str::to_owned);
                if let Some((previous_response, step_index)) = assistant_response.as_ref()
                    && response_id
                        .as_deref()
                        .is_some_and(|id| id == previous_response)
                {
                    merge_assistant_message(&mut steps[*step_index], message, cursor_ms);
                    cursor_ms = max_time(cursor_ms, steps[*step_index].end_ms);
                    continue;
                }
                let step = build_assistant_step(&detail.session.id, index, message, cursor_ms);
                cursor_ms = max_time(cursor_ms, step.end_ms);
                assistant_response = response_id.map(|id| (id, steps.len()));
                steps.push(step);
            }
            MessageType::ToolUse => {
                assistant_response = None;
                let result = pairing
                    .get(&index)
                    .and_then(|result_index| messages.get(*result_index));
                let child_id =
                    child_session_id(message).or_else(|| result.and_then(child_session_id));
                let subagent = child_id.is_some() || is_subagent_tool(message);
                let tool_without_usage;
                let mut tool_message = message;
                if let Some(response_start) = metadata_ms(message, META_RESPONSE_START_MS)
                    && (message_has_prose(message) || message.usage.is_some())
                {
                    let first_tool_start =
                        metadata_ms(message, META_START_MS).or_else(|| message_time_ms(message));
                    let response_end = metadata_ms(message, META_RESPONSE_END_MS);
                    let end_ms = first_tool_start
                        .filter(|start| *start >= response_start)
                        .or(response_end)
                        .or_else(|| result.and_then(message_time_ms));
                    let (model, model_provider) = model_and_provider(
                        message.model.as_deref(),
                        message.model_provider.as_deref(),
                    );
                    let step = TimelineStep {
                        kind: TimelineStepKind::Assistant,
                        session_id: detail.session.id.clone(),
                        title: None,
                        summary: message_preview(message),
                        model,
                        model_provider,
                        start_ms: Some(response_start),
                        end_ms,
                        duration_ms: duration_between(Some(response_start), end_ms),
                        tokens: message.usage.clone(),
                        message_index: Some(index),
                        failed: false,
                        child_session_id: None,
                        children: Vec::new(),
                    };
                    cursor_ms = max_time(cursor_ms, end_ms);
                    steps.push(step);
                    // The response usage belongs to the model step, not the tool execution.
                    if message.usage.is_some() {
                        let mut clone = message.clone();
                        clone.usage = None;
                        tool_without_usage = clone;
                        tool_message = &tool_without_usage;
                    }
                }
                let step = if subagent {
                    build_subagent_step(
                        &detail.session.id,
                        index,
                        Some(tool_message),
                        result,
                        child_id.as_deref(),
                        by_id,
                        visited,
                        missing_children,
                    )
                } else {
                    build_tool_step(
                        &detail.session.id,
                        index,
                        Some(tool_message),
                        result,
                        cursor_ms,
                    )
                };
                cursor_ms = max_time(cursor_ms, step.end_ms.or(step.start_ms));
                steps.push(step);
            }
            MessageType::ToolResult => {
                if pairing.values().any(|result| *result == index) {
                    continue;
                }
                assistant_response = None;
                let timestamp = message_time_ms(message);
                if let Some(child_id) = child_session_id(message) {
                    let step = build_subagent_step(
                        &detail.session.id,
                        index,
                        None,
                        Some(message),
                        Some(&child_id),
                        by_id,
                        visited,
                        missing_children,
                    );
                    cursor_ms = max_time(cursor_ms, step.end_ms.or(step.start_ms));
                    steps.push(step);
                } else {
                    let (model, model_provider) = model_and_provider(
                        message.model.as_deref(),
                        message.model_provider.as_deref(),
                    );
                    let step = TimelineStep {
                        kind: TimelineStepKind::Tool,
                        session_id: detail.session.id.clone(),
                        title: message.tool_name.clone(),
                        summary: None,
                        model,
                        model_provider,
                        start_ms: metadata_ms(message, META_START_MS).or(timestamp),
                        end_ms: metadata_ms(message, META_END_MS).or(timestamp),
                        duration_ms: None,
                        tokens: message.usage.clone(),
                        message_index: Some(index),
                        failed: message_failed(message),
                        child_session_id: None,
                        children: Vec::new(),
                    };
                    cursor_ms = max_time(cursor_ms, step.end_ms.or(step.start_ms));
                    steps.push(step);
                }
            }
        }
    }
    steps
}

fn build_assistant_step(
    session_id: &str,
    index: usize,
    message: &SessionMessage,
    cursor_ms: Option<i64>,
) -> TimelineStep {
    let metadata_start = metadata_ms(message, META_START_MS);
    let timestamp = message_time_ms(message);
    let mut end_ms = metadata_ms(message, META_END_MS).or(timestamp);
    let (start_ms, inferred_start) = match metadata_start {
        Some(start) => (Some(start), false),
        None => {
            let end = end_ms;
            let inferred = end.and_then(|end| cursor_ms.filter(|cursor| *cursor <= end));
            (inferred.or(end), inferred.is_some())
        }
    };
    if end_ms.is_none() {
        end_ms = start_ms;
    }
    let duration_ms = if metadata_start.is_some() || inferred_start {
        duration_between(start_ms, end_ms)
    } else {
        None
    };
    let (model, model_provider) =
        model_and_provider(message.model.as_deref(), message.model_provider.as_deref());
    TimelineStep {
        kind: TimelineStepKind::Assistant,
        session_id: session_id.to_owned(),
        title: None,
        summary: message_preview(message),
        model,
        model_provider,
        start_ms,
        end_ms,
        duration_ms,
        tokens: message.usage.clone(),
        message_index: Some(index),
        failed: false,
        child_session_id: None,
        children: Vec::new(),
    }
}

fn merge_assistant_message(
    existing: &mut TimelineStep,
    message: &SessionMessage,
    cursor_ms: Option<i64>,
) {
    let next = build_assistant_step(
        &existing.session_id,
        existing.message_index.unwrap_or_default(),
        message,
        cursor_ms,
    );
    existing.start_ms = min_time(existing.start_ms, next.start_ms);
    existing.end_ms = max_time(existing.end_ms, next.end_ms);
    existing.duration_ms = duration_between(existing.start_ms, existing.end_ms);
    if message_has_content(message) {
        existing.summary = next.summary;
    } else if existing.summary.is_none() {
        existing.summary = next.summary;
    }
    match (&existing.model, &next.model) {
        (None, Some(_)) => {
            existing.model = next.model;
            existing.model_provider = next.model_provider;
        }
        (Some(current), Some(next_model)) if current != next_model => {
            existing.model = next.model;
            existing.model_provider = next.model_provider;
        }
        (Some(_), Some(_)) => {
            if existing.model_provider.is_none() {
                existing.model_provider = next.model_provider;
            }
        }
        _ => {}
    }
    if existing
        .model
        .as_deref()
        .is_none_or(|model| model.trim().is_empty())
    {
        existing.model_provider = None;
    }
    if next.tokens.is_some() {
        existing.tokens = next.tokens;
    }
    existing.failed |= next.failed;
}

fn build_tool_step(
    session_id: &str,
    index: usize,
    tool_use: Option<&SessionMessage>,
    tool_result: Option<&SessionMessage>,
    _cursor_ms: Option<i64>,
) -> TimelineStep {
    let start_ms = tool_use.and_then(|message| {
        metadata_ms(message, META_START_MS).or_else(|| message_time_ms(message))
    });
    let end_ms = tool_use
        .and_then(|message| metadata_ms(message, META_END_MS))
        .or_else(|| {
            tool_result.and_then(|message| {
                metadata_ms(message, META_END_MS).or_else(|| message_time_ms(message))
            })
        })
        .filter(|end| start_ms.is_none_or(|start| *end >= start));
    let summary = tool_use.and_then(|message| {
        tool_summary(message.tool_name.as_deref(), message.tool_input.as_ref())
    });
    let tokens = tool_use
        .and_then(|message| message.usage.clone())
        .or_else(|| tool_result.and_then(|message| message.usage.clone()));
    let (model, model_provider) = model_and_provider(
        tool_use.and_then(|message| message.model.as_deref()),
        tool_use.and_then(|message| message.model_provider.as_deref()),
    );
    TimelineStep {
        kind: TimelineStepKind::Tool,
        session_id: session_id.to_owned(),
        title: tool_use
            .and_then(|message| message.tool_name.clone())
            .or_else(|| tool_result.and_then(|message| message.tool_name.clone())),
        summary,
        model,
        model_provider,
        start_ms,
        end_ms,
        duration_ms: duration_between(start_ms, end_ms),
        tokens,
        message_index: Some(index),
        failed: tool_use.is_some_and(message_failed) || tool_result.is_some_and(message_failed),
        child_session_id: None,
        children: Vec::new(),
    }
}

fn build_subagent_step<'a>(
    session_id: &str,
    index: usize,
    tool_use: Option<&SessionMessage>,
    tool_result: Option<&SessionMessage>,
    child_id: Option<&str>,
    by_id: &HashMap<String, &'a SessionDetail>,
    visited: &mut HashSet<String>,
    missing_children: &mut Vec<String>,
) -> TimelineStep {
    let mut step = build_tool_step(session_id, index, tool_use, tool_result, None);
    step.kind = TimelineStepKind::Subagent;
    step.child_session_id = child_id.map(str::to_owned);
    if step.summary.is_none() {
        step.summary =
            tool_use.and_then(|message| subagent_description(message.tool_input.as_ref()));
    }
    let mut children = Vec::new();
    if let Some(child_id) = child_id {
        if visited.contains(child_id) {
            // Cycles are ignored; the group is already rendered by an ancestor.
        } else if let Some(child) = by_id.get(child_id) {
            visited.insert(child_id.to_owned());
            visited.insert(child.session.id.clone());
            if let Some(uuid) = child.session.uuid.as_deref() {
                visited.insert(uuid.to_owned());
            }
            let group = build_group(child, by_id, visited, missing_children);
            if step.summary.is_none() {
                step.summary = Some(group.title.clone());
            }
            children.push(group);
        } else if !missing_children.iter().any(|id| id == child_id) {
            missing_children.push(child_id.to_owned());
        }
    }
    step.children = children;
    step
}

fn pair_tools(messages: &[SessionMessage]) -> HashMap<usize, usize> {
    let mut pending: Vec<(usize, Option<String>, Option<String>)> = Vec::new();
    let mut pairs = HashMap::new();
    let mut paired_uses = HashSet::new();
    for (index, message) in messages.iter().enumerate() {
        match message.message_type {
            MessageType::ToolUse => {
                pending.push((index, message.call_id.clone(), message.tool_name.clone()));
            }
            MessageType::ToolResult => {
                let matched = message
                    .call_id
                    .as_deref()
                    .and_then(|call_id| {
                        pending.iter().position(|(use_index, pending_call, _)| {
                            !paired_uses.contains(use_index)
                                && pending_call.as_deref() == Some(call_id)
                        })
                    })
                    .or_else(|| {
                        message.tool_name.as_deref().and_then(|tool_name| {
                            pending
                                .iter()
                                .position(|(use_index, pending_call, pending_name)| {
                                    !paired_uses.contains(use_index)
                                        && (pending_call.is_none() || message.call_id.is_none())
                                        && pending_name.as_deref() == Some(tool_name)
                                })
                        })
                    })
                    .or_else(|| {
                        pending.iter().position(|(use_index, pending_call, _)| {
                            !paired_uses.contains(use_index)
                                && (pending_call.is_none() || message.call_id.is_none())
                        })
                    });
                if let Some(position) = matched {
                    let (use_index, _, _) = pending[position];
                    paired_uses.insert(use_index);
                    pairs.insert(use_index, index);
                }
            }
            _ => {}
        }
    }
    pairs
}

fn child_session_id(message: &SessionMessage) -> Option<String> {
    message
        .sub_agent_session_id
        .clone()
        .or_else(|| {
            message
                .metadata
                .get("childSessionId")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        })
        .filter(|id| !id.is_empty())
}

fn is_subagent_tool(message: &SessionMessage) -> bool {
    message.tool_name.as_deref().is_some_and(|tool_name| {
        let name = tool_name.to_lowercase();
        name == "task"
            || name.contains("agent")
            || name.contains("spawn")
            || name.contains("delegate")
    })
}

fn message_failed(message: &SessionMessage) -> bool {
    message
        .metadata
        .get("subtype")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|status| {
            matches!(
                status.to_ascii_lowercase().as_str(),
                "error" | "failed" | "failure"
            )
        })
}

fn response_id(message: &SessionMessage) -> Option<&str> {
    message
        .metadata
        .get("response_id")
        .and_then(serde_json::Value::as_str)
        .filter(|id| !id.is_empty())
}

fn system_title(message: &SessionMessage) -> Option<String> {
    message
        .metadata
        .get("subtype")
        .or_else(|| message.metadata.get("source"))
        .or_else(|| message.metadata.get("kind"))
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn metadata_ms(message: &SessionMessage, key: &str) -> Option<i64> {
    let value = message.metadata.get(key)?;
    value
        .as_i64()
        .or_else(|| value.as_u64().and_then(|value| i64::try_from(value).ok()))
        .or_else(|| value.as_str().and_then(parse_time_ms))
}

fn message_time_ms(message: &SessionMessage) -> Option<i64> {
    parse_time_ms(&message.timestamp)
}

fn parse_time_ms(value: &str) -> Option<i64> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(numeric) = trimmed.parse::<i64>() {
        return Some(numeric);
    }
    DateTime::parse_from_rfc3339(trimmed)
        .ok()
        .map(|value| value.timestamp_millis())
}

fn message_has_content(message: &SessionMessage) -> bool {
    message
        .content
        .as_deref()
        .is_some_and(|text| !text.trim().is_empty())
}

fn message_has_prose(message: &SessionMessage) -> bool {
    message_has_content(message)
        || message
            .reasoning_content
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty())
        || !message.attachments.is_empty()
}

fn message_preview(message: &SessionMessage) -> Option<String> {
    if let Some(text) = message
        .content
        .as_deref()
        .filter(|text| !text.trim().is_empty())
        .or_else(|| {
            message
                .redacted_content
                .as_deref()
                .filter(|text| !text.trim().is_empty())
        })
        .or_else(|| {
            message
                .reasoning_content
                .as_deref()
                .filter(|text| !text.trim().is_empty())
        })
    {
        return Some(truncate_text(text, PREVIEW_CHARS));
    }
    (!message.attachments.is_empty())
        .then(|| format!("{} attachment(s)", message.attachments.len()))
}

fn truncate_text(text: &str, max_chars: usize) -> String {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = normalized.chars();
    let prefix = chars.by_ref().take(max_chars).collect::<String>();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn tool_summary(
    tool_name: Option<&str>,
    input: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Option<String> {
    let input = input?;
    if input.is_empty() {
        return None;
    }
    let name = tool_name.unwrap_or_default().to_lowercase();
    let keys: &[&str] = if name.contains("bash")
        || name.contains("shell")
        || name.contains("exec")
        || name.contains("command")
        || name.contains("terminal")
    {
        &["command", "cmd"]
    } else if name.contains("read")
        || name.contains("write")
        || name.contains("edit")
        || name.contains("file")
        || name.contains("patch")
    {
        &["file_path", "filePath", "path"]
    } else if name.contains("grep")
        || name.contains("search")
        || name.contains("glob")
        || name.contains("find")
    {
        &["pattern", "query", "glob", "path"]
    } else if name.contains("fetch")
        || name.contains("web")
        || name.contains("http")
        || name.contains("curl")
    {
        &["url", "query"]
    } else if name == "task" || name.contains("agent") || name.contains("spawn") {
        &["description", "task", "prompt", "message", "task_name"]
    } else {
        &[
            "description",
            "command",
            "cmd",
            "query",
            "file_path",
            "filePath",
            "path",
            "pattern",
            "url",
        ]
    };
    keys.iter()
        .find_map(|key| input.get(*key).and_then(serde_json::Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| truncate_text(value, PREVIEW_LINE_CHARS))
}

fn subagent_description(
    input: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Option<String> {
    let input = input?;
    ["description", "task", "prompt", "message", "task_name"]
        .into_iter()
        .filter_map(|key| input.get(key).and_then(serde_json::Value::as_str))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .find(|value| {
            !(value.starts_with("gAAAA")
                && value.len() >= 100
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_=".contains(&byte)))
        })
        .map(|value| truncate_text(value, PREVIEW_LINE_CHARS))
}

fn duration_between(start_ms: Option<i64>, end_ms: Option<i64>) -> Option<u64> {
    let (start, end) = (start_ms?, end_ms?);
    u64::try_from(end.saturating_sub(start)).ok()
}

fn min_time(left: Option<i64>, right: Option<i64>) -> Option<i64> {
    match (left, right) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn max_time(left: Option<i64>, right: Option<i64>) -> Option<i64> {
    match (left, right) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn merge_usage(total: &mut Option<TokenUsage>, next: &Option<TokenUsage>) {
    let Some(next) = next else { return };
    *total = match total.take() {
        Some(previous) => TokenUsage::aggregate([&previous, next]),
        None => Some(next.clone()),
    };
}

fn describe_steps(
    steps: &[TimelineStep],
) -> (
    Option<i64>,
    Option<i64>,
    usize,
    usize,
    usize,
    Option<TokenUsage>,
) {
    let mut start_ms = None;
    let mut end_ms = None;
    let mut step_count = 0;
    let mut tool_count = 0;
    let mut subagent_count = 0;
    let mut tokens = None;
    for step in steps {
        start_ms = min_time(start_ms, step.start_ms);
        end_ms = max_time(end_ms, step.end_ms.or(step.start_ms));
        step_count += 1;
        if step.kind == TimelineStepKind::Tool {
            tool_count += 1;
        }
        if step.kind == TimelineStepKind::Subagent {
            subagent_count += 1;
        }
        merge_usage(&mut tokens, &step.tokens);
        for group in &step.children {
            start_ms = min_time(start_ms, group.start_ms);
            end_ms = max_time(end_ms, group.end_ms);
            step_count += group.step_count;
            tool_count += group.tool_count;
            subagent_count += group.subagent_count;
            merge_usage(&mut tokens, &group.tokens);
        }
    }
    (
        start_ms,
        end_ms,
        step_count,
        tool_count,
        subagent_count,
        tokens,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Session, SessionKind};
    use serde_json::json;
    use std::path::PathBuf;

    fn detail(id: &str, kind: SessionKind, messages: Vec<SessionMessage>) -> SessionDetail {
        SessionDetail {
            subtree_usage: None,
            session: Session {
                id: id.into(),
                app_type: crate::AppType::Claude,
                file_name: format!("{id}.jsonl"),
                file_path: PathBuf::from(format!("{id}.jsonl")),
                created_at: 1_000,
                updated_at: 20_000,
                message_count: messages.len(),
                first_message: format!("Title {id}"),
                last_message: String::new(),
                directory: None,
                uuid: None,
                kind,
                parent_session_id: None,
                agent_type: None,
                archived: false,
                is_worktree: false,
            },
            messages,
        }
    }

    fn message(kind: MessageType, timestamp: &str, content: &str) -> SessionMessage {
        SessionMessage::text(kind, timestamp, content)
    }

    fn usage(input: u64, output: u64) -> TokenUsage {
        TokenUsage {
            input_tokens: Some(input),
            output_tokens: Some(output),
            total_tokens: Some(input + output),
            cache_read_tokens: Some(0),
        }
    }

    #[test]
    fn pairs_tools_measures_durations_and_nests_subagents() {
        let mut root = detail("root", SessionKind::Main, Vec::new());
        let mut user = message(
            MessageType::User,
            "2026-01-01T10:00:00Z",
            "please investigate",
        );
        user.content = Some("please investigate".into());
        let mut assistant = message(MessageType::Assistant, "2026-01-01T10:00:05Z", "looking");
        assistant.model = Some("model-a".into());
        assistant.model_provider = Some("provider-a".into());
        assistant.usage = Some(usage(100, 20));
        let mut tool_use = message(MessageType::ToolUse, "2026-01-01T10:00:06Z", "");
        tool_use.tool_name = Some("read".into());
        tool_use.call_id = Some("call-1".into());
        tool_use.tool_input = Some(
            json!({"file_path": "/repo/src/main.rs"})
                .as_object()
                .unwrap()
                .clone(),
        );
        let mut tool_result = message(MessageType::ToolResult, "2026-01-01T10:00:08Z", "");
        tool_result.call_id = Some("call-1".into());
        let mut sub_use = message(MessageType::ToolUse, "2026-01-01T10:00:09Z", "");
        sub_use.tool_name = Some("task".into());
        sub_use.call_id = Some("call-2".into());
        sub_use.tool_input = Some(
            json!({"description": "Review the fix"})
                .as_object()
                .unwrap()
                .clone(),
        );
        sub_use.sub_agent_session_id = Some("child".into());
        let mut sub_result = message(MessageType::ToolResult, "2026-01-01T10:00:19Z", "");
        sub_result.call_id = Some("call-2".into());
        sub_result.sub_agent_session_id = Some("child".into());
        root.messages = vec![user, assistant, tool_use, tool_result, sub_use, sub_result];

        let mut child = detail("child", SessionKind::Subagent, Vec::new());
        let mut child_assistant = message(MessageType::Assistant, "2026-01-01T10:00:15Z", "done");
        child_assistant.usage = Some(usage(50, 10));
        child_assistant.model = Some("model-b".into());
        child.messages = vec![child_assistant];

        let timeline = build_timeline(&root, [&child]);
        assert_eq!(timeline.steps.len(), 4);
        assert_eq!(timeline.steps[0].kind, TimelineStepKind::User);
        assert_eq!(timeline.steps[1].kind, TimelineStepKind::Assistant);
        assert_eq!(timeline.steps[1].model.as_deref(), Some("model-a"));
        assert_eq!(
            timeline.steps[1].model_provider.as_deref(),
            Some("provider-a")
        );
        assert_eq!(
            timeline.steps[1].selection_copy().model_provider.as_deref(),
            Some("provider-a")
        );
        assert_eq!(timeline.steps[1].duration_ms, Some(5_000));
        assert_eq!(timeline.steps[2].kind, TimelineStepKind::Tool);
        assert_eq!(timeline.steps[2].title.as_deref(), Some("read"));
        assert_eq!(
            timeline.steps[2].summary.as_deref(),
            Some("/repo/src/main.rs")
        );
        assert_eq!(timeline.steps[2].duration_ms, Some(2_000));
        assert_eq!(timeline.steps[3].kind, TimelineStepKind::Subagent);
        assert_eq!(timeline.steps[3].duration_ms, Some(10_000));
        assert_eq!(timeline.steps[3].children.len(), 1);
        let group = &timeline.steps[3].children[0];
        assert_eq!(group.session_id, "child");
        assert_eq!(group.steps[0].duration_ms, None);
        assert_eq!(group.tokens.as_ref().unwrap().total_tokens, Some(60));
        assert_eq!(timeline.step_count, 5);
        assert_eq!(timeline.tool_count, 1);
        assert_eq!(timeline.subagent_count, 1);
        let tokens = timeline.tokens.unwrap();
        assert_eq!(tokens.input_tokens, Some(150));
        assert_eq!(tokens.output_tokens, Some(30));
        assert_eq!(timeline.total_duration_ms, Some(19_000));
    }

    #[test]
    fn opencode_metadata_timing_and_synthetic_assistant_step() {
        let mut root = detail("root", SessionKind::Main, Vec::new());
        let mut tool_use = message(MessageType::ToolUse, "2026-01-01T10:00:00Z", "");
        tool_use.tool_name = Some("bash".into());
        tool_use.call_id = Some("call-1".into());
        tool_use.usage = Some(usage(30, 5));
        tool_use.content = Some("Let me check".into());
        tool_use.tool_input = Some(
            json!({"command": "cargo test"})
                .as_object()
                .unwrap()
                .clone(),
        );
        tool_use
            .metadata
            .insert(META_RESPONSE_START_MS.into(), json!(1_000));
        tool_use
            .metadata
            .insert(META_RESPONSE_END_MS.into(), json!(4_000));
        tool_use.metadata.insert(META_START_MS.into(), json!(4_000));
        tool_use.metadata.insert(META_END_MS.into(), json!(9_000));
        root.messages = vec![tool_use];

        let timeline = build_timeline(&root, std::iter::empty());
        assert_eq!(timeline.steps.len(), 2);
        assert_eq!(timeline.steps[0].kind, TimelineStepKind::Assistant);
        assert_eq!(timeline.steps[0].start_ms, Some(1_000));
        assert_eq!(timeline.steps[0].end_ms, Some(4_000));
        assert_eq!(timeline.steps[0].duration_ms, Some(3_000));
        assert_eq!(
            timeline.steps[0].tokens.as_ref().unwrap().total_tokens,
            Some(35)
        );
        assert_eq!(timeline.steps[1].kind, TimelineStepKind::Tool);
        assert_eq!(timeline.steps[1].start_ms, Some(4_000));
        assert_eq!(timeline.steps[1].end_ms, Some(9_000));
        assert_eq!(timeline.steps[1].duration_ms, Some(5_000));
        assert!(timeline.steps[1].tokens.is_none());
        assert_eq!(timeline.tokens.unwrap().total_tokens, Some(35));
        assert_eq!(timeline.total_duration_ms, Some(8_000));
    }

    #[test]
    fn assistant_fragments_share_response_and_missing_timestamps_stay_unknown() {
        let mut root = detail("root", SessionKind::Main, Vec::new());
        let mut first = message(MessageType::Assistant, "2026-01-01T10:00:02Z", "");
        first.reasoning_content = Some("thinking".into());
        first.metadata.insert("response_id".into(), json!("resp-1"));
        let mut second = message(MessageType::Assistant, "2026-01-01T10:00:04Z", "answer");
        second
            .metadata
            .insert("response_id".into(), json!("resp-1"));
        second.usage = Some(usage(10, 5));
        let mut untimed = message(MessageType::User, "", "no time");
        untimed.content = Some("no time".into());
        root.messages = vec![first, second, untimed];
        let timeline = build_timeline(&root, std::iter::empty());
        assert_eq!(timeline.steps.len(), 2);
        assert_eq!(timeline.steps[0].duration_ms, Some(2_000));
        assert_eq!(timeline.steps[0].summary.as_deref(), Some("answer"));
        assert_eq!(
            timeline.steps[0].tokens.as_ref().unwrap().total_tokens,
            Some(15)
        );
        assert!(timeline.steps[1].start_ms.is_none());
        assert!(timeline.steps[1].duration_ms.is_none());
    }

    #[test]
    fn merged_assistant_fragments_keep_provider_aligned_with_model() {
        let mut root = detail("root", SessionKind::Main, Vec::new());
        let mut first = message(MessageType::Assistant, "2026-01-01T10:00:02Z", "part one");
        first.model = Some("model-a".into());
        first.model_provider = Some("provider-a".into());
        first.metadata.insert("response_id".into(), json!("resp-1"));
        let mut second = message(MessageType::Assistant, "2026-01-01T10:00:04Z", "part two");
        second.model = Some("model-a".into());
        second.model_provider = Some("provider-b".into());
        second
            .metadata
            .insert("response_id".into(), json!("resp-1"));
        let mut third = message(MessageType::Assistant, "2026-01-01T10:00:05Z", "part three");
        third.model = Some("model-b".into());
        third.model_provider = Some("provider-c".into());
        third.metadata.insert("response_id".into(), json!("resp-1"));
        root.messages = vec![first, second, third];
        let timeline = build_timeline(&root, std::iter::empty());
        assert_eq!(timeline.steps.len(), 1);
        assert_eq!(timeline.steps[0].model.as_deref(), Some("model-b"));
        assert_eq!(
            timeline.steps[0].model_provider.as_deref(),
            Some("provider-c")
        );
    }

    #[test]
    fn steps_without_model_do_not_expose_provider() {
        let mut root = detail("root", SessionKind::Main, Vec::new());
        let mut user = message(MessageType::User, "2026-01-01T10:00:00Z", "hello");
        user.model_provider = Some("leak".into());
        let mut assistant = message(MessageType::Assistant, "2026-01-01T10:00:02Z", "answer");
        assistant.model = Some("   ".into());
        assistant.model_provider = Some("leak".into());
        let mut tool = message(MessageType::ToolUse, "2026-01-01T10:00:03Z", "");
        tool.tool_name = Some("read".into());
        tool.call_id = Some("call-1".into());
        tool.model = Some(String::new());
        tool.model_provider = Some("leak".into());
        let mut result = message(MessageType::ToolResult, "2026-01-01T10:00:04Z", "");
        result.call_id = Some("call-1".into());
        root.messages = vec![user, assistant, tool, result];
        let timeline = build_timeline(&root, std::iter::empty());
        assert_eq!(timeline.steps.len(), 3);
        assert!(timeline.steps.iter().all(|step| step.model.is_none()));
        assert!(
            timeline
                .steps
                .iter()
                .all(|step| step.model_provider.is_none())
        );
    }

    #[test]
    fn missing_and_cyclic_children_are_bounded() {
        let mut root = detail("root", SessionKind::Main, Vec::new());
        let mut use_message = message(MessageType::ToolUse, "2026-01-01T10:00:00Z", "");
        use_message.tool_name = Some("task".into());
        use_message.sub_agent_session_id = Some("missing".into());
        let mut loop_use = message(MessageType::ToolUse, "2026-01-01T10:00:01Z", "");
        loop_use.tool_name = Some("task".into());
        loop_use.sub_agent_session_id = Some("child".into());
        root.messages = vec![use_message, loop_use];
        let mut child = detail("child", SessionKind::Subagent, Vec::new());
        let mut back = message(MessageType::ToolUse, "2026-01-01T10:00:02Z", "");
        back.tool_name = Some("task".into());
        back.sub_agent_session_id = Some("root".into());
        child.messages = vec![back];
        let timeline = build_timeline(&root, [&child]);
        assert_eq!(timeline.missing_children, vec!["missing".to_string()]);
        assert_eq!(timeline.steps[0].children.len(), 0);
        assert_eq!(timeline.steps[1].children.len(), 1);
        assert_eq!(timeline.steps[1].children[0].steps.len(), 1);
        assert!(timeline.steps[1].children[0].steps[0].children.is_empty());
    }
}
