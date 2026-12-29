use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
};

use gpui_kit::base::{Disableable as _, StyledExt};
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName,
    button::{Button, ButtonCustomVariant, ButtonVariants as _},
    menu::{PopupMenu, PopupMenuItem},
    message_scroller::{MessageScroller, MessageScrollerState},
    text::{TextView, TextViewStyle},
    tooltip::Tooltip,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use yes_core::mermaid::{ContentSegment, split_mermaid_blocks};
use yes_core::{AppType, Language, MessageType, SessionMessage};

use crate::{
    app::YesSessions, app_assets::ProviderIcon, i18n::tr, mermaid::MermaidDiagram,
    model_display::model_badge_label,
};

#[derive(Clone, Copy)]
pub struct ConversationOptions {
    pub language: Language,
    pub provider: AppType,
    pub is_subagent: bool,
    pub show_thinking: bool,
    pub chat_bubbles: bool,
    pub collapse_tool_blocks: bool,
    pub content_max_width: Option<f32>,
}

#[derive(Clone)]
struct IndexedMessage {
    index: usize,
    message: Arc<SessionMessage>,
    formatted_json: Option<SharedString>,
}

impl IndexedMessage {
    fn new(index: usize, message: Arc<SessionMessage>) -> Self {
        let formatted_json = format_json_response(&message);
        Self {
            index,
            message,
            formatted_json,
        }
    }

    fn plain(index: usize, message: Arc<SessionMessage>) -> Self {
        Self {
            index,
            message,
            formatted_json: None,
        }
    }
}

fn format_json_response(message: &SessionMessage) -> Option<SharedString> {
    const MAX_JSON_PARSE_BYTES: usize = 512 * 1024;
    if message.message_type != MessageType::Assistant {
        return None;
    }
    let trimmed = message.content.as_deref()?.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_JSON_PARSE_BYTES {
        return None;
    }
    let is_json_container = (trimmed.starts_with('{') && trimmed.ends_with('}'))
        || (trimmed.starts_with('[') && trimmed.ends_with(']'));
    if !is_json_container {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    serde_json::to_string_pretty(&value).ok().map(Into::into)
}

fn fenced_json(pretty: &str) -> String {
    let longest = pretty.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest.max(2) + 1);
    format!("{fence}json\n{pretty}\n{fence}")
}

fn needs_virtual_json(pretty: &str) -> bool {
    pretty.len() > 8 * 1024
        || pretty
            .bytes()
            .filter(|byte| *byte == b'\n')
            .take(80)
            .count()
            == 80
}

#[derive(Clone, Default)]
struct ConversationTurn {
    messages: Vec<IndexedMessage>,
}

/// Reuse grouping and navigation indexes for the immutable loaded detail.
#[derive(Default)]
pub struct ConversationCache {
    source: std::sync::Weak<yes_core::SessionDetail>,
    layout: Option<Arc<ConversationLayout>>,
}

impl ConversationCache {
    pub fn get(&mut self, detail: &Arc<yes_core::SessionDetail>) -> Arc<ConversationLayout> {
        if self.source.ptr_eq(&Arc::downgrade(detail)) {
            if let Some(layout) = &self.layout {
                return layout.clone();
            }
        }
        let layout = Arc::new(ConversationLayout::new(
            &detail.messages,
            detail.session.app_type,
        ));
        self.source = Arc::downgrade(detail);
        self.layout = Some(layout.clone());
        layout
    }
}

pub struct ConversationLayout {
    turns: Vec<ConversationTurn>,
    message_turns: Vec<usize>,
    anchors: Vec<Option<usize>>,
}

impl ConversationLayout {
    pub fn new(messages: &[SessionMessage], provider: AppType) -> Self {
        let turns = display_turns(messages, provider);
        let mut message_turns = vec![0; messages.len()];
        let mut active_message = None;
        let anchors = turns
            .iter()
            .enumerate()
            .map(|(index, turn)| {
                for item in &turn.messages {
                    message_turns[item.index] = index;
                    if crate::app::is_navigable_user_message(&item.message) {
                        active_message = Some(item.index);
                    }
                }
                active_message
            })
            .collect();
        Self {
            turns,
            message_turns,
            anchors,
        }
    }

    pub fn turn_index_for_message(&self, index: usize) -> usize {
        self.message_turns.get(index).copied().unwrap_or_default()
    }
}

pub(crate) fn export_turn_indices(
    messages: &[SessionMessage],
    provider: AppType,
) -> Vec<Vec<usize>> {
    display_turns(messages, provider)
        .into_iter()
        .map(|turn| turn.messages.into_iter().map(|item| item.index).collect())
        .collect()
}

pub(crate) fn export_tool_pairs(
    messages: &[SessionMessage],
    indices: &[usize],
) -> Vec<(Option<usize>, Option<usize>)> {
    let items = indices
        .iter()
        .map(|&index| IndexedMessage::plain(index, messages[index].clone().into()))
        .collect::<Vec<_>>();
    pair_tool_messages(&items)
        .into_iter()
        .map(|pair| {
            (
                pair.tool_use.map(|item| item.index),
                pair.tool_result.map(|item| item.index),
            )
        })
        .collect()
}

pub(crate) fn export_tool_title(tool_name: &str) -> String {
    tool_display_name(tool_name)
}

pub(crate) fn export_tool_summary(
    tool_name: &str,
    input: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Option<String> {
    tool_summary(tool_name, input)
}

pub(crate) fn export_tool_output_text(message: &SessionMessage) -> Option<String> {
    tool_output_text(Some(message))
}

fn conversation_markdown(
    id: impl Into<ElementId>,
    markdown: impl Into<SharedString>,
    cx: &App,
) -> TextView {
    let mut style = TextViewStyle::default().inline_code(HighlightStyle {
        font_weight: Some(FontWeight::BOLD),
        ..Default::default()
    });
    if cx.theme().mode.is_dark() {
        style.code_block.background = Some(rgb(0x151d29).into());
    }
    style.heading_base_font_size = px(15.);
    TextView::markdown(id, markdown)
        .style(style)
        .text_sm()
        .text_size(px(15.))
}

#[derive(Clone, Default)]
struct ToolPair {
    tool_use: Option<IndexedMessage>,
    tool_result: Option<IndexedMessage>,
}

fn tool_use_matches_result(tool_use: &IndexedMessage, tool_result: &IndexedMessage) -> bool {
    let use_message = &tool_use.message;
    let result_message = &tool_result.message;
    if use_message.message_type != MessageType::ToolUse
        || result_message.message_type != MessageType::ToolResult
    {
        return false;
    }
    if let Some(call_id) = result_message.call_id.as_deref() {
        return use_message.call_id.as_deref() == Some(call_id);
    }
    result_message
        .tool_name
        .as_deref()
        .is_some_and(|tool_name| use_message.tool_name.as_deref() == Some(tool_name))
}

// Legacy transcripts may omit IDs; an explicit mismatch must remain an orphan.
fn tool_ids_allow_fallback(tool_use: &IndexedMessage, tool_result: &IndexedMessage) -> bool {
    tool_use.message.call_id.is_none() || tool_result.message.call_id.is_none()
}

fn tool_use_name_matches_result(tool_use: &IndexedMessage, tool_result: &IndexedMessage) -> bool {
    tool_use.message.message_type == MessageType::ToolUse
        && tool_result.message.message_type == MessageType::ToolResult
        && tool_ids_allow_fallback(tool_use, tool_result)
        && tool_result
            .message
            .tool_name
            .as_deref()
            .is_some_and(|name| tool_use.message.tool_name.as_deref() == Some(name))
}

fn turn_has_matching_tool_use(turn: &ConversationTurn, tool_result: &IndexedMessage) -> bool {
    turn.messages.iter().any(|candidate| {
        tool_use_matches_result(candidate, tool_result)
            && !turn.messages.iter().any(|existing| {
                existing.message.message_type == MessageType::ToolResult
                    && existing.message.call_id.is_some()
                    && existing.message.call_id == candidate.message.call_id
            })
    })
}

fn turn_has_matching_tool_name(turn: &ConversationTurn, tool_result: &IndexedMessage) -> bool {
    turn.messages.iter().any(|candidate| {
        tool_use_name_matches_result(candidate, tool_result)
            && !turn.messages.iter().any(|existing| {
                existing.message.message_type == MessageType::ToolResult
                    && ((existing.message.call_id.is_some()
                        && existing.message.call_id == candidate.message.call_id)
                        || (existing.message.call_id.is_none()
                            && existing.message.tool_name == candidate.message.tool_name))
            })
    })
}

fn turn_has_unmatched_tool_use(turn: &ConversationTurn, tool_result: &IndexedMessage) -> bool {
    turn.messages.iter().any(|candidate| {
        candidate.message.message_type == MessageType::ToolUse
            && tool_ids_allow_fallback(candidate, tool_result)
            && !turn.messages.iter().any(|existing| {
                existing.message.message_type == MessageType::ToolResult
                    && ((existing.message.call_id.is_some()
                        && existing.message.call_id == candidate.message.call_id)
                        || (existing.message.call_id.is_none()
                            && existing.message.tool_name == candidate.message.tool_name))
            })
    })
}

fn build_turns(messages: &[SessionMessage], provider: AppType) -> Vec<ConversationTurn> {
    let mut turns = Vec::new();
    let mut current: Option<ConversationTurn> = None;

    for (index, message) in messages.iter().cloned().enumerate() {
        let item = IndexedMessage::new(index, message.into());
        match item.message.message_type {
            MessageType::User => {
                if let Some(turn) = current.take().filter(|turn| !turn.messages.is_empty()) {
                    turns.push(turn);
                }
                current = Some(ConversationTurn {
                    messages: vec![item],
                });
            }
            MessageType::System => current
                .get_or_insert_with(ConversationTurn::default)
                .messages
                .push(item),
            MessageType::ToolUse => {
                if let Some(turn) = current.as_mut() {
                    turn.messages.push(item);
                } else {
                    turns.push(ConversationTurn {
                        messages: vec![item],
                    });
                }
            }
            MessageType::ToolResult => {
                if let Some(turn) = current
                    .as_mut()
                    .filter(|turn| turn_has_matching_tool_use(turn, &item))
                {
                    turn.messages.push(item);
                } else if let Some(turn) = turns
                    .iter_mut()
                    .rev()
                    .find(|turn| turn_has_matching_tool_use(turn, &item))
                {
                    turn.messages.push(item);
                } else if let Some(turn) = current
                    .as_mut()
                    .filter(|turn| turn_has_matching_tool_name(turn, &item))
                {
                    turn.messages.push(item);
                } else if let Some(turn) = turns
                    .iter_mut()
                    .find(|turn| turn_has_matching_tool_name(turn, &item))
                {
                    turn.messages.push(item);
                } else if let Some(turn) = current
                    .as_mut()
                    .filter(|turn| turn_has_unmatched_tool_use(turn, &item))
                {
                    turn.messages.push(item);
                } else if let Some(turn) = turns
                    .iter_mut()
                    .rev()
                    .find(|turn| turn_has_unmatched_tool_use(turn, &item))
                {
                    turn.messages.push(item);
                } else if let Some(turn) = current.as_mut() {
                    turn.messages.push(item);
                } else {
                    turns.push(ConversationTurn {
                        messages: vec![item],
                    });
                }
            }
            MessageType::Assistant => {
                if let Some(turn) = current.as_mut() {
                    turn.messages.push(item);
                    let next = messages.get(index + 1);
                    let keep_open = provider == AppType::Claude
                        && next.is_some_and(|message| {
                            matches!(
                                message.message_type,
                                MessageType::Assistant | MessageType::ToolUse
                            )
                        });
                    if !keep_open {
                        turns.push(current.take().expect("current turn exists"));
                    }
                } else {
                    turns.push(ConversationTurn {
                        messages: vec![item],
                    });
                }
            }
        }
    }
    if let Some(turn) = current.filter(|turn| !turn.messages.is_empty()) {
        turns.push(turn);
    }
    turns
}

fn has_prose(message: &SessionMessage) -> bool {
    message
        .metadata
        .get("user_context")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|text| !text.is_empty())
        || !message.attachments.is_empty()
        || message
            .content
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty())
        || message
            .reasoning_content
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty())
}

fn is_subagent_message(message: &SessionMessage) -> bool {
    message.sub_agent_session_id.is_some()
        || message
            .metadata
            .get("childSessionId")
            .and_then(|value| value.as_str())
            .is_some()
        || message
            .tool_name
            .as_deref()
            .is_some_and(|name| tool_type(name) == ToolType::Subagent)
}

fn groupable_tool(message: &SessionMessage, show_thinking: bool) -> bool {
    matches!(
        message.message_type,
        MessageType::ToolUse | MessageType::ToolResult
    ) && !is_subagent_message(message)
        && message.linked_session.is_none()
        && !message.tool_name.as_deref().is_some_and(is_question_tool)
        && message.attachments.is_empty()
        && (message.message_type == MessageType::ToolResult
            || (!message
                .content
                .as_deref()
                .is_some_and(|text| !text.trim().is_empty())
                && (!show_thinking
                    || !message
                        .reasoning_content
                        .as_deref()
                        .is_some_and(|text| !text.trim().is_empty()))))
}

// Keep provider-specific result pairing intact before combining display rows.
fn legacy_display_turns(messages: &[SessionMessage], provider: AppType) -> Vec<ConversationTurn> {
    let mergeable = |item: &IndexedMessage| {
        groupable_tool(&item.message, false)
            || (item.message.message_type == MessageType::Assistant
                && item.message.attachments.is_empty()
                && !item
                    .message
                    .content
                    .as_deref()
                    .is_some_and(|text| !text.trim().is_empty()))
    };
    let mut display = Vec::<ConversationTurn>::new();
    for mut turn in build_turns(messages, provider) {
        turn.messages.retain(|item| {
            item.message.message_type != MessageType::Assistant
                || item.message.usage.is_some()
                || has_prose(&item.message)
        });
        if turn.messages.is_empty() {
            continue;
        }
        let tools_only = turn.messages.iter().all(mergeable);
        if tools_only
            && display.last().is_some_and(|previous| {
                previous
                    .messages
                    .iter()
                    .rev()
                    .find(|item| item.message.message_type != MessageType::ToolResult)
                    .is_some_and(mergeable)
            })
        {
            display.last_mut().unwrap().messages.extend(turn.messages);
        } else {
            display.push(turn);
        }
    }
    display
}

fn response_id(message: &SessionMessage) -> Option<&str> {
    message
        .metadata
        .get("response_id")
        .and_then(serde_json::Value::as_str)
        .filter(|id| !id.is_empty())
}

fn display_turns(messages: &[SessionMessage], provider: AppType) -> Vec<ConversationTurn> {
    let legacy = legacy_display_turns(messages, provider);
    let calls = messages
        .iter()
        .filter(|message| message.message_type == MessageType::ToolUse)
        .filter_map(|message| Some((message.call_id.as_deref()?, response_id(message)?)))
        .collect::<HashMap<_, _>>();
    let mut response_turns = HashMap::<String, usize>::new();
    let mut turns = Vec::<ConversationTurn>::new();
    for turn in legacy {
        let mut fallback = ConversationTurn::default();
        for item in turn.messages {
            let id = if item.message.message_type == MessageType::ToolResult {
                item.message
                    .call_id
                    .as_deref()
                    .and_then(|call| calls.get(call).copied())
                    .or_else(|| response_id(&item.message))
            } else if item.message.message_type == MessageType::User {
                None
            } else {
                response_id(&item.message)
            };
            if let Some(id) = id {
                if !fallback.messages.is_empty() {
                    turns.push(std::mem::take(&mut fallback));
                }
                let index = *response_turns.entry(id.to_owned()).or_insert_with(|| {
                    turns.push(ConversationTurn::default());
                    turns.len() - 1
                });
                turns[index].messages.push(item);
            } else {
                fallback.messages.push(item);
            }
        }
        if !fallback.messages.is_empty() {
            turns.push(fallback);
        }
    }
    let tools_only = |turn: &ConversationTurn| {
        turn.messages.iter().all(|item| {
            groupable_tool(&item.message, true)
                || (item.message.message_type == MessageType::Assistant
                    && !has_prose(&item.message))
        })
    };
    let mut display = Vec::<ConversationTurn>::new();
    for turn in turns {
        if tools_only(&turn) && display.last().is_some_and(tools_only) {
            display.last_mut().unwrap().messages.extend(turn.messages);
        } else {
            display.push(turn);
        }
    }
    display
}

fn tool_failed(pair: &ToolPair) -> bool {
    pair.tool_use
        .iter()
        .chain(pair.tool_result.iter())
        .any(|item| {
            item.message
                .metadata
                .get("subtype")
                .and_then(|value| value.as_str())
                .is_some_and(|status| {
                    matches!(
                        status.to_ascii_lowercase().as_str(),
                        "error" | "failed" | "failure"
                    )
                })
        })
}

fn activity_keys(items: &[IndexedMessage], show_thinking: bool) -> HashMap<usize, usize> {
    let pairs = pair_tool_messages(items);
    let mut entries = pairs
        .iter()
        .map(|pair| {
            let members = pair
                .tool_use
                .iter()
                .chain(pair.tool_result.iter())
                .collect::<Vec<_>>();
            (
                members[0].index,
                members
                    .iter()
                    .all(|item| groupable_tool(&item.message, show_thinking)),
                members.iter().map(|item| item.index).collect::<Vec<_>>(),
            )
        })
        .collect::<Vec<_>>();
    entries.extend(
        items
            .iter()
            .filter(|item| {
                item.message.message_type == MessageType::System
                    || (item.message.message_type == MessageType::Assistant
                        && (!item.message.attachments.is_empty()
                            || item
                                .message
                                .content
                                .as_deref()
                                .is_some_and(|text| !text.trim().is_empty())
                            || (show_thinking && has_prose(&item.message))))
            })
            .map(|item| (item.index, false, vec![])),
    );
    entries.sort_by_key(|(index, _, _)| *index);
    let mut keys = HashMap::new();
    for run in entries
        .split(|(_, groupable, _)| !groupable)
        .filter(|run| run.len() > 1)
    {
        let key = usize::MAX - run[0].0;
        for (_, _, members) in run {
            for index in members {
                keys.insert(*index, key);
            }
        }
    }
    keys
}

pub fn tool_activity_key_for_message(
    messages: &[SessionMessage],
    message_index: usize,
    provider: AppType,
    show_thinking: bool,
) -> Option<usize> {
    display_turns(messages, provider)
        .iter()
        .find(|turn| turn.messages.iter().any(|item| item.index == message_index))
        .and_then(|turn| {
            activity_keys(&turn.messages, show_thinking)
                .get(&message_index)
                .copied()
        })
}

pub fn conversation_turn_count(messages: &[SessionMessage], provider: AppType) -> usize {
    display_turns(messages, provider).len()
}

pub fn turn_index_for_message(
    messages: &[SessionMessage],
    message_index: usize,
    provider: AppType,
) -> usize {
    display_turns(messages, provider)
        .iter()
        .position(|turn| turn.messages.iter().any(|item| item.index == message_index))
        .unwrap_or_default()
}

fn pair_tool_messages(items: &[IndexedMessage]) -> Vec<ToolPair> {
    let mut pairs = Vec::<ToolPair>::new();
    for item in items {
        match item.message.message_type {
            MessageType::ToolUse => pairs.push(ToolPair {
                tool_use: Some(item.clone()),
                tool_result: None,
            }),
            MessageType::ToolResult => {
                let call_id = item.message.call_id.as_deref();
                let tool_name = item.message.tool_name.as_deref();
                let matching_index =
                    call_id
                        .and_then(|call_id| {
                            pairs.iter().position(|pair| {
                                pair.tool_result.is_none()
                                    && pair
                                        .tool_use
                                        .as_ref()
                                        .and_then(|message| message.message.call_id.as_deref())
                                        == Some(call_id)
                            })
                        })
                        .or_else(|| {
                            tool_name.and_then(|tool_name| {
                                pairs.iter().position(|pair| {
                                    pair.tool_result.is_none()
                                        && pair.tool_use.as_ref().is_some_and(|tool_use| {
                                            tool_ids_allow_fallback(tool_use, item)
                                        })
                                        && pair.tool_use.as_ref().and_then(|message| {
                                            message.message.tool_name.as_deref()
                                        }) == Some(tool_name)
                                })
                            })
                        })
                        .or_else(|| {
                            pairs.iter().position(|pair| {
                                pair.tool_result.is_none()
                                    && pair.tool_use.as_ref().is_some_and(|tool_use| {
                                        tool_ids_allow_fallback(tool_use, item)
                                    })
                            })
                        });
                if let Some(index) = matching_index {
                    pairs[index].tool_result = Some(item.clone());
                } else {
                    pairs.push(ToolPair {
                        tool_use: None,
                        tool_result: Some(item.clone()),
                    });
                }
            }
            _ => {}
        }
    }
    pairs
}

fn display_time(timestamp: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(timestamp)
        .map(|value| {
            value
                .with_timezone(&chrono::Local)
                .format("%H:%M")
                .to_string()
        })
        .unwrap_or_else(|_| timestamp.chars().take(16).collect())
}

pub(crate) fn display_datetime(timestamp: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(timestamp)
        .map(|value| {
            value
                .with_timezone(&chrono::Local)
                .format("%Y/%m/%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|_| timestamp.chars().take(16).collect())
}

fn display_tool_time(timestamp: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(timestamp)
        .map(|value| {
            value
                .with_timezone(&chrono::Local)
                .format("%H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|_| timestamp.to_owned())
}

fn display_message_datetime(timestamp: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(timestamp)
        .map(|value| {
            value
                .with_timezone(&chrono::Local)
                .format("%Y/%m/%d %H:%M:%S")
                .to_string()
        })
        .unwrap_or_else(|_| timestamp.to_owned())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolType {
    Mcp,
    Subagent,
    Plan,
    Filesystem,
    Search,
    Code,
    Generic,
}

fn tool_type(tool_name: &str) -> ToolType {
    let name = tool_name.to_lowercase();
    if name.contains("skill") || name.contains("mcp") {
        ToolType::Mcp
    } else if name == "task"
        || name.contains("agent")
        || name.contains("spawn")
        || name.contains("delegate")
    {
        ToolType::Subagent
    } else if name.contains("planmode") || name == "enterplanmode" || name == "exitplanmode" {
        ToolType::Plan
    } else if [
        "read",
        "write",
        "glob",
        "grep",
        "edit",
        "ls",
        "mkdir",
        "apply_patch",
    ]
    .contains(&name.as_str())
        || name.contains("file")
    {
        ToolType::Filesystem
    } else if ["search", "fetch", "curl", "web"]
        .iter()
        .any(|part| name.contains(part))
    {
        ToolType::Search
    } else if [
        "bash",
        "python",
        "node",
        "npm",
        "exec_command",
        "write_stdin",
        "shell",
    ]
    .contains(&name.as_str())
        || name.contains("command")
    {
        ToolType::Code
    } else {
        ToolType::Generic
    }
}

fn tool_display_name(tool_name: &str) -> String {
    if let Some(name) = tool_name.strip_prefix("mcp:") {
        return format!("MCP {name}");
    }
    match tool_name {
        "read" => "Read File".into(),
        "write" => "Write File".into(),
        "edit" => "Edit File".into(),
        "glob" => "Find Files".into(),
        "grep" => "Search Content".into(),
        "ls" => "List Directory".into(),
        "mkdir" => "Create Directory".into(),
        "bash" | "exec_command" => "Execute Command".into(),
        "write_stdin" => "Write Stdin".into(),
        "apply_patch" => "Apply Patch".into(),
        "skill" => "MCP Skill".into(),
        "EnterPlanMode" => "Enter Plan Mode".into(),
        "ExitPlanMode" => "Exit Plan Mode".into(),
        _ => {
            let mut chars = tool_name.chars();
            chars
                .next()
                .map(|first| first.to_uppercase().chain(chars).collect())
                .unwrap_or_default()
        }
    }
}

fn input_string<'a>(
    input: &'a serde_json::Map<String, serde_json::Value>,
    keys: &[&str],
) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| input.get(*key).and_then(serde_json::Value::as_str))
}

fn tool_file_target(
    name: &str,
    input: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Option<(PathBuf, Option<usize>)> {
    if !matches!(
        name.to_ascii_lowercase().as_str(),
        "read" | "write" | "edit" | "multiedit" | "read_file" | "write_file" | "edit_file"
    ) {
        return None;
    }
    let input = input?;
    let path = input_string(input, &["file_path", "filePath", "path"])?;
    if path.trim().is_empty() || path.contains('\0') {
        return None;
    }
    let line = ["start_line", "line", "offset"]
        .iter()
        .find_map(|key| input.get(*key).and_then(serde_json::Value::as_u64))
        .and_then(|line| usize::try_from(line).ok())
        .filter(|line| *line > 0);
    Some((PathBuf::from(path), line))
}

/// Keep the filename and its two nearest directories when shortening a tool path.
fn compact_tool_path(path: &str, home: Option<&std::path::Path>) -> String {
    let display = home
        .filter(|home| !home.as_os_str().is_empty())
        .and_then(|home| std::path::Path::new(path).strip_prefix(home).ok())
        .map(|relative| {
            if relative.as_os_str().is_empty() {
                "~".to_owned()
            } else {
                format!("~/{}", relative.display())
            }
        })
        .unwrap_or_else(|| path.to_owned());
    let parts: Vec<_> = display.split('/').filter(|part| !part.is_empty()).collect();
    if display.chars().count() <= 64 || parts.len() <= 3 {
        return display;
    }
    let root = if display.starts_with("~/") {
        "~/"
    } else if display.starts_with('/') {
        "/"
    } else {
        ""
    };
    format!("{root}.../{}", parts[parts.len() - 3..].join("/"))
}

fn path_basename(path: &str) -> &str {
    path.rsplit('/')
        .next()
        .filter(|part| !part.is_empty())
        .unwrap_or(path)
}

fn tool_summary(
    tool_name: &str,
    input: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Option<String> {
    let input = input?;
    let name = tool_name.to_lowercase();
    match name.as_str() {
        "read" | "write" | "edit" => input_string(input, &["file_path", "path"])
            .map(path_basename)
            .map(str::to_owned),
        "glob" => input_string(input, &["pattern", "glob"]).map(str::to_owned),
        "grep" => input_string(input, &["pattern", "regex"]).map(|pattern| {
            let location = input_string(input, &["path", "file_path"])
                .map(|path| format!(" in {}", path_basename(path)))
                .unwrap_or_default();
            format!("\"{pattern}\"{location}")
        }),
        "bash" | "exec_command" => {
            input_string(input, &["command", "cmd"]).map(single_line_tool_summary)
        }
        "ls" => input_string(input, &["dir", "directory", "path"])
            .map(path_basename)
            .map(str::to_owned),
        _ => None,
    }
}

fn single_line_tool_summary(text: &str) -> String {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = normalized.chars();
    let prefix = chars.by_ref().take(50).collect::<String>();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

fn format_tool_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(value) => value.clone(),
        serde_json::Value::Null => "null".into(),
        serde_json::Value::Bool(value) => value.to_string(),
        serde_json::Value::Number(value) => value.to_string(),
        serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
            serde_json::to_string(value).unwrap_or_default()
        }
    }
}

fn tool_input_rows(
    input: Option<&serde_json::Map<String, serde_json::Value>>,
    omit_edit_strings: bool,
) -> Vec<(String, String)> {
    input
        .into_iter()
        .flat_map(|input| input.iter())
        .filter(|(key, value)| {
            !omit_edit_strings
                || match key.as_str() {
                    "old_string" | "new_string" | "oldString" | "newString" | "oldText"
                    | "newText" => false,
                    "edits" => !value
                        .as_array()
                        .is_some_and(|edits| edits.len() == 1 && edits[0].is_object()),
                    _ => true,
                }
        })
        .map(|(key, value)| (key.clone(), format_tool_value(value)))
        .collect()
}

fn edit_pair<'a>(
    object: &'a serde_json::Map<String, serde_json::Value>,
) -> Option<(&'a str, &'a str)> {
    let old = ["old_string", "oldString", "oldText"]
        .into_iter()
        .find_map(|key| object.get(key).and_then(serde_json::Value::as_str))?;
    let new = ["new_string", "newString", "newText"]
        .into_iter()
        .find_map(|key| object.get(key).and_then(serde_json::Value::as_str))?;
    Some((old, new))
}

fn edit_strings<'a>(
    tool_name: &str,
    input: Option<&'a serde_json::Map<String, serde_json::Value>>,
) -> Option<(&'a str, &'a str)> {
    if !tool_name.eq_ignore_ascii_case("edit") && !tool_name.eq_ignore_ascii_case("edit_file") {
        return None;
    }
    let input = input?;
    edit_pair(input).or_else(|| {
        let edits = input.get("edits")?.as_array()?;
        if edits.len() != 1 {
            return None;
        }
        edit_pair(edits[0].as_object()?)
    })
}

fn render_edit_diff(
    index: usize,
    diff: crate::edit_diff::EditDiff,
    language: Language,
    cx: &App,
) -> AnyElement {
    use crate::edit_diff::Kind;
    let added = hsla(0.40, 0.55, 0.43, 1.);
    let removed = hsla(0.96, 0.72, 0.56, 1.);
    div()
        .mt_2()
        .min_w_0()
        .border_1()
        .border_color(cx.theme().border)
        .rounded(px(4.))
        .child(
            div()
                .flex()
                .items_center()
                .gap_3()
                .px_2()
                .py_1()
                .child(tr(language, "message.editDiff"))
                .when(diff.complete_input, |header| {
                    header
                        .child(div().text_color(added).child(format!("+{}", diff.added)))
                        .child(
                            div()
                                .text_color(removed)
                                .child(format!("−{}", diff.removed)),
                        )
                }),
        )
        .when(diff.limited, |view| {
            view.child(
                div()
                    .px_2()
                    .py_1()
                    .text_color(cx.theme().muted_foreground)
                    .child(tr(language, "message.editDiffLimited")),
            )
        })
        .child(
            div()
                .id(("historical-edit-diff", index))
                .debug_selector(|| "historical-edit-diff".into())
                .max_h(px(360.))
                .overflow_y_scroll()
                .map(|mut view| {
                    view.style().restrict_scroll_to_axis = Some(true);
                    view
                })
                .font_family(cx.theme().mono_font_family.clone())
                .children(diff.rows.into_iter().map(|row| {
                    let (marker, color) = match row.kind {
                        Kind::Added => ("+", added),
                        Kind::Removed => ("−", removed),
                        Kind::Context | Kind::Omitted => (" ", cx.theme().muted_foreground),
                    };
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .items_start()
                        .px_2()
                        .gap_2()
                        .when(matches!(row.kind, Kind::Added | Kind::Removed), |view| {
                            view.bg(color.opacity(0.12))
                        })
                        .child(div().flex_none().text_color(color).child(marker))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .whitespace_normal()
                                .child(if row.text.is_empty() {
                                    " ".into()
                                } else {
                                    row.text
                                })
                                .when(
                                    row.no_newline
                                        && matches!(row.kind, Kind::Added | Kind::Removed),
                                    |view| {
                                        view.child(
                                            div()
                                                .text_color(cx.theme().muted_foreground)
                                                .text_xs()
                                                .child(format!(
                                                    "\\ {}",
                                                    tr(language, "message.noFinalNewline")
                                                )),
                                        )
                                    },
                                ),
                        )
                })),
        )
        .into_any_element()
}

fn is_question_tool(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "askuserquestion" | "askquestion"
    )
}

fn question_markdown(message: &SessionMessage, language: Language) -> Option<String> {
    if !message.tool_name.as_deref().is_some_and(is_question_tool) {
        return None;
    }
    let questions = message.tool_input.as_ref()?.get("questions")?.as_array()?;
    let mut sections = Vec::new();
    for question in questions {
        let Some(text) = question.get("question").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let mut section = String::new();
        if let Some(header) = question.get("header").and_then(serde_json::Value::as_str) {
            section.push_str(&format!("### {header}\n\n"));
        }
        section.push_str(text);
        if let Some(multiple) = question
            .get("multiSelect")
            .and_then(serde_json::Value::as_bool)
        {
            section.push_str(&format!(
                "\n\n{}",
                tr(
                    language,
                    if multiple {
                        "message.multipleChoice"
                    } else {
                        "message.singleChoice"
                    }
                )
            ));
        }
        if let Some(options) = question
            .get("options")
            .and_then(serde_json::Value::as_array)
        {
            for option in options {
                if let Some(label) = option.get("label").and_then(serde_json::Value::as_str) {
                    section.push_str(&format!("\n\n- {label}"));
                    if let Some(description) = option
                        .get("description")
                        .and_then(serde_json::Value::as_str)
                    {
                        section.push_str(&format!("\n\n  {}", description.replace('\n', "\n  ")));
                    }
                }
            }
        }
        sections.push(section);
    }
    (!sections.is_empty()).then(|| sections.join("\n\n"))
}

fn tool_output_text(message: Option<&SessionMessage>) -> Option<String> {
    let message = message?;
    if let Some(output) = message.tool_output.as_ref() {
        if let Some(text) = output.output.clone().filter(|text| !text.is_empty()) {
            return Some(text);
        }
        if let Some(text) = output.extra.get("content").and_then(|content| {
            content.as_array().map(|items| {
                items
                    .iter()
                    .filter(|item| {
                        item.get("type").and_then(|value| value.as_str()) == Some("text")
                    })
                    .filter_map(|item| item.get("text").and_then(|value| value.as_str()))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
        }) {
            if !text.is_empty() {
                return Some(text);
            }
        }
        if let Some(preview) = output.preview.clone().filter(|text| !text.is_empty()) {
            return Some(preview);
        }
        return serde_json::to_string_pretty(output).ok();
    }
    message
        .content
        .clone()
        .filter(|content| !content.is_empty())
}

fn tool_icon(tool_name: &str) -> IconName {
    let normalized = tool_name.to_lowercase();
    let operation = normalized.rsplit("__").next().unwrap_or(&normalized);
    let operation = operation.rsplit(':').next().unwrap_or(operation);
    match operation {
        "read" | "read_file" => IconName::BookOpen,
        "edit" | "edit_file" | "apply_patch" | "multiedit" => IconName::Replace,
        "write" | "write_file" | "create_file" => IconName::File,
        "glob" | "ls" | "list_files" | "list_directory" | "mkdir" => IconName::Folder,
        "grep" | "search" | "search_content" | "search_files" => IconName::Search,
        "exec" | "bash" | "shell" | "exec_command" | "write_stdin" => IconName::SquareTerminal,
        "webfetch" | "websearch" | "web_fetch" | "web_search" | "fetch" | "curl" => IconName::Globe,
        "askuserquestion" | "askquestion" | "ask_user_question" => IconName::Info,
        _ => match tool_type(tool_name) {
            ToolType::Mcp => IconName::Network,
            ToolType::Subagent => IconName::Bot,
            ToolType::Plan => IconName::GalleryVerticalEnd,
            ToolType::Filesystem => IconName::FileText,
            ToolType::Search => IconName::Search,
            ToolType::Code => IconName::SquareTerminal,
            ToolType::Generic => IconName::Settings2,
        },
    }
}

fn tool_color(tool_type: ToolType, cx: &App) -> Hsla {
    let (light, dark) = match tool_type {
        ToolType::Mcp => (0x075dcc, 0x9fbfea),
        ToolType::Filesystem => (0x00783d, 0x95d3ad),
        ToolType::Search => (0x956000, 0xdec88f),
        ToolType::Code => (0xb34b00, 0xe7bc99),
        ToolType::Subagent => (0x8430b5, 0xcbb3e6),
        ToolType::Plan => (0x5146bd, 0xbfbbea),
        ToolType::Generic => (0x364254, 0xb6c1d1),
    };
    rgb(if cx.theme().mode.is_dark() {
        dark
    } else {
        light
    })
    .into()
}

pub(crate) fn tool_visual(tool_name: &str, cx: &App) -> (IconName, Hsla) {
    (tool_icon(tool_name), tool_color(tool_type(tool_name), cx))
}

pub(crate) fn user_avatar_colors(cx: &App) -> (Hsla, Hsla) {
    if cx.theme().mode.is_dark() {
        (rgb(0x344763).into(), rgb(0xb8c9e4).into())
    } else {
        (rgb(0xdce5f2).into(), rgb(0x526986).into())
    }
}

fn message_content(
    item: &IndexedMessage,
    language: Language,
    mermaid_views: &HashMap<(usize, usize), Entity<MermaidDiagram>>,
    cx: &App,
) -> AnyElement {
    let Some(content) = item
        .message
        .content
        .clone()
        .filter(|value| !value.is_empty())
    else {
        return div().into_any_element();
    };
    if let Some(pretty) = item.formatted_json.as_ref() {
        if needs_virtual_json(pretty.as_ref()) {
            return crate::large_message::LargeMessage {
                id: item.index,
                source: pretty.clone(),
                language,
                header_key: Some("message.largeJson"),
            }
            .into_any_element();
        }
        return conversation_markdown(("json-body", item.index), fenced_json(pretty.as_ref()), cx)
            .into_any_element();
    }
    if crate::large_message::needs_virtual_text(&content) {
        return crate::large_message::LargeMessage {
            id: item.index,
            source: content.into(),
            language,
            header_key: None,
        }
        .into_any_element();
    }
    message_content_text(&content, item.index, "body", 0, mermaid_views, cx)
}

fn message_content_text(
    content: &str,
    message_index: usize,
    part: &str,
    diagram_start: usize,
    mermaid_views: &HashMap<(usize, usize), Entity<MermaidDiagram>>,
    cx: &App,
) -> AnyElement {
    let markdown_view = |id: ElementId, markdown: String| -> AnyElement {
        conversation_markdown(id, markdown, cx).into_any_element()
    };
    let mut body = div().v_flex().gap_2().min_w_0().w_full().text_sm();
    let mut diagram_index = diagram_start;
    for segment in split_mermaid_blocks(content) {
        match segment {
            ContentSegment::Markdown(markdown) => {
                body = body.child(markdown_view(
                    (
                        ElementId::from(("message-content", message_index)),
                        format!("{part}-{diagram_index}"),
                    )
                        .into(),
                    markdown,
                ));
            }
            ContentSegment::Mermaid(source) => {
                if let Some(diagram) = mermaid_views.get(&(message_index, diagram_index)) {
                    body = body.child(diagram.clone());
                } else {
                    body = body.child(markdown_view(
                        (
                            ElementId::from(("mermaid-fallback", message_index)),
                            format!("{part}-{diagram_index}"),
                        )
                            .into(),
                        format!("```mermaid\n{source}\n```"),
                    ));
                }
                diagram_index += 1;
            }
        }
    }
    body.into_any_element()
}

fn xml_file_markdown(content: &str) -> String {
    // A payload may itself contain fences or HTML. Keep it entirely inside code.
    let longest = content.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest.max(2) + 1);
    format!("{fence}text\n{content}\n{fence}")
}

fn assistant_content(
    turn_index: usize,
    item: &IndexedMessage,
    options: ConversationOptions,
    mermaid_views: &HashMap<(usize, usize), Entity<MermaidDiagram>>,
    owner: WeakEntity<YesSessions>,
    cx: &App,
) -> AnyElement {
    use yes_core::claude_xml::{ClaudeXmlSegment, parse_claude_xml};
    if options.provider != AppType::Claude {
        return message_content(item, options.language, mermaid_views, cx);
    }
    let segments = parse_claude_xml(item.message.content.as_deref().unwrap_or_default());
    let card_indices: Vec<_> = segments
        .iter()
        .enumerate()
        .filter_map(|(i, segment)| (!matches!(segment, ClaudeXmlSegment::Text(_))).then_some(i))
        .collect();
    if card_indices.is_empty() {
        return message_content(item, options.language, mermaid_views, cx);
    }
    let message_index = item.index;
    let mut body = div().v_flex().w_full().min_w_0().gap_2();
    if card_indices.len() > 1 {
        let mut actions = div().flex().justify_end().gap_2();
        for (expand, key) in [
            (true, "sessions.expandAll"),
            (false, "sessions.collapseAll"),
        ] {
            let owner = owner.clone();
            let indices = card_indices.clone();
            actions = actions.child(
                Button::new((ElementId::from(("xml-actions", message_index)), key))
                    .ghost()
                    .debug_selector(move || format!("xml-action-{expand}"))
                    .label(tr(options.language, key))
                    .text_size(px(12.))
                    .on_click(move |_, _, cx| {
                        let _ = owner.update(cx, |this, cx| {
                            this.toggle_claude_xml(
                                turn_index,
                                message_index,
                                indices.clone(),
                                expand,
                                cx,
                            );
                        });
                    }),
            );
        }
        body = body.child(actions);
    }
    for (index, segment) in segments.into_iter().enumerate() {
        let (path, content, entries) = match segment {
            ClaudeXmlSegment::Text(text) => {
                let original = item.message.content.as_deref().unwrap_or_default();
                let preceding = &original[..text.as_ptr() as usize - original.as_ptr() as usize];
                let diagram_start = split_mermaid_blocks(preceding)
                    .iter()
                    .filter(|segment| matches!(segment, ContentSegment::Mermaid(_)))
                    .count();
                body = body.child(message_content_text(
                    text,
                    message_index,
                    &format!("xml-{index}"),
                    diagram_start,
                    mermaid_views,
                    cx,
                ));
                continue;
            }
            ClaudeXmlSegment::File { path, content } => (path, Some(content), None),
            ClaudeXmlSegment::Directory { path, entries } => (path, None, Some(entries)),
        };
        let expanded = owner
            .upgrade()
            .and_then(|owner| {
                owner
                    .read(cx)
                    .claude_xml_expanded
                    .get(&(message_index, index))
                    .copied()
            })
            .unwrap_or(index == card_indices[0]);
        let directory = entries.is_some();
        let toggle_owner = owner.clone();
        let mut card = div()
            .w_full()
            .min_w_0()
            .rounded_lg()
            .border_1()
            .border_color(cx.theme().border)
            .overflow_hidden()
            .child(
                Button::new((
                    ElementId::from(("xml-card", message_index)),
                    index.to_string(),
                ))
                .ghost()
                .w_full()
                .h(px(36.))
                .px_3()
                .rounded_none()
                .debug_selector(move || format!("xml-card-{message_index}-{index}"))
                .accessibility_label(path.to_owned())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .w_full()
                        .min_w_0()
                        .gap_2()
                        .child(
                            Icon::new(if directory {
                                IconName::Folder
                            } else {
                                IconName::FileText
                            })
                            .size(px(14.)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_sm()
                                .font_weight(FontWeight::MEDIUM)
                                .child(path_basename(path.trim_end_matches('/')).to_owned()),
                        )
                        .child(
                            div()
                                .max_w(px(160.))
                                .min_w_0()
                                .truncate()
                                .text_size(px(12.))
                                .text_color(cx.theme().muted_foreground)
                                .child(compact_tool_path(
                                    path,
                                    std::env::var_os("HOME").map(PathBuf::from).as_deref(),
                                )),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_size(px(12.))
                                .text_color(cx.theme().muted_foreground)
                                .child(tr(
                                    options.language,
                                    if directory {
                                        "sessions.directory"
                                    } else {
                                        "message.xmlFile"
                                    },
                                )),
                        )
                        .child(
                            Icon::new(if expanded {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            })
                            .size(px(14.)),
                        ),
                )
                .on_click(move |_, _, cx| {
                    let _ = toggle_owner.update(cx, |this, cx| {
                        this.toggle_claude_xml(
                            turn_index,
                            message_index,
                            vec![index],
                            !expanded,
                            cx,
                        );
                    });
                }),
            );
        if expanded {
            let mut payload = div()
                .id((
                    ElementId::from(("xml-body", message_index)),
                    index.to_string(),
                ))
                .debug_selector(move || format!("xml-body-{message_index}-{index}"))
                .w_full()
                .min_w_0()
                .max_h(px(360.))
                .overflow_y_scroll()
                .border_t_1()
                .border_color(cx.theme().border)
                .p_3();
            if let Some(content) = content {
                payload = payload.child(conversation_markdown(
                    (
                        ElementId::from(("xml-code", message_index)),
                        index.to_string(),
                    ),
                    xml_file_markdown(content),
                    cx,
                ));
            }
            if let Some(entries) = entries {
                let mut listing = div().v_flex().gap_1().child(
                    div()
                        .text_size(px(12.))
                        .text_color(cx.theme().muted_foreground)
                        .child(format!(
                            "{} {}",
                            entries.len(),
                            tr(options.language, "message.xmlEntries")
                        )),
                );
                for entry in entries {
                    listing = listing.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_sm()
                            .child(
                                Icon::new(if entry.ends_with('/') {
                                    IconName::Folder
                                } else {
                                    IconName::FileText
                                })
                                .size(px(14.)),
                            )
                            .child(div().min_w_0().child(entry.to_owned())),
                    );
                }
                payload = payload.child(listing);
            }
            card = card.child(payload);
        }
        body = body.child(card);
    }
    body.into_any_element()
}

fn avatar(icon: impl Into<Icon>, foreground: Hsla, background: Hsla) -> AnyElement {
    div()
        .flex_none()
        .size(px(32.))
        .rounded_full()
        .flex()
        .items_center()
        .justify_center()
        .bg(background)
        .text_color(foreground)
        .child(Icon::new(icon).size(px(16.)))
        .into_any_element()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SystemKind {
    Subagent,
    Shell,
    Compaction,
    Command,
    CommandOutput,
    InjectedContext,
    Generic,
}

fn message_metadata_str<'a>(message: &'a SessionMessage, key: &str) -> Option<&'a str> {
    message
        .metadata
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn system_kind(message: &SessionMessage) -> SystemKind {
    match (
        message_metadata_str(message, "source"),
        message_metadata_str(message, "subtype"),
    ) {
        (Some("subagent"), _) => SystemKind::Subagent,
        (Some("shell"), _) => SystemKind::Shell,
        (_, Some("compaction")) => SystemKind::Compaction,
        (_, Some("command")) => SystemKind::Command,
        (_, Some("command_output")) => SystemKind::CommandOutput,
        (_, Some("synthetic")) => SystemKind::InjectedContext,
        _ => SystemKind::Generic,
    }
}

fn system_title_key(kind: SystemKind) -> &'static str {
    match kind {
        SystemKind::Subagent => "message.systemSubagentResult",
        SystemKind::Shell => "message.systemBackgroundShell",
        SystemKind::Compaction => "message.systemCompaction",
        SystemKind::Command => "message.systemCommand",
        SystemKind::CommandOutput => "message.systemCommandOutput",
        SystemKind::InjectedContext => "message.systemInjectedContext",
        SystemKind::Generic => "message.system",
    }
}

fn system_icon(kind: SystemKind) -> IconName {
    match kind {
        SystemKind::Subagent => IconName::Bot,
        SystemKind::Shell => IconName::SquareTerminal,
        SystemKind::Compaction => IconName::FileText,
        _ => IconName::Info,
    }
}

fn first_non_empty_line(content: &str) -> Option<String> {
    content
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_owned)
}

fn first_plain_summary_line(content: &str) -> Option<String> {
    content.lines().find_map(|line| {
        let cleaned = line
            .trim()
            .trim_start_matches(|ch: char| matches!(ch, '#' | '>' | '-' | '*' | ' ' | '\t'))
            .trim();
        (!cleaned.is_empty()).then(|| cleaned.to_owned())
    })
}

fn system_summary(kind: SystemKind, message: &SessionMessage) -> Option<String> {
    let content = message.content.as_deref().unwrap_or_default();
    match kind {
        SystemKind::Subagent => message_metadata_str(message, "description")
            .and_then(first_non_empty_line)
            .or_else(|| first_plain_summary_line(content)),
        SystemKind::Shell => message_metadata_str(message, "command")
            .and_then(first_non_empty_line)
            .or_else(|| first_plain_summary_line(content)),
        _ => first_plain_summary_line(content),
    }
}

fn system_is_collapsible(message: &SessionMessage) -> bool {
    let subtype = message_metadata_str(message, "subtype");
    let content = message.content.as_deref().unwrap_or_default();
    matches!(subtype, Some("synthetic") | Some("compaction"))
        || content.lines().count() > 2
        || content.chars().count() > 160
        || !message.attachments.is_empty()
}

fn is_search_landing_target(owner: &WeakEntity<YesSessions>, index: usize, cx: &App) -> bool {
    owner.upgrade().is_some_and(|owner| {
        owner
            .read(cx)
            .search_landing
            .is_some_and(|(target, started)| {
                target == index && started.elapsed().as_secs_f32() < 4.
            })
    })
}

fn success_badge_colors(cx: &App) -> (Hsla, Hsla) {
    let dark = cx.theme().mode.is_dark();
    (
        hsla(142. / 360., 0.60, if dark { 0.20 } else { 0.91 }, 1.),
        hsla(142. / 360., 0.65, if dark { 0.68 } else { 0.34 }, 1.),
    )
}

fn running_badge_colors(cx: &App) -> (Hsla, Hsla) {
    let dark = cx.theme().mode.is_dark();
    (
        hsla(43. / 360., 0.92, if dark { 0.20 } else { 0.90 }, 1.),
        hsla(38. / 360., 0.75, if dark { 0.68 } else { 0.38 }, 1.),
    )
}

fn failure_badge_colors(cx: &App) -> (Hsla, Hsla) {
    let dark = cx.theme().mode.is_dark();
    (
        hsla(0., 0.72, if dark { 0.20 } else { 0.93 }, 1.),
        hsla(0., 0.68, if dark { 0.70 } else { 0.48 }, 1.),
    )
}

fn status_badge_label_key(status: &str) -> &'static str {
    match status {
        "completed" | "success" | "succeeded" => "sessions.completed",
        "running" | "pending" | "in_progress" => "sessions.running",
        _ => "sessions.failed",
    }
}

fn status_badge_colors(status: &str, cx: &App) -> (Hsla, Hsla) {
    match status {
        "completed" | "success" | "succeeded" => success_badge_colors(cx),
        "running" | "pending" | "in_progress" => running_badge_colors(cx),
        _ => failure_badge_colors(cx),
    }
}

fn system_badge(label: impl Into<SharedString>, background: Hsla, foreground: Hsla) -> Div {
    div()
        .flex_none()
        .rounded_full()
        .bg(background)
        .px(px(6.))
        .py(px(2.))
        .text_size(px(10.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(foreground)
        .child(label.into())
}

#[allow(clippy::too_many_arguments)]
fn render_system(
    turn_index: usize,
    item: &IndexedMessage,
    options: ConversationOptions,
    expanded: &HashSet<usize>,
    mermaid_views: &HashMap<(usize, usize), Entity<MermaidDiagram>>,
    owner: &WeakEntity<YesSessions>,
    cx: &App,
) -> AnyElement {
    let kind = system_kind(&item.message);
    let title = tr(options.language, system_title_key(kind));
    let summary = system_summary(kind, &item.message);
    let collapsible = system_is_collapsible(&item.message);
    let is_expanded =
        expanded.contains(&item.index) || is_search_landing_target(owner, item.index, cx);
    let show_body = !collapsible || is_expanded;
    let message_index = item.index;
    let group = format!("message-actions-{message_index}");

    let mut badges = Vec::new();
    match kind {
        SystemKind::Subagent => {
            if let Some(state) = message_metadata_str(&item.message, "state") {
                let (background, foreground) = status_badge_colors(state, cx);
                badges.push(
                    system_badge(
                        tr(options.language, status_badge_label_key(state)),
                        background,
                        foreground,
                    )
                    .into_any_element(),
                );
            }
        }
        SystemKind::Shell => {
            if let Some(signal) = message_metadata_str(&item.message, "signal") {
                let (background, foreground) = failure_badge_colors(cx);
                badges.push(
                    system_badge(format!("signal {signal}"), background, foreground)
                        .into_any_element(),
                );
            } else if let Some(exit_code) = item
                .message
                .metadata
                .get("exit_code")
                .and_then(serde_json::Value::as_i64)
            {
                let (background, foreground) = if exit_code == 0 {
                    success_badge_colors(cx)
                } else {
                    failure_badge_colors(cx)
                };
                badges.push(
                    system_badge(format!("exit {exit_code}"), background, foreground)
                        .into_any_element(),
                );
            } else if let Some(state) = message_metadata_str(&item.message, "state") {
                let (background, foreground) = status_badge_colors(state, cx);
                badges.push(
                    system_badge(
                        tr(options.language, status_badge_label_key(state)),
                        background,
                        foreground,
                    )
                    .into_any_element(),
                );
            }
        }
        _ => {}
    }

    let mut actions = div().ml_auto().flex_none().flex().items_center().gap_1();
    if let Some(child_id) = item.message.sub_agent_session_id.clone() {
        let view_owner = owner.clone();
        actions = actions.child(
            Button::new(("system-sub-agent-open", message_index))
                .debug_selector(move || format!("system-sub-agent-open-{message_index}"))
                .ghost()
                .compact()
                .h(px(24.))
                .text_size(px(11.))
                .text_color(cx.theme().foreground)
                .icon(IconName::ArrowRight)
                .label(tr(options.language, "sessions.viewSubAgentSession"))
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    let _ = view_owner.update(cx, |this, cx| this.open_sub_agent(&child_id, cx));
                }),
        );
    }
    actions = actions.child(
        hover_actions(group.clone())
            .flex_none()
            .child(message_copy_button(item, options)),
    );
    if collapsible {
        actions = actions.child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .text_size(px(12.))
                .text_color(cx.theme().muted_foreground)
                .child(tr(
                    options.language,
                    if is_expanded {
                        "message.collapse"
                    } else {
                        "message.expand"
                    },
                ))
                .child(
                    Icon::new(if is_expanded {
                        IconName::ChevronUp
                    } else {
                        IconName::ChevronDown
                    })
                    .size(px(14.)),
                ),
        );
    }

    let toggle_owner = owner.clone();
    let mut header = div()
        .id(("system-header", message_index))
        .debug_selector(move || format!("system-header-{message_index}"))
        .w_full()
        .min_w_0()
        .px_3()
        .py_2()
        .v_flex()
        .gap_1()
        .when(collapsible, |view| {
            view.cursor_pointer().on_click(move |_, _, cx| {
                let _ = toggle_owner.update(cx, |this, cx| {
                    this.toggle_message(message_index, turn_index, cx)
                });
            })
        })
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .text_sm()
                .child(
                    div()
                        .flex_none()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(cx.theme().foreground)
                        .child(title),
                )
                .children(badges)
                .child(
                    div()
                        .flex_none()
                        .whitespace_nowrap()
                        .text_size(px(12.))
                        .text_color(cx.theme().muted_foreground)
                        .child(display_time(&item.message.timestamp)),
                )
                .child(actions),
        );
    if collapsible && !is_expanded {
        header = header.when_some(summary, |view, summary| {
            view.child(
                div()
                    .w_full()
                    .min_w_0()
                    .truncate()
                    .text_size(px(12.))
                    .text_color(cx.theme().muted_foreground)
                    .child(summary),
            )
        });
    }

    let card = div()
        .w_full()
        .min_w_0()
        .rounded_lg()
        .border_1()
        .border_color(tool_card_border(cx))
        .bg(tool_card_background(cx))
        .overflow_hidden()
        .child(header)
        .when(show_body, |view| {
            view.child(
                div()
                    .w_full()
                    .min_w_0()
                    .v_flex()
                    .gap_2()
                    .when(collapsible, |view| {
                        view.border_t_1().border_color(tool_card_border(cx))
                    })
                    .px_4()
                    .py_3()
                    .text_sm()
                    .when(!item.message.attachments.is_empty(), |view| {
                        view.child(crate::attachments::Attachments {
                            id: item.index,
                            items: item.message.attachments.clone(),
                            language: options.language,
                        })
                    })
                    .child(message_content(item, options.language, mermaid_views, cx)),
            )
        });

    div()
        .group(group)
        .debug_selector(move || format!("system-card-{message_index}"))
        .w_full()
        .min_w_0()
        .flex()
        .items_start()
        .gap_3()
        .child(avatar(
            system_icon(kind),
            cx.theme().muted_foreground,
            cx.theme().muted,
        ))
        .child(div().flex_1().min_w_0().child(card))
        .into_any_element()
}

fn render_reasoning(
    turn_index: usize,
    item: &IndexedMessage,
    options: ConversationOptions,
    expanded: &HashSet<usize>,
    owner: WeakEntity<YesSessions>,
    cx: &App,
) -> AnyElement {
    let content = item.message.reasoning_content.clone().unwrap_or_default();
    if !options.show_thinking || content.is_empty() {
        return div().into_any_element();
    }
    let message_index = item.index;
    let is_expanded = expanded.contains(&message_index);
    div()
        .rounded_lg()
        .border_1()
        .border_color(cx.theme().warning.opacity(0.35))
        .bg(cx.theme().warning.opacity(0.08))
        .overflow_hidden()
        .child(
            Button::new(("thinking", message_index))
                .ghost()
                .w_full()
                .h(px(34.))
                .px_3()
                .accessibility_label(tr(options.language, "message.thinking"))
                .child(
                    div()
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_between()
                        .text_size(px(12.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .text_color(cx.theme().warning)
                                .child(Icon::new(IconName::Asterisk).size(px(14.)))
                                .child(tr(options.language, "message.thinking")),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .text_color(cx.theme().muted_foreground)
                                .child(if is_expanded {
                                    tr(options.language, "message.collapse")
                                } else {
                                    tr(options.language, "message.expand")
                                })
                                .child(
                                    Icon::new(if is_expanded {
                                        IconName::ChevronUp
                                    } else {
                                        IconName::ChevronDown
                                    })
                                    .size(px(14.)),
                                ),
                        ),
                )
                .on_click(move |_, _, cx| {
                    let _ = owner.update(cx, |this, cx| {
                        this.toggle_message(message_index, turn_index, cx)
                    });
                }),
        )
        .when(is_expanded, |view| {
            view.child(
                div()
                    .px_3()
                    .pb_3()
                    .pt_2()
                    .text_sm()
                    .child(conversation_markdown(
                        ("reasoning", item.index),
                        content,
                        cx,
                    )),
            )
        })
        .into_any_element()
}

fn tool_card_background(cx: &App) -> Hsla {
    if cx.theme().mode.is_dark() {
        rgb(0x202a3a).into()
    } else {
        rgb(0xf1f4f9).into()
    }
}

fn tool_card_border(cx: &App) -> Hsla {
    if cx.theme().mode.is_dark() {
        rgb(0x3b4960).into()
    } else {
        rgb(0xd6dfed).into()
    }
}

fn render_tool(
    turn_index: usize,
    tool_use: Option<&IndexedMessage>,
    tool_result: Option<&IndexedMessage>,
    options: ConversationOptions,
    group_model: &str,
    expanded: &HashSet<usize>,
    owner: WeakEntity<YesSessions>,
    cx: &App,
) -> AnyElement {
    let Some(item) = tool_use.or(tool_result) else {
        return div().into_any_element();
    };
    let linked_session = tool_use.and_then(|item| item.message.linked_session.clone());
    let linked_session_active = linked_session.as_ref().is_some_and(|linked| {
        owner.upgrade().is_some_and(|owner| {
            owner
                .read(cx)
                .active_linked_session()
                .is_some_and(|(app_type, session_id)| {
                    app_type == linked.app_type && session_id == linked.session_id
                })
        })
    });
    let linked_session_owner = owner.clone();
    let border = tool_card_border(cx);
    let is_expanded = if options.collapse_tool_blocks {
        expanded.contains(&item.index)
    } else {
        !expanded.contains(&item.index)
    };
    let tool_name = tool_use
        .and_then(|item| item.message.tool_name.as_deref())
        .filter(|name| !name.is_empty())
        .or_else(|| {
            tool_result
                .and_then(|item| item.message.tool_name.as_deref())
                .filter(|name| !name.is_empty())
        })
        .unwrap_or("unknown")
        .to_owned();
    let title = tool_display_name(&tool_name);
    let kind = tool_type(&tool_name);
    let model = tool_use
        .into_iter()
        .chain(tool_result)
        .find_map(|item| {
            let model = item
                .message
                .model
                .as_deref()
                .filter(|model| !model.is_empty())?;
            Some(model_badge_label(
                model,
                item.message.model_provider.as_deref(),
            ))
        })
        .unwrap_or_default();
    let model = if model == group_model {
        String::new()
    } else {
        model
    };
    let timestamp = tool_use
        .map(|item| item.message.timestamp.as_str())
        .filter(|timestamp| !timestamp.is_empty())
        .or_else(|| {
            tool_result
                .map(|item| item.message.timestamp.as_str())
                .filter(|timestamp| !timestamp.is_empty())
        })
        .map(display_tool_time)
        .unwrap_or_default();
    let summary = tool_summary(
        &tool_name,
        tool_use.and_then(|item| item.message.tool_input.as_ref()),
    );
    let input = tool_use.and_then(|item| item.message.tool_input.as_ref());
    let file_target = tool_file_target(&tool_name, input).filter(|_| {
        owner
            .upgrade()
            .is_some_and(|owner| owner.read(cx).has_workspace())
    });
    let preview_owner = owner.clone();
    let chevron_owner = owner.clone();
    let summary = summary.filter(|_| file_target.is_none());
    let edit = is_expanded
        .then(|| edit_strings(&tool_name, input))
        .flatten();
    let input_rows = if is_expanded {
        tool_input_rows(input, edit.is_some())
    } else {
        Vec::new()
    };
    let edit_diff = edit.map(|(old, new)| crate::edit_diff::compare(old, new));
    let output = is_expanded
        .then(|| {
            tool_output_text(tool_result.map(|item| item.message.as_ref()))
                .or_else(|| tool_output_text(tool_use.map(|item| item.message.as_ref())))
        })
        .flatten();
    let message_index = item.index;
    let missing_input_label = if tool_use.is_none() {
        format!(" · {}", tr(options.language, "message.noInput"))
    } else {
        String::new()
    };
    let accessibility_label = format!(
        "{} · {} · {}{}",
        title,
        timestamp,
        if is_expanded {
            tr(options.language, "message.collapse")
        } else {
            tr(options.language, "message.expand")
        },
        missing_input_label,
    );
    ToolCardOverlay {
        index: message_index,
        actions: tool_copy_actions(tool_use, tool_result, options, cx)
            .visible()
            .into_any_element(),
        content: div()
            .group(format!("tool-actions-{message_index}"))
            .debug_selector(move || format!("tool-card-{message_index}"))
            .rounded_lg()
            .border_1()
            .border_color(border)
            .bg(tool_card_background(cx))
            .overflow_hidden()
            .child(
                div()
                    .id(("tool-header", message_index))
                    .relative()
                    .h(px(38.))
                    .w_full()
                    .flex()
                    .items_center()
                    .bg(tool_card_background(cx))
                    .child(
                        Button::new(("tool-toggle", message_index))
                            .custom(
                                ButtonCustomVariant::new(cx)
                                    .color(cx.theme().transparent)
                                    .foreground(cx.theme().foreground)
                                    .hover(cx.theme().transparent)
                                    .active(cx.theme().transparent),
                            )
                            .rounded_none()
                            .flex_1()
                            .min_w_0()
                            .h(px(38.))
                            .px_3()
                            .accessibility_label(accessibility_label)
                            .child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .text_sm()
                                    .child(
                                        Icon::new(tool_icon(&tool_name))
                                            .size(px(16.))
                                            .text_color(tool_color(kind, cx)),
                                    )
                                    .child(
                                        div()
                                            .id(("tool-name", message_index))
                                            .text_color(tool_color(kind, cx))
                                            .max_w(px(180.))
                                            .min_w_0()
                                            .truncate()
                                            .font_weight(FontWeight::MEDIUM)
                                            .child(title),
                                    )
                                    .when(!model.is_empty(), |view| {
                                        let tooltip = model.clone();
                                        view.child(
                                            div()
                                                .id(("tool-model", message_index))
                                                .max_w(px(260.))
                                                .min_w_0()
                                                .truncate()
                                                .rounded(px(4.))
                                                .bg(cx.theme().muted)
                                                .px(px(6.))
                                                .py(px(2.))
                                                .text_size(px(12.))
                                                .text_color(cx.theme().foreground.opacity(0.78))
                                                .child(model.clone())
                                                .tooltip(move |window, cx| {
                                                    Tooltip::new(tooltip.clone()).build(window, cx)
                                                }),
                                        )
                                    })
                                    .child(
                                        div()
                                            .flex_none()
                                            .whitespace_nowrap()
                                            .text_size(px(12.))
                                            .text_color(cx.theme().muted_foreground)
                                            .child(timestamp),
                                    )
                                    .when_some(summary, |view, summary| {
                                        view.child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .truncate()
                                                .text_right()
                                                .text_size(px(12.))
                                                .text_color(cx.theme().muted_foreground)
                                                .child(summary),
                                        )
                                    })
                                    .when(tool_use.is_none(), |view| {
                                        view.child(
                                            div()
                                                .flex_none()
                                                .text_size(px(10.))
                                                .text_color(cx.theme().warning.opacity(0.7))
                                                .child("※"),
                                        )
                                    }),
                            )
                            .on_click(move |_, _, cx| {
                                let _ = owner.update(cx, |this, cx| {
                                    this.toggle_message(message_index, turn_index, cx)
                                });
                            }),
                    )
                    .when_some(file_target, |view, (path, line)| {
                        let full_path = path.display().to_string();
                        let home = std::env::var_os("HOME").map(PathBuf::from);
                        let label = compact_tool_path(&full_path, home.as_deref());
                        let (directory, filename) = label
                            .rsplit_once('/')
                            .map(|(directory, filename)| {
                                (format!("{directory}/"), filename.to_owned())
                            })
                            .unwrap_or_else(|| (String::new(), label));
                        view.child(
                            Button::new(("tool-file-preview", message_index))
                                .custom(
                                    ButtonCustomVariant::new(cx)
                                        .color(cx.theme().transparent)
                                        .foreground(cx.theme().foreground)
                                        .hover(cx.theme().transparent)
                                        .active(cx.theme().transparent),
                                )
                                .max_w(relative(0.6))
                                .min_w_0()
                                .h(px(38.))
                                .px_2()
                                .accessibility_label(full_path.clone())
                                .child(
                                    div()
                                        .id(("tool-path", message_index))
                                        .min_w_0()
                                        .flex()
                                        .items_center()
                                        .text_size(px(12.))
                                        .text_color(cx.theme().muted_foreground)
                                        .child(div().min_w_0().truncate().child(directory))
                                        .child(
                                            div().flex_none().whitespace_nowrap().child(filename),
                                        )
                                        .hoverable_tooltip(move |window, cx| {
                                            let path = full_path.clone();
                                            let width = (window.viewport_size().width - px(48.))
                                                .min(px(560.))
                                                .max(px(1.));
                                            let height = window.viewport_size().height * 0.6;
                                            Tooltip::element(move |_, cx| {
                                                div()
                                                    .id("tool-path-tooltip")
                                                    .w(width)
                                                    .max_h(height)
                                                    .overflow_y_scroll()
                                                    .whitespace_normal()
                                                    .text_size(px(12.))
                                                    .text_color(cx.theme().popover_foreground)
                                                    .child(path.clone())
                                            })
                                            .build(window, cx)
                                        }),
                                )
                                .on_click(move |_, window, cx| {
                                    let _ = preview_owner.update(cx, |this, cx| {
                                        this.open_workspace_file(path.clone(), line, window, cx);
                                    });
                                }),
                        )
                    })
                    .child(
                        Button::new(("tool-chevron-toggle", message_index))
                            .custom(
                                ButtonCustomVariant::new(cx)
                                    .color(cx.theme().transparent)
                                    .foreground(cx.theme().foreground)
                                    .hover(cx.theme().transparent)
                                    .active(cx.theme().transparent),
                            )
                            .rounded_none()
                            .flex_none()
                            .w(px(38.))
                            .bg(tool_card_background(cx))
                            .h(px(38.))
                            .icon(if is_expanded {
                                IconName::ChevronUp
                            } else {
                                IconName::ChevronDown
                            })
                            .accessibility_label(tr(
                                options.language,
                                if is_expanded {
                                    "message.collapse"
                                } else {
                                    "message.expand"
                                },
                            ))
                            .on_click(move |_, _, cx| {
                                let _ = chevron_owner.update(cx, |this, cx| {
                                    this.toggle_message(message_index, turn_index, cx)
                                });
                            }),
                    ),
            )
            .when_some(linked_session, |view, linked| {
                view.child(render_linked_session_bar(
                    item.index,
                    linked,
                    linked_session_active,
                    linked_session_owner,
                    options.language,
                    cx,
                ))
            })
            .when(is_expanded, |view| {
                view.when_some(
                    tool_use
                        .and_then(|item| item.message.usage.as_ref())
                        .or_else(|| tool_result.and_then(|item| item.message.usage.as_ref())),
                    |view, usage| {
                        view.child(
                            div()
                                .border_t_1()
                                .border_dashed()
                                .border_color(border)
                                .px_3()
                                .py_2()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(cx.theme().muted_foreground)
                                        .child(tr(options.language, "usage.label")),
                                )
                                .child(crate::token_usage::render(
                                    ("tool-usage", message_index),
                                    usage,
                                    options.language,
                                    cx,
                                )),
                        )
                    },
                )
            })
            .when(is_expanded && input.is_some(), |view| {
                view.child(
                    div()
                        .border_t_1()
                        .border_dashed()
                        .border_color(border)
                        .px_3()
                        .py_2()
                        .text_size(px(12.))
                        .child(
                            div()
                                .mb_1()
                                .text_color(cx.theme().muted_foreground)
                                .child(tr(options.language, "message.input")),
                        )
                        .when(input_rows.is_empty() && edit_diff.is_none(), |section| {
                            section.child(
                                div()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(tr(options.language, "message.noInput")),
                            )
                        })
                        .when_some(edit_diff, |section, diff| {
                            section.child(render_edit_diff(
                                message_index,
                                diff,
                                options.language,
                                cx,
                            ))
                        })
                        .children(input_rows.into_iter().map(|(key, value)| {
                            div()
                                .w_full()
                                .min_w_0()
                                .flex()
                                .items_start()
                                .gap_2()
                                .py(px(2.))
                                .font_family(cx.theme().mono_font_family.clone())
                                .child(
                                    div()
                                        .flex_none()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(format!("{key}:")),
                                )
                                .child(div().flex_1().min_w_0().whitespace_normal().child(value))
                        })),
                )
            })
            .when(is_expanded && output.is_some(), |view| {
                view.child(
                    div()
                        .border_t_1()
                        .border_color(border)
                        .px_3()
                        .py_2()
                        .text_size(px(12.))
                        .child(
                            div()
                                .mb_1()
                                .text_color(cx.theme().muted_foreground)
                                .child(tr(options.language, "message.output")),
                        )
                        .child(
                            div()
                                .w_full()
                                .min_w_0()
                                .rounded(px(4.))
                                .bg(cx.theme().foreground.opacity(0.035))
                                .p_2()
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_color(cx.theme().foreground.opacity(0.72))
                                .whitespace_normal()
                                .child(if tool_name == "ExitPlanMode" {
                                    conversation_markdown(
                                        ("plan-output", message_index),
                                        output.unwrap_or_default(),
                                        cx,
                                    )
                                    .font_family(cx.theme().font_family.clone())
                                    .text_color(cx.theme().foreground)
                                    .into_any_element()
                                } else {
                                    div().child(output.unwrap_or_default()).into_any_element()
                                }),
                        ),
                )
            })
            .into_any_element(),
    }
    .into_any_element()
}

fn render_linked_session_bar(
    index: usize,
    linked: yes_core::LinkedSession,
    active: bool,
    owner: WeakEntity<YesSessions>,
    language: Language,
    cx: &App,
) -> AnyElement {
    let dark = cx.theme().mode.is_dark();
    let accent = if dark {
        hsla(210. / 360., 0.85, 0.68, 1.)
    } else {
        hsla(214. / 360., 0.72, 0.48, 1.)
    };
    let bar_bg = if dark {
        hsla(217. / 360., 0.33, 0.17, 1.)
    } else {
        hsla(210. / 360., 0.40, 0.965, 1.)
    };
    let hover_bg = if dark {
        hsla(217. / 360., 0.33, 0.22, 1.)
    } else {
        hsla(210. / 360., 0.40, 0.93, 1.)
    };
    let action_label = tr(
        language,
        if active {
            "sessions.companionActive"
        } else {
            "sessions.openCompanionWindow"
        },
    );
    let message_count = linked
        .message_count
        .map(|count| format!("{count} {}", tr(language, "sessions.messages")));
    let click_linked = linked.clone();
    div()
        .id(("tool-linked-session", index))
        .debug_selector(|| "linked-session-entry".into())
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .gap_2()
        .cursor_pointer()
        .px_3()
        .py_2()
        .border_t_1()
        .border_color(if active { accent } else { tool_card_border(cx) })
        .when(active, |view| {
            view.bg(accent.opacity(if dark { 0.14 } else { 0.09 }))
        })
        .when(!active, |view| view.bg(bar_bg))
        .hover(move |style| style.bg(hover_bg))
        .on_click(move |_, window, cx| {
            let linked = click_linked.clone();
            let _ = owner.update(cx, |this, cx| {
                this.open_linked_session_window(linked, window, cx);
            });
        })
        .child(Icon::new(ProviderIcon::from(linked.app_type)).size(px(14.)))
        .child(
            div()
                .flex_none()
                .rounded(px(4.))
                .bg(cx.theme().muted)
                .px(px(6.))
                .py(px(1.))
                .text_size(px(10.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(cx.theme().muted_foreground)
                .child(tr(language, "sessions.linkedSession")),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(cx.theme().foreground)
                .child(linked.title.clone()),
        )
        .when_some(message_count, |view, count| {
            view.child(
                div()
                    .flex_none()
                    .whitespace_nowrap()
                    .text_size(px(11.))
                    .text_color(cx.theme().muted_foreground)
                    .child(count),
            )
        })
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap_1()
                .rounded(px(4.))
                .when(active, |view| {
                    view.bg(accent.opacity(0.16)).px(px(6.)).py(px(1.))
                })
                .text_size(px(11.))
                .text_color(if active {
                    accent
                } else {
                    cx.theme().foreground.opacity(0.75)
                })
                .child(
                    Icon::new(if active {
                        IconName::Check
                    } else {
                        IconName::ExternalLink
                    })
                    .size(px(12.)),
                )
                .child(action_label),
        )
        .into_any_element()
}

fn subagent_string(
    input: Option<&serde_json::Map<String, serde_json::Value>>,
    key: &str,
) -> Option<String> {
    input?
        .get(key)?
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn subagent_description(
    input: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Option<String> {
    ["description", "task", "prompt", "message", "task_name"]
        .into_iter()
        .filter_map(|key| subagent_string(input, key))
        .find(|value| {
            // Codex can persist the delegated message as an opaque URL-safe token.
            // Only suppress a whole token, not readable text mentioning one.
            !(value.starts_with("gAAAA")
                && value.len() >= 100
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_=".contains(&byte)))
        })
}

#[allow(clippy::too_many_arguments)]
fn render_subagent(
    turn_index: usize,
    tool_use: Option<&IndexedMessage>,
    tool_result: Option<&IndexedMessage>,
    options: ConversationOptions,
    group_model: &str,
    expanded: &HashSet<usize>,
    owner: WeakEntity<YesSessions>,
    cx: &App,
) -> Option<AnyElement> {
    let item = tool_use.or(tool_result)?;
    if !tool_use
        .into_iter()
        .chain(tool_result)
        .any(|item| is_subagent_message(&item.message))
    {
        return None;
    }

    let input = tool_use.and_then(|item| item.message.tool_input.as_ref());
    let description = subagent_description(input)
        .unwrap_or_else(|| tr(options.language, "sessions.subAgentDefaultDesc").to_owned());
    let child_id = tool_result
        .and_then(|item| item.message.sub_agent_session_id.clone())
        .or_else(|| {
            tool_result.and_then(|item| {
                item.message
                    .metadata
                    .get("childSessionId")
                    .and_then(|value| value.as_str())
                    .map(str::to_owned)
            })
        })
        .or_else(|| tool_use.and_then(|item| item.message.sub_agent_session_id.clone()));
    let Some(child_id) = child_id else {
        // Older or incomplete logs may only contain a tool result. Keep it readable.
        return Some(render_tool(
            turn_index,
            tool_use,
            tool_result,
            options,
            group_model,
            expanded,
            owner,
            cx,
        ));
    };
    let status = tool_result
        .and_then(|item| item.message.metadata.get("subtype"))
        .or_else(|| tool_use.and_then(|item| item.message.metadata.get("subtype")))
        .and_then(|value| value.as_str())
        .unwrap_or(if tool_result.is_some() {
            "completed"
        } else {
            "running"
        });
    let status_label = tr(options.language, status_badge_label_key(status));
    let (status_bg, status_fg) = status_badge_colors(status, cx);

    Some(
        div()
            .group(format!("tool-actions-{}", item.index))
            .debug_selector(|| "subagent-summary".into())
            .w_full()
            .min_w_0()
            .rounded_lg()
            .border_1()
            .border_color(tool_card_border(cx))
            .bg(tool_card_background(cx))
            .p_3()
            .v_flex()
            .gap_2()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(
                        Icon::new(IconName::Bot)
                            .size(px(16.))
                            .text_color(cx.theme().muted_foreground),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().foreground)
                            .child(tr(options.language, "sessions.subAgent")),
                    )
                    .child(
                        div()
                            .flex_none()
                            .rounded_full()
                            .bg(status_bg)
                            .px(px(6.))
                            .py(px(2.))
                            .text_size(px(10.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(status_fg)
                            .child(status_label),
                    )
                    .when_some(
                        tool_use.and_then(|item| item.message.usage.as_ref()),
                        |view, usage| {
                            view.child(crate::token_usage::render(
                                ("subagent-usage", item.index),
                                usage,
                                options.language,
                                cx,
                            ))
                        },
                    )
                    .child(tool_copy_actions(tool_use, tool_result, options, cx))
                    .child(
                        div()
                            .debug_selector(|| "subagent-open-action".into())
                            .ml_auto()
                            .child(
                                Button::new(("sub-agent-open", item.index))
                                    .ghost()
                                    .compact()
                                    .h(px(26.))
                                    .text_size(px(12.))
                                    .text_color(cx.theme().foreground)
                                    .icon(IconName::ArrowRight)
                                    .label(tr(options.language, "sessions.viewSubAgentSession"))
                                    .on_click(move |_, _, cx| {
                                        let _ = owner.update(cx, |this, cx| {
                                            this.open_sub_agent(&child_id, cx)
                                        });
                                    }),
                            ),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .text_sm()
                    .line_clamp(2)
                    .child(description),
            )
            .into_any_element(),
    )
}

fn message_copy_text(message: &SessionMessage, show_thinking: bool) -> String {
    let mut parts = Vec::new();
    if show_thinking {
        parts.extend(
            message
                .reasoning_content
                .clone()
                .filter(|text| !text.is_empty()),
        );
    }
    parts.extend(message.content.clone().filter(|text| !text.is_empty()));
    if let Some(input) = &message.tool_input {
        parts.push(serde_json::to_string_pretty(input).unwrap_or_default());
    }
    if message.tool_output.is_some() {
        if let Some(output) = tool_output_text(Some(message)) {
            if !parts.contains(&output) {
                parts.push(output);
            }
        }
    }
    parts.join("\n\n")
}

fn hover_actions(group: String) -> Div {
    div()
        .flex()
        .items_center()
        .gap_1()
        .invisible()
        .group_hover(group, |style| style.visible())
}

const MESSAGE_ACTION_GAP: f32 = 24.;

fn message_header_actions(group: String, button: Button) -> Div {
    hover_actions(group).ml_auto().child(button.h(px(20.)))
}

#[derive(Default)]
struct ReplyMenuState {
    menu: Option<(Entity<PopupMenu>, Point<Pixels>)>,
    subscription: Option<Subscription>,
}

#[derive(IntoElement)]
struct ReplyContextMenu {
    index: usize,
    content: AnyElement,
    messages: Vec<IndexedMessage>,
    options: ConversationOptions,
}

impl RenderOnce for ReplyContextMenu {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let state = window.use_keyed_state(("reply-context", self.index), cx, |_, _| {
            ReplyMenuState::default()
        });
        let overlay = state.read(cx).menu.clone().map(|(menu, position)| {
            deferred(
                anchored()
                    .position(position)
                    .snap_to_window_with_margin(px(8.))
                    .child(menu),
            )
            .with_priority(gpui_kit::base::POPUP_PRIORITY)
        });
        div()
            .w_full()
            .child(self.content)
            .children(overlay)
            .on_mouse_down(MouseButton::Right, move |event, window, cx| {
                cx.stop_propagation();
                let messages = self.messages.clone();
                let options = self.options;
                let previous_focus = window.focused(cx);
                let menu = PopupMenu::build(window, cx, move |menu, _, _| {
                    let menu =
                        menu.when_some(previous_focus, |menu, focus| menu.action_context(focus));
                    menu.item(
                        PopupMenuItem::new(tr(options.language, "message.copyReply"))
                            .icon(IconName::Copy)
                            .on_click(move |_, window, cx| {
                                let text = messages_copy_text(&messages, options.show_thinking);
                                if !text.is_empty() {
                                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                                    crate::toast::copy_success(
                                        options.language,
                                        "copy.message",
                                        window,
                                        cx,
                                    );
                                }
                            }),
                    )
                });
                menu.update(cx, |menu, cx| {
                    menu.focus_handle(cx).focus(window, cx);
                });
                state.update(cx, |state, cx| {
                    state.subscription =
                        Some(cx.subscribe(&menu, |state, _, _: &DismissEvent, cx| {
                            state.menu = None;
                            state.subscription = None;
                            cx.notify();
                        }));
                    state.menu = Some((menu, event.position));
                    cx.notify();
                });
                window.refresh();
            })
    }
}

#[derive(IntoElement)]
struct ToolCardOverlay {
    index: usize,
    content: AnyElement,
    actions: AnyElement,
}

impl RenderOnce for ToolCardOverlay {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let hovered = window.use_keyed_state(("tool-copy-hover", self.index), cx, |_, _| false);
        let show = *hovered.read(cx);
        let background = tool_card_background(cx);
        div()
            .id(("tool-copy-overlay", self.index))
            .relative()
            .w_full()
            .child(self.content)
            .on_hover(move |value, window, cx| {
                hovered.update(cx, |hovered, cx| {
                    *hovered = *value;
                    cx.notify();
                });
                window.refresh();
            })
            .when(show, |view| {
                view.child(
                    deferred(
                        div()
                            .absolute()
                            .top(px(1.))
                            .right(px(39.))
                            .w(px(56.))
                            .h(px(38.))
                            .flex()
                            .items_center()
                            .child(div().flex_none().w(px(24.)).h_full().bg(linear_gradient(
                                90.,
                                linear_color_stop(background.opacity(0.), 0.),
                                linear_color_stop(background, 1.),
                            )))
                            .child(
                                div()
                                    .flex_none()
                                    .w(px(32.))
                                    .h_full()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .bg(background)
                                    .child(self.actions),
                            ),
                    )
                    .with_priority(1),
                )
            })
    }
}

fn tool_copy_actions(
    tool_use: Option<&IndexedMessage>,
    tool_result: Option<&IndexedMessage>,
    options: ConversationOptions,
    cx: &App,
) -> Div {
    let items = tool_use
        .into_iter()
        .chain(tool_result)
        .cloned()
        .collect::<Vec<_>>();
    let index = items
        .iter()
        .map(|item| item.index)
        .min()
        .unwrap_or_default();
    hover_actions(format!("tool-actions-{index}")).child(
        messages_copy_button(&items, options, true).custom(
            ButtonCustomVariant::new(cx)
                .color(cx.theme().transparent)
                .foreground(cx.theme().foreground)
                .hover(cx.theme().transparent)
                .active(cx.theme().transparent),
        ),
    )
}

fn message_copy_button(item: &IndexedMessage, options: ConversationOptions) -> Button {
    messages_copy_button(std::slice::from_ref(item), options, false)
}

fn messages_copy_text(items: &[IndexedMessage], show_thinking: bool) -> String {
    let mut ordered = items.iter().collect::<Vec<_>>();
    ordered.sort_by_key(|item| item.index);
    ordered
        .into_iter()
        .map(|item| message_copy_text(&item.message, show_thinking))
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn messages_copy_button(
    items: &[IndexedMessage],
    options: ConversationOptions,
    is_tool: bool,
) -> Button {
    let index = items
        .iter()
        .map(|item| item.index)
        .min()
        .unwrap_or_default();
    let messages = items.to_vec();
    let has_text = messages.iter().any(|item| {
        let message = &item.message;
        message
            .content
            .as_ref()
            .is_some_and(|text| !text.is_empty())
            || (options.show_thinking
                && message
                    .reasoning_content
                    .as_ref()
                    .is_some_and(|text| !text.is_empty()))
            || message.tool_input.is_some()
            || message.tool_output.is_some()
    });
    let prefix = if is_tool { "copy-tool" } else { "copy-message" };
    let label = if is_tool {
        "message.copyTool"
    } else {
        "message.copy"
    };
    let target = if is_tool { "copy.tool" } else { "copy.message" };
    Button::new((prefix, index))
        .debug_selector(move || format!("{prefix}-{index}"))
        .ghost()
        .compact()
        .flex_none()
        .size(px(24.))
        .icon(Icon::new(IconName::Copy).size(px(14.)))
        .accessibility_label(tr(options.language, label))
        .tooltip(tr(options.language, label))
        .disabled(!has_text)
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            let text = messages_copy_text(&messages, options.show_thinking);
            if !text.is_empty() {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                crate::toast::copy_success(options.language, target, window, cx);
            }
        })
}

fn user_context_payload(index: usize, text: TextView, cx: &App) -> AnyElement {
    div()
        .id(("user-context-body", index))
        .debug_selector(move || format!("user-context-body-{index}"))
        .w_full()
        .min_w_0()
        .h(px(280.))
        .overflow_hidden()
        .on_scroll(|_, _, cx| cx.stop_propagation())
        .rounded_md()
        .bg(cx.theme().background.opacity(0.5))
        .child(
            text.scrollable(true)
                .selectable(true)
                .h_full()
                .w_full()
                .p_2(),
        )
        .into_any_element()
}

fn render_user_context(
    turn_index: usize,
    item: &IndexedMessage,
    options: ConversationOptions,
    owner: WeakEntity<YesSessions>,
    cx: &App,
) -> AnyElement {
    let Some(context) = item
        .message
        .metadata
        .get("user_context")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return div().into_any_element();
    };
    let index = item.index;
    let expanded = owner
        .upgrade()
        .is_some_and(|owner| owner.read(cx).user_context_expanded.contains(&index));
    let toggle_owner = owner.clone();
    let toggle = Button::new(("user-context-toggle", index))
        .debug_selector(move || format!("user-context-toggle-{index}"))
        .ghost()
        .compact()
        .icon(if expanded {
            IconName::ChevronDown
        } else {
            IconName::ChevronRight
        })
        .label(tr(options.language, "message.userContext"))
        .accessibility_label(tr(options.language, "message.userContext"))
        .on_click(move |_, _, cx| {
            let _ = toggle_owner.update(cx, |this, cx| {
                this.toggle_user_context(index, turn_index, cx)
            });
        });
    div()
        .w_full()
        .min_w_0()
        .v_flex()
        .gap_2()
        .text_color(cx.theme().muted_foreground)
        .child(div().flex().justify_start().child(toggle))
        .when(expanded, |view| {
            let view = view.child(user_context_payload(
                index,
                conversation_markdown(("user-context-text", index), xml_file_markdown(context), cx),
                cx,
            ));
            let Some(original) = item
                .message
                .metadata
                .get("original_user_content")
                .and_then(serde_json::Value::as_str)
            else {
                return view;
            };
            let copy = original.to_owned();
            view.child(
                div().flex().flex_wrap().items_center().gap_2().child(
                    Button::new(("copy-user-original", index))
                        .debug_selector(move || format!("copy-user-original-{index}"))
                        .ghost()
                        .compact()
                        .icon(IconName::Copy)
                        .label(tr(options.language, "message.copyOriginal"))
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                            crate::toast::copy_success(
                                options.language,
                                "copy.message",
                                window,
                                cx,
                            );
                        }),
                ),
            )
        })
        .into_any_element()
}

fn render_user(
    turn_index: usize,
    owner: WeakEntity<YesSessions>,
    item: &IndexedMessage,
    options: ConversationOptions,
    mermaid_views: &HashMap<(usize, usize), Entity<MermaidDiagram>>,
    cx: &App,
) -> AnyElement {
    let (background, avatar_foreground) = if options.is_subagent {
        (cx.theme().button, cx.theme().foreground)
    } else if cx.theme().mode.is_dark() {
        (rgb(0x344763).into(), rgb(0xb8c9e4).into())
    } else {
        (rgb(0xdce5f2).into(), rgb(0x526986).into())
    };
    let header = div()
        .w_full()
        .flex()
        .items_center()
        .gap_2()
        .mb_1()
        .text_sm()
        .child(
            div()
                .flex_none()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(cx.theme().foreground)
                .when(options.is_subagent, |view| {
                    view.rounded(px(4.))
                        .px_2()
                        .py(px(2.))
                        .bg(if cx.theme().mode.is_dark() {
                            rgb(0x292338).into()
                        } else {
                            hsla(270. / 360., 0.67, 0.42, 1.)
                        })
                        .text_color(if cx.theme().mode.is_dark() {
                            rgb(0xc4b5d9)
                        } else {
                            rgb(0xffffff)
                        })
                })
                .child(tr(
                    options.language,
                    if options.is_subagent {
                        "message.mainAgent"
                    } else {
                        "message.user"
                    },
                )),
        )
        .child(
            div()
                .text_size(px(12.))
                .text_color(cx.theme().muted_foreground)
                .child(display_message_datetime(&item.message.timestamp)),
        )
        .child(message_header_actions(
            format!("message-actions-{}", item.index),
            message_copy_button(item, options),
        ));
    let bubble = div()
        .debug_selector({
            let index = item.index;
            move || format!("conversation-bubble-{index}")
        })
        .rounded_lg()
        .bg(background)
        .text_color(cx.theme().foreground)
        .p_3()
        .v_flex()
        .gap_2()
        .text_sm()
        .when(options.chat_bubbles, |view| {
            view.border_1().border_color(cx.theme().border)
        })
        .when(!item.message.attachments.is_empty(), |view| {
            view.child(crate::attachments::Attachments {
                id: item.index,
                items: item.message.attachments.clone(),
                language: options.language,
            })
        })
        .child(
            if crate::large_message::needs_virtual_text(
                item.message.content.as_deref().unwrap_or_default(),
            ) {
                crate::large_message::LargeMessage {
                    id: item.index,
                    source: item.message.content.clone().unwrap_or_default().into(),
                    language: options.language,
                    header_key: None,
                }
                .into_any_element()
            } else {
                message_content(item, options.language, mermaid_views, cx)
            },
        );
    let bubble = bubble.when(item.message.metadata.contains_key("user_context"), |view| {
        view.child(render_user_context(turn_index, item, options, owner, cx))
    });
    let user_avatar = avatar(
        if options.is_subagent {
            Icon::new(ProviderIcon::from(options.provider))
        } else {
            Icon::new(IconName::User)
        },
        avatar_foreground,
        background,
    );
    if options.chat_bubbles {
        div()
            .group(format!("message-actions-{}", item.index))
            .pb(px(MESSAGE_ACTION_GAP))
            .mb(px(-MESSAGE_ACTION_GAP))
            .w_full()
            .flex()
            .justify_end()
            .items_start()
            .gap_3()
            .child(
                div()
                    .max_w(relative(0.85))
                    .min_w_0()
                    .v_flex()
                    .items_end()
                    .child(header)
                    .child(bubble),
            )
            .child(user_avatar)
            .into_any_element()
    } else {
        div()
            .group(format!("message-actions-{}", item.index))
            .pb(px(MESSAGE_ACTION_GAP))
            .mb(px(-MESSAGE_ACTION_GAP))
            .w_full()
            .flex()
            .items_start()
            .gap_3()
            .child(user_avatar)
            .child(div().flex_1().min_w_0().child(header).child(bubble))
            .into_any_element()
    }
}

// Paint above the message without changing its measured size or intercepting input.
fn search_landing_feedback(
    index: usize,
    content: AnyElement,
    owner: &WeakEntity<YesSessions>,
    cx: &App,
) -> AnyElement {
    let Some(owner_entity) = owner.upgrade() else {
        return content;
    };
    let app = owner_entity.read(cx);
    let search_landing = app
        .search_landing
        .filter(|(target, started)| *target == index && started.elapsed().as_secs_f32() < 4.);
    let new_message_landing = app
        .new_message_landing
        .filter(|(target, started)| *target == index && started.elapsed().as_secs_f32() < 3.);
    let should_scroll = app.search_landing_scroll_pending;
    if search_landing.is_none() && new_message_landing.is_none() {
        return content;
    }
    if let Some((target, started)) = search_landing {
        let scroll_owner = owner.clone();
        return div()
            .debug_selector(move || format!("search-landing-{index}").into())
            .relative()
            .w_full()
            .min_w_0()
            .child(content)
            .child(
                canvas(
                    move |bounds, window, _| {
                        if should_scroll {
                            window.request_autoscroll(Bounds {
                                origin: bounds.origin,
                                size: size(bounds.size.width, bounds.size.height.min(px(48.))),
                            });
                        }
                    },
                    move |_, _, _, cx| {
                        if should_scroll {
                            cx.defer(move |cx| {
                                let _ = scroll_owner.update(cx, |this, cx| {
                                    if this.search_landing == Some((target, started)) {
                                        this.search_landing_scroll_pending = false;
                                        cx.notify();
                                    }
                                });
                            });
                        }
                    },
                )
                .absolute()
                .inset_0(),
            )
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .rounded(px(8.))
                    .border_2()
                    .with_animation(
                        SharedString::from(format!("search-landing-{target}-{started:?}")),
                        Animation::new(std::time::Duration::from_secs(4)),
                        move |view, _| {
                            let elapsed = started.elapsed().as_secs_f32();
                            let fade = ((4. - elapsed) / 0.8).clamp(0., 1.);
                            let pulse = 0.5 + 0.5 * (elapsed * std::f32::consts::TAU / 1.25).cos();
                            view.border_color(rgb(0xe8b521).opacity((0.35 + pulse * 0.6) * fade))
                                .bg(rgb(0xffd54f).opacity((0.035 + pulse * 0.075) * fade))
                        },
                    ),
            )
            .into_any_element();
    }
    let Some((target, started)) = new_message_landing else {
        return content;
    };
    let selector = format!("new-message-landing-{target}");
    div()
        .debug_selector(move || selector.clone().into())
        .relative()
        .w_full()
        .min_w_0()
        .child(content)
        .child(
            div()
                .absolute()
                .top(px(-8.))
                .bottom(px(-8.))
                .left(px(-8.))
                .right(px(-8.))
                .rounded(px(10.))
                .with_animation(
                    SharedString::from(format!("new-message-landing-{target}-{started:?}")),
                    Animation::new(std::time::Duration::from_secs(3)),
                    move |view, _| {
                        let elapsed = started.elapsed().as_secs_f32();
                        let fade = ((3. - elapsed) / 0.8).clamp(0., 1.);
                        let pulse = 0.5 + 0.5 * (elapsed * std::f32::consts::TAU / 1.1).cos();
                        view.bg(rgb(0xffd54f).opacity((0.16 + pulse * 0.14) * fade))
                    },
                ),
        )
        .into_any_element()
}

fn render_assistant_group(
    turn_index: usize,
    items: Vec<IndexedMessage>,
    options: ConversationOptions,
    expanded: &HashSet<usize>,
    mermaid_views: &HashMap<(usize, usize), Entity<MermaidDiagram>>,
    owner: WeakEntity<YesSessions>,
    cx: &App,
) -> AnyElement {
    let start_time = items
        .iter()
        .min_by_key(|item| item.index)
        .map(|item| display_message_datetime(&item.message.timestamp))
        .unwrap_or_default();
    let end_time = items
        .iter()
        .max_by_key(|item| item.index)
        .map(|item| display_message_datetime(&item.message.timestamp))
        .unwrap_or_default();
    let timestamp = if start_time == end_time {
        start_time
    } else {
        format!("{start_time}–{end_time}")
    };
    let model = items
        .iter()
        .find_map(|item| {
            let model = item
                .message
                .model
                .as_deref()
                .filter(|model| !model.is_empty())?;
            Some(model_badge_label(
                model,
                item.message.model_provider.as_deref(),
            ))
        })
        .unwrap_or_default();
    let group_keys = activity_keys(&items, options.show_thinking);
    let search_target = owner
        .upgrade()
        .and_then(|owner| owner.read(cx).search_landing)
        .map(|(index, _)| index);
    let mut sections = Vec::new();
    let mut activity_tools = HashMap::new();
    let mut preview_counts = HashMap::<usize, usize>::new();
    for pair in pair_tool_messages(&items) {
        let index = pair
            .tool_use
            .as_ref()
            .or(pair.tool_result.as_ref())
            .unwrap()
            .index;
        if pair
            .tool_use
            .iter()
            .chain(pair.tool_result.iter())
            .all(|item| groupable_tool(&item.message, options.show_thinking))
        {
            let members = pair
                .tool_use
                .iter()
                .chain(pair.tool_result.iter())
                .map(|item| item.index)
                .collect::<Vec<_>>();
            activity_tools.insert(index, (tool_failed(&pair), members));
        }
        if let Some(key) = group_keys.get(&index) {
            let count = preview_counts.entry(*key).or_default();
            *count += 1;
            if *count > 2
                && !expanded.contains(key)
                && search_target.and_then(|target| group_keys.get(&target)) != Some(key)
            {
                sections.push((index, div().into_any_element()));
                continue;
            }
        }
        let mut body = div().v_flex().gap_2().min_w_0().w_full();
        for item in pair.tool_use.iter().chain(pair.tool_result.iter()) {
            if !item.message.attachments.is_empty() {
                body = body.child(crate::attachments::Attachments {
                    id: item.index,
                    items: item.message.attachments.clone(),
                    language: options.language,
                });
            }
        }
        if let Some(tool_use) = pair.tool_use.as_ref().filter(|item| {
            item.message
                .content
                .as_deref()
                .is_some_and(|text| !text.trim().is_empty())
        }) {
            body = body.child(assistant_content(
                turn_index,
                tool_use,
                options,
                mermaid_views,
                owner.clone(),
                cx,
            ));
        }
        if let Some((item, markdown)) = pair.tool_use.as_ref().and_then(|item| {
            question_markdown(&item.message, options.language).map(|markdown| (item, markdown))
        }) {
            body = body.child(conversation_markdown(
                ("tool-questions", item.index),
                markdown,
                cx,
            ));
        }
        if let Some(tool_use) = pair.tool_use.as_ref().filter(|item| {
            item.message
                .reasoning_content
                .as_deref()
                .is_some_and(|content| !content.is_empty())
        }) {
            body = body.child(render_reasoning(
                turn_index,
                tool_use,
                options,
                expanded,
                owner.clone(),
                cx,
            ));
        }
        if let Some(card) = render_subagent(
            turn_index,
            pair.tool_use.as_ref(),
            pair.tool_result.as_ref(),
            options,
            &model,
            expanded,
            owner.clone(),
            cx,
        ) {
            body = body.child(card);
        } else {
            body = body.child(render_tool(
                turn_index,
                pair.tool_use.as_ref(),
                pair.tool_result.as_ref(),
                options,
                &model,
                expanded,
                owner.clone(),
                cx,
            ));
        }
        let landing_targets = owner.upgrade().map(|owner| {
            let app = owner.read(cx);
            (
                app.search_landing.map(|(index, _)| index),
                app.new_message_landing.map(|(index, _)| index),
            )
        });
        let feedback_index = pair
            .tool_result
            .as_ref()
            .filter(|item| {
                landing_targets
                    .as_ref()
                    .is_some_and(|(search, new_message)| {
                        Some(item.index) == *search || Some(item.index) == *new_message
                    })
            })
            .map_or(index, |item| item.index);
        sections.push((
            index,
            search_landing_feedback(feedback_index, body.into_any_element(), &owner, cx),
        ));
    }
    for item in items.iter().filter(|item| {
        item.message.message_type == MessageType::Assistant
            && (item.message.usage.is_some()
                || !item.message.attachments.is_empty()
                || item
                    .message
                    .content
                    .as_deref()
                    .is_some_and(|text| !text.trim().is_empty())
                || (options.show_thinking
                    && item
                        .message
                        .reasoning_content
                        .as_deref()
                        .is_some_and(|text| !text.trim().is_empty())))
    }) {
        let body = div()
            .v_flex()
            .gap_2()
            .min_w_0()
            .w_full()
            .when(!item.message.attachments.is_empty(), |view| {
                view.child(crate::attachments::Attachments {
                    id: item.index,
                    items: item.message.attachments.clone(),
                    language: options.language,
                })
            })
            .child(render_reasoning(
                turn_index,
                item,
                options,
                expanded,
                owner.clone(),
                cx,
            ))
            .when(
                item.message
                    .content
                    .as_deref()
                    .is_some_and(|content| !content.is_empty()),
                |view| {
                    view.child(assistant_content(
                        turn_index,
                        item,
                        options,
                        mermaid_views,
                        owner.clone(),
                        cx,
                    ))
                },
            );
        sections.push((
            item.index,
            search_landing_feedback(item.index, body.into_any_element(), &owner, cx),
        ));
    }
    // Text is a boundary even when a provider stores it alongside tool calls.
    sections.sort_by_key(|(index, _)| *index);
    let mut grouped_sections = Vec::new();
    let mut sections = sections.into_iter().peekable();
    while let Some((index, element)) = sections.next() {
        if !group_keys.contains_key(&index) {
            grouped_sections.push((index, element));
            continue;
        }
        let mut run = vec![(index, element)];
        while sections
            .peek()
            .is_some_and(|(index, _)| group_keys.get(index) == group_keys.get(&run[0].0))
        {
            run.push(sections.next().unwrap());
        }
        if run.len() == 1 {
            grouped_sections.push(run.pop().unwrap());
            continue;
        }
        let mut failures = 0;
        let mut contains_target = false;
        for (index, _) in &run {
            let (failed, members) = &activity_tools[index];
            failures += usize::from(*failed);
            contains_target |= search_target.is_some_and(|target| members.contains(&target));
        }
        // Group expansion has its own key, separate from each tool's detail state.
        let expansion_key = usize::MAX - index;
        let open = expanded.contains(&expansion_key) || contains_target;
        let label = tr(
            options.language,
            if open {
                "message.collapseToolActivity"
            } else {
                "message.expandToolActivity"
            },
        )
        .replace("{count}", &run.len().to_string());
        let group_owner = owner.clone();
        let preview_owner = owner.clone();
        let background = cx.theme().background;
        let body = div()
            .v_flex()
            .min_w_0()
            .w_full()
            .child(
                div()
                    .id(("tool-activity-preview", index))
                    .debug_selector(move || format!("tool-activity-preview-{index}"))
                    .relative()
                    .v_flex()
                    .gap_2()
                    .min_w_0()
                    .w_full()
                    .when(!open, |view| {
                        view.h(px(76.)).overflow_hidden().cursor_pointer().on_click(
                            move |_, _, cx| {
                                let _ = preview_owner.update(cx, |this, cx| {
                                    this.toggle_message(expansion_key, turn_index, cx)
                                });
                            },
                        )
                    })
                    .children(
                        run.into_iter()
                            .take(if open { usize::MAX } else { 2 })
                            .map(|(_, element)| element),
                    )
                    .when(!open, |view| {
                        view.child(
                            div()
                                .id(("tool-activity-mask", index))
                                .absolute()
                                .inset_0()
                                .child(
                                    div()
                                        .absolute()
                                        .bottom_0()
                                        .left_0()
                                        .right_0()
                                        .h(px(36.))
                                        .bg(linear_gradient(
                                            180.,
                                            linear_color_stop(background.opacity(0.), 0.),
                                            linear_color_stop(background, 1.),
                                        )),
                                ),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .py_1()
                    .child(
                        Button::new(("tool-activity", index))
                            .debug_selector(move || format!("tool-activity-{index}"))
                            .custom(
                                ButtonCustomVariant::new(cx)
                                    .hover(tool_card_background(cx))
                                    .active(cx.theme().button_active),
                            )
                            .compact()
                            .h(px(28.))
                            .px_3()
                            .icon(if open {
                                IconName::ChevronUp
                            } else {
                                IconName::ChevronDown
                            })
                            .label(label)
                            .on_click(move |_, _, cx| {
                                let _ = group_owner.update(cx, |this, cx| {
                                    this.toggle_message(expansion_key, turn_index, cx)
                                });
                            }),
                    )
                    .when(failures > 0, |view| {
                        view.child(
                            div()
                                .flex_none()
                                .text_size(px(12.))
                                .text_color(cx.theme().danger)
                                .child(
                                    tr(options.language, "message.toolFailures")
                                        .replace("{count}", &failures.to_string()),
                                ),
                        )
                    }),
            );
        grouped_sections.push((index, body.into_any_element()));
    }
    if grouped_sections.is_empty() {
        return div().into_any_element();
    }
    let reply_usage = yes_core::model::TokenUsage::aggregate(
        items.iter().filter_map(|item| item.message.usage.as_ref()),
    );
    let copy_items = items
        .into_iter()
        .filter(|item| item.message.message_type != MessageType::System)
        .collect::<Vec<_>>();
    let context_copy_items = copy_items.clone();
    let body =
        div()
            .v_flex()
            .gap_2()
            .min_w_0()
            .w_full()
            .children(grouped_sections.into_iter().map(|(index, element)| {
                div()
                    .debug_selector(move || format!("assistant-section-{index}"))
                    .w_full()
                    .min_w_0()
                    .child(element)
            }));
    let content = div()
        .group(format!("reply-actions-{turn_index}"))
        .pb(px(MESSAGE_ACTION_GAP))
        .mb(px(-MESSAGE_ACTION_GAP))
        .debug_selector(move || format!("assistant-reply-{turn_index}"))
        .w_full()
        .flex()
        .items_start()
        .gap_3()
        .child(avatar(
            ProviderIcon::from(options.provider),
            cx.theme().foreground,
            cx.theme().button,
        ))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .v_flex()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .mb_1()
                        .text_sm()
                        .child(
                            div()
                                .font_weight(FontWeight::MEDIUM)
                                .child(options.provider.display_name()),
                        )
                        .when(!model.is_empty(), |view| {
                            let tooltip = model.clone();
                            view.child(
                                div()
                                    .id(("turn-model", turn_index))
                                    .min_w_0()
                                    .max_w(px(360.))
                                    .truncate()
                                    .rounded(px(4.))
                                    .bg(cx.theme().muted)
                                    .px(px(6.))
                                    .py(px(2.))
                                    .text_size(px(12.))
                                    .text_color(cx.theme().muted_foreground)
                                    .child(model.clone())
                                    .tooltip(move |window, cx| {
                                        Tooltip::new(tooltip.clone()).build(window, cx)
                                    }),
                            )
                        })
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(cx.theme().muted_foreground)
                                .child(timestamp),
                        )
                        .when_some(reply_usage.as_ref(), |view, usage| {
                            view.child(crate::token_usage::render_compact(
                                ("reply-usage", turn_index),
                                usage,
                                options.language,
                                cx,
                            ))
                        })
                        .child(message_header_actions(
                            format!("reply-actions-{turn_index}"),
                            messages_copy_button(&copy_items, options, false),
                        )),
                )
                .child(body),
        )
        .into_any_element();
    ReplyContextMenu {
        index: turn_index,
        content,
        messages: context_copy_items,
        options,
    }
    .into_any_element()
}

fn render_turn(
    turn_index: usize,
    remeasure_turn_index: usize,
    turn: ConversationTurn,
    options: ConversationOptions,
    expanded: &HashSet<usize>,
    mermaid_views: &HashMap<(usize, usize), Entity<MermaidDiagram>>,
    owner: WeakEntity<YesSessions>,
    cx: &App,
) -> AnyElement {
    let systems = turn
        .messages
        .iter()
        .filter(|item| item.message.message_type == MessageType::System)
        .cloned()
        .collect::<Vec<_>>();
    let user = turn
        .messages
        .iter()
        .find(|item| item.message.message_type == MessageType::User)
        .cloned();
    let assistant = turn
        .messages
        .into_iter()
        .filter(|item| {
            matches!(
                item.message.message_type,
                MessageType::Assistant
                    | MessageType::ToolUse
                    | MessageType::ToolResult
                    | MessageType::System
            )
        })
        .collect::<Vec<_>>();
    div()
        .id(("conversation-turn", turn_index))
        .debug_selector(move || format!("conversation-turn-{turn_index}"))
        .w_full()
        .v_flex()
        .gap(px(MESSAGE_ACTION_GAP))
        .children(systems.iter().map(|item| {
            search_landing_feedback(
                item.index,
                render_system(
                    turn_index,
                    item,
                    options,
                    expanded,
                    mermaid_views,
                    &owner,
                    cx,
                ),
                &owner,
                cx,
            )
        }))
        .when_some(user, |view, item| {
            view.child(search_landing_feedback(
                item.index,
                render_user(
                    remeasure_turn_index,
                    owner.clone(),
                    &item,
                    options,
                    mermaid_views,
                    cx,
                ),
                &owner,
                cx,
            ))
        })
        .when(!assistant.is_empty(), |view| {
            view.child(render_assistant_group(
                remeasure_turn_index,
                assistant,
                options,
                expanded,
                mermaid_views,
                owner,
                cx,
            ))
        })
        .into_any_element()
}

pub fn conversation_scroller(
    layout: Arc<ConversationLayout>,
    state: Entity<MessageScrollerState>,
    options: ConversationOptions,
    expanded: HashSet<usize>,
    mermaid_views: Arc<HashMap<(usize, usize), Entity<MermaidDiagram>>>,
    owner: WeakEntity<YesSessions>,
) -> MessageScroller {
    let scroll_state = state.clone();
    MessageScroller::new("conversation", state, move |index, _window, cx| {
        let Some(turn) = layout.turns.get(index).cloned() else {
            return div().into_any_element();
        };
        let content = render_turn(
            index,
            index,
            turn,
            options,
            &expanded,
            &mermaid_views,
            owner.clone(),
            cx,
        );
        let anchor = layout.anchors[index];
        let anchor_owner = owner.clone();
        let anchor_state = scroll_state.clone();
        let mut body = div().w_full().min_w_0().v_flex().child(content);
        if index + 1 == layout.turns.len() {
            body = body.child(
                div()
                    .debug_selector(|| "conversation-end".into())
                    .w_full()
                    .py_4()
                    .text_center()
                    .text_size(px(12.))
                    .text_color(cx.theme().muted_foreground)
                    .child(tr(options.language, "sessions.reachedBottom")),
            );
        }
        let body = match options.content_max_width {
            Some(max_width) => div()
                .w_full()
                .flex()
                .justify_center()
                .child(
                    div()
                        .debug_selector(move || format!("conversation-turn-content-{index}"))
                        .w_full()
                        .max_w(px(max_width))
                        .min_w_0()
                        .child(body),
                )
                .into_any_element(),
            None => body.into_any_element(),
        };
        div()
            .relative()
            .w_full()
            .child(body)
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, _, window, cx| {
                        let viewport = window.content_mask().bounds;
                        let reading_edge = viewport.top() + px(12.);
                        let active = bounds.top() <= reading_edge && bounds.bottom() > reading_edge;
                        if active && bounds.intersects(&viewport) {
                            if let Some(message_index) = anchor {
                                cx.defer(move |cx| {
                                    let _ = anchor_owner.update(cx, |this, cx| {
                                        this.sync_navigator_message(
                                            message_index,
                                            &anchor_state,
                                            cx,
                                        );
                                    });
                                });
                            }
                        }
                    },
                )
                .absolute()
                .inset_0(),
            )
            .into_any_element()
    })
    .with_row_style(StyleRefinement::default().pb(px(MESSAGE_ACTION_GAP)))
    .with_jump_button_label(tr(options.language, "sessions.jumpLatest"))
}

#[cfg(test)]
mod tests {
    use super::{
        IndexedMessage, ToolType, build_turns, display_datetime, display_time, pair_tool_messages,
        tool_display_name, tool_input_rows, tool_summary, tool_type,
    };
    use serde_json::json;
    use yes_core::{AppType, MessageType, SessionMessage};

    #[test]
    fn cached_layout_reuses_snapshot_and_rebuilds_after_refresh() {
        use std::sync::Arc;
        let mut detail: yes_core::SessionDetail = serde_json::from_value(json!({
            "id":"test", "app_type":"codebuddy", "file_name":"test", "file_path":"test.jsonl",
            "created_at":0, "updated_at":0, "message_count":0,
            "first_message":"", "last_message":"", "kind":"main", "messages":[]
        }))
        .unwrap();
        detail
            .messages
            .push(SessionMessage::text(MessageType::User, "", "first"));
        let original = Arc::new(detail);
        let mut cache = super::ConversationCache::default();
        let first = cache.get(&original);
        assert!(Arc::ptr_eq(&first, &cache.get(&original)));
        let mut refreshed = (*original).clone();
        refreshed
            .messages
            .push(SessionMessage::text(MessageType::User, "", "second"));
        let refreshed = Arc::new(refreshed);
        let second = cache.get(&refreshed);
        assert!(!Arc::ptr_eq(&first, &second));
        assert_eq!(second.turn_index_for_message(1), 1);
        assert_eq!(second.anchors, vec![Some(0), Some(1)]);
        // Returning from a child session must restore the parent's own indexes.
        let restored = cache.get(&original);
        assert_eq!(restored.turns.len(), 1);
        assert_eq!(restored.anchors, vec![Some(0)]);
    }

    #[test]
    fn layout_indexes_preserve_provider_pairing_and_hidden_message_fallback() {
        for provider in AppType::ALL {
            let messages = vec![
                SessionMessage::text(MessageType::Assistant, "", ""),
                SessionMessage::text(MessageType::User, "", "first"),
                tool_message(2, MessageType::ToolUse, "Read", "a")
                    .message
                    .as_ref()
                    .clone(),
                SessionMessage::text(MessageType::Assistant, "", "answer"),
                SessionMessage::text(MessageType::User, "", "second"),
                tool_message(5, MessageType::ToolResult, "Read", "a")
                    .message
                    .as_ref()
                    .clone(),
            ];
            let layout = super::ConversationLayout::new(&messages, provider);
            for index in 0..=messages.len() {
                assert_eq!(
                    layout.turn_index_for_message(index),
                    super::turn_index_for_message(&messages, index, provider)
                );
            }
            assert_eq!(
                layout.turn_index_for_message(2),
                layout.turn_index_for_message(5)
            );
        }
    }

    #[test]
    fn subagent_description_skips_opaque_tokens_and_uses_task_name() {
        let token = format!("gAAAA{}-_==", "A".repeat(120));
        for key in ["description", "task", "prompt", "message"] {
            let input = json!({key: token, "task_name": "review_git"});
            assert_eq!(
                super::subagent_description(input.as_object()).as_deref(),
                Some("review_git")
            );
        }
        let input = json!({"message": token});
        assert_eq!(super::subagent_description(input.as_object()), None);
        assert_eq!(super::subagent_description(None), None);
    }

    #[test]
    fn subagent_description_preserves_readable_provider_fields() {
        for key in ["description", "task", "prompt", "message"] {
            let input = json!({key: " Review changes ", "task_name": "review_git"});
            assert_eq!(
                super::subagent_description(input.as_object()).as_deref(),
                Some("Review changes")
            );
        }
        let input = json!({"description": " ", "message": "Explain gAAAA tokens"});
        assert_eq!(
            super::subagent_description(input.as_object()).as_deref(),
            Some("Explain gAAAA tokens")
        );
    }

    struct EditDiffTestView;

    impl gpui_kit::Render for EditDiffTestView {
        fn render(
            &mut self,
            _: &mut gpui_kit::Window,
            cx: &mut gpui_kit::Context<Self>,
        ) -> impl gpui_kit::IntoElement {
            super::render_edit_diff(
                0,
                crate::edit_diff::compare("let old = 1;\n", "let new = 2;\n"),
                yes_core::Language::En,
                cx,
            )
        }
    }

    #[gpui_kit::test]
    fn historical_edit_diff_renders_in_a_narrow_message(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{px, size};
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(300.), px(400.)), |_, _| EditDiffTestView);
        let mut visual = gpui_kit::VisualTestContext::from_window(*window, cx);
        visual.run_until_parked();
        let bounds = visual.debug_bounds("historical-edit-diff").unwrap();
        assert!(bounds.size.width > px(0.) && bounds.size.width <= px(300.));
        assert!(bounds.size.height > px(0.));
    }

    #[test]
    fn usage_only_responses_are_kept_in_the_conversation() {
        let mut message = SessionMessage::text(MessageType::Assistant, "", "");
        assert!(super::display_turns(&[message.clone()], AppType::CodeBuddy).is_empty());
        message.usage = Some(yes_core::model::TokenUsage {
            input_tokens: Some(100),
            output_tokens: Some(0),
            total_tokens: Some(100),
            cache_read_tokens: Some(90),
        });
        assert_eq!(
            super::display_turns(&[message], AppType::CodeBuddy).len(),
            1
        );
    }

    #[test]
    fn questions_remain_visible_outside_collapsed_tool_groups() {
        let mut message = SessionMessage::text(MessageType::ToolUse, "", "");
        message.tool_name = Some("AskUserQuestion".into());
        message.tool_input = json!({"questions":[
            {"header":"范围", "question":"需要哪些内容？", "multiSelect":true,
             "options":[{"label":"计划", "description":"展示 Markdown 正文"},
                        {"label":"问题", "description":"保留选项说明"}]},
            {"question":"Continue?", "multiSelect":false, "options":[]}
        ]})
        .as_object()
        .cloned();
        let markdown = super::question_markdown(&message, yes_core::Language::Zh).unwrap();
        for expected in [
            "### 范围",
            "需要哪些内容？",
            "可多选",
            "- 计划",
            "展示 Markdown 正文",
            "- 问题",
            "保留选项说明",
            "Continue?",
            "单选",
        ] {
            assert!(markdown.contains(expected), "missing {expected}");
        }
        assert!(!super::groupable_tool(&message, false));
        let english = super::question_markdown(&message, yes_core::Language::En).unwrap();
        assert!(english.contains("Select multiple options"));
        assert!(english.contains("Select one option"));
        message.tool_name = Some("Bash".into());
        assert!(super::question_markdown(&message, yes_core::Language::En).is_none());
        message.tool_name = Some("AskQuestion".into());
        message.tool_input = json!({"questions":[{"unexpected":true}]})
            .as_object()
            .cloned();
        assert!(super::question_markdown(&message, yes_core::Language::En).is_none());
    }

    #[test]
    fn xml_code_payload_cannot_escape_its_fence() {
        let source = "```\n<script>text</script>\n````";
        assert_eq!(
            super::xml_file_markdown(source),
            format!("`````text\n{source}\n`````")
        );
    }

    #[test]
    fn edit_arguments_require_matching_tool_and_both_strings() {
        let snake = json!({"old_string":"before", "new_string":"after"});
        let camel = json!({"oldString":"", "newString":"added"});
        let mixed =
            json!({"old_string":null,"oldString":"old","new_string":"","newString":"ignored"});
        assert_eq!(
            super::edit_strings("edit", mixed.as_object()),
            Some(("old", ""))
        );
        assert_eq!(
            super::edit_strings("Edit", snake.as_object()),
            Some(("before", "after"))
        );
        assert_eq!(
            super::edit_strings("edit_file", camel.as_object()),
            Some(("", "added"))
        );
        assert_eq!(super::edit_strings("read", snake.as_object()), None);
        assert_eq!(
            super::edit_strings("edit", json!({"old_string":"old"}).as_object()),
            None
        );
        assert_eq!(
            super::edit_strings(
                "edit",
                json!({"old_string":1,"new_string":"new"}).as_object()
            ),
            None
        );
    }

    #[test]
    fn pi_edit_schema_renders_inline_diff_and_hides_edit_rows() {
        let direct = json!({"path": "/tmp/a.rs", "oldText": "before", "newText": "after"});
        let edits = json!({
            "path": "/tmp/a.rs",
            "edits": [{"oldText": "before", "newText": "after"}]
        });
        let multiple = json!({
            "path": "/tmp/a.rs",
            "edits": [
                {"oldText": "a", "newText": "b"},
                {"oldText": "c", "newText": "d"}
            ]
        });
        assert_eq!(
            super::edit_strings("edit", direct.as_object()),
            Some(("before", "after"))
        );
        assert_eq!(
            super::edit_strings("edit", edits.as_object()),
            Some(("before", "after"))
        );
        assert_eq!(super::edit_strings("edit", multiple.as_object()), None);

        let rows = super::tool_input_rows(direct.as_object(), true);
        assert!(
            rows.iter()
                .any(|(key, value)| key == "path" && value == "/tmp/a.rs")
        );
        assert!(
            !rows
                .iter()
                .any(|(key, _)| key == "oldText" || key == "newText")
        );

        let rows = super::tool_input_rows(edits.as_object(), true);
        assert!(
            rows.iter()
                .any(|(key, value)| key == "path" && value == "/tmp/a.rs")
        );
        assert!(!rows.iter().any(|(key, _)| key == "edits"));

        let rows = super::tool_input_rows(multiple.as_object(), false);
        assert!(rows.iter().any(|(key, _)| key == "edits"));
    }

    #[test]
    fn tool_paths_keep_filename_and_nearest_directories() {
        let home = Some(std::path::Path::new("/Users/krabswang"));
        assert_eq!(
            super::compact_tool_path(
                "/Users/krabswang/Workspaces/iPhoneqq/QQMainProject/Submodules/VAS/VASDubhe/StrongRemind/HalfScreen/QQStrongRemindHalfScreenView.m",
                home
            ),
            "~/.../StrongRemind/HalfScreen/QQStrongRemindHalfScreenView.m"
        );
        assert_eq!(
            super::compact_tool_path("/Users/krabswang/project/src/main.rs", home),
            "~/project/src/main.rs"
        );
        assert_eq!(
            super::compact_tool_path("/Users/krabswang-other/src/main.rs", home),
            "/Users/krabswang-other/src/main.rs"
        );
        assert_eq!(
            super::compact_tool_path("src/界面/文件.rs", home),
            "src/界面/文件.rs"
        );
        assert_eq!(super::compact_tool_path("README.md", None), "README.md");
        assert_eq!(super::compact_tool_path("/Users/krabswang", home), "~");
    }

    fn tool_message(
        index: usize,
        message_type: MessageType,
        name: &str,
        call_id: &str,
    ) -> IndexedMessage {
        let mut message = SessionMessage::text(message_type, "2026-09-04T12:00:00Z", "payload");
        message.tool_name = Some(name.to_owned());
        message.call_id = Some(call_id.to_owned());
        IndexedMessage::plain(index, message.into())
    }

    #[test]
    fn render_copies_share_tool_payloads() {
        let items = vec![
            tool_message(0, MessageType::ToolUse, "Read", "a"),
            tool_message(1, MessageType::ToolResult, "Read", "a"),
        ];
        let cloned = items.clone();
        let pairs = pair_tool_messages(&cloned);
        assert!(std::sync::Arc::ptr_eq(
            &items[0].message,
            &pairs[0].tool_use.as_ref().unwrap().message,
        ));
        assert!(std::sync::Arc::ptr_eq(
            &items[1].message,
            &pairs[0].tool_result.as_ref().unwrap().message,
        ));
    }

    #[test]
    fn preview_links_only_target_explicit_file_tools() {
        let input = serde_json::json!({"file_path": "src/main.rs", "offset": 12});
        assert_eq!(
            super::tool_file_target("Read", input.as_object()),
            Some((std::path::PathBuf::from("src/main.rs"), Some(12)))
        );
        assert!(super::tool_file_target("grep", input.as_object()).is_none());
        assert!(super::tool_file_target("bash", input.as_object()).is_none());
        assert!(
            super::tool_file_target("read", serde_json::json!({"path":""}).as_object()).is_none()
        );
    }

    #[test]
    fn pairs_tool_results_by_call_id_before_position() {
        let items = vec![
            tool_message(0, MessageType::ToolUse, "Read", "read-1"),
            tool_message(1, MessageType::ToolUse, "Bash", "bash-1"),
            tool_message(2, MessageType::ToolResult, "Bash", "bash-1"),
            tool_message(3, MessageType::ToolResult, "Read", "read-1"),
        ];

        let pairs = pair_tool_messages(&items);
        assert_eq!(pairs.len(), 2);
        assert_eq!(
            pairs[0].tool_result.as_ref().map(|item| item.index),
            Some(3)
        );
        assert_eq!(
            pairs[1].tool_result.as_ref().map(|item| item.index),
            Some(2)
        );
    }

    #[test]
    fn codebuddy_turns_preserve_assistant_and_tool_chronology() {
        let messages = vec![
            SessionMessage::text(MessageType::User, "2026-09-04T12:00:00Z", "question"),
            SessionMessage::text(MessageType::Assistant, "2026-09-04T12:00:01Z", "intro"),
            tool_message(2, MessageType::ToolUse, "Skill", "skill-1")
                .message
                .as_ref()
                .clone(),
            tool_message(3, MessageType::ToolResult, "Skill", "skill-1")
                .message
                .as_ref()
                .clone(),
            SessionMessage::text(MessageType::Assistant, "2026-09-04T12:00:02Z", "next"),
            tool_message(5, MessageType::ToolUse, "Bash", "bash-1")
                .message
                .as_ref()
                .clone(),
            tool_message(6, MessageType::ToolResult, "Bash", "bash-1")
                .message
                .as_ref()
                .clone(),
        ];

        let turns = build_turns(&messages, AppType::CodeBuddy);
        assert_eq!(turns.len(), 4);
        assert_eq!(turns[0].messages.len(), 2);
        assert_eq!(turns[0].messages[0].message.message_type, MessageType::User);
        assert_eq!(
            turns[0].messages[1].message.message_type,
            MessageType::Assistant
        );
        assert_eq!(turns[1].messages.len(), 2);
        assert_eq!(
            turns[1].messages[0].message.tool_name.as_deref(),
            Some("Skill")
        );
        assert_eq!(
            turns[2].messages[0].message.message_type,
            MessageType::Assistant
        );
        assert_eq!(turns[3].messages.len(), 2);
        assert_eq!(
            turns[3].messages[0].message.tool_name.as_deref(),
            Some("Bash")
        );
    }

    fn activity_message(index: usize, kind: MessageType, name: &str, id: &str) -> IndexedMessage {
        let mut item = tool_message(index, kind, name, id);
        std::sync::Arc::make_mut(&mut item.message).content = None;
        item
    }

    #[test]
    fn attachment_only_messages_stay_visible_and_break_tool_groups() {
        for provider in AppType::ALL {
            let mut attachment = SessionMessage::text(MessageType::Assistant, "", "");
            attachment.attachments.push(yes_core::SessionAttachment {
                name: "diagram.png".into(),
                embedded_fallback: None,
                mime_type: Some("image/png".into()),
                source: yes_core::AttachmentSource::LocalPath("/tmp/diagram.png".into()),
            });
            let messages = vec![
                activity_message(0, MessageType::ToolUse, "Read", "a")
                    .message
                    .as_ref()
                    .clone(),
                attachment.clone(),
                activity_message(2, MessageType::ToolUse, "Read", "b")
                    .message
                    .as_ref()
                    .clone(),
            ];
            let turns = super::display_turns(&messages, provider);
            assert!(
                turns
                    .iter()
                    .any(|turn| turn.messages.iter().any(|item| item.index == 1))
            );
            let items = messages
                .into_iter()
                .enumerate()
                .map(|(index, message)| IndexedMessage::plain(index, message.into()))
                .collect::<Vec<_>>();
            assert!(super::activity_keys(&items, false).is_empty());
            attachment.message_type = MessageType::User;
            assert!(crate::app::is_navigable_user_message(&attachment));
        }
    }

    #[test]
    fn tool_activity_preserves_provider_pairing_and_message_locations() {
        for provider in AppType::ALL {
            let mut messages = vec![
                activity_message(0, MessageType::ToolUse, "Read", "a")
                    .message
                    .as_ref()
                    .clone(),
            ];
            if provider != AppType::OpenCode {
                messages.push(
                    activity_message(1, MessageType::ToolResult, "Read", "a")
                        .message
                        .as_ref()
                        .clone(),
                );
            } else {
                messages[0].tool_output = Some(yes_core::model::ToolOutput {
                    output: Some("embedded result".into()),
                    preview: None,
                    truncated: false,
                    extra: Default::default(),
                });
            }
            messages.push(SessionMessage::text(MessageType::Assistant, "", ""));
            let second = messages.len();
            messages.push(
                activity_message(second, MessageType::ToolUse, "Read", "b")
                    .message
                    .as_ref()
                    .clone(),
            );
            let mut result = activity_message(second + 1, MessageType::ToolResult, "Read", "b")
                .message
                .as_ref()
                .clone();
            result.content = Some("CodeBuddy output preview".into());
            result.metadata.insert("subtype".into(), json!("error"));
            if provider == AppType::OpenCode {
                messages[second].metadata = result.metadata;
            } else {
                messages.push(result);
            }
            let turns = super::display_turns(&messages, provider);
            assert_eq!(turns.len(), 1, "{provider:?}");
            let pairs = pair_tool_messages(&turns[0].messages);
            assert_eq!(pairs.len(), 2);
            assert!(!super::tool_failed(&pairs[0]));
            assert!(super::tool_failed(&pairs[1]));
            for (index, message) in messages
                .iter()
                .enumerate()
                .filter(|(_, message)| message.message_type != MessageType::Assistant)
            {
                assert_eq!(super::turn_index_for_message(&messages, index, provider), 0);
                assert_eq!(
                    super::tool_activity_key_for_message(&messages, index, provider, false),
                    Some(usize::MAX)
                );
                assert!(matches!(message.call_id.as_deref(), Some("a" | "b")));
            }
        }
    }

    #[test]
    fn tool_activity_respects_prose_thinking_and_subagent_boundaries() {
        for provider in AppType::ALL {
            let calls = || {
                vec![
                    activity_message(0, MessageType::ToolUse, "Read", "a")
                        .message
                        .as_ref()
                        .clone(),
                    activity_message(1, MessageType::ToolUse, "Read", "b")
                        .message
                        .as_ref()
                        .clone(),
                ]
            };
            for boundary in [
                MessageType::User,
                MessageType::Assistant,
                MessageType::System,
            ] {
                let mut messages = calls();
                messages.insert(1, SessionMessage::text(boundary, "", "visible text"));
                assert!(
                    super::tool_activity_key_for_message(&messages, 0, provider, false).is_none()
                );
                messages.insert(0, SessionMessage::text(MessageType::User, "", "question"));
                assert!(
                    super::tool_activity_key_for_message(&messages, 1, provider, false).is_none()
                );
            }
            let mut messages = calls();
            let mut thinking = SessionMessage::text(MessageType::Assistant, "", "");
            thinking.reasoning_content = Some("reasoning".into());
            messages.insert(1, thinking);
            assert_eq!(
                super::tool_activity_key_for_message(&messages, 0, provider, false),
                Some(usize::MAX)
            );
            assert!(super::tool_activity_key_for_message(&messages, 0, provider, true).is_none());
            let mut messages = calls();
            messages[0].content = Some("OpenCode inline prose".into());
            assert!(super::tool_activity_key_for_message(&messages, 0, provider, false).is_none());
            let mut messages = calls();
            messages[0].tool_name = Some("Task".into());
            messages[0].sub_agent_session_id = Some("child".into());
            assert!(super::is_subagent_message(&messages[0]));
            assert!(super::tool_activity_key_for_message(&messages, 0, provider, false).is_none());
        }
    }

    #[test]
    fn parallel_same_name_tools_pair_results_by_call_id() {
        let messages = vec![
            tool_message(0, MessageType::ToolUse, "Bash", "bash-a")
                .message
                .as_ref()
                .clone(),
            tool_message(1, MessageType::ToolUse, "Bash", "bash-b")
                .message
                .as_ref()
                .clone(),
            tool_message(2, MessageType::ToolResult, "Bash", "bash-a")
                .message
                .as_ref()
                .clone(),
            tool_message(3, MessageType::ToolResult, "Bash", "bash-b")
                .message
                .as_ref()
                .clone(),
        ];

        let turns = build_turns(&messages, AppType::CodeBuddy);
        assert_eq!(turns.len(), 2);
        for (turn, call_id) in turns.iter().zip(["bash-a", "bash-b"]) {
            assert_eq!(turn.messages.len(), 2);
            assert!(
                turn.messages
                    .iter()
                    .all(|message| message.message.call_id.as_deref() == Some(call_id))
            );
        }
    }

    #[test]
    fn unmatched_explicit_ids_remain_orphans_but_missing_ids_can_pair() {
        for result_name in ["Read", "Bash"] {
            let items = vec![
                tool_message(0, MessageType::ToolUse, "Read", "a"),
                tool_message(1, MessageType::ToolResult, result_name, "b"),
            ];
            let pairs = pair_tool_messages(&items);
            assert_eq!(pairs.len(), 2);
            assert!(pairs[0].tool_result.is_none());
            assert!(pairs[1].tool_use.is_none());
            let messages = items
                .into_iter()
                .map(|item| item.message.as_ref().clone())
                .collect::<Vec<_>>();
            let turns = build_turns(&messages, AppType::Claude);
            assert_eq!(turns.len(), 2);
        }
        for missing_use in [false, true] {
            let mut items = vec![
                tool_message(0, MessageType::ToolUse, "Read", "a"),
                tool_message(1, MessageType::ToolResult, "Read", "b"),
            ];
            std::sync::Arc::make_mut(&mut items[usize::from(!missing_use)].message).call_id = None;
            assert_eq!(pair_tool_messages(&items).len(), 1);
            let messages = items
                .into_iter()
                .map(|item| item.message.as_ref().clone())
                .collect::<Vec<_>>();
            assert_eq!(build_turns(&messages, AppType::Claude).len(), 1);
        }
    }

    use super::{ConversationOptions, render_user};
    use crate::app::YesSessions;
    use gpui_kit::{
        AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render, Styled as _,
        TestAppContext, VisualTestContext, Window, div, px, size,
    };
    use std::sync::Arc;
    use yes_core::Language;

    struct UserContextTestView {
        owner: Entity<YesSessions>,
        language: Language,
    }

    impl Render for UserContextTestView {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let mut message = SessionMessage::text(
                MessageType::User,
                "",
                "Please inspect <widget> as user code.",
            );
            message.metadata.insert(
                "user_context".into(),
                serde_json::json!("<user_info>\nShell: Zsh\n</user_info>"),
            );
            message.metadata.insert("original_user_content".into(), serde_json::json!("<user_info>\nShell: Zsh\n</user_info>\n<user_query>Please inspect <widget> as user code.</user_query>"));
            let options = ConversationOptions {
                language: self.language,
                provider: AppType::CodeBuddyCn,
                is_subagent: false,
                show_thinking: false,
                chat_bubbles: false,
                collapse_tool_blocks: true,
                content_max_width: None,
            };
            div().w_full().child(render_user(
                0,
                self.owner.downgrade(),
                &IndexedMessage::plain(0, Arc::new(message)),
                options,
                &Default::default(),
                cx,
            ))
        }
    }

    #[gpui_kit::test]
    fn user_context_is_collapsed_and_original_copy_is_explicit(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        for language in [Language::Zh, Language::En] {
            let window = cx.open_window(size(px(440.), px(1000.)), |window, cx| {
                let owner = cx.new(|cx| YesSessions::new(window, cx));
                let view = cx.new(|cx| {
                    cx.observe(&owner, |_, _, cx| cx.notify()).detach();
                    UserContextTestView { owner, language }
                });
                gpui_kit::component::Root::new(view, window, cx)
            });
            let mut visual = VisualTestContext::from_window(*window, cx);
            assert!(visual.debug_bounds("user-context-body-0").is_none());
            assert!(visual.debug_bounds("user-original-body-0").is_none());
            let bubble = visual.debug_bounds("conversation-bubble-0").unwrap();
            visual.simulate_mouse_move(bubble.center(), None, Default::default());
            let copy = visual.debug_bounds("copy-message-0").unwrap();
            visual.simulate_click(copy.center(), Default::default());
            assert_eq!(
                cx.update(|cx| cx.read_from_clipboard().unwrap().text().unwrap()),
                "Please inspect <widget> as user code."
            );
            let toggle = visual.debug_bounds("user-context-toggle-0").unwrap();
            visual.simulate_click(toggle.center(), Default::default());
            visual.run_until_parked();
            let body = visual.debug_bounds("user-context-body-0").unwrap();
            assert!(body.right() <= px(440.));
            assert!(visual.debug_bounds("user-original-body-0").is_none());
            assert!(visual.debug_bounds("user-original-toggle-0").is_none());
            let copy = visual.debug_bounds("copy-user-original-0").unwrap();
            assert!(copy.right() <= px(440.));
            visual.simulate_click(copy.center(), Default::default());
            assert_eq!(
                cx.update(|cx| cx.read_from_clipboard().unwrap().text().unwrap()),
                "<user_info>\nShell: Zsh\n</user_info>\n<user_query>Please inspect <widget> as user code.</user_query>"
            );
            let toggle = visual.debug_bounds("user-context-toggle-0").unwrap();
            visual.simulate_click(toggle.center(), Default::default());
            visual.run_until_parked();
            assert!(visual.debug_bounds("user-context-body-0").is_none());
            assert!(visual.debug_bounds("user-original-body-0").is_none());
        }
    }

    struct ContextScrollTestView {
        outer_scroll: gpui_kit::ScrollHandle,
        text: Entity<gpui_kit::component::text::TextViewState>,
    }
    impl Render for ContextScrollTestView {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            use gpui_kit::{InteractiveElement as _, StatefulInteractiveElement as _};
            div()
                .id("context-outer-scroll")
                .h(px(400.))
                .overflow_y_scroll()
                .track_scroll(&self.outer_scroll)
                .child(super::user_context_payload(
                    0,
                    gpui_kit::component::text::TextView::new(&self.text),
                    cx,
                ))
                .child(div().h(px(1000.)))
        }
    }

    #[gpui_kit::test]
    fn user_context_scrolls_to_end_and_back(cx: &mut TestAppContext) {
        use gpui_kit::component::text::TextViewState;
        use gpui_kit::{ScrollDelta, ScrollEvent, TouchPhase, point};
        cx.update(gpui_kit::init);
        let mut text = None;
        let outer_scroll = gpui_kit::ScrollHandle::new();
        let window = cx.open_window(size(px(440.), px(500.)), |_, cx| {
            let source = super::xml_file_markdown(
                &(0..300)
                    .map(|i| format!("Context line {i}\n"))
                    .collect::<String>(),
            );
            let state = cx.new(|cx| TextViewState::markdown(&source, cx));
            text = Some(state.clone());
            ContextScrollTestView {
                text: state,
                outer_scroll: outer_scroll.clone(),
            }
        });
        let text = text.unwrap();
        let mut visual = VisualTestContext::from_window(*window, cx);
        visual.run_until_parked();
        let bounds = visual.debug_bounds("user-context-body-0").unwrap();
        assert_eq!(bounds.size.height, px(280.));
        let offset = |cx: &TestAppContext| {
            text.read_with(cx, |state, _| {
                let offset = state.list_state().logical_scroll_top();
                (offset.item_ix, offset.offset_in_item)
            })
        };
        let initial = offset(cx);
        let scroll = |visual: &mut VisualTestContext, delta| {
            visual.simulate_event(ScrollEvent {
                position: bounds.center(),
                delta: ScrollDelta::Pixels(point(px(0.), px(delta))),
                modifiers: Default::default(),
                touch_phase: TouchPhase::Moved,
                source: Default::default(),
            });
            visual.run_until_parked();
        };
        scroll(&mut visual, -100_000.);
        let end = offset(cx);
        assert_eq!(
            outer_scroll.offset().y,
            px(0.),
            "inner scrolling must not move the conversation"
        );
        assert_ne!(end, initial, "wheel must move the inner text viewport");
        scroll(&mut visual, -100_000.);
        assert_eq!(offset(cx), end, "a second large scroll stays at the end");
        scroll(&mut visual, 100_000.);
        assert_eq!(offset(cx), initial, "wheel can return to the first line");
        assert_eq!(visual.debug_bounds("user-context-body-0").unwrap(), bounds);
    }

    struct CopyMessageTestView {
        owner: gpui_kit::Entity<crate::app::YesSessions>,
        is_subagent: bool,
    }

    impl gpui_kit::Render for CopyMessageTestView {
        fn render(
            &mut self,
            _: &mut gpui_kit::Window,
            cx: &mut gpui_kit::Context<Self>,
        ) -> impl gpui_kit::IntoElement {
            use gpui_kit::{ParentElement as _, Styled as _};
            let options = super::ConversationOptions {
                language: yes_core::Language::En,
                provider: AppType::Claude,
                is_subagent: self.is_subagent,
                show_thinking: false,
                chat_bubbles: true,
                collapse_tool_blocks: true,
                content_max_width: None,
            };
            let user = super::IndexedMessage::plain(
                0,
                yes_core::SessionMessage::text(MessageType::User, "", "Only this question").into(),
            );
            let assistant = super::IndexedMessage::new(
                1,
                yes_core::SessionMessage::text(
                    MessageType::Assistant,
                    "",
                    "**Answer**\n```rust\nlet x = 1;\n```",
                )
                .into(),
            );
            let mut items = vec![assistant];
            for i in 0..3 {
                let mut call = tool_message(
                    2 + i * 2,
                    MessageType::ToolUse,
                    "Bash",
                    &format!("call-{i}"),
                );
                std::sync::Arc::make_mut(&mut call.message).content = None;
                std::sync::Arc::make_mut(&mut call.message).tool_input =
                    Some(serde_json::Map::from_iter([(
                        "command".into(),
                        serde_json::json!(format!("command {i}")),
                    )]));
                let mut result = tool_message(
                    3 + i * 2,
                    MessageType::ToolResult,
                    "Bash",
                    &format!("call-{i}"),
                );
                std::sync::Arc::make_mut(&mut result.message).content = Some(format!("Result {i}"));
                items.extend([call, result]);
            }
            gpui_kit::div()
                .flex()
                .flex_col()
                .gap(gpui_kit::px(super::MESSAGE_ACTION_GAP))
                .w_full()
                .child(super::render_user(
                    0,
                    self.owner.downgrade(),
                    &user,
                    options,
                    &Default::default(),
                    cx,
                ))
                .child(super::render_assistant_group(
                    0,
                    items,
                    options,
                    &Default::default(),
                    &Default::default(),
                    self.owner.downgrade(),
                    cx,
                ))
        }
    }

    #[gpui_kit::test]
    fn copies_only_clicked_message_in_main_and_subagent_details(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{AppContext as _, px, size};
        cx.update(gpui_kit::init);
        for is_subagent in [false, true] {
            let window = cx.open_window(size(px(440.), px(1200.)), |window, cx| {
                let owner = cx.new(|cx| crate::app::YesSessions::new(window, cx));
                let view = cx.new(|_| CopyMessageTestView { owner, is_subagent });
                gpui_kit::component::Root::new(view, window, cx)
            });
            let mut visual = gpui_kit::VisualTestContext::from_window(*window, cx);
            let mut expected_reply = "**Answer**\n```rust\nlet x = 1;\n```".to_owned();
            for i in 0..3 {
                expected_reply.push_str(&format!(
                    "\n\n{{\n  \"command\": \"command {i}\"\n}}\n\nResult {i}"
                ));
            }
            visual.simulate_mouse_move(
                gpui_kit::point(px(430.), px(1190.)),
                None,
                Default::default(),
            );
            assert!(visual.debug_bounds("copy-message-0").is_none());
            assert!(visual.debug_bounds("copy-message-1").is_none());
            assert!(visual.debug_bounds("copy-tool-2").is_none());
            let reply_before_hover = visual.debug_bounds("assistant-reply-0").unwrap();
            assert!(visual.debug_bounds("copy-message-2").is_none());
            assert!(visual.debug_bounds("copy-message-3").is_none());
            let user_body = visual.debug_bounds("conversation-bubble-0").unwrap();
            visual.simulate_mouse_move(user_body.center(), None, Default::default());
            let user_copy = visual.debug_bounds("copy-message-0").unwrap();
            assert!(user_copy.bottom() <= user_body.top());
            assert_eq!(user_copy.right(), user_body.right());
            assert!(user_copy.bottom() <= reply_before_hover.top());
            for (index, parent, expected) in [
                (
                    "copy-message-0",
                    "conversation-bubble-0",
                    "Only this question",
                )
                    .into(),
                (
                    "copy-message-1",
                    "assistant-reply-0",
                    expected_reply.as_str(),
                ),
                (
                    "copy-tool-2",
                    "tool-card-2",
                    "{\n  \"command\": \"command 0\"\n}\n\nResult 0",
                ),
            ] {
                let parent_bounds = visual.debug_bounds(parent).unwrap();
                visual.simulate_mouse_move(parent_bounds.center(), None, Default::default());
                visual.run_until_parked();
                let bounds = visual
                    .debug_bounds(index)
                    .unwrap_or_else(|| panic!("missing hovered {index}"));
                assert!(bounds.right() <= px(440.));
                visual.simulate_click(bounds.center(), Default::default());
                assert_eq!(
                    cx.update(|cx| cx.read_from_clipboard().unwrap().text().unwrap()),
                    expected
                );
                assert_eq!(
                    reply_before_hover,
                    visual.debug_bounds("assistant-reply-0").unwrap()
                );
            }
            visual.simulate_mouse_move(user_body.center(), None, Default::default());
            assert!(visual.debug_bounds("copy-tool-2").is_none());
            assert!(visual.debug_bounds("copy-message-1").is_none());
            // Copy from the body, without moving back to the header button.
            let section = visual.debug_bounds("assistant-section-1").unwrap();
            visual.simulate_mouse_move(section.center(), None, Default::default());
            cx.update(|cx| {
                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("sentinel".into()))
            });
            visual.simulate_mouse_down(
                section.center(),
                gpui_kit::MouseButton::Right,
                Default::default(),
            );
            visual.run_until_parked();
            visual.update(|window, cx| {
                let _ = window.draw(cx);
            });
            visual.simulate_keystrokes("down enter");
            visual.run_until_parked();
            assert_eq!(
                cx.update(|cx| cx.read_from_clipboard().unwrap().text().unwrap()),
                expected_reply
            );
        }
    }

    #[test]
    fn message_copy_preserves_long_text_and_respects_hidden_thinking() {
        let text = "你好\n```rust\nlet x = 1;\n```\n".repeat(10_000);
        let mut message = yes_core::SessionMessage::text(MessageType::Assistant, "", &text);
        message.reasoning_content = Some("Reasoning".into());
        assert_eq!(super::message_copy_text(&message, false), text);
        assert_eq!(
            super::message_copy_text(&message, true),
            format!("Reasoning\n\n{text}")
        );
    }

    struct AssistantOrderTestView {
        owner: gpui_kit::Entity<crate::app::YesSessions>,
    }

    impl gpui_kit::Render for AssistantOrderTestView {
        fn render(
            &mut self,
            _: &mut gpui_kit::Window,
            cx: &mut gpui_kit::Context<Self>,
        ) -> impl gpui_kit::IntoElement {
            let mut intro = tool_message(0, MessageType::Assistant, "", "");
            std::sync::Arc::make_mut(&mut intro.message).content =
                Some("First explain the plan".into());
            let mut conclusion = tool_message(3, MessageType::Assistant, "", "");
            std::sync::Arc::make_mut(&mut conclusion.message).content =
                Some("Then explain the result".into());
            super::render_assistant_group(
                0,
                vec![
                    intro,
                    tool_message(1, MessageType::ToolUse, "Read", "read"),
                    tool_message(2, MessageType::ToolResult, "Read", "read"),
                    conclusion,
                ],
                super::ConversationOptions {
                    language: yes_core::Language::En,
                    provider: AppType::Claude,
                    is_subagent: false,
                    show_thinking: false,
                    chat_bubbles: false,
                    collapse_tool_blocks: true,
                    content_max_width: None,
                },
                &Default::default(),
                &Default::default(),
                self.owner.downgrade(),
                cx,
            )
        }
    }

    #[gpui_kit::test]
    fn claude_renders_text_before_and_after_its_tool(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{AppContext as _, px, size};
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(800.), px(600.)), |window, cx| {
            let owner = cx.new(|cx| crate::app::YesSessions::new(window, cx));
            AssistantOrderTestView { owner }
        });
        let mut visual = gpui_kit::VisualTestContext::from_window(*window, cx);
        let intro = visual.debug_bounds("assistant-section-0").unwrap();
        let tool = visual.debug_bounds("assistant-section-1").unwrap();
        let conclusion = visual.debug_bounds("assistant-section-3").unwrap();
        assert!(intro.bottom() <= tool.top());
        assert!(tool.bottom() <= conclusion.top());
        assert!(visual.debug_bounds("assistant-section-2").is_none());
    }

    struct SubagentSummaryTestView {
        owner: gpui_kit::Entity<crate::app::YesSessions>,
        language: yes_core::Language,
    }

    impl gpui_kit::Render for SubagentSummaryTestView {
        fn render(
            &mut self,
            _: &mut gpui_kit::Window,
            cx: &mut gpui_kit::Context<Self>,
        ) -> impl gpui_kit::IntoElement {
            use gpui_kit::base::StyledExt as _;
            use gpui_kit::{ParentElement as _, Styled as _};
            let mut call = tool_message(0, MessageType::ToolUse, "Task", "task");
            std::sync::Arc::make_mut(&mut call.message).sub_agent_session_id = Some("child".into());
            std::sync::Arc::make_mut(&mut call.message).tool_input = Some(
                serde_json::Map::from_iter([(
                    "description".into(),
                    serde_json::json!(
                        "检查客户端与服务端的会话渲染实现 including_a_very_long_unbroken_identifier_that_should_not_cover_the_navigation_button"
                    ),
                )]),
            );
            gpui_kit::div().size_full().v_flex().child(
                super::render_subagent(
                    0,
                    Some(&call),
                    None,
                    super::ConversationOptions {
                        language: self.language,
                        provider: AppType::Claude,
                        is_subagent: false,
                        show_thinking: false,
                        chat_bubbles: false,
                        collapse_tool_blocks: true,
                        content_max_width: None,
                    },
                    "",
                    &Default::default(),
                    self.owner.downgrade(),
                    cx,
                )
                .unwrap(),
            )
        }
    }

    #[gpui_kit::test]
    fn subagent_summary_keeps_navigation_visible_in_narrow_panels(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::{AppContext as _, px, size};
        cx.update(gpui_kit::init);
        for language in [yes_core::Language::Zh, yes_core::Language::En] {
            for width in [360., 900.] {
                let window = cx.open_window(size(px(width), px(300.)), |window, cx| {
                    let owner = cx.new(|cx| crate::app::YesSessions::new(window, cx));
                    SubagentSummaryTestView { owner, language }
                });
                let mut visual = gpui_kit::VisualTestContext::from_window(*window, cx);
                let summary = visual.debug_bounds("subagent-summary").unwrap();
                let action = visual.debug_bounds("subagent-open-action").unwrap();
                assert!(summary.size.height < px(150.));
                assert!(action.left() >= summary.left());
                assert!(action.right() <= summary.right());
                assert!(action.bottom() <= summary.bottom());
            }
        }
    }

    #[test]
    fn compact_message_time_uses_the_local_timezone() {
        let timestamp = "2026-09-03T13:35:00Z";
        let expected = chrono::DateTime::parse_from_rfc3339(timestamp)
            .unwrap()
            .with_timezone(&chrono::Local)
            .format("%H:%M")
            .to_string();

        assert_eq!(display_time(timestamp), expected);

        let expected_datetime = chrono::DateTime::parse_from_rfc3339(timestamp)
            .unwrap()
            .with_timezone(&chrono::Local)
            .format("%Y/%m/%d %H:%M")
            .to_string();
        assert_eq!(display_datetime(timestamp), expected_datetime);
        assert_eq!(
            display_datetime("2026-09-03T21:35:00+08:00"),
            expected_datetime
        );
    }

    #[test]
    fn header_times_include_seconds_and_keep_tool_times_compact() {
        let timestamp = "2026-09-03T13:35:42Z";
        let local = chrono::DateTime::parse_from_rfc3339(timestamp)
            .unwrap()
            .with_timezone(&chrono::Local);
        assert_eq!(
            super::display_tool_time(timestamp),
            local.format("%H:%M:%S").to_string()
        );
        assert_eq!(
            super::display_message_datetime(timestamp),
            local.format("%Y/%m/%d %H:%M:%S").to_string()
        );
    }

    #[test]
    fn preserves_orphan_tool_results() {
        let pairs = pair_tool_messages(&[tool_message(
            4,
            MessageType::ToolResult,
            "Unknown",
            "missing",
        )]);

        assert_eq!(pairs.len(), 1);
        assert!(pairs[0].tool_use.is_none());
        assert_eq!(
            pairs[0].tool_result.as_ref().map(|item| item.index),
            Some(4)
        );
    }

    #[test]
    fn classifies_tool_types_with_legacy_priority() {
        let cases = [
            ("mcp:filesystem", ToolType::Mcp),
            ("Skill", ToolType::Mcp),
            ("spawn_agent", ToolType::Subagent),
            ("EnterPlanMode", ToolType::Plan),
            ("apply_patch", ToolType::Filesystem),
            ("read_file", ToolType::Filesystem),
            ("web_search", ToolType::Search),
            ("exec_command", ToolType::Code),
            ("custom", ToolType::Generic),
        ];

        for (name, expected) in cases {
            assert_eq!(tool_type(name), expected, "unexpected type for {name}");
        }
    }

    #[test]
    fn tool_icons_distinguish_operations_and_namespaced_tools() {
        use super::tool_icon;
        use gpui_kit::component::{IconName, IconNamed};

        for (name, expected) in [
            ("Read", IconName::BookOpen),
            ("Edit", IconName::Replace),
            ("Write", IconName::File),
            ("Glob", IconName::Folder),
            ("Grep", IconName::Search),
            ("Exec", IconName::SquareTerminal),
            ("WebFetch", IconName::Globe),
            ("Task", IconName::Bot),
            ("AskUserQuestion", IconName::Info),
            ("mcp:filesystem:read_file", IconName::BookOpen),
            ("mcp__filesystem__edit_file", IconName::Replace),
            ("custom", IconName::Settings2),
        ] {
            assert_eq!(
                tool_icon(name).path(),
                expected.path(),
                "unexpected icon for {name}"
            );
        }
    }

    #[test]
    fn response_ids_group_text_and_tools_without_merging_other_responses() {
        let mut text =
            SessionMessage::text(MessageType::Assistant, "", "I'll look at the file first.");
        text.metadata.insert("response_id".into(), json!("first"));
        let mut read = SessionMessage::text(MessageType::ToolUse, "", "");
        read.tool_name = Some("Read".into());
        read.call_id = Some("read-call".into());
        read.metadata.insert("response_id".into(), json!("first"));
        let mut grep = SessionMessage::text(MessageType::ToolUse, "", "");
        grep.tool_name = Some("Grep".into());
        grep.metadata.insert("response_id".into(), json!("second"));
        let mut result = SessionMessage::text(MessageType::ToolResult, "", "file contents");
        result.tool_name = Some("Read".into());
        result.call_id = Some("read-call".into());
        let turns = super::display_turns(&[text, read, grep, result], AppType::CodeBuddy);
        assert_eq!(turns.len(), 2);
        assert_eq!(
            turns[0]
                .messages
                .iter()
                .map(|item| item.index)
                .collect::<Vec<_>>(),
            vec![0, 1, 3]
        );
        assert_eq!(turns[1].messages[0].index, 2);
    }

    #[test]
    fn consecutive_tool_responses_merge_without_absorbing_text_response() {
        let mut text = SessionMessage::text(MessageType::Assistant, "", "Checking the file.");
        text.metadata.insert("response_id".into(), json!("first"));
        let mut messages = vec![text];
        for (index, response) in ["first", "second", "third"].into_iter().enumerate() {
            let mut call = SessionMessage::text(MessageType::ToolUse, "", "");
            call.tool_name = Some("Read".into());
            call.call_id = Some(format!("call-{index}"));
            call.metadata.insert("response_id".into(), json!(response));
            call.usage = Some(yes_core::model::TokenUsage {
                input_tokens: Some(100),
                output_tokens: Some(10),
                ..Default::default()
            });
            messages.push(call);
        }
        let turns = super::display_turns(&messages, AppType::CodeBuddy);
        assert_eq!(turns.len(), 2);
        assert_eq!(
            turns[0]
                .messages
                .iter()
                .map(|item| item.index)
                .collect::<Vec<_>>(),
            vec![0, 1]
        );
        assert_eq!(
            turns[1]
                .messages
                .iter()
                .map(|item| item.index)
                .collect::<Vec<_>>(),
            vec![2, 3]
        );
        let usage = yes_core::model::TokenUsage::aggregate(
            turns[1]
                .messages
                .iter()
                .filter_map(|item| item.message.usage.as_ref()),
        )
        .unwrap();
        assert_eq!(usage.input_tokens, Some(200));
        assert_eq!(usage.output_tokens, Some(20));
        assert_eq!(super::activity_keys(&turns[1].messages, false).len(), 2);
    }

    #[test]
    fn tools_in_one_response_keep_the_activity_fold() {
        let messages = (0..4)
            .map(|index| {
                let mut message = SessionMessage::text(MessageType::ToolUse, "", "");
                message.tool_name = Some("Read".into());
                message.call_id = Some(format!("call-{index}"));
                message
                    .metadata
                    .insert("response_id".into(), json!("response"));
                message
            })
            .collect::<Vec<_>>();
        let turns = super::display_turns(&messages, AppType::CodeBuddy);
        assert_eq!(turns.len(), 1);
        let keys = super::activity_keys(&turns[0].messages, false);
        assert_eq!(keys.len(), 4);
        assert!(keys.values().all(|key| *key == keys[&0]));
    }

    #[test]
    fn linked_tool_calls_stay_outside_the_activity_fold() {
        let mut messages = (0..5)
            .map(|index| {
                let mut message = SessionMessage::text(MessageType::ToolUse, "", "");
                message.tool_name = Some("Shell".into());
                message.call_id = Some(format!("call-{index}"));
                message
                    .metadata
                    .insert("response_id".into(), json!("response"));
                message
            })
            .collect::<Vec<_>>();
        messages[2].linked_session = Some(yes_core::LinkedSession {
            app_type: AppType::OpenCode,
            session_id: "linked".into(),
            title: "Linked Pi session".into(),
            message_count: Some(2),
        });
        let turns = super::display_turns(&messages, AppType::OpenCode);
        assert_eq!(turns.len(), 1);
        let keys = super::activity_keys(&turns[0].messages, false);
        assert!(!keys.contains_key(&2));
        assert!(keys.contains_key(&0));
        assert_eq!(keys.get(&0), keys.get(&1));
        assert_eq!(keys.get(&3), keys.get(&4));
        assert_ne!(keys.get(&0), keys.get(&3));
    }

    #[test]
    fn formats_legacy_tool_display_names() {
        assert_eq!(tool_display_name("read"), "Read File");
        assert_eq!(tool_display_name("exec_command"), "Execute Command");
        assert_eq!(tool_display_name("EnterPlanMode"), "Enter Plan Mode");
        assert_eq!(tool_display_name("mcp:browser"), "MCP browser");
        assert_eq!(tool_display_name("custom_tool"), "Custom_tool");
    }

    #[test]
    fn derives_legacy_tool_summaries() {
        let read = json!({ "file_path": "/Users/example/src/main.rs" });
        assert_eq!(
            tool_summary("read", read.as_object()),
            Some("main.rs".into())
        );

        let grep = json!({ "pattern": "ToolCall", "path": "/repo/src" });
        assert_eq!(
            tool_summary("grep", grep.as_object()),
            Some("\"ToolCall\" in src".into())
        );

        let command = "x".repeat(51);
        let bash = json!({ "command": command });
        assert_eq!(
            tool_summary("bash", bash.as_object()),
            Some(format!("{}...", "x".repeat(50)))
        );

        let multiline = json!({ "command": "python3 -c '\nimport zipfile\nprint(1)\n'" });
        assert_eq!(
            tool_summary("bash", multiline.as_object()),
            Some("python3 -c ' import zipfile print(1) '".into())
        );

        let glob = json!({ "glob": "**/*.rs" });
        assert_eq!(
            tool_summary("glob", glob.as_object()),
            Some("**/*.rs".into())
        );
    }

    #[test]
    fn renders_tool_input_as_key_value_rows() {
        let input = json!({
            "enabled": true,
            "options": { "depth": 2 },
            "path": "/tmp/example.rs",
            "value": null
        });
        let rows = tool_input_rows(input.as_object(), false);

        assert!(rows.contains(&("enabled".into(), "true".into())));
        assert!(rows.contains(&("options".into(), "{\"depth\":2}".into())));
        assert!(rows.contains(&("path".into(), "/tmp/example.rs".into())));
        assert!(rows.contains(&("value".into(), "null".into())));
    }

    #[test]
    fn assistant_json_responses_are_formatted_with_size_guard() {
        let compact = r#"{"status":"complete","sources":[{"title":"a"}]}"#;
        let assistant_json = SessionMessage::text(MessageType::Assistant, "", compact);
        let formatted = super::format_json_response(&assistant_json).unwrap();
        assert!(formatted.contains("{\n  \"status\": \"complete\""));
        assert!(!crate::large_message::needs_virtual_text(&formatted));

        let user_json = SessionMessage::text(MessageType::User, "", compact);
        assert!(super::format_json_response(&user_json).is_none());

        let prose = SessionMessage::text(MessageType::Assistant, "", "Here is {\"a\":1}");
        assert!(super::format_json_response(&prose).is_none());

        let oversized = format!(r#"{{"blob":"{}"}}"#, "a".repeat(512 * 1024));
        let oversized_msg = SessionMessage::text(MessageType::Assistant, "", oversized);
        assert!(super::format_json_response(&oversized_msg).is_none());
        assert!(crate::large_message::needs_virtual_text(
            oversized_msg.content.as_deref().unwrap()
        ));

        let fenced = super::fenced_json("{\n  \"code\": \"```md\"\n}");
        assert!(fenced.starts_with("````json\n"));
        assert!(fenced.ends_with("\n````"));
    }

    #[gpui_kit::test]
    fn large_json_response_uses_bounded_virtual_view(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let items = (0..150)
            .map(|index| json!({ "id": index, "url": format!("https://example.com/{index}") }))
            .collect::<Vec<_>>();
        let payload =
            serde_json::to_string(&json!({ "status": "partial", "sources": items })).unwrap();
        let message = SessionMessage::text(MessageType::Assistant, "2026-12-02T12:00:00Z", payload);
        let item = super::IndexedMessage::new(0, Arc::new(message));
        assert!(
            item.formatted_json
                .as_deref()
                .is_some_and(super::needs_virtual_json)
        );

        struct JsonView {
            item: super::IndexedMessage,
        }
        impl Render for JsonView {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                div().w(px(720.)).child(super::message_content(
                    &self.item,
                    yes_core::Language::En,
                    &std::collections::HashMap::new(),
                    cx,
                ))
            }
        }

        let (view, visual) = cx.add_window_view(|_, _| JsonView { item });
        let bounds = visual.debug_bounds("large-message").unwrap();
        assert!(bounds.size.height < px(450.));
        drop(view);
    }

    #[test]
    fn classifies_system_messages_from_metadata() {
        use super::{SystemKind, system_kind, system_title_key};

        let mut message = SessionMessage::text(MessageType::System, "", "plain");
        assert_eq!(system_kind(&message), SystemKind::Generic);
        assert_eq!(system_title_key(system_kind(&message)), "message.system");

        for (subtype, expected, title) in [
            (
                "synthetic",
                SystemKind::InjectedContext,
                "message.systemInjectedContext",
            ),
            (
                "compaction",
                SystemKind::Compaction,
                "message.systemCompaction",
            ),
            ("command", SystemKind::Command, "message.systemCommand"),
            (
                "command_output",
                SystemKind::CommandOutput,
                "message.systemCommandOutput",
            ),
            ("unknown", SystemKind::Generic, "message.system"),
        ] {
            message.metadata.insert("subtype".into(), json!(subtype));
            assert_eq!(system_kind(&message), expected, "{subtype}");
            assert_eq!(system_title_key(expected), title);
        }

        message.metadata.insert("source".into(), json!("subagent"));
        assert_eq!(system_kind(&message), SystemKind::Subagent);
        assert_eq!(
            system_title_key(SystemKind::Subagent),
            "message.systemSubagentResult"
        );
        message.metadata.insert("source".into(), json!("shell"));
        assert_eq!(system_kind(&message), SystemKind::Shell);
        assert_eq!(
            system_title_key(SystemKind::Shell),
            "message.systemBackgroundShell"
        );
        message.metadata.remove("source");
        message.metadata.remove("subtype");
        message
            .metadata
            .insert("subtype".into(), json!("synthetic"));
        message.metadata.insert("source".into(), json!("goal"));
        assert_eq!(system_kind(&message), SystemKind::InjectedContext);
    }

    #[test]
    fn extracts_system_summaries_from_metadata_and_plain_lines() {
        use super::{SystemKind, system_summary};

        let mut subagent = SessionMessage::text(MessageType::System, "", "# 调研报告\n\nDetails");
        assert_eq!(
            system_summary(SystemKind::Subagent, &subagent).as_deref(),
            Some("调研报告")
        );
        subagent
            .metadata
            .insert("description".into(), json!("Inspect rendering"));
        assert_eq!(
            system_summary(SystemKind::Subagent, &subagent).as_deref(),
            Some("Inspect rendering")
        );

        let mut shell = SessionMessage::text(MessageType::System, "", "> line one\nline two");
        assert_eq!(
            system_summary(SystemKind::Shell, &shell).as_deref(),
            Some("line one")
        );
        shell
            .metadata
            .insert("command".into(), json!("cargo test --workspace"));
        assert_eq!(
            system_summary(SystemKind::Shell, &shell).as_deref(),
            Some("cargo test --workspace")
        );

        let compaction =
            SessionMessage::text(MessageType::System, "", "\n## Summary\n\n- item one");
        assert_eq!(
            system_summary(SystemKind::Compaction, &compaction).as_deref(),
            Some("Summary")
        );

        let injected =
            SessionMessage::text(MessageType::System, "", "\n  - first injected line\nsecond");
        assert_eq!(
            system_summary(SystemKind::InjectedContext, &injected).as_deref(),
            Some("first injected line")
        );

        let empty = SessionMessage::text(MessageType::System, "", "\n\n#\n");
        assert!(system_summary(SystemKind::Generic, &empty).is_none());
    }

    #[test]
    fn collapses_synthetic_compaction_and_long_system_messages() {
        use super::system_is_collapsible;

        let short = SessionMessage::text(MessageType::System, "", "short");
        assert!(!system_is_collapsible(&short));

        let mut synthetic = SessionMessage::text(MessageType::System, "", "short");
        synthetic
            .metadata
            .insert("subtype".into(), json!("synthetic"));
        assert!(system_is_collapsible(&synthetic));

        let mut compaction = SessionMessage::text(MessageType::System, "", "short");
        compaction
            .metadata
            .insert("subtype".into(), json!("compaction"));
        assert!(system_is_collapsible(&compaction));

        let two_lines = SessionMessage::text(MessageType::System, "", "one\ntwo");
        assert!(!system_is_collapsible(&two_lines));
        let three_lines = SessionMessage::text(MessageType::System, "", "one\ntwo\nthree");
        assert!(system_is_collapsible(&three_lines));

        let boundary = SessionMessage::text(MessageType::System, "", "x".repeat(160));
        assert!(!system_is_collapsible(&boundary));
        let too_long = SessionMessage::text(MessageType::System, "", "x".repeat(161));
        assert!(system_is_collapsible(&too_long));

        let mut with_attachment = SessionMessage::text(MessageType::System, "", "short");
        with_attachment
            .attachments
            .push(yes_core::SessionAttachment {
                name: "context.png".into(),
                embedded_fallback: None,
                mime_type: Some("image/png".into()),
                source: yes_core::AttachmentSource::RemoteUrl(
                    "https://example.com/context.png".into(),
                ),
            });
        assert!(system_is_collapsible(&with_attachment));
    }
}
