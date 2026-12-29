#[path = "agent_search.rs"]
mod agent_search;
use agent_search::{AgentSearch, AgentSearchLanding};
#[path = "session_search.rs"]
mod session_search;
use session_search::SessionSearch;
#[path = "tabs.rs"]
mod tabs;
use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};
use tabs::InactiveTabState;

use chrono::{Local, TimeZone as _};
use gpui_kit::base::{Button as BaseButton, Selectable as _, StyledExt};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Theme, ThemeMode, WindowExt as _,
    button::{Button, ButtonCustomVariant, ButtonVariants as _},
    h_resizable,
    menu::{DropdownMenu as _, PopupMenuItem},
    message_scroller::MessageScrollerState,
    notification::Notification,
    resizable_panel,
    tooltip::Tooltip,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use yes_core::mermaid::{ContentSegment, split_mermaid_blocks};
use yes_core::providers::{PiProvider, has_unlinked_pi_command};
use yes_core::{
    AppSettings, AppType, ChatLayout, ContentWidth, Language, LinkedSession, PreferredTerminal,
    ProviderRegistry, Session, SessionDetail, SessionProvider, SettingsStore, ThemePreference,
    terminal::{TerminalInfo, resume_session, terminal_info},
};

const OPEN_NEW_TAB_BUTTON_SIZE: Pixels = px(36.);
/// Base 320px sidebar minus the open-new-tab button.
const SIDEBAR_DEFAULT_WIDTH: Pixels = px(284.);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    General,
    Experience,
    Terminal,
    About,
}

#[derive(Clone)]
struct SidebarResize;

impl Render for SidebarResize {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionViewMode {
    Date,
    Directory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionDetailView {
    Conversation,
    Timeline,
}

#[derive(Clone, PartialEq, Eq)]
struct SourceFileSignature {
    path: PathBuf,
    length: u64,
    modified: Option<SystemTime>,
}

#[derive(Clone, PartialEq, Eq)]
struct DetailSourceSignature {
    descendants: Vec<(String, Option<SourceFileSignature>)>,
    primary: SourceFileSignature,
    sqlite_wal: Option<SourceFileSignature>,
    pi_sessions: Option<Vec<(PathBuf, Option<SystemTime>)>>,
}

fn source_file_signature(path: PathBuf) -> Option<SourceFileSignature> {
    let metadata = std::fs::metadata(&path).ok()?;
    Some(SourceFileSignature {
        path,
        length: metadata.len(),
        modified: metadata.modified().ok(),
    })
}

fn sidebar_session_title(session: &Session, title: String) -> String {
    let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
    if session.kind != yes_core::model::SessionKind::Subagent {
        return title;
    }
    session
        .agent_type
        .as_deref()
        .map(str::trim)
        .filter(|agent| !agent.is_empty())
        .map(|agent| format!("[{agent}] {title}"))
        .unwrap_or(title)
}

fn detail_source_signature(session: &Session) -> Option<DetailSourceSignature> {
    let primary = source_file_signature(session.file_path.clone())?;
    let sqlite_wal = matches!(session.app_type, AppType::OpenCode | AppType::Cursor).then(|| {
        let mut path = session.file_path.as_os_str().to_os_string();
        path.push("-wal");
        source_file_signature(PathBuf::from(path))
    });
    Some(DetailSourceSignature {
        descendants: Vec::new(),
        primary,
        sqlite_wal: sqlite_wal.flatten(),
        pi_sessions: None,
    })
}

fn with_linked_pi_signature(
    signature: Option<DetailSourceSignature>,
    app: AppType,
    detail: Option<&SessionDetail>,
) -> Option<DetailSourceSignature> {
    let mut signature = signature?;
    if matches!(app, AppType::Antigravity | AppType::OpenCode)
        && detail.is_some_and(|detail| has_unlinked_pi_command(&detail.messages))
    {
        signature.pi_sessions = PiProvider::default_sessions_dir_fingerprint();
    }
    Some(signature)
}

fn subtree_source_signature(
    session: &Session,
    sessions: &[Session],
) -> Option<DetailSourceSignature> {
    let mut signature = detail_source_signature(session)?;
    let mut children = HashMap::<&str, Vec<&Session>>::new();
    for child in sessions {
        if let Some(parent) = child.parent_session_id.as_deref() {
            children.entry(parent).or_default().push(child);
        }
    }
    let mut pending = vec![session];
    let mut visited = HashSet::from([session.id.as_str()]);
    while let Some(parent) = pending.pop() {
        for id in std::iter::once(parent.id.as_str()).chain(parent.uuid.as_deref()) {
            for child in children.get(id).into_iter().flatten() {
                if visited.insert(child.id.as_str()) {
                    signature.descendants.push((
                        child.id.clone(),
                        source_file_signature(child.file_path.clone()),
                    ));
                    pending.push(child);
                }
            }
        }
    }
    signature.descendants.sort_by(|a, b| a.0.cmp(&b.0));
    Some(signature)
}

fn ancestor_session_ids(sessions: &[Session], session_id: &str) -> Vec<String> {
    let parent_by_id = sessions
        .iter()
        .map(|session| (session.id.as_str(), session.parent_session_id.as_deref()))
        .collect::<HashMap<_, _>>();
    let mut ancestors = Vec::new();
    let mut visited = HashSet::new();
    let mut current = session_id;
    visited.insert(session_id.to_owned());

    while let Some(Some(parent_id)) = parent_by_id.get(current) {
        if !visited.insert((*parent_id).to_owned()) {
            break;
        }
        ancestors.push((*parent_id).to_owned());
        current = parent_id;
    }

    ancestors
}

fn directory_group_root(paths: &HashSet<String>) -> Option<PathBuf> {
    let mut parents = paths
        .iter()
        .filter_map(|path| std::path::Path::new(path).parent());
    let mut root = parents.next()?.to_path_buf();
    for parent in parents {
        while !parent.starts_with(&root) {
            if !root.pop() {
                return None;
            }
        }
    }
    Some(root)
}

fn directory_group_labels(path: &str, root: Option<&std::path::Path>) -> (String, Option<String>) {
    let path = std::path::Path::new(path);
    let directory = path
        .file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned();
    let parent = path.parent().and_then(|parent| {
        let parent = root
            .and_then(|root| parent.strip_prefix(root).ok())
            .unwrap_or(parent);
        let parts = parent
            .components()
            .filter_map(|part| match part {
                std::path::Component::Normal(name) => Some(name.to_string_lossy()),
                _ => None,
            })
            .collect::<Vec<_>>();
        if parts.is_empty() {
            None
        } else {
            // Closest ancestors carry more context than common workspace prefixes.
            Some(parts[parts.len().saturating_sub(2)..].join("/"))
        }
    });
    (directory, parent)
}

fn detail_directory_label(path: &std::path::Path) -> String {
    let parts = path.iter().collect::<Vec<_>>();
    let directories = parts
        .iter()
        .filter(|part| **part != std::ffi::OsStr::new("/"))
        .count();
    if directories <= 3 {
        return path.display().to_string();
    }
    let tail = parts[parts.len() - 3..].iter().collect::<PathBuf>();
    format!("…/{}", tail.display())
}

fn session_directory_group_key(session: &Session, no_directory_label: &str) -> String {
    session
        .directory
        .as_deref()
        .or_else(|| {
            session
                .file_path
                .parent()
                .filter(|path| !path.as_os_str().is_empty())
        })
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| no_directory_label.to_owned())
}

fn navigator_preview(text: &str, max_chars: usize) -> String {
    let clean = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.is_empty() {
        return "...".into();
    }
    if clean.chars().count() <= max_chars {
        return clean;
    }
    let mut preview = clean.chars().take(max_chars).collect::<String>();
    while preview.ends_with(char::is_whitespace) {
        preview.pop();
    }
    preview.push_str("...");
    preview
}

pub(crate) fn is_navigable_user_message(message: &yes_core::SessionMessage) -> bool {
    message.message_type == yes_core::MessageType::User
        && (!message.attachments.is_empty()
            || message
                .content
                .as_deref()
                .or(message.redacted_content.as_deref())
                .is_some_and(|content| !content.trim().is_empty()))
}

fn collect_mermaid_sources(
    messages: &[yes_core::SessionMessage],
    index_offset: usize,
    sources: &mut Vec<((usize, usize), String)>,
) {
    for (message_index, message) in messages.iter().enumerate() {
        let Some(content) = message.content.as_deref() else {
            continue;
        };
        let mut diagram_index = 0;
        for segment in split_mermaid_blocks(content) {
            if let ContentSegment::Mermaid(source) = segment {
                sources.push((
                    (index_offset.saturating_add(message_index), diagram_index),
                    source,
                ));
                diagram_index += 1;
            }
        }
    }
}

fn mermaid_sources_changed(
    previous: &[yes_core::SessionMessage],
    next: &[yes_core::SessionMessage],
) -> bool {
    let mut before = Vec::new();
    let mut after = Vec::new();
    collect_mermaid_sources(previous, 0, &mut before);
    collect_mermaid_sources(next, 0, &mut after);
    before != after
}

fn tab_session_title(
    detail: Option<&SessionDetail>,
    sessions: &[Session],
    selected_session_id: Option<&str>,
) -> String {
    if let Some(detail) = detail {
        let session = &detail.session;
        return if session.first_message.is_empty() {
            session.file_name.clone()
        } else {
            session.first_message.clone()
        };
    }
    if let Some(id) = selected_session_id {
        if let Some(session) = sessions
            .iter()
            .find(|session| session.id == id || session.uuid.as_deref() == Some(id))
        {
            return if session.first_message.is_empty() {
                session.file_name.clone()
            } else {
                session.first_message.clone()
            };
        }
        return id.to_owned();
    }
    String::new()
}

fn hide_only_mermaid_views(views: &HashMap<(usize, usize), Entity<MermaidDiagram>>, cx: &mut App) {
    for diagram in views.values() {
        MermaidDiagram::hide(diagram, cx);
    }
}

fn hide_mermaid_views(views: &mut HashMap<(usize, usize), Entity<MermaidDiagram>>, cx: &mut App) {
    hide_only_mermaid_views(views, cx);
    views.clear();
}

fn update_conversation_scroll(
    state: &mut MessageScrollerState,
    previous_count: usize,
    next_count: usize,
    cx: &mut Context<MessageScrollerState>,
) {
    if next_count > previous_count {
        state.append(next_count - previous_count, cx);
    } else if next_count < previous_count {
        state.splice(next_count..previous_count, 0, cx);
    }
    // Preserve the absolute position within a turn when streaming changes its height.
    state.remeasure_items(0..next_count, cx);
}

fn unread_after_refresh(current: usize, previous: usize, next: usize, scrolled_up: bool) -> usize {
    if scrolled_up {
        current.saturating_add(next.saturating_sub(previous))
    } else {
        0
    }
}

fn session_unread_total(unread: &HashMap<String, usize>) -> usize {
    unread.values().sum()
}

fn accumulate_session_unread(
    previous: &[Session],
    next: &[Session],
    unread: &mut HashMap<String, usize>,
    skip_session_id: Option<&str>,
) {
    if previous.is_empty() {
        return;
    }
    let previous_counts = previous
        .iter()
        .map(|session| (session.id.as_str(), session.message_count))
        .collect::<HashMap<_, _>>();
    let mut next_ids = HashSet::new();
    for session in next {
        next_ids.insert(session.id.as_str());
        if skip_session_id == Some(session.id.as_str()) {
            continue;
        }
        let delta = previous_counts
            .get(session.id.as_str())
            .map_or(session.message_count, |previous_count| {
                session.message_count.saturating_sub(*previous_count)
            });
        if delta > 0 {
            *unread.entry(session.id.clone()).or_default() += delta;
        }
    }
    unread.retain(|id, _| next_ids.contains(id.as_str()));
}

fn selection_after_refresh(
    previous: &[Session],
    next: &[Session],
    selected: Option<&str>,
) -> Option<String> {
    if let Some(id) = selected {
        let matches = |session: &&Session| session.id == id || session.uuid.as_deref() == Some(id);
        if let Some(session) = next.iter().find(matches) {
            return Some(session.id.clone());
        }
        // A directly opened subagent may not be enumerated by its provider.
        if !previous
            .iter()
            .any(|session| session.id == id || session.uuid.as_deref() == Some(id))
        {
            return Some(id.to_owned());
        }
    }
    next.iter()
        .find(|session| session.kind == yes_core::model::SessionKind::Main)
        .map(|session| session.id.clone())
}

fn navigator_tick_width(position: usize, focus: Option<usize>, active: bool) -> f32 {
    let width: f32 = match focus.map(|focus| position.abs_diff(focus)) {
        Some(0) => 28.,
        Some(1) => 21.,
        Some(2) => 15.,
        Some(3) => 10.,
        _ => 6.,
    };
    if active { width.max(18.) } else { width }
}

fn navigator_window(total: usize, active: usize, max_visible: usize) -> Range<usize> {
    if total <= max_visible {
        return 0..total;
    }
    let mut start = active.saturating_sub(max_visible / 2);
    let mut end = (start + max_visible).min(total);
    start = end.saturating_sub(max_visible);
    end = (start + max_visible).min(total);
    start..end
}

fn format_count(value: usize) -> String {
    let digits = value.to_string();
    let mut formatted = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            formatted.push(',');
        }
        formatted.push(digit);
    }
    formatted
}

const SESSION_GROUP_INITIAL_COUNT: usize = 5;
const SESSION_GROUP_PAGE_SIZE: usize = 10;

#[derive(Clone)]
enum SessionListRow {
    ShowMore {
        key: String,
        visible_count: usize,
    },
    Header {
        key: String,
        label: String,
        collapsed: bool,
    },
    Session {
        session: Box<Session>,
        depth: usize,
        child_count: usize,
    },
}

fn append_session_tree(
    rows: &mut Vec<SessionListRow>,
    session: Session,
    depth: usize,
    children: &HashMap<String, Vec<Session>>,
    expanded: &HashSet<String>,
) {
    let descendants = children.get(&session.id);
    let child_count = descendants.map_or(0, Vec::len);
    let session_id = session.id.clone();
    rows.push(SessionListRow::Session {
        session: Box::new(session),
        depth,
        child_count,
    });
    if expanded.contains(&session_id)
        && let Some(descendants) = descendants
    {
        for child in descendants {
            append_session_tree(rows, child.clone(), depth + 1, children, expanded);
        }
    }
}

use crate::{
    app_assets::ProviderIcon,
    conversation::{
        ConversationCache, ConversationLayout, ConversationOptions, conversation_scroller,
        conversation_turn_count, turn_index_for_message,
    },
    i18n::tr,
    mermaid::{MermaidDiagram, create_mermaid_diagram},
    preview::WorkspacePreview,
    session_export,
};

// Keep the virtual list itself, including the offset within a message, while visiting children.
struct ParentConversation {
    session_id: String,
    detail: Arc<SessionDetail>,
    scroll: Entity<MessageScrollerState>,
    expanded_messages: HashSet<usize>,
    user_context_expanded: HashSet<usize>,
    claude_xml_expanded: HashMap<(usize, usize), bool>,
    unread: usize,
    active_message: Option<usize>,
    source_signature: Option<DetailSourceSignature>,
}

pub struct YesSessions {
    root_focus: FocusHandle,
    pub(crate) search_landing_scroll_pending: bool,
    pub(crate) search_landing: Option<(usize, Instant)>,
    pub(crate) new_message_landing: Option<(usize, Instant)>,
    session_search: SessionSearch,
    agent_search: AgentSearch,
    agent_search_landing: Option<AgentSearchLanding>,
    copied_metadata: Option<(&'static str, Instant)>,
    registry: Arc<ProviderRegistry>,
    dashboard: Option<Entity<crate::dashboard::Dashboard>>,
    dashboard_open: bool,
    dashboard_subscription: Option<Subscription>,
    dashboard_session: Option<(AppType, String)>,
    settings_store: SettingsStore,
    pub settings: AppSettings,
    selected_app: AppType,
    sessions: Arc<Vec<Session>>,
    selected_session_id: Option<String>,
    detail: Option<Arc<SessionDetail>>,
    detail_view: SessionDetailView,
    timeline: Option<Arc<yes_core::timeline::SessionTimeline>>,
    timeline_source: Option<std::sync::Weak<SessionDetail>>,
    timeline_children: Vec<Arc<SessionDetail>>,
    timeline_children_signature: Option<DetailSourceSignature>,
    timeline_children_loaded: bool,
    timeline_loading: bool,
    timeline_collapsed: HashSet<String>,
    timeline_selected: Option<crate::timeline::TimelineSelection>,
    timeline_drawer_generation: u64,
    timeline_scroll: UniformListScrollHandle,
    conversation_cache: ConversationCache,
    conversation_state: Entity<MessageScrollerState>,
    scroll_subscription: Option<Subscription>,
    parent_conversations: Vec<ParentConversation>,
    unread_message_count: usize,
    session_unread: HashMap<String, usize>,
    skip_session_unread_once: bool,
    pending_unread_reveal: bool,
    loading_sessions: bool,
    refreshing_sessions: bool,
    loading_detail: bool,
    error: Option<String>,
    workspace_preview: Option<Entity<WorkspacePreview>>,
    preview_subscription: Option<Subscription>,
    preview_open: bool,
    preview_icon_transition: Option<(Instant, f32)>,
    settings_open: bool,
    settings_tab: SettingsTab,
    active_tab_id: u64,
    next_tab_id: u64,
    tab_order: Vec<u64>,
    inactive_tabs: HashMap<u64, InactiveTabState>,
    live_refresh_tick: u64,
    session_view_mode: SessionViewMode,
    collapsed_groups: HashSet<String>,
    group_visible_counts: HashMap<String, usize>,
    expanded_parents: HashSet<String>,
    parent_transition: Option<(String, Instant, bool)>,
    expanded_messages: HashSet<usize>,
    pub(crate) user_context_expanded: HashSet<usize>,
    pub(crate) claude_xml_expanded: HashMap<(usize, usize), bool>,
    marquee_session_id: Option<String>,
    sidebar_icon_transition: Option<(Instant, f32)>,
    sidebar_width: Pixels,
    stats_hovered: bool,
    navigator_active_message: Option<usize>,
    navigator_focus: Option<usize>,
    navigator_previous_focus: Option<usize>,
    navigator_motion: Option<Instant>,
    navigator_start: Option<usize>,
    navigator_wheel: f32,
    mermaid_views: HashMap<(usize, usize), Entity<MermaidDiagram>>,
    mermaid_prepared_for: std::sync::Weak<SessionDetail>,
    terminal_info: TerminalInfo,
    sessions_generation: u64,
    detail_generation: u64,
    detail_source_signature: Option<DetailSourceSignature>,
    refreshing_detail: bool,
    companion_mode: bool,
    companion_window: Option<(
        WindowHandle<gpui_kit::component::Root>,
        WeakEntity<YesSessions>,
    )>,
    active_linked_session: Option<(AppType, String)>,
}

impl YesSessions {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::new_with_session(window, cx, false, None, None)
    }

    pub fn new_companion(
        app_type: AppType,
        session_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_with_session(window, cx, true, Some(app_type), Some(session_id))
    }

    fn new_with_session(
        window: &mut Window,
        cx: &mut Context<Self>,
        companion_mode: bool,
        companion_app: Option<AppType>,
        companion_session: Option<String>,
    ) -> Self {
        let settings_store = SettingsStore::new(SettingsStore::default_path());
        let settings = settings_store.load();
        let selected_app = companion_app.unwrap_or_else(|| settings.effective_default_app());
        let terminal_info = terminal_info(settings.preferred_terminal);
        Self::configure_theme(settings.theme, window, cx);
        let mut this = Self {
            root_focus: cx.focus_handle(),
            search_landing: None,
            search_landing_scroll_pending: false,
            new_message_landing: None,
            session_search: SessionSearch::default(),
            agent_search: AgentSearch::default(),
            agent_search_landing: None,
            copied_metadata: None,
            registry: Arc::new(ProviderRegistry::new(
                settings.include_archived_opencode_sessions,
            )),
            dashboard: None,
            dashboard_open: false,
            dashboard_subscription: None,
            dashboard_session: None,
            settings_store,
            settings,
            selected_app,
            sessions: Arc::new(Vec::new()),
            selected_session_id: None,
            detail: None,
            detail_view: SessionDetailView::Conversation,
            timeline: None,
            timeline_source: None,
            timeline_children: Vec::new(),
            timeline_children_signature: None,
            timeline_children_loaded: false,
            timeline_loading: false,
            timeline_collapsed: HashSet::new(),
            timeline_selected: None,
            timeline_drawer_generation: 0,
            timeline_scroll: UniformListScrollHandle::new(),
            conversation_cache: ConversationCache::default(),
            conversation_state: cx.new(|cx| MessageScrollerState::new(0, cx)),
            scroll_subscription: None,
            parent_conversations: Vec::new(),
            unread_message_count: 0,
            session_unread: HashMap::new(),
            skip_session_unread_once: false,
            pending_unread_reveal: false,
            loading_sessions: false,
            refreshing_sessions: false,
            loading_detail: false,
            error: None,
            workspace_preview: None,
            preview_subscription: None,
            preview_open: false,
            preview_icon_transition: None,
            settings_open: false,
            settings_tab: SettingsTab::General,
            active_tab_id: 1,
            next_tab_id: 2,
            tab_order: vec![1],
            inactive_tabs: HashMap::new(),
            live_refresh_tick: 0,
            session_view_mode: SessionViewMode::Date,
            collapsed_groups: HashSet::new(),
            group_visible_counts: HashMap::new(),
            expanded_parents: HashSet::new(),
            parent_transition: None,
            expanded_messages: HashSet::new(),
            user_context_expanded: HashSet::new(),
            claude_xml_expanded: HashMap::new(),
            marquee_session_id: None,
            sidebar_icon_transition: None,
            sidebar_width: SIDEBAR_DEFAULT_WIDTH,
            stats_hovered: false,
            navigator_active_message: None,
            navigator_focus: None,
            navigator_previous_focus: None,
            navigator_motion: None,
            navigator_start: None,
            navigator_wheel: 0.,
            mermaid_views: HashMap::new(),
            mermaid_prepared_for: Default::default(),
            terminal_info,
            sessions_generation: 0,
            detail_generation: 0,
            detail_source_signature: None,
            refreshing_detail: false,
            companion_mode,
            companion_window: None,
            active_linked_session: None,
        };
        cx.observe_window_appearance(window, |this, window, cx| {
            // AppKit may report appearance again when restoring/activating a window.
            // Do not rebuild themes and Mermaid views unless light/dark actually changed.
            if this.settings.theme == ThemePreference::System
                && ThemeMode::from(window.appearance()) != cx.theme().mode
            {
                Self::configure_theme(ThemePreference::System, window, cx);
                hide_mermaid_views(&mut this.mermaid_views, cx);
                this.mermaid_prepared_for = Default::default();
                for tab in this.inactive_tabs.values_mut() {
                    hide_mermaid_views(&mut tab.mermaid_views, cx);
                    tab.mermaid_prepared_for = Default::default();
                }
                cx.notify();
            }
        })
        .detach();
        this.root_focus.focus(window, cx);
        this.observe_conversation_scroll(cx);
        crate::commands::update_menus(this.settings.language, cx);
        if companion_mode {
            if let Some(session_id) = companion_session {
                this.load_companion_session(selected_app, session_id, cx);
            }
        } else {
            this.load_sessions(cx);
            this.start_live_refresh(cx);
        }
        this
    }

    pub fn active_linked_session(&self) -> Option<(AppType, &str)> {
        self.active_linked_session
            .as_ref()
            .map(|(app_type, session_id)| (*app_type, session_id.as_str()))
    }

    pub fn load_companion_session(
        &mut self,
        app_type: AppType,
        session_id: String,
        cx: &mut Context<Self>,
    ) {
        self.selected_app = app_type;
        let unread = self.session_unread.get(&session_id).copied().unwrap_or(0);
        self.reset_detail(cx);
        self.selected_session_id = Some(session_id.clone());
        self.pending_unread_reveal = unread > 0;
        self.session_unread.remove(&session_id);
        self.loading_detail = true;
        cx.notify();
        let generation = self.detail_generation;
        let Some(provider) = self.registry.get(app_type) else {
            self.loading_detail = false;
            self.error = Some("Provider is not available".into());
            cx.notify();
            return;
        };
        let task = cx.background_executor().spawn(async move {
            provider
                .session_detail_with_usage(&session_id)
                .map_err(|error| error.to_string())
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let Some(this) = this.upgrade() else { return };
            this.update(cx, |this, cx| {
                if this.detail_generation != generation {
                    return;
                }
                this.loading_detail = false;
                let reveal_unread = std::mem::replace(&mut this.pending_unread_reveal, false);
                match result {
                    Ok(Some(detail)) => {
                        let last_message = detail.messages.len().checked_sub(1);
                        let count = conversation_turn_count(&detail.messages, this.selected_app);
                        this.navigator_active_message =
                            detail.messages.iter().position(is_navigable_user_message);
                        this.detail = Some(Arc::new(detail));
                        this.conversation_state.update(cx, |state, cx| {
                            state.reset(count, cx);
                            if count > 0 {
                                if reveal_unread {
                                    state.scroll_to_end(cx);
                                } else {
                                    let _ = state.scroll_to_item(0, cx);
                                }
                            }
                        });
                        if reveal_unread {
                            this.new_message_landing =
                                last_message.map(|index| (index, Instant::now()));
                        }
                        if this.detail_view == SessionDetailView::Timeline {
                            this.ensure_timeline(cx);
                        }
                    }
                    Ok(None) => this.error = Some("Session was not found".into()),
                    Err(error) => this.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn open_linked_session_window(
        &mut self,
        linked: LinkedSession,
        main_window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.active_linked_session = Some((linked.app_type, linked.session_id.clone()));
        let title = if linked.title.trim().is_empty() {
            tr(self.settings.language, "sessions.linkedSession").to_owned()
        } else {
            linked.title.clone()
        };
        if let Some((handle, view_weak)) = self.companion_window.clone() {
            let loaded = view_weak
                .update(cx, |view, cx| {
                    view.load_companion_session(linked.app_type, linked.session_id.clone(), cx);
                })
                .is_ok();
            if loaded
                && handle
                    .update(cx, |_, window, _| {
                        window.set_window_title(&title);
                        window.activate_window();
                    })
                    .is_ok()
            {
                cx.notify();
                return;
            }
            self.companion_window = None;
        }

        let main_bounds = main_window.bounds();
        let width = px(620.0);
        let height = main_bounds.size.height.max(px(560.0));
        let displays = cx.displays();
        let display_bounds = displays
            .iter()
            .map(|display| display.visible_bounds())
            .find(|bounds| bounds.contains(&main_bounds.center()))
            .or_else(|| cx.primary_display().map(|display| display.visible_bounds()))
            .or_else(|| displays.first().map(|display| display.visible_bounds()));
        let companion_bounds = if let Some(display) = display_bounds {
            let gap = px(12.0);
            let right_x = main_bounds.origin.x + main_bounds.size.width + gap;
            let left_x = main_bounds.origin.x - width - gap;
            let max_x = (display.right() - width).max(display.left());
            let x = if right_x + width <= display.right() {
                right_x
            } else if left_x >= display.left() {
                left_x
            } else {
                right_x.min(max_x).max(display.left())
            };
            let max_y = (display.bottom() - height).max(display.top());
            let y = main_bounds.origin.y.max(display.top()).min(max_y);
            Bounds::new(point(x, y), size(width, height))
        } else {
            Bounds::new(
                point(
                    main_bounds.origin.x + main_bounds.size.width + px(12.0),
                    main_bounds.origin.y,
                ),
                size(width, height),
            )
        };

        let app_type = linked.app_type;
        let session_id = linked.session_id.clone();
        let title_for_window = title.clone();
        let weak_slot: std::rc::Rc<std::cell::RefCell<Option<WeakEntity<YesSessions>>>> =
            std::rc::Rc::new(std::cell::RefCell::new(None));
        let weak_slot_in = weak_slot.clone();
        let open_task = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(companion_bounds)),
                window_min_size: Some(size(px(460.0), px(480.0))),
                titlebar: Some(TitlebarOptions {
                    title: Some(title.into()),
                    appears_transparent: true,
                    traffic_light_position: Some(point(px(14.0), px(18.0))),
                }),
                ..Default::default()
            },
            move |window, cx| {
                let view = cx
                    .new(|cx| YesSessions::new_companion(app_type, session_id.clone(), window, cx));
                *weak_slot_in.borrow_mut() = Some(view.downgrade());
                cx.new(|cx| gpui_kit::component::Root::new(view, window, cx))
            },
        );
        cx.spawn(async move |this, cx| match open_task.await {
            Ok(handle) => {
                let _ = handle.update(cx, |_, window, _| {
                    window.set_window_title(&title_for_window);
                    window.activate_window();
                });
                let weak = weak_slot.borrow_mut().take();
                let _ = this.update(cx, |this, cx| {
                    if let Some(weak) = weak {
                        this.companion_window = Some((handle, weak));
                        cx.notify();
                    }
                });
            }
            Err(error) => {
                eprintln!("Unable to open companion window: {error}");
            }
        })
        .detach();
        cx.notify();
    }

    pub(crate) fn sync_navigator_message(
        &mut self,
        message_index: usize,
        state: &Entity<MessageScrollerState>,
        cx: &mut Context<Self>,
    ) {
        if state != &self.conversation_state || self.navigator_active_message == Some(message_index)
        {
            return;
        }
        self.navigator_active_message = Some(message_index);
        if self.navigator_focus.is_none() {
            self.navigator_start = None;
        }
        cx.notify();
    }

    fn scroll_subscription(
        state: Entity<MessageScrollerState>,
        cx: &mut Context<Self>,
    ) -> Subscription {
        let mut was_scrolled_up = false;
        cx.observe(&state, move |this, observed, cx| {
            if observed != this.conversation_state {
                return;
            }
            let state = observed.read(cx);
            let scrolled_up = state.is_scrolled_up();
            let clear_unread = this.unread_message_count > 0 && state.is_following_tail();
            if clear_unread {
                this.set_active_unread(0);
            }
            if clear_unread || scrolled_up != was_scrolled_up {
                was_scrolled_up = scrolled_up;
                cx.notify();
            }
        })
    }

    fn observe_conversation_scroll(&mut self, cx: &mut Context<Self>) {
        self.scroll_subscription = Some(Self::scroll_subscription(
            self.conversation_state.clone(),
            cx,
        ));
    }

    fn set_active_unread(&mut self, count: usize) {
        self.unread_message_count = count;
        if let Some(id) = self.selected_session_id.clone() {
            if count > 0 {
                self.session_unread.insert(id, count);
            } else {
                self.session_unread.remove(&id);
            }
        }
    }

    fn restore_active_unread_after_tab_switch(&mut self, cx: &mut Context<Self>) {
        let Some(session_id) = self.selected_session_id.clone() else {
            self.unread_message_count = 0;
            return;
        };
        let unread = self.session_unread.get(&session_id).copied().unwrap_or(0);
        if unread == 0 {
            self.unread_message_count = 0;
            return;
        }
        self.unread_message_count = unread;
        if let Some(detail) = self.detail.clone() {
            self.conversation_state
                .update(cx, |state, cx| state.scroll_to_end(cx));
            if let Some(last_message) = detail.messages.len().checked_sub(1) {
                self.new_message_landing = Some((last_message, Instant::now()));
            }
        } else {
            self.pending_unread_reveal = true;
        }
    }

    pub fn configure_theme(preference: ThemePreference, window: &mut Window, cx: &mut App) {
        let mode = match preference {
            ThemePreference::Light => ThemeMode::Light,
            ThemePreference::Dark => ThemeMode::Dark,
            ThemePreference::System => window.appearance().into(),
        };
        Theme::change(mode, Some(window), cx);
        let theme = Theme::global_mut(cx);
        theme.font_family = ".SystemUIFont".into();
        theme.font_size = px(14.);
        theme.mono_font_family = "Menlo".into();
        theme.mono_font_size = px(12.);
        theme.radius = px(8.);
        theme.radius_lg = px(8.);
        theme.notification.placement = Anchor::TopCenter;
        theme.notification.width = px(360.);
        theme.notification.max_items = 1;
        theme.overlay =
            gpui_kit::black().opacity(if mode == ThemeMode::Dark { 0.60 } else { 0.35 });
        if mode == ThemeMode::Dark {
            let background = hsla(222.2 / 360., 0.84, 0.049, 1.);
            let foreground = hsla(210. / 360., 0.40, 0.98, 1.);
            let surface = hsla(217.2 / 360., 0.326, 0.175, 1.);
            let muted_foreground = hsla(215. / 360., 0.202, 0.651, 1.);
            theme.background = background;
            theme.foreground = foreground;
            theme.popover = background;
            theme.popover_foreground = foreground;
            theme.sidebar = background;
            theme.sidebar_foreground = foreground;
            theme.border = surface;
            theme.input = surface;
            theme.muted = surface;
            theme.secondary = surface;
            theme.accent = surface;
            theme.colors.list = background;
            theme.list_head = background;
            theme.list_hover = surface.opacity(0.5);
            theme.sidebar_border = surface;
            theme.muted_foreground = muted_foreground;
            theme.secondary_foreground = foreground;
            theme.accent_foreground = foreground;
        } else {
            let background = hsla(0., 0., 1., 1.);
            let foreground = hsla(222.2 / 360., 0.84, 0.049, 1.);
            let surface = hsla(210. / 360., 0.40, 0.961, 1.);
            let border = hsla(214.3 / 360., 31.8 / 100., 0.914, 1.);
            let muted_foreground = hsla(215.4 / 360., 0.163, 0.469, 1.);
            theme.background = background;
            theme.foreground = foreground;
            theme.popover = background;
            theme.popover_foreground = foreground;
            theme.sidebar = background;
            theme.sidebar_foreground = foreground;
            theme.border = border;
            theme.input = border;
            theme.muted = surface;
            theme.secondary = surface;
            theme.accent = surface;
            theme.colors.list = background;
            theme.list_head = background;
            theme.list_hover = surface.opacity(0.5);
            theme.sidebar_border = border;
            theme.muted_foreground = muted_foreground;
            theme.secondary_foreground = foreground;
            theme.accent_foreground = foreground;
        }
        // Keep every neutral component state in the same cool slate palette.
        // Theme::change resets both colors and tokens to the component defaults.
        let dark = mode == ThemeMode::Dark;
        let background = theme.background;
        let foreground = theme.foreground;
        let surface = theme.secondary;
        let border = theme.border;
        let selected = Hsla::from(rgb(if dark { 0x344763 } else { 0xdce5f2 }));
        let hover = Hsla::from(rgb(if dark { 0x29364a } else { 0xe8edf5 }));
        let primary = Hsla::from(rgb(if dark { 0xdce5f2 } else { 0x334155 }));
        let primary_hover = Hsla::from(rgb(if dark { 0xc5d3e5 } else { 0x475569 }));
        let primary_active = Hsla::from(rgb(if dark { 0xb8c9e4 } else { 0x1e293b }));
        theme.primary = primary;
        theme.primary_hover = primary_hover;
        theme.primary_active = primary_active;
        theme.primary_foreground = background;
        theme.secondary_hover = hover;
        theme.secondary_active = selected;
        theme.button = surface;
        theme.button_foreground = foreground;
        theme.button_hover = hover;
        theme.button_active = selected;
        theme.button_primary = primary;
        theme.button_primary_hover = primary_hover;
        theme.button_primary_active = primary_active;
        theme.button_primary_foreground = background;
        theme.button_secondary = surface;
        theme.button_secondary_hover = hover;
        theme.button_secondary_active = selected;
        theme.button_secondary_foreground = foreground;
        theme.sidebar_accent = selected;
        theme.sidebar_accent_foreground = foreground;
        theme.sidebar_primary = primary;
        theme.sidebar_primary_foreground = background;
        theme.list_active = selected;
        theme.list_active_border = theme.muted_foreground;
        theme.list_even = surface;
        // Match search highlights, but keep the overlay translucent because
        // Markdown paints selection over glyphs.
        theme.selection = Hsla::from(rgb(0xffdf61)).opacity(if dark { 0.32 } else { 0.42 });
        theme.caret = primary;
        theme.ring = theme.muted_foreground;
        theme.drag_border = theme.ring;
        theme.drop_target = selected.opacity(0.5);
        theme.accordion = surface;
        theme.group_box = surface;
        theme.group_box_foreground = foreground;
        theme.description_list_label = surface;
        theme.description_list_label_foreground = theme.muted_foreground;
        theme.skeleton = border;
        theme.scrollbar = background.opacity(0.5);
        theme.scrollbar_thumb = theme.muted_foreground.opacity(0.3);
        theme.scrollbar_thumb_hover = theme.muted_foreground.opacity(0.5);
        theme.progress_bar = primary;
        theme.slider_bar = primary;
        theme.slider_thumb = background;
        theme.switch = border;
        theme.switch_thumb = background;
        theme.tab = surface;
        theme.tab_foreground = theme.muted_foreground;
        theme.tab_active = selected;
        theme.tab_active_foreground = foreground;
        theme.tab_bar = background;
        theme.tab_bar_segmented = surface;
        theme.table = background;
        theme.table_active = selected;
        theme.table_active_border = theme.list_active_border;
        theme.table_even = surface;
        theme.table_head = surface;
        theme.table_head_foreground = foreground;
        theme.table_foot = surface;
        theme.table_foot_foreground = foreground;
        theme.table_hover = hover;
        theme.table_row_border = border;
        theme.title_bar = background;
        theme.title_bar_border = border;
        theme.status_bar = background;
        theme.status_bar_border = border;
        theme.window_border = border;
        // Native components also read tokens directly; sync_base alone does not
        // rebuild these legacy tokens from the updated colors.
        theme.tokens = theme.colors.into();
        Theme::sync_base(cx);
    }

    fn save_settings(&mut self) {
        if let Err(error) = self.settings_store.save(&self.settings) {
            self.error = Some(error.to_string())
        }
    }

    fn ignore_setting_change(_: &mut YesSessions, _: &mut Context<YesSessions>) {}

    fn apply_archived_sessions_setting(&mut self, cx: &mut Context<Self>) {
        self.registry = Arc::new(ProviderRegistry::new(
            self.settings.include_archived_opencode_sessions,
        ));
        if self.selected_app == AppType::OpenCode {
            self.load_sessions(cx);
        }
        let inactive_ids = self
            .tab_order
            .iter()
            .copied()
            .filter(|id| *id != self.active_tab_id)
            .collect::<Vec<_>>();
        for tab_id in inactive_ids {
            if self
                .inactive_tabs
                .get(&tab_id)
                .is_some_and(|tab| tab.selected_app == AppType::OpenCode)
            {
                self.reload_inactive_tab_sessions(tab_id, cx);
            }
        }
    }

    fn apply_timeline_switcher_setting(&mut self, cx: &mut Context<Self>) {
        if !self.settings.enable_timeline_switcher {
            self.detail_view = SessionDetailView::Conversation;
            self.timeline_selected = None;
            for tab in self.inactive_tabs.values_mut() {
                tab.detail_view = SessionDetailView::Conversation;
                tab.timeline_selected = None;
            }
        }
        cx.notify();
    }

    fn load_sessions(&mut self, cx: &mut Context<Self>) {
        self.agent_search = AgentSearch::default();
        self.agent_search_landing = None;
        self.session_search = SessionSearch::default();
        self.parent_conversations.clear();
        self.unread_message_count = 0;
        self.session_unread.clear();
        self.skip_session_unread_once = false;
        self.pending_unread_reveal = false;
        self.new_message_landing = None;
        self.sessions_generation += 1;
        self.detail_generation += 1;
        let generation = self.sessions_generation;
        let tab_id = self.active_tab_id;
        self.loading_sessions = true;
        self.refreshing_sessions = false;
        self.loading_detail = false;
        self.refreshing_detail = false;
        self.detail_source_signature = None;
        self.error = None;
        self.sessions = Arc::new(Vec::new());
        self.detail = None;
        self.conversation_cache = ConversationCache::default();
        self.workspace_preview = None;
        self.preview_subscription = None;
        self.preview_open = false;
        self.preview_icon_transition = None;
        hide_mermaid_views(&mut self.mermaid_views, cx);
        self.mermaid_prepared_for = Default::default();
        self.selected_session_id = None;
        self.conversation_state
            .update(cx, |state, cx| state.reset(0, cx));
        let Some(provider) = self.registry.get(self.selected_app) else {
            return;
        };
        let task = cx.background_executor().spawn(async move {
            if let Ok(Some(fast)) = provider.fast_sessions()
                && !fast.is_empty()
            {
                return (Ok(fast), true);
            }
            (
                provider.sessions().map_err(|error| error.to_string()),
                false,
            )
        });
        cx.spawn(async move |this, cx| {
            let (result, needs_full_refresh) = task.await;
            let Some(this) = this.upgrade() else { return };
            this.update(cx, |this, cx| {
                this.handle_sessions_result(tab_id, generation, result, needs_full_refresh, cx);
            });
        })
        .detach();
    }

    fn handle_sessions_result(
        &mut self,
        tab_id: u64,
        generation: u64,
        result: Result<Vec<Session>, String>,
        needs_full_refresh: bool,
        cx: &mut Context<Self>,
    ) {
        if self.active_tab_id == tab_id {
            if self.sessions_generation != generation {
                return;
            }
            self.loading_sessions = false;
            match result {
                Ok(sessions) => {
                    self.sessions = Arc::new(sessions);
                    if self.agent_search.input.is_some() {
                        self.sync_agent_search_directories();
                    }
                    if let Some((app, id)) = self.dashboard_session.take()
                        && app == self.selected_app
                    {
                        self.select_session(id, cx);
                    } else if let Some(first) = self
                        .sessions
                        .iter()
                        .find(|session| session.kind == yes_core::model::SessionKind::Main)
                        .cloned()
                    {
                        self.select_session(first.id, cx);
                    }
                    if needs_full_refresh {
                        self.skip_session_unread_once = true;
                        self.refresh_sessions(cx);
                    }
                }
                Err(error) => self.error = Some(error),
            }
            cx.notify();
            return;
        }
        let Some(tab) = self.inactive_tabs.get_mut(&tab_id) else {
            return;
        };
        if tab.sessions_generation != generation {
            return;
        }
        tab.loading_sessions = false;
        let mut refresh = false;
        match result {
            Ok(sessions) => {
                tab.sessions = Arc::new(sessions);
                tab.selected_session_id = None;
                tab.detail = None;
                tab.detail_generation += 1;
                tab.detail_source_signature = None;
                tab.conversation_cache = ConversationCache::default();
                tab.parent_conversations.clear();
                tab.navigator_active_message = None;
                tab.timeline = None;
                tab.timeline_source = None;
                tab.timeline_children.clear();
                tab.timeline_children_signature = None;
                tab.timeline_children_loaded = false;
                tab.timeline_loading = false;
                tab.unread_message_count = 0;
                tab.session_unread.clear();
                tab.skip_session_unread_once = needs_full_refresh;
                tab.pending_unread_reveal = false;
                tab.agent_search = AgentSearch::default();
                tab.agent_search_landing = None;
                tab.session_search = SessionSearch::default();
                tab.conversation_state
                    .update(cx, |state, cx| state.reset(0, cx));
                hide_mermaid_views(&mut tab.mermaid_views, cx);
                tab.mermaid_prepared_for = Default::default();
                refresh = needs_full_refresh;
            }
            Err(error) => tab.error = Some(error),
        }
        cx.notify();
        if refresh {
            self.refresh_inactive_sessions(tab_id, cx);
        }
    }

    fn reload_inactive_tab_sessions(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(tab) = self.inactive_tabs.get_mut(&tab_id) else {
            return;
        };
        let app = tab.selected_app;
        tab.agent_search = AgentSearch::default();
        tab.agent_search_landing = None;
        tab.session_search = SessionSearch::default();
        tab.parent_conversations.clear();
        tab.unread_message_count = 0;
        tab.session_unread.clear();
        tab.skip_session_unread_once = false;
        tab.pending_unread_reveal = false;
        tab.sessions_generation += 1;
        tab.detail_generation += 1;
        let generation = tab.sessions_generation;
        tab.loading_sessions = true;
        tab.refreshing_sessions = false;
        tab.loading_detail = false;
        tab.refreshing_detail = false;
        tab.detail_source_signature = None;
        tab.error = None;
        tab.sessions = Arc::new(Vec::new());
        tab.detail = None;
        tab.selected_session_id = None;
        tab.conversation_cache = ConversationCache::default();
        tab.workspace_preview = None;
        tab.preview_subscription = None;
        tab.preview_open = false;
        tab.preview_icon_transition = None;
        tab.timeline = None;
        tab.timeline_source = None;
        tab.timeline_children.clear();
        tab.timeline_children_signature = None;
        tab.timeline_children_loaded = false;
        tab.timeline_loading = false;
        hide_mermaid_views(&mut tab.mermaid_views, cx);
        tab.mermaid_prepared_for = Default::default();
        tab.conversation_state
            .update(cx, |state, cx| state.reset(0, cx));
        let Some(provider) = self.registry.get(app) else {
            return;
        };
        let task = cx.background_executor().spawn(async move {
            if let Ok(Some(fast)) = provider.fast_sessions()
                && !fast.is_empty()
            {
                return (Ok(fast), true);
            }
            (
                provider.sessions().map_err(|error| error.to_string()),
                false,
            )
        });
        cx.spawn(async move |this, cx| {
            let (result, needs_full_refresh) = task.await;
            let Some(this) = this.upgrade() else { return };
            this.update(cx, |this, cx| {
                this.handle_sessions_result(tab_id, generation, result, needs_full_refresh, cx);
            });
        })
        .detach();
    }

    fn refresh_sessions(&mut self, cx: &mut Context<Self>) {
        if self.loading_sessions || self.refreshing_sessions {
            return;
        }
        let Some(provider) = self.registry.get(self.selected_app) else {
            return;
        };
        self.refreshing_sessions = true;
        let generation = self.sessions_generation;
        let tab_id = self.active_tab_id;
        self.spawn_sessions_refresh(tab_id, generation, provider, cx);
    }

    fn spawn_sessions_refresh(
        &mut self,
        tab_id: u64,
        generation: u64,
        provider: Arc<dyn SessionProvider>,
        cx: &mut Context<Self>,
    ) {
        let task = cx
            .background_executor()
            .spawn(async move { provider.sessions() });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.handle_sessions_refresh_result(tab_id, generation, result, cx);
            });
        })
        .detach();
    }

    fn refresh_inactive_sessions(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(tab) = self.inactive_tabs.get_mut(&tab_id) else {
            return;
        };
        if tab.loading_sessions || tab.refreshing_sessions {
            return;
        }
        let app = tab.selected_app;
        let generation = tab.sessions_generation;
        let Some(provider) = self.registry.get(app) else {
            return;
        };
        if let Some(tab) = self.inactive_tabs.get_mut(&tab_id) {
            tab.refreshing_sessions = true;
        }
        self.spawn_sessions_refresh(tab_id, generation, provider, cx);
    }

    fn handle_sessions_refresh_result(
        &mut self,
        tab_id: u64,
        generation: u64,
        result: anyhow::Result<Vec<Session>>,
        cx: &mut Context<Self>,
    ) {
        if self.active_tab_id == tab_id {
            if self.sessions_generation != generation {
                return;
            }
            self.refreshing_sessions = false;
            let skip_unread = std::mem::take(&mut self.skip_session_unread_once);
            let Ok(sessions) = result else { return };
            let selection = selection_after_refresh(
                self.sessions.as_slice(),
                &sessions,
                self.selected_session_id.as_deref(),
            );
            let changed = self.sessions.as_slice() != sessions.as_slice();
            if changed {
                let selected_id = self.selected_session_id.clone();
                if !skip_unread {
                    accumulate_session_unread(
                        self.sessions.as_slice(),
                        &sessions,
                        &mut self.session_unread,
                        selected_id.as_deref(),
                    );
                }
                self.sessions = Arc::new(sessions);
                self.sync_agent_search_directories();
            }
            if selection != self.selected_session_id {
                if let Some(id) = selection {
                    self.select_session(id, cx);
                } else {
                    self.reset_detail(cx);
                }
                cx.notify();
            } else if changed {
                cx.notify();
            }
            return;
        }
        let Some(tab) = self.inactive_tabs.get_mut(&tab_id) else {
            return;
        };
        if tab.sessions_generation != generation {
            return;
        }
        tab.refreshing_sessions = false;
        let skip_unread = std::mem::take(&mut tab.skip_session_unread_once);
        let Ok(sessions) = result else { return };
        let selection = selection_after_refresh(
            tab.sessions.as_slice(),
            &sessions,
            tab.selected_session_id.as_deref(),
        );
        let changed = tab.sessions.as_slice() != sessions.as_slice();
        if changed {
            if !skip_unread {
                accumulate_session_unread(
                    tab.sessions.as_slice(),
                    &sessions,
                    &mut tab.session_unread,
                    None,
                );
            }
            tab.sessions = Arc::new(sessions);
            tab.unread_message_count = session_unread_total(&tab.session_unread);
        }
        if selection != tab.selected_session_id {
            tab.selected_session_id = selection;
            tab.detail = None;
            tab.detail_generation += 1;
            tab.detail_source_signature = None;
            tab.conversation_cache = ConversationCache::default();
            tab.parent_conversations.clear();
            tab.timeline = None;
            tab.timeline_source = None;
            tab.timeline_children.clear();
            tab.timeline_children_signature = None;
            tab.timeline_children_loaded = false;
            tab.timeline_loading = false;
            hide_mermaid_views(&mut tab.mermaid_views, cx);
            tab.mermaid_prepared_for = Default::default();
            cx.notify();
        } else if changed {
            cx.notify();
        }
    }

    fn refresh_inactive_detail(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        let Some(tab) = self.inactive_tabs.get_mut(&tab_id) else {
            return;
        };
        if tab.loading_detail || tab.refreshing_detail {
            return;
        }
        let Some(session_id) = tab.selected_session_id.clone() else {
            return;
        };
        let current_signature = tab
            .sessions
            .iter()
            .find(|session| {
                session.id == session_id || session.uuid.as_deref() == Some(&session_id)
            })
            .and_then(|session| subtree_source_signature(session, &tab.sessions));
        let current_signature =
            with_linked_pi_signature(current_signature, tab.selected_app, tab.detail.as_deref());
        let pending_plan = tab.selected_app == AppType::CodeBuddy
            && tab.detail.as_ref().is_some_and(|detail| {
                detail.messages.iter().any(|message| {
                    message
                        .metadata
                        .get("codebuddyPendingPlan")
                        .and_then(serde_json::Value::as_bool)
                        == Some(true)
                })
            });
        let has_unlisted_children = tab.detail.as_ref().is_some_and(|detail| {
            detail
                .messages
                .iter()
                .filter_map(|message| message.sub_agent_session_id.as_deref())
                .any(|id| {
                    !tab.sessions
                        .iter()
                        .any(|session| session.id == id || session.uuid.as_deref() == Some(id))
                })
        });
        if !has_unlisted_children
            && !pending_plan
            && current_signature.is_some()
            && current_signature == tab.detail_source_signature
        {
            return;
        }
        let app = tab.selected_app;
        let Some(provider) = self.registry.get(app) else {
            return;
        };
        tab.refreshing_detail = true;
        let generation = tab.detail_generation;
        let sessions = tab.sessions.clone();
        let task = cx.background_executor().spawn(async move {
            (
                current_signature,
                provider
                    .session_detail_with_usage_from_sessions(&session_id, &sessions)
                    .map_err(|error| error.to_string()),
            )
        });
        cx.spawn(async move |this, cx| {
            let (source_signature, result) = task.await;
            let Some(this) = this.upgrade() else { return };
            this.update(cx, |this, cx| {
                this.handle_inactive_detail_result(
                    tab_id,
                    generation,
                    source_signature,
                    result,
                    false,
                    cx,
                );
            });
        })
        .detach();
    }

    fn handle_inactive_detail_result(
        &mut self,
        tab_id: u64,
        generation: u64,
        source_signature: Option<DetailSourceSignature>,
        result: Result<Option<SessionDetail>, String>,
        initial_load: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.inactive_tabs.get_mut(&tab_id) else {
            return;
        };
        if tab.detail_generation != generation {
            return;
        }
        if initial_load {
            tab.loading_detail = false;
        } else {
            tab.refreshing_detail = false;
        }
        let reveal_unread = std::mem::replace(&mut tab.pending_unread_reveal, false);
        match result {
            Ok(Some(detail)) => {
                let app = tab.selected_app;
                tab.detail_source_signature =
                    with_linked_pi_signature(source_signature, app, Some(&detail));
                let next_count = conversation_turn_count(&detail.messages, app);
                if initial_load {
                    tab.navigator_active_message =
                        detail.messages.iter().position(is_navigable_user_message);
                    tab.detail = Some(Arc::new(detail));
                    tab.conversation_state.update(cx, |state, cx| {
                        state.reset(next_count, cx);
                        if next_count > 0 {
                            if reveal_unread {
                                state.scroll_to_end(cx);
                            } else {
                                let _ = state.scroll_to_item(0, cx);
                            }
                        }
                    });
                } else if tab.detail.as_deref() != Some(&detail) {
                    let previous_count = tab
                        .detail
                        .as_ref()
                        .map(|detail| conversation_turn_count(&detail.messages, app))
                        .unwrap_or_default();
                    if tab.detail.as_ref().is_some_and(|previous| {
                        mermaid_sources_changed(&previous.messages, &detail.messages)
                    }) {
                        hide_mermaid_views(&mut tab.mermaid_views, cx);
                        tab.mermaid_prepared_for = Default::default();
                    }
                    tab.detail = Some(Arc::new(detail));
                    tab.conversation_state.update(cx, |state, cx| {
                        update_conversation_scroll(state, previous_count, next_count, cx);
                    });
                    tab.timeline = None;
                    tab.timeline_source = None;
                    tab.timeline_loading = false;
                }
            }
            Ok(None) => {
                if initial_load {
                    tab.error = Some("Session was not found".into());
                }
            }
            Err(error) => {
                if initial_load {
                    tab.error = Some(error);
                }
            }
        }
        cx.notify();
    }

    fn find_tab_by_app(&self, app_type: AppType) -> Option<u64> {
        if self.selected_app == app_type {
            return Some(self.active_tab_id);
        }
        self.inactive_tabs
            .values()
            .find(|tab| tab.selected_app == app_type)
            .map(|tab| tab.id)
    }

    fn unopened_visible_apps(&self) -> Vec<AppType> {
        self.settings
            .visible_apps()
            .into_iter()
            .filter(|app_type| self.find_tab_by_app(*app_type).is_none())
            .collect()
    }

    fn open_tab(&mut self, app_type: AppType, cx: &mut Context<Self>) {
        if let Some(tab_id) = self.find_tab_by_app(app_type) {
            self.switch_to_tab(tab_id, cx);
            return;
        }
        let old_active_id = self.active_tab_id;
        let tab_id = self.next_tab_id;
        self.next_tab_id = self.next_tab_id.wrapping_add(1);
        hide_only_mermaid_views(&self.mermaid_views, cx);
        let mut new_tab = InactiveTabState::fresh(tab_id, app_type, cx);
        new_tab.scroll_subscription = Some(Self::scroll_subscription(
            new_tab.conversation_state.clone(),
            cx,
        ));
        self.swap_active_tab_state(&mut new_tab);
        new_tab.id = old_active_id;
        new_tab.unread_message_count = session_unread_total(&new_tab.session_unread);
        self.inactive_tabs.insert(old_active_id, new_tab);
        self.active_tab_id = tab_id;
        self.tab_order.push(tab_id);
        self.dashboard_open = false;
        self.load_sessions(cx);
        cx.notify();
    }

    fn switch_to_tab(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if tab_id == self.active_tab_id {
            if self.dashboard_open {
                self.dashboard_open = false;
                cx.notify();
            }
            return;
        }
        let Some(mut target) = self.inactive_tabs.remove(&tab_id) else {
            return;
        };
        let old_active_id = self.active_tab_id;
        hide_only_mermaid_views(&self.mermaid_views, cx);
        self.swap_active_tab_state(&mut target);
        target.id = old_active_id;
        target.unread_message_count = session_unread_total(&target.session_unread);
        self.inactive_tabs.insert(old_active_id, target);
        self.active_tab_id = tab_id;
        self.dashboard_open = false;
        self.new_message_landing = None;
        self.restore_active_unread_after_tab_switch(cx);
        if self.detail_view == SessionDetailView::Timeline {
            self.ensure_timeline(cx);
        }
        cx.notify();
    }

    fn close_tab(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if self.tab_order.len() <= 1 {
            return;
        }
        let Some(position) = self.tab_order.iter().position(|id| *id == tab_id) else {
            return;
        };
        let old_active_id = self.active_tab_id;
        if tab_id == old_active_id {
            let neighbor_id = if position > 0 {
                self.tab_order[position - 1]
            } else {
                self.tab_order[position + 1]
            };
            let Some(mut next) = self.inactive_tabs.remove(&neighbor_id) else {
                return;
            };
            hide_mermaid_views(&mut self.mermaid_views, cx);
            self.swap_active_tab_state(&mut next);
            next.id = old_active_id;
            self.active_tab_id = neighbor_id;
            self.tab_order.remove(position);
            self.dashboard_open = false;
            self.new_message_landing = None;
            self.restore_active_unread_after_tab_switch(cx);
            if self.detail_view == SessionDetailView::Timeline {
                self.ensure_timeline(cx);
            }
            drop(next);
        } else {
            if let Some(mut closed) = self.inactive_tabs.remove(&tab_id) {
                hide_mermaid_views(&mut closed.mermaid_views, cx);
                drop(closed);
            }
            self.tab_order.remove(position);
        }
        cx.notify();
    }

    fn select_app(&mut self, app_type: AppType, cx: &mut Context<Self>) {
        if let Some(tab_id) = self.find_tab_by_app(app_type) {
            if tab_id != self.active_tab_id {
                self.switch_to_tab(tab_id, cx);
            } else if self.dashboard_open {
                self.dashboard_open = false;
                cx.notify();
            }
            return;
        }
        if self.selected_app == app_type {
            return;
        }
        self.group_visible_counts.clear();
        self.selected_app = app_type;
        self.load_sessions(cx);
    }

    fn reset_detail(&mut self, cx: &mut Context<Self>) {
        self.agent_search_landing = None;
        self.copied_metadata = None;
        self.search_landing = None;
        self.search_landing_scroll_pending = false;
        self.session_search = SessionSearch::default();
        self.unread_message_count = 0;
        self.pending_unread_reveal = false;
        self.new_message_landing = None;
        self.detail_generation += 1;
        self.selected_session_id = None;
        self.error = None;
        self.loading_detail = false;
        self.refreshing_detail = false;
        self.detail_source_signature = None;
        self.detail = None;
        self.timeline = None;
        self.timeline_source = None;
        self.timeline_children.clear();
        self.timeline_children_signature = None;
        self.timeline_children_loaded = false;
        self.timeline_loading = false;
        self.timeline_collapsed.clear();
        self.timeline_selected = None;
        self.timeline_scroll = UniformListScrollHandle::new();
        self.conversation_cache = ConversationCache::default();
        self.workspace_preview = None;
        self.preview_subscription = None;
        self.preview_open = false;
        self.preview_icon_transition = None;
        self.expanded_messages.clear();
        self.user_context_expanded.clear();
        self.claude_xml_expanded.clear();
        self.navigator_active_message = None;
        self.navigator_focus = None;
        self.navigator_previous_focus = None;
        self.navigator_start = None;
        self.navigator_motion = None;
        self.navigator_wheel = 0.;
        hide_mermaid_views(&mut self.mermaid_views, cx);
        self.mermaid_prepared_for = Default::default();
        self.conversation_state
            .update(cx, |state, cx| state.reset(0, cx));
    }

    fn select_session(&mut self, session_id: String, cx: &mut Context<Self>) {
        let ancestors = ancestor_session_ids(&self.sessions, &session_id);
        if self
            .parent_conversations
            .iter()
            .any(|saved| saved.session_id == session_id || ancestors.contains(&saved.session_id))
            || self
                .detail
                .as_ref()
                .is_some_and(|detail| ancestors.contains(&detail.session.id))
        {
            self.open_sub_agent(&session_id, cx);
            return;
        }
        self.parent_conversations.clear();
        self.load_session(session_id, cx);
    }

    fn load_session(&mut self, session_id: String, cx: &mut Context<Self>) {
        if self.companion_mode {
            self.load_companion_session(self.selected_app, session_id, cx);
            return;
        }
        let ancestors = ancestor_session_ids(&self.sessions, &session_id);
        for parent_id in &ancestors {
            self.expanded_parents.insert(parent_id.clone());
        }
        let root_id = ancestors.last().unwrap_or(&session_id);
        if let Some(root) = self.sessions.iter().find(|session| session.id == *root_id) {
            let key = self.session_group_key(root);
            self.collapsed_groups.remove(&key);
            // A new navigation to a hidden session may reveal it after a pagination reset.
            if !self.session_rows().iter().any(|row| {
                matches!(row, SessionListRow::Session { session, .. } if session.id == *root_id)
            }) {
                self.group_visible_counts.remove(&key);
            }
        }
        let unread = self.session_unread.get(&session_id).copied().unwrap_or(0);
        self.reset_detail(cx);
        self.selected_session_id = Some(session_id.clone());
        self.pending_unread_reveal = unread > 0;
        self.session_unread.remove(&session_id);
        self.loading_detail = true;
        cx.notify();
        let generation = self.detail_generation;
        let tab_id = self.active_tab_id;
        let Some(provider) = self.registry.get(self.selected_app) else {
            return;
        };
        let source_signature = self
            .sessions
            .iter()
            .find(|session| {
                session.id == session_id || session.uuid.as_deref() == Some(&session_id)
            })
            .and_then(|session| subtree_source_signature(session, &self.sessions));
        let sessions = self.sessions.clone();
        let task = cx.background_executor().spawn(async move {
            (
                source_signature,
                provider
                    .session_detail_with_usage_from_sessions(&session_id, &sessions)
                    .map_err(|error| error.to_string()),
            )
        });
        cx.spawn(async move |this, cx| {
            let (source_signature, result) = task.await;
            let Some(this) = this.upgrade() else { return };
            this.update(cx, |this, cx| {
                if this.active_tab_id != tab_id {
                    this.handle_inactive_detail_result(
                        tab_id,
                        generation,
                        source_signature,
                        result,
                        true,
                        cx,
                    );
                    return;
                }
                if this.detail_generation != generation {
                    return;
                }
                this.loading_detail = false;
                let reveal_unread = std::mem::replace(&mut this.pending_unread_reveal, false);
                match result {
                    Ok(Some(detail)) => {
                        this.detail_source_signature = with_linked_pi_signature(
                            source_signature,
                            this.selected_app,
                            Some(&detail),
                        );
                        let last_message = detail.messages.len().checked_sub(1);
                        let count = conversation_turn_count(&detail.messages, this.selected_app);
                        this.navigator_active_message =
                            detail.messages.iter().position(is_navigable_user_message);
                        this.detail = Some(Arc::new(detail));
                        this.conversation_state.update(cx, |state, cx| {
                            state.reset(count, cx);
                            if count > 0 {
                                if reveal_unread {
                                    state.scroll_to_end(cx);
                                } else {
                                    let _ = state.scroll_to_item(0, cx);
                                }
                            }
                        });
                        if reveal_unread {
                            this.new_message_landing =
                                last_message.map(|index| (index, Instant::now()));
                        }
                        if this.detail_view == SessionDetailView::Timeline {
                            this.ensure_timeline(cx);
                        }
                        this.finish_agent_search_landing(cx);
                    }
                    Ok(None) => this.error = Some("Session was not found".into()),
                    Err(error) => this.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn refresh_selected_detail(&mut self, cx: &mut Context<Self>) {
        if self.loading_detail || self.refreshing_detail {
            return;
        }
        let Some(session_id) = self.selected_session_id.clone() else {
            return;
        };
        let current_signature = self
            .sessions
            .iter()
            .find(|session| {
                session.id == session_id || session.uuid.as_deref() == Some(&session_id)
            })
            .and_then(|session| subtree_source_signature(session, &self.sessions));
        let current_signature =
            with_linked_pi_signature(current_signature, self.selected_app, self.detail.as_deref());
        let pending_plan = self.selected_app == AppType::CodeBuddy
            && self.detail.as_ref().is_some_and(|detail| {
                detail.messages.iter().any(|message| {
                    message
                        .metadata
                        .get("codebuddyPendingPlan")
                        .and_then(serde_json::Value::as_bool)
                        == Some(true)
                })
            });
        let has_unlisted_children = self.detail.as_ref().is_some_and(|detail| {
            detail
                .messages
                .iter()
                .filter_map(|message| message.sub_agent_session_id.as_deref())
                .any(|id| {
                    !self
                        .sessions
                        .iter()
                        .any(|session| session.id == id || session.uuid.as_deref() == Some(id))
                })
        });
        if !has_unlisted_children
            && !pending_plan
            && current_signature.is_some()
            && current_signature == self.detail_source_signature
        {
            return;
        }
        let Some(provider) = self.registry.get(self.selected_app) else {
            return;
        };
        self.refreshing_detail = true;
        let generation = self.detail_generation;
        let tab_id = self.active_tab_id;
        let sessions = self.sessions.clone();
        let task = cx.background_executor().spawn(async move {
            (
                current_signature,
                provider
                    .session_detail_with_usage_from_sessions(&session_id, &sessions)
                    .map_err(|error| error.to_string()),
            )
        });
        cx.spawn(async move |this, cx| {
            let (source_signature, result) = task.await;
            let Some(this) = this.upgrade() else { return };
            this.update(cx, |this, cx| {
                if this.active_tab_id != tab_id {
                    this.handle_inactive_detail_result(
                        tab_id,
                        generation,
                        source_signature,
                        result,
                        false,
                        cx,
                    );
                    return;
                }
                if this.detail_generation != generation {
                    return;
                }
                this.refreshing_detail = false;
                if let Ok(Some(detail)) = result {
                    this.detail_source_signature = with_linked_pi_signature(
                        source_signature,
                        this.selected_app,
                        Some(&detail),
                    );
                    let previous_count = this
                        .detail
                        .as_ref()
                        .map(|detail| conversation_turn_count(&detail.messages, this.selected_app))
                        .unwrap_or_default();
                    let next_count = conversation_turn_count(&detail.messages, this.selected_app);
                    if this.detail.as_deref() != Some(&detail) {
                        if this.detail.as_ref().is_some_and(|previous| {
                            mermaid_sources_changed(&previous.messages, &detail.messages)
                        }) {
                            hide_mermaid_views(&mut this.mermaid_views, cx);
                            this.mermaid_prepared_for = Default::default();
                        }
                        let next_unread = unread_after_refresh(
                            this.unread_message_count,
                            this.detail
                                .as_ref()
                                .map_or(0, |detail| detail.messages.len()),
                            detail.messages.len(),
                            !this.conversation_state.read(cx).is_following_tail(),
                        );
                        this.set_active_unread(next_unread);
                        this.detail = Some(Arc::new(detail));
                        this.conversation_state.update(cx, |state, cx| {
                            update_conversation_scroll(state, previous_count, next_count, cx);
                        });
                        if this.detail_view == SessionDetailView::Timeline {
                            this.ensure_timeline(cx);
                        }
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn ensure_timeline(&mut self, cx: &mut Context<Self>) {
        let Some(detail) = self.detail.clone() else {
            return;
        };
        if self.timeline_loading {
            return;
        }
        if self
            .timeline_source
            .as_ref()
            .is_some_and(|source| source.ptr_eq(&Arc::downgrade(&detail)))
            && self.timeline.is_some()
        {
            return;
        }
        let signature = self
            .sessions
            .iter()
            .find(|session| {
                session.id == detail.session.id
                    || session.uuid.as_deref() == Some(detail.session.id.as_str())
            })
            .and_then(|session| subtree_source_signature(session, &self.sessions));
        // Rebuild off the UI thread so large sessions never stall live refresh.
        let reuse_children =
            self.timeline_children_loaded && signature == self.timeline_children_signature;
        let Some(provider) = self.registry.get(self.selected_app) else {
            if reuse_children {
                let timeline = yes_core::timeline::build_timeline(
                    &detail,
                    self.timeline_children.iter().map(|child| child.as_ref()),
                );
                self.timeline = Some(Arc::new(timeline));
                self.timeline_source = Some(Arc::downgrade(&detail));
                self.refresh_timeline_selection();
                cx.notify();
                return;
            }
            let timeline = yes_core::timeline::build_timeline(&detail, std::iter::empty());
            self.timeline = Some(Arc::new(timeline));
            self.timeline_source = Some(Arc::downgrade(&detail));
            self.timeline_children_loaded = true;
            self.timeline_children_signature = signature;
            self.refresh_timeline_selection();
            cx.notify();
            return;
        };
        self.timeline_loading = true;
        let generation = self.detail_generation;
        let tab_id = self.active_tab_id;
        let sessions = self.sessions.clone();
        let cached_children = self.timeline_children.clone();
        let expected_root = detail.clone();
        let root = detail;
        let task = cx.background_executor().spawn(async move {
            let children = if reuse_children {
                cached_children
            } else {
                crate::session_export::collect_bundle(root.clone(), sessions, provider)
                    .map(|bundle| bundle.details.into_iter().skip(1).collect::<Vec<_>>())
                    .unwrap_or_default()
            };
            let timeline = yes_core::timeline::build_timeline(
                &root,
                children.iter().map(|child| child.as_ref()),
            );
            (signature, children, timeline)
        });
        cx.spawn(async move |this, cx| {
            let (signature, children, timeline) = task.await;
            let Some(this) = this.upgrade() else { return };
            this.update(cx, |this, cx| {
                if this.active_tab_id != tab_id {
                    let Some(tab) = this.inactive_tabs.get_mut(&tab_id) else {
                        return;
                    };
                    if tab.detail_generation != generation {
                        return;
                    }
                    tab.timeline_loading = false;
                    tab.timeline_children = children;
                    tab.timeline_children_signature = signature;
                    tab.timeline_children_loaded = true;
                    let Some(detail) = tab.detail.clone() else {
                        return;
                    };
                    if !Arc::ptr_eq(&detail, &expected_root) {
                        tab.timeline = None;
                        tab.timeline_source = None;
                        cx.notify();
                        return;
                    }
                    tab.timeline = Some(Arc::new(timeline));
                    tab.timeline_source = Some(Arc::downgrade(&detail));
                    if let Some(mut selection) = tab.timeline_selected.take()
                        && let Some(timeline) = tab.timeline.as_ref()
                        && let Some(step) = crate::timeline::resolve_step(timeline, &selection.path)
                    {
                        selection.step = step.selection_copy();
                        tab.timeline_selected = Some(selection);
                    }
                    cx.notify();
                    return;
                }
                if this.detail_generation != generation {
                    return;
                }
                this.timeline_loading = false;
                this.timeline_children = children;
                this.timeline_children_signature = signature;
                this.timeline_children_loaded = true;
                let Some(detail) = this.detail.clone() else {
                    return;
                };
                if !Arc::ptr_eq(&detail, &expected_root) {
                    // The detail changed while this build ran; rebuild on the background executor.
                    this.ensure_timeline(cx);
                    cx.notify();
                    return;
                }
                this.timeline = Some(Arc::new(timeline));
                this.timeline_source = Some(Arc::downgrade(&detail));
                this.refresh_timeline_selection();
                cx.notify();
            });
        })
        .detach();
    }

    fn refresh_timeline_selection(&mut self) {
        let Some(mut selection) = self.timeline_selected.take() else {
            return;
        };
        if let Some(timeline) = self.timeline.as_ref()
            && let Some(step) = crate::timeline::resolve_step(timeline, &selection.path)
        {
            selection.step = step.selection_copy();
            self.timeline_selected = Some(selection);
        }
    }

    pub(crate) fn select_timeline_step(
        &mut self,
        path: Vec<usize>,
        provider: AppType,
        cx: &mut Context<Self>,
    ) {
        if self
            .timeline_selected
            .as_ref()
            .is_some_and(|selection| selection.path == path)
        {
            self.timeline_selected = None;
            cx.notify();
            return;
        }
        let opening = self.timeline_selected.is_none();
        let Some(step) = self
            .timeline
            .as_ref()
            .and_then(|timeline| crate::timeline::resolve_step(timeline, &path))
            .map(|step| step.selection_copy())
        else {
            return;
        };
        if opening {
            self.timeline_drawer_generation = self.timeline_drawer_generation.wrapping_add(1);
        }
        self.timeline_selected = Some(crate::timeline::TimelineSelection {
            path,
            step,
            provider,
        });
        cx.notify();
    }

    pub(crate) fn clear_timeline_selection(&mut self, cx: &mut Context<Self>) {
        self.timeline_selected = None;
        cx.notify();
    }

    fn timeline_step_provider(&self, step: &yes_core::timeline::TimelineStep) -> AppType {
        if let Some(detail) = self.detail.as_ref()
            && (detail.session.id == step.session_id
                || detail.session.uuid.as_deref() == Some(step.session_id.as_str()))
        {
            return detail.session.app_type;
        }
        self.timeline_children
            .iter()
            .find(|child| {
                child.session.id == step.session_id
                    || child.session.uuid.as_deref() == Some(step.session_id.as_str())
            })
            .map(|child| child.session.app_type)
            .unwrap_or(self.selected_app)
    }

    pub(crate) fn step_timeline_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(timeline) = self.timeline.clone() else {
            return;
        };
        let paths = crate::timeline::visible_step_paths(&timeline, &self.timeline_collapsed);
        if paths.is_empty() {
            return;
        }
        let current = self
            .timeline_selected
            .as_ref()
            .and_then(|selection| paths.iter().position(|path| *path == selection.path));
        if current.is_none() {
            self.timeline_drawer_generation = self.timeline_drawer_generation.wrapping_add(1);
        }
        let next_index = match current {
            Some(index) => (index as isize + delta).clamp(0, (paths.len() - 1) as isize) as usize,
            None if delta >= 0 => 0,
            None => paths.len() - 1,
        };
        let Some(path) = paths.get(next_index).cloned() else {
            return;
        };
        let Some(step) =
            crate::timeline::resolve_step(&timeline, &path).map(|step| step.selection_copy())
        else {
            return;
        };
        let provider = self.timeline_step_provider(&step);
        self.timeline_selected = Some(crate::timeline::TimelineSelection {
            path,
            step,
            provider,
        });
        cx.notify();
    }

    pub(crate) fn toggle_timeline_group(&mut self, session_id: &str, cx: &mut Context<Self>) {
        if !self.timeline_collapsed.remove(session_id) {
            self.timeline_collapsed.insert(session_id.to_owned());
        }
        cx.notify();
    }

    pub(crate) fn set_timeline_groups_collapsed(
        &mut self,
        collapsed: bool,
        session_ids: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        if collapsed {
            self.timeline_collapsed.extend(session_ids);
        } else {
            for session_id in session_ids {
                self.timeline_collapsed.remove(&session_id);
            }
        }
        cx.notify();
    }

    fn start_live_refresh(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(5)).await;
                if this
                    .update(cx, |this, cx| {
                        this.live_refresh_tick = this.live_refresh_tick.wrapping_add(1);
                        this.refresh_sessions(cx);
                        this.refresh_selected_detail(cx);
                        if this.preview_open {
                            if let Some(preview) = &this.workspace_preview {
                                preview.update(cx, |preview, cx| preview.check_for_changes(cx));
                            }
                        }
                        if this.live_refresh_tick % 5 == 0 {
                            let inactive_ids = this
                                .tab_order
                                .iter()
                                .copied()
                                .filter(|tab_id| *tab_id != this.active_tab_id)
                                .collect::<Vec<_>>();
                            for tab_id in inactive_ids {
                                this.refresh_inactive_sessions(tab_id, cx);
                                this.refresh_inactive_detail(tab_id, cx);
                            }
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    pub fn open_sub_agent(&mut self, session_id: &str, cx: &mut Context<Self>) {
        let id = self
            .sessions
            .iter()
            .find(|session| session.id == session_id || session.uuid.as_deref() == Some(session_id))
            .map(|session| session.id.clone())
            .unwrap_or_else(|| session_id.to_owned());
        if self.selected_session_id.as_deref() == Some(&id) {
            return;
        }
        if let Some(index) = self
            .parent_conversations
            .iter()
            .rposition(|saved| saved.session_id == id)
        {
            let saved = self.parent_conversations.remove(index);
            self.parent_conversations.truncate(index);
            self.reset_detail(cx);
            self.selected_session_id = Some(saved.session_id);
            self.detail = Some(saved.detail);
            self.conversation_state = saved.scroll;
            self.observe_conversation_scroll(cx);
            self.expanded_messages = saved.expanded_messages;
            self.user_context_expanded = saved.user_context_expanded;
            self.claude_xml_expanded = saved.claude_xml_expanded;
            self.set_active_unread(saved.unread);
            self.navigator_active_message = saved.active_message;
            self.detail_source_signature = saved.source_signature;
            if self.detail_view == SessionDetailView::Timeline {
                self.ensure_timeline(cx);
            }
            // Refresh changed content through the normal anchor-preserving update path.
            self.refresh_selected_detail(cx);
            cx.notify();
            return;
        }
        let ancestors = ancestor_session_ids(&self.sessions, &id);
        if let Some(detail) = self
            .detail
            .as_ref()
            .filter(|detail| ancestors.contains(&detail.session.id))
        {
            self.parent_conversations.push(ParentConversation {
                session_id: detail.session.id.clone(),
                detail: detail.clone(),
                scroll: self.conversation_state.clone(),
                expanded_messages: self.expanded_messages.clone(),
                user_context_expanded: self.user_context_expanded.clone(),
                claude_xml_expanded: self.claude_xml_expanded.clone(),
                unread: self.unread_message_count,
                active_message: self.navigator_active_message,
                source_signature: self.detail_source_signature.clone(),
            });
            self.conversation_state = cx.new(|cx| MessageScrollerState::new(0, cx));
            self.observe_conversation_scroll(cx);
            self.load_session(id, cx);
        } else {
            let retained = self
                .parent_conversations
                .iter()
                .rposition(|saved| ancestors.contains(&saved.session_id))
                .map_or(0, |index| index + 1);
            self.parent_conversations.truncate(retained);
            self.load_session(id, cx);
        }
    }

    pub(crate) fn toggle_claude_xml(
        &mut self,
        turn_index: usize,
        message_index: usize,
        item_indices: Vec<usize>,
        expanded: bool,
        cx: &mut Context<Self>,
    ) {
        for index in item_indices {
            self.claude_xml_expanded
                .insert((message_index, index), expanded);
        }
        self.conversation_state.update(cx, |state, cx| {
            let _ = state.remeasure_items(turn_index..turn_index + 1, cx);
        });
        cx.notify();
    }

    pub(crate) fn toggle_user_context(
        &mut self,
        message_index: usize,
        turn_index: usize,
        cx: &mut Context<Self>,
    ) {
        if !self.user_context_expanded.remove(&message_index) {
            self.user_context_expanded.insert(message_index);
        }
        self.conversation_state.update(cx, |state, cx| {
            let _ = state.remeasure_items(turn_index..turn_index + 1, cx);
        });
        cx.notify();
    }

    pub fn toggle_message(
        &mut self,
        message_index: usize,
        turn_index: usize,
        cx: &mut Context<Self>,
    ) {
        if !self.expanded_messages.remove(&message_index) {
            self.expanded_messages.insert(message_index);
        }
        self.conversation_state.update(cx, |state, cx| {
            let _ = state.remeasure_items(turn_index..turn_index + 1, cx);
        });
        cx.notify();
    }

    fn toggle_settings(&mut self, cx: &mut Context<Self>) {
        self.settings_open = !self.settings_open;
        cx.notify();
    }

    fn set_default_app(&mut self, app_type: AppType, cx: &mut Context<Self>) {
        self.settings.default_app = Some(app_type);
        self.save_settings();
        cx.notify();
    }

    fn app_is_available(&self, app: AppType) -> bool {
        self.registry
            .get(app)
            .is_some_and(|provider| provider.is_available())
    }

    fn commit_visibility_change(&mut self, cx: &mut Context<Self>) {
        if self
            .settings
            .default_app
            .is_some_and(|app| !self.settings.is_app_visible(app))
        {
            self.settings.default_app = Some(self.settings.effective_default_app());
        }
        self.save_settings();
        if self.tab_order.len() <= 1 && !self.settings.is_app_visible(self.selected_app) {
            let app = self.settings.effective_default_app();
            self.select_app(app, cx);
        }
        cx.notify();
    }

    fn set_app_visibility(&mut self, app: AppType, visible: bool, cx: &mut Context<Self>) {
        if visible {
            self.settings.hidden_apps.retain(|hidden| *hidden != app);
        } else {
            if self.settings.is_app_visible(app) && self.settings.visible_apps().len() <= 1 {
                cx.notify();
                return;
            }
            if !self.settings.hidden_apps.contains(&app) {
                self.settings.hidden_apps.push(app);
            }
        }
        self.commit_visibility_change(cx);
    }

    fn toggle_app_visibility(&mut self, app: AppType, cx: &mut Context<Self>) {
        let visible = self.settings.is_app_visible(app);
        self.set_app_visibility(app, !visible, cx);
    }

    fn show_only_installed_apps(&mut self, cx: &mut Context<Self>) {
        let unavailable = AppType::ALL
            .into_iter()
            .filter(|app| !self.app_is_available(*app))
            .collect::<Vec<_>>();
        if unavailable.len() == AppType::ALL.len() {
            cx.notify();
            return;
        }
        self.settings.hidden_apps = unavailable;
        self.commit_visibility_change(cx);
    }

    fn show_all_apps(&mut self, cx: &mut Context<Self>) {
        self.settings.hidden_apps.clear();
        self.commit_visibility_change(cx);
    }

    fn set_terminal(&mut self, terminal: PreferredTerminal, cx: &mut Context<Self>) {
        self.settings.preferred_terminal = terminal;
        self.save_settings();
        cx.notify();
    }

    fn set_chat_layout(&mut self, layout: ChatLayout, cx: &mut Context<Self>) {
        self.settings.chat_layout = layout;
        self.save_settings();
        self.conversation_state
            .update(cx, |state, cx| state.remeasure(cx));
        for tab in self.inactive_tabs.values() {
            tab.conversation_state
                .update(cx, |state, cx| state.remeasure(cx));
        }
        cx.notify();
    }

    fn set_content_width(&mut self, width: ContentWidth, cx: &mut Context<Self>) {
        self.settings.content_width = width;
        self.save_settings();
        self.conversation_state
            .update(cx, |state, cx| state.remeasure(cx));
        for tab in self.inactive_tabs.values() {
            tab.conversation_state
                .update(cx, |state, cx| state.remeasure(cx));
        }
        cx.notify();
    }

    fn set_language(&mut self, language: Language, cx: &mut Context<Self>) {
        self.settings.language = language;
        crate::commands::update_menus(language, cx);
        if let Some(dashboard) = &self.dashboard {
            dashboard.update(cx, |dashboard, cx| dashboard.set_language(language, cx));
        }
        if let Some(preview) = &self.workspace_preview {
            preview.update(cx, |preview, cx| preview.set_language(language, cx));
        }
        hide_mermaid_views(&mut self.mermaid_views, cx);
        self.mermaid_prepared_for = Default::default();
        for tab in self.inactive_tabs.values_mut() {
            if let Some(preview) = &tab.workspace_preview {
                preview.update(cx, |preview, cx| preview.set_language(language, cx));
            }
            hide_mermaid_views(&mut tab.mermaid_views, cx);
            tab.mermaid_prepared_for = Default::default();
        }
        self.save_settings();
        cx.notify();
    }

    fn set_theme(&mut self, theme: ThemePreference, window: &mut Window, cx: &mut Context<Self>) {
        self.settings.theme = theme;
        Self::configure_theme(theme, window, cx);
        hide_mermaid_views(&mut self.mermaid_views, cx);
        self.mermaid_prepared_for = Default::default();
        for tab in self.inactive_tabs.values_mut() {
            hide_mermaid_views(&mut tab.mermaid_views, cx);
            tab.mermaid_prepared_for = Default::default();
        }
        self.save_settings();
        cx.notify();
    }

    fn sidebar_icon_scale(&self) -> f32 {
        let target = if self.settings.sidebar_collapsed {
            -1.
        } else {
            1.
        };
        let Some((started, from)) = self.sidebar_icon_transition else {
            return target;
        };
        let progress = (started.elapsed().as_secs_f32() / 0.2).min(1.);
        from + (target - from) * ease_in_out(progress)
    }

    fn preview_icon_scale(&self) -> f32 {
        let target = if self.preview_open { -1. } else { 1. };
        let Some((started, from)) = self.preview_icon_transition else {
            return target;
        };
        let progress = (started.elapsed().as_secs_f32() / 0.2).min(1.);
        from + (target - from) * ease_in_out(progress)
    }

    fn open_dashboard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings_open = false;
        self.agent_search = AgentSearch::default();
        self.session_search = SessionSearch::default();
        hide_mermaid_views(&mut self.mermaid_views, cx);
        self.mermaid_prepared_for = Default::default();
        if self.dashboard.is_none() {
            let registry = self.registry.clone();
            let language = self.settings.language;
            let dashboard =
                cx.new(|cx| crate::dashboard::Dashboard::new(registry, language, window, cx));
            self.dashboard_subscription = Some(cx.subscribe(&dashboard, |this, _, event, cx| {
                match event {
                    crate::dashboard::DashboardEvent::Close => this.dashboard_open = false,
                    crate::dashboard::DashboardEvent::OpenSession(app, id) => {
                        if let Some(tab_id) = this.find_tab_by_app(*app) {
                            this.dashboard_open = false;
                            if tab_id != this.active_tab_id {
                                this.switch_to_tab(tab_id, cx);
                            }
                            if this.loading_sessions {
                                this.dashboard_session = Some((*app, id.clone()));
                            } else {
                                this.select_session(id.clone(), cx);
                            }
                        } else {
                            this.dashboard_open = false;
                            this.dashboard_session = Some((*app, id.clone()));
                            this.select_app(*app, cx);
                        }
                    }
                }
                cx.notify();
            }));
            self.dashboard = Some(dashboard);
        }
        self.dashboard_open = true;
        if let Some(dashboard) = &self.dashboard {
            dashboard.update(cx, |dashboard, cx| {
                dashboard.set_language(self.settings.language, cx);
                dashboard.refresh(cx);
            });
        }
        cx.notify();
    }

    fn render_header(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self
            .parent_transition
            .as_ref()
            .is_some_and(|(_, started, _)| started.elapsed() < Duration::from_millis(160))
        {
            window.request_animation_frame();
        }
        if self
            .navigator_motion
            .is_some_and(|started| started.elapsed() < Duration::from_millis(140))
        {
            window.request_animation_frame();
        }

        if self
            .sidebar_icon_transition
            .is_some_and(|(started, _)| started.elapsed() < Duration::from_millis(200))
        {
            window.request_animation_frame();
        }
        if self
            .preview_icon_transition
            .is_some_and(|(started, _)| started.elapsed() < Duration::from_millis(200))
        {
            window.request_animation_frame();
        }
        let language = self.settings.language;
        div()
            // Traffic lights start at y=18 and are 14pt tall, centered at y=25.
            .h(px(50.))
            .flex_none()
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .pl(px(76.))
            .pr_4()
            .border_b_1()
            .border_color(cx.theme().border.opacity(0.5))
            .bg(cx.theme().background)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        Button::new("toggle-sidebar")
                            .debug_selector(|| "toggle-sidebar".into())
                            .ghost()
                            .compact()
                            .size(px(32.))
                            .child(Icon::new(IconName::PanelLeft).size(px(16.)).transform(
                                Transformation::scale(size(self.sidebar_icon_scale(), 1.)),
                            ))
                            .tooltip(if self.settings.sidebar_collapsed {
                                tr(language, "app.expandSidebar")
                            } else {
                                tr(language, "app.collapseSidebar")
                            })
                            .accessibility_label(if self.settings.sidebar_collapsed {
                                tr(language, "app.expandSidebar")
                            } else {
                                tr(language, "app.collapseSidebar")
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                let from = this.sidebar_icon_scale();
                                this.settings.sidebar_collapsed = !this.settings.sidebar_collapsed;
                                this.sidebar_icon_transition = Some((Instant::now(), from));
                                this.save_settings();
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .text_size(px(16.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(tr(language, "app.title")),
                    )
                    .when(
                        self.settings.sidebar_collapsed && self.tab_order.len() <= 1,
                        |view| {
                            view.child(
                                div()
                                    .debug_selector(|| "collapsed-agent-label".into())
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .text_size(px(14.))
                                    .text_color(cx.theme().muted_foreground)
                                    .child("-")
                                    .child(
                                        Icon::new(ProviderIcon::from(self.selected_app))
                                            .size(px(18.)),
                                    )
                                    .child(self.selected_app.display_name()),
                            )
                        },
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Button::new("open-dashboard")
                            .ghost()
                            .compact()
                            .size(px(32.))
                            .child(Icon::new(IconName::ChartPie).size(px(16.)))
                            .tooltip(tr(language, "dashboard.title"))
                            .accessibility_label(tr(language, "dashboard.title"))
                            .selected(self.dashboard_open)
                            .on_click(cx.listener(|this, _, window, cx| {
                                if this.dashboard_open {
                                    this.dashboard_open = false;
                                    cx.notify();
                                } else {
                                    this.open_dashboard(window, cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("toggle-workspace")
                            .ghost()
                            .compact()
                            .size(px(32.))
                            .disabled(!self.has_workspace() || self.dashboard_open)
                            .child(Icon::new(IconName::PanelLeft).size(px(16.)).transform(
                                Transformation::scale(size(self.preview_icon_scale(), 1.)),
                            ))
                            .tooltip(tr(
                                language,
                                if self.preview_open {
                                    "preview.collapsePanel"
                                } else {
                                    "preview.expandPanel"
                                },
                            ))
                            .accessibility_label(tr(
                                language,
                                if self.preview_open {
                                    "preview.collapsePanel"
                                } else {
                                    "preview.expandPanel"
                                },
                            ))
                            .on_click(
                                cx.listener(|this, _, window, cx| {
                                    this.toggle_workspace(window, cx)
                                }),
                            ),
                    ),
            )
    }

    fn render_tab_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.companion_mode || self.tab_order.len() < 2 {
            return Empty.into_any_element();
        }
        let language = self.settings.language;
        let mut tabs = Vec::new();
        for tab_id in &self.tab_order {
            let Some((app_type, unread, title)) = (if *tab_id == self.active_tab_id {
                Some((
                    self.selected_app,
                    self.unread_message_count,
                    tab_session_title(
                        self.detail.as_deref(),
                        &self.sessions,
                        self.selected_session_id.as_deref(),
                    ),
                ))
            } else {
                self.inactive_tabs.get(tab_id).map(|tab| {
                    (
                        tab.selected_app,
                        tab.unread_message_count,
                        tab_session_title(
                            tab.detail.as_deref(),
                            &tab.sessions,
                            tab.selected_session_id.as_deref(),
                        ),
                    )
                })
            }) else {
                continue;
            };
            let tab_id = *tab_id;
            let active = tab_id == self.active_tab_id && !self.dashboard_open;
            let tooltip = if title.is_empty() {
                app_type.display_name().to_string()
            } else {
                format!("{} · {}", app_type.display_name(), title)
            };
            let close_label = tr(language, "tabs.closeTab");
            let tab_tooltip = tooltip.clone();
            let tab = div()
                .id(("agent-tab", tab_id))
                .debug_selector(move || format!("agent-tab-{}", app_type.as_str()).into())
                .min_w_0()
                .max_w(px(220.))
                .h(px(26.))
                .px_2()
                .rounded_md()
                .flex()
                .items_center()
                .gap_1()
                .cursor_pointer()
                .when(active, |view| {
                    view.bg(cx.theme().sidebar_accent)
                        .text_color(cx.theme().foreground)
                })
                .when(!active, |view| {
                    view.text_color(cx.theme().muted_foreground)
                        .hover(|style| style.bg(cx.theme().accent.opacity(0.35)))
                })
                .tooltip(move |window, cx| Tooltip::new(tab_tooltip.clone()).build(window, cx))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.switch_to_tab(tab_id, cx);
                }))
                .child(
                    Icon::new(ProviderIcon::from(app_type))
                        .size(px(14.))
                        .flex_none(),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(px(12.))
                        .when(active, |view| view.font_weight(FontWeight::MEDIUM))
                        .child(app_type.display_name()),
                )
                .when(unread > 0, |view| {
                    let label = if unread > 99 {
                        "99+".to_string()
                    } else {
                        unread.to_string()
                    };
                    view.child(
                        div()
                            .flex_none()
                            .min_w(px(16.))
                            .h(px(16.))
                            .px(px(4.))
                            .rounded_full()
                            .bg(cx.theme().primary)
                            .text_color(cx.theme().primary_foreground)
                            .text_size(px(10.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(label),
                    )
                })
                .child(
                    Button::new(("close-tab", tab_id))
                        .debug_selector(move || format!("close-tab-{}", app_type.as_str()).into())
                        .flex_none()
                        .ghost()
                        .compact()
                        .size(px(20.))
                        .icon(Icon::new(IconName::Close).size(px(12.)))
                        .tooltip(close_label)
                        .accessibility_label(close_label)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.close_tab(tab_id, cx);
                        })),
                );
            tabs.push(tab.into_any_element());
        }
        let unopened = self.unopened_visible_apps();
        let has_unopened = !unopened.is_empty();
        let owner = cx.weak_entity();
        let add_label = if has_unopened {
            tr(language, "tabs.newTab")
        } else {
            tr(language, "tabs.allVisibleOpen")
        };
        let add_tab = Button::new("add-tab-button")
            .debug_selector(|| "add-tab-button".into())
            .flex_none()
            .ghost()
            .compact()
            .size(px(26.))
            .child(Icon::new(crate::app_assets::AppIcon::TabPlus).size(px(14.)))
            .disabled(!has_unopened)
            .tooltip(add_label)
            .accessibility_label(add_label)
            .dropdown_menu(move |menu, _, _| {
                unopened
                    .iter()
                    .copied()
                    .fold(menu.min_w(px(240.)), |menu, app_type| {
                        let owner = owner.clone();
                        menu.item(
                            PopupMenuItem::element(move |_, _| {
                                div()
                                    .w_full()
                                    .h(px(32.))
                                    .px_2()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .rounded_md()
                                    .text_size(px(14.))
                                    .child(Icon::new(ProviderIcon::from(app_type)).size(px(16.)))
                                    .child(app_type.display_name())
                            })
                            .on_click(move |_, _, cx| {
                                let _ = owner.update(cx, |this, cx| this.open_tab(app_type, cx));
                            }),
                        )
                    })
            });
        div()
            .id("agent-tab-bar")
            .debug_selector(|| "agent-tab-bar".into())
            .h(px(34.))
            .flex_none()
            .w_full()
            .flex()
            .items_center()
            .gap_1()
            .px_2()
            .overflow_hidden()
            .border_b_1()
            .border_color(cx.theme().border.opacity(0.5))
            .bg(cx.theme().background)
            .children(tabs)
            // The sidebar's new-tab button takes over while the sidebar is visible.
            .when(
                (self.settings.sidebar_collapsed || self.dashboard_open) && has_unopened,
                |view| {
                    view.child(
                        div()
                            .flex_none()
                            .with_animation(
                                "tab-bar-add-tab",
                                Animation::new(Duration::from_millis(180))
                                    .with_easing(|t| 1. - (1. - t).powi(3)),
                                |element, phase| element.opacity(phase),
                            )
                            .child(add_tab),
                    )
                },
            )
            .into_any_element()
    }

    fn render_provider_selector(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let owner = cx.weak_entity();
        let selected_app = self.selected_app;
        let visible_apps = self.settings.visible_apps();
        let open_tab_apps = self
            .inactive_tabs
            .values()
            .map(|tab| tab.selected_app)
            .collect::<HashSet<_>>();
        let language = self.settings.language;
        Button::new("provider-selector")
            .outline()
            .w_full()
            .h(px(36.))
            .text_size(px(14.))
            .font_weight(FontWeight::MEDIUM)
            .accessibility_label(self.selected_app.display_name())
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(Icon::new(ProviderIcon::from(self.selected_app)).size(px(16.)))
                    .child(self.selected_app.display_name()),
            )
            .dropdown_caret(true)
            .dropdown_menu(move |menu, _, _| {
                let manage_owner = owner.clone();
                let menu =
                    visible_apps
                        .iter()
                        .copied()
                        .fold(menu.min_w(px(252.)), |menu, app_type| {
                            let owner = owner.clone();
                            let selected = app_type == selected_app;
                            let open_in_another_tab = open_tab_apps.contains(&app_type);
                            menu.item(
                                PopupMenuItem::element(move |_, cx| {
                                    // Bleed through the menu row's horizontal padding so the
                                    // selected highlight matches the row's hover highlight.
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .mx_neg_2()
                                        .h(px(32.))
                                        .px_2()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .rounded_md()
                                        .when(selected, |view| {
                                            view.bg(cx.theme().accent)
                                                .text_color(cx.theme().accent_foreground)
                                        })
                                        .text_size(px(14.))
                                        .child(if selected {
                                            Icon::new(IconName::Check)
                                                .size(px(16.))
                                                .text_color(cx.theme().primary)
                                                .into_any_element()
                                        } else {
                                            div().size(px(16.)).into_any_element()
                                        })
                                        .child(
                                            Icon::new(ProviderIcon::from(app_type)).size(px(16.)),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .truncate()
                                                .child(app_type.display_name()),
                                        )
                                        .when(open_in_another_tab, |view| {
                                            view.child(
                                                div()
                                                    .ml_auto()
                                                    .flex_none()
                                                    .rounded(px(4.))
                                                    .bg(cx.theme().muted)
                                                    .px(px(5.))
                                                    .py(px(1.))
                                                    .text_size(px(10.))
                                                    .text_color(cx.theme().muted_foreground)
                                                    .child(tr(language, "tabs.alreadyOpen")),
                                            )
                                        })
                                })
                                .on_click(move |_, _, cx| {
                                    let _ =
                                        owner.update(cx, |this, cx| this.select_app(app_type, cx));
                                }),
                            )
                        });
                let manage_label = tr(language, "sessions.manageVisibleApps");
                menu.separator().item(
                    PopupMenuItem::element(move |_, _| {
                        div()
                            .flex_1()
                            .min_w_0()
                            .mx_neg_2()
                            .h(px(26.))
                            .px_2()
                            .flex()
                            .items_center()
                            .gap_2()
                            .rounded_md()
                            .text_size(px(14.))
                            .child(Icon::new(IconName::Settings).size(px(16.)))
                            .child(manage_label)
                    })
                    .on_click(move |_, _, cx| {
                        let _ = manage_owner.update(cx, |this, cx| {
                            this.settings_open = true;
                            this.settings_tab = SettingsTab::General;
                            cx.notify();
                        });
                    }),
                )
            })
    }

    fn render_open_new_tab_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let language = self.settings.language;
        let unopened = self.unopened_visible_apps();
        let has_unopened = !unopened.is_empty();
        let owner = cx.weak_entity();
        let tooltip = if has_unopened {
            tr(language, "tabs.openInNewTab")
        } else {
            tr(language, "tabs.allVisibleOpen")
        };
        Button::new("open-new-tab")
            .debug_selector(|| "open-new-tab".into())
            .outline()
            .compact()
            .size(OPEN_NEW_TAB_BUTTON_SIZE)
            .child(Icon::new(crate::app_assets::AppIcon::TabPlus).size(px(16.)))
            .disabled(!has_unopened)
            .tooltip(tooltip)
            .accessibility_label(tooltip)
            .dropdown_menu(move |menu, _, _| {
                unopened
                    .iter()
                    .copied()
                    .fold(menu.min_w(px(240.)), |menu, app_type| {
                        let owner = owner.clone();
                        menu.item(
                            PopupMenuItem::element(move |_, _| {
                                div()
                                    .w_full()
                                    .h(px(32.))
                                    .px_2()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .rounded_md()
                                    .text_size(px(14.))
                                    .child(Icon::new(ProviderIcon::from(app_type)).size(px(16.)))
                                    .child(app_type.display_name())
                            })
                            .on_click(move |_, _, cx| {
                                let _ = owner.update(cx, |this, cx| this.open_tab(app_type, cx));
                            }),
                        )
                    })
            })
    }

    fn session_group_key(&self, session: &Session) -> String {
        match self.session_view_mode {
            SessionViewMode::Date => Local
                .timestamp_millis_opt(session.updated_at)
                .single()
                .map(|value| value.format("%Y-%m-%d").to_string())
                .unwrap_or_else(|| "unknown".into()),
            SessionViewMode::Directory => session_directory_group_key(
                session,
                tr(self.settings.language, "sessions.noDirectory"),
            ),
        }
    }

    fn session_rows(&self) -> Vec<SessionListRow> {
        let mut children = HashMap::<String, Vec<Session>>::new();
        for session in self
            .sessions
            .iter()
            .filter(|session| session.kind == yes_core::model::SessionKind::Subagent)
        {
            if let Some(parent_id) = &session.parent_session_id {
                children
                    .entry(parent_id.clone())
                    .or_default()
                    .push(session.clone());
            }
        }
        for values in children.values_mut() {
            values.sort_by(|left, right| {
                right
                    .created_at
                    .cmp(&left.created_at)
                    .then_with(|| left.id.cmp(&right.id))
            });
        }
        let mut sessions = self
            .sessions
            .iter()
            .filter(|session| session.kind == yes_core::model::SessionKind::Main)
            .cloned()
            .collect::<Vec<_>>();
        sessions.sort_by(|left, right| {
            right
                .created_at
                .cmp(&left.created_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        let mut groups: Vec<(String, Vec<Session>)> = Vec::new();
        for session in sessions {
            let key = self.session_group_key(&session);
            if let Some((_, values)) = groups.iter_mut().find(|(group, _)| *group == key) {
                values.push(session);
            } else {
                groups.push((key, vec![session]));
            }
        }
        let today = Local::now().format("%Y-%m-%d").to_string();
        let yesterday = (Local::now() - chrono::Duration::days(1))
            .format("%Y-%m-%d")
            .to_string();
        let selected_root = self.selected_session_id.as_ref().map(|id| {
            ancestor_session_ids(&self.sessions, id)
                .last()
                .cloned()
                .unwrap_or_else(|| id.clone())
        });
        let mut rows = Vec::new();
        for (key, sessions) in groups {
            let label = match self.session_view_mode {
                SessionViewMode::Date if key == today => {
                    tr(self.settings.language, "sessions.today").into()
                }
                SessionViewMode::Date if key == yesterday => {
                    tr(self.settings.language, "sessions.yesterday").into()
                }
                _ => key.clone(),
            };
            let collapsed = self.collapsed_groups.contains(&key);
            rows.push(SessionListRow::Header {
                key: key.clone(),
                label,
                collapsed,
            });
            if !collapsed {
                // Keep sessions opened from search visible, including a subagent's root.
                let selected_count = sessions
                    .iter()
                    .position(|session| selected_root.as_deref() == Some(session.id.as_str()))
                    .map_or(0, |index| {
                        SESSION_GROUP_INITIAL_COUNT
                            + (index + 1)
                                .saturating_sub(SESSION_GROUP_INITIAL_COUNT)
                                .div_ceil(SESSION_GROUP_PAGE_SIZE)
                                * SESSION_GROUP_PAGE_SIZE
                    });
                let visible_count = self
                    .group_visible_counts
                    .get(&key)
                    .copied()
                    .unwrap_or(SESSION_GROUP_INITIAL_COUNT.max(selected_count));
                let has_more = sessions.len() > visible_count;
                for session in sessions.into_iter().take(visible_count) {
                    append_session_tree(&mut rows, session, 0, &children, &self.expanded_parents);
                }
                if has_more {
                    rows.push(SessionListRow::ShowMore { key, visible_count });
                }
            }
        }
        rows
    }

    fn toggle_group(&mut self, key: &str, cx: &mut Context<Self>) {
        if !self.collapsed_groups.remove(key) {
            self.collapsed_groups.insert(key.to_owned());
        }
        cx.notify();
    }

    fn expand_all_groups(&mut self, cx: &mut Context<Self>) {
        self.collapsed_groups.clear();
        cx.notify();
    }

    fn collapse_all_groups(&mut self, cx: &mut Context<Self>) {
        self.collapsed_groups = self
            .sessions
            .iter()
            .filter(|session| session.kind == yes_core::model::SessionKind::Main)
            .map(|session| self.session_group_key(session))
            .collect();
        // Explicit limits also reset groups containing a selected session on a later page.
        self.group_visible_counts = self
            .collapsed_groups
            .iter()
            .map(|key| (key.clone(), SESSION_GROUP_INITIAL_COUNT))
            .collect();
        cx.notify();
    }

    fn toggle_parent(&mut self, id: &str, cx: &mut Context<Self>) {
        let expanding = !self.expanded_parents.contains(id);
        self.parent_transition = Some((id.to_owned(), Instant::now(), expanding));
        if !self.expanded_parents.remove(id) {
            self.expanded_parents.insert(id.to_owned());
        }
        cx.notify();
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        let language = self.settings.language;
        let sessions = self.sessions.clone();
        let selected = self.selected_session_id.clone();
        let loading = self.loading_sessions;
        let main_count = sessions
            .iter()
            .filter(|session| session.kind == yes_core::model::SessionKind::Main)
            .count();
        let sub_agent_count = sessions.len().saturating_sub(main_count);
        let message_count = sessions
            .iter()
            .map(|session| session.message_count)
            .sum::<usize>();
        let stats_summary = match (self.selected_app, language) {
            (AppType::WorkBuddy, _) => tr(language, "sessions.statsWithoutMessages")
                .replace("{sessions}", &format_count(main_count))
                .replace("{subagents}", &format_count(sub_agent_count)),
            (_, Language::Zh) => format!(
                "会话: {}  ·  子代理: {}  ·  消息: {}",
                format_count(main_count),
                format_count(sub_agent_count),
                format_count(message_count)
            ),
            (_, Language::En) => format!(
                "Sessions: {}  ·  Sub-agents: {}  ·  Messages: {}",
                format_count(main_count),
                format_count(sub_agent_count),
                format_count(message_count)
            ),
        };
        let available = self
            .registry
            .get(self.selected_app)
            .is_some_and(|provider| provider.is_available());
        let rows = Arc::new(self.session_rows());
        let view_mode = self.session_view_mode;
        let expanded_parents = self.expanded_parents.clone();
        let parent_transition = self.parent_transition.clone();
        let session_unread = self.session_unread.clone();
        let marquee_session_id = self.marquee_session_id.clone();
        let marquee_enabled = self.settings.enable_title_marquee;
        let group_keys = sessions
            .iter()
            .filter(|session| session.kind == yes_core::model::SessionKind::Main)
            .map(|session| self.session_group_key(session))
            .collect::<HashSet<_>>();
        let directory_root = directory_group_root(&group_keys);
        let all_expanded = group_keys
            .iter()
            .all(|key| !self.collapsed_groups.contains(key));
        let all_collapsed = !group_keys.is_empty()
            && group_keys
                .iter()
                .all(|key| self.collapsed_groups.contains(key));
        div()
            .debug_selector(|| "sessions-sidebar".into())
            .w_full()
            .min_w_0()
            .h_full()
            .v_flex()
            .min_h_0()
            .border_r_1()
            .border_color(cx.theme().sidebar_border)
            .bg(cx.theme().sidebar.opacity(0.5))
            .child(
                div()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(cx.theme().sidebar_border.opacity(0.4))
                    .bg(cx.theme().background)
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(self.render_provider_selector(cx)),
                    )
                    .when(!self.unopened_visible_apps().is_empty(), |view| {
                        view.child(self.render_open_new_tab_button(cx))
                    }),
            )
            .child(
                div()
                    .px_3()
                    .py(px(6.))
                    .flex()
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(cx.theme().sidebar_border.opacity(0.4))
                    .child(
                        div()
                            .id("session-stats-region")
                            .relative()
                            .flex_none()
                            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                                if this.stats_hovered != *hovered {
                                    this.stats_hovered = *hovered;
                                    cx.notify();
                                }
                            }))
                            .child(
                                Button::new("session-stats")
                                    .ghost()
                                    .compact()
                                    .size(px(28.))
                                    .icon(IconName::Info)
                                    .accessibility_label(tr(language, "sessions.statistics")),
                            )
                            .when(self.stats_hovered, |view| {
                                view.child(deferred(
                                    div()
                                        .absolute()
                                        .bottom(px(32.))
                                        .left_0()
                                        .h(px(28.))
                                        .whitespace_nowrap()
                                        .rounded_md()
                                        .border_1()
                                        .border_color(cx.theme().border)
                                        .bg(cx.theme().popover)
                                        .text_color(cx.theme().popover_foreground)
                                        .shadow_md()
                                        .px_3()
                                        .flex()
                                        .items_center()
                                        .text_size(px(14.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .child(stats_summary.clone()),
                                ))
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .rounded_md()
                            .bg(cx.theme().button)
                            .p(px(2.))
                            .child(
                                Button::new("group-date")
                                    .custom(
                                        ButtonCustomVariant::new(cx)
                                            .color(
                                                if self.session_view_mode == SessionViewMode::Date {
                                                    cx.theme().background
                                                } else {
                                                    cx.theme().transparent
                                                },
                                            )
                                            .foreground(
                                                if self.session_view_mode == SessionViewMode::Date {
                                                    cx.theme().primary
                                                } else {
                                                    cx.theme().muted_foreground
                                                },
                                            )
                                            .hover(cx.theme().background.opacity(0.72))
                                            .active(cx.theme().background)
                                            .shadow(
                                                self.session_view_mode == SessionViewMode::Date,
                                            ),
                                    )
                                    .compact()
                                    .h(px(24.))
                                    .px_2()
                                    .text_size(px(10.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .selected(self.session_view_mode == SessionViewMode::Date)
                                    .label(tr(language, "sessions.byDate"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.session_view_mode = SessionViewMode::Date;
                                        this.collapsed_groups.clear();
                                        this.group_visible_counts.clear();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("group-directory")
                                    .custom(
                                        ButtonCustomVariant::new(cx)
                                            .color(
                                                if self.session_view_mode
                                                    == SessionViewMode::Directory
                                                {
                                                    cx.theme().background
                                                } else {
                                                    cx.theme().transparent
                                                },
                                            )
                                            .foreground(
                                                if self.session_view_mode
                                                    == SessionViewMode::Directory
                                                {
                                                    cx.theme().primary
                                                } else {
                                                    cx.theme().muted_foreground
                                                },
                                            )
                                            .hover(cx.theme().background.opacity(0.72))
                                            .active(cx.theme().background)
                                            .shadow(
                                                self.session_view_mode
                                                    == SessionViewMode::Directory,
                                            ),
                                    )
                                    .compact()
                                    .h(px(24.))
                                    .px_2()
                                    .text_size(px(10.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .selected(self.session_view_mode == SessionViewMode::Directory)
                                    .label(tr(language, "sessions.byDirectory"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.session_view_mode = SessionViewMode::Directory;
                                        this.collapsed_groups.clear();
                                        this.group_visible_counts.clear();
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .child(if loading {
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(14.))
                    .text_color(cx.theme().muted_foreground)
                    .child(tr(language, "sessions.loading"))
                    .into_any_element()
            } else if !available {
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(14.))
                    .text_color(cx.theme().muted_foreground)
                    .child(format!(
                        "{} {}",
                        self.selected_app.display_name(),
                        tr(language, "sessions.notInstalled")
                    ))
                    .into_any_element()
            } else if main_count == 0 {
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(14.))
                    .text_color(cx.theme().muted_foreground)
                    .child(tr(language, "sessions.empty"))
                    .into_any_element()
            } else {
                uniform_list(
                    "session-list",
                    rows.len(),
                    cx.processor(move |_this, range: Range<usize>, _window, cx| {
                        range
                            .map(|index| {
                                if let SessionListRow::ShowMore { key, visible_count } =
                                    rows[index].clone()
                                {
                                    return div()
                                        .id(("show-more-wrapper", index))
                                        .pl_4()
                                        .pr_2()
                                        .w_full()
                                        .h(px(36.))
                                        .child(
                                            BaseButton::new(("show-more", index))
                                                .debug_selector(move || {
                                                    format!("session-show-more-{index}").into()
                                                })
                                                .accessibility_label(tr(
                                                    language,
                                                    "sessions.showMore",
                                                ))
                                                .w_full()
                                                .h_full()
                                                .px_2()
                                                .rounded(px(4.))
                                                .flex()
                                                .items_center()
                                                .text_size(px(12.))
                                                .text_color(
                                                    cx.theme().muted_foreground.opacity(0.6),
                                                )
                                                .cursor_pointer()
                                                .hover(|style| {
                                                    style.bg(cx.theme().accent.opacity(0.3))
                                                })
                                                .child(tr(language, "sessions.showMore"))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.group_visible_counts.insert(
                                                        key.clone(),
                                                        visible_count + SESSION_GROUP_PAGE_SIZE,
                                                    );
                                                    cx.notify();
                                                })),
                                        );
                                }
                                let SessionListRow::Session {
                                    session,
                                    depth,
                                    child_count,
                                } = rows[index].clone()
                                else {
                                    let SessionListRow::Header {
                                        key,
                                        label,
                                        collapsed,
                                    } = rows[index].clone()
                                    else {
                                        unreachable!()
                                    };
                                    let (group_label, parent_path) = if view_mode
                                        == SessionViewMode::Directory
                                    {
                                        directory_group_labels(&label, directory_root.as_deref())
                                    } else {
                                        (label, None)
                                    };
                                    let full_path = key.clone();
                                    return div()
                                        .id(("group", index))
                                        .debug_selector(move || {
                                            format!("session-group-{index}").into()
                                        })
                                        .tooltip(move |window, cx| {
                                            Tooltip::new(full_path.clone()).build(window, cx)
                                        })
                                        .w_full()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .h(px(36.))
                                        .px_4()
                                        .rounded_md()
                                        .cursor_pointer()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .hover(|style| style.bg(cx.theme().accent.opacity(0.5)))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.toggle_group(&key, cx)
                                        }))
                                        .child(
                                            div()
                                                .flex()
                                                .flex_1()
                                                .min_w_0()
                                                .items_center()
                                                .gap_2()
                                                .text_size(px(14.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(cx.theme().foreground)
                                                .child(
                                                    Icon::new(match (view_mode, collapsed) {
                                                        (SessionViewMode::Directory, true) => {
                                                            IconName::Folder
                                                        }
                                                        (SessionViewMode::Directory, false) => {
                                                            IconName::FolderOpen
                                                        }
                                                        (_, true) => IconName::ChevronRight,
                                                        (_, false) => IconName::ChevronDown,
                                                    })
                                                    .size(px(16.))
                                                    .when(
                                                        view_mode == SessionViewMode::Directory,
                                                        |icon| {
                                                            icon.text_color(
                                                                cx.theme().muted_foreground,
                                                            )
                                                        },
                                                    ),
                                                )
                                                .child(
                                                    div().min_w_0().truncate().child(group_label),
                                                )
                                                .when_some(parent_path, |view, parent_path| {
                                                    view.child(
                                                        div()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .whitespace_nowrap()
                                                            .text_ellipsis()
                                                            .text_size(px(12.))
                                                            .font_weight(FontWeight::NORMAL)
                                                            .text_color(
                                                                cx.theme()
                                                                    .muted_foreground
                                                                    .opacity(0.6),
                                                            )
                                                            .child(parent_path),
                                                    )
                                                }),
                                        )
                                        .when(index == 0, |view| {
                                            view.child(
                                                div()
                                                    .flex()
                                                    .flex_none()
                                                    .items_center()
                                                    .gap(px(2.))
                                                    .child(
                                                        Button::new("expand-all-groups")
                                                            .debug_selector(|| {
                                                                "expand-all-groups".into()
                                                            })
                                                            .ghost()
                                                            .compact()
                                                            .size(px(24.))
                                                            .icon(IconName::ChevronDown)
                                                            .disabled(
                                                                loading
                                                                    || main_count == 0
                                                                    || all_expanded,
                                                            )
                                                            .tooltip(tr(
                                                                language,
                                                                "sessions.expandAll",
                                                            ))
                                                            .on_click(cx.listener(
                                                                |this, _, _, cx| {
                                                                    cx.stop_propagation();
                                                                    this.expand_all_groups(cx);
                                                                },
                                                            )),
                                                    )
                                                    .child(
                                                        Button::new("collapse-all-groups")
                                                            .debug_selector(|| {
                                                                "collapse-all-groups".into()
                                                            })
                                                            .ghost()
                                                            .compact()
                                                            .size(px(24.))
                                                            .icon(IconName::ChevronUp)
                                                            .disabled(
                                                                loading
                                                                    || main_count == 0
                                                                    || all_collapsed,
                                                            )
                                                            .tooltip(tr(
                                                                language,
                                                                "sessions.collapseAll",
                                                            ))
                                                            .on_click(cx.listener(
                                                                |this, _, _, cx| {
                                                                    cx.stop_propagation();
                                                                    this.collapse_all_groups(cx);
                                                                },
                                                            )),
                                                    ),
                                            )
                                        });
                                };
                                let is_selected = selected.as_deref() == Some(session.id.as_str());
                                let unread_count =
                                    session_unread.get(&session.id).copied().unwrap_or(0);
                                let unread_selector = format!("session-unread-{}", session.id);
                                let is_subagent =
                                    session.kind == yes_core::model::SessionKind::Subagent;
                                let base_title = if session.first_message.is_empty() {
                                    session.file_name.clone()
                                } else {
                                    session.first_message.clone()
                                };
                                let title = sidebar_session_title(&session, base_title);
                                let has_title = !title.trim().is_empty();
                                let generating_title = tr(language, "sessions.generatingTitle");
                                let trailing_agent = if is_subagent {
                                    None
                                } else {
                                    session.agent_type.clone()
                                };
                                let timestamp = Local
                                    .timestamp_millis_opt(session.updated_at)
                                    .single()
                                    .map(|value| value.format("%m/%d %H:%M").to_string())
                                    .unwrap_or_default();
                                let id = session.id.clone();
                                let hovered_id = session.id.clone();
                                let children_expanded = expanded_parents.contains(&session.id);
                                let transition =
                                    parent_transition.as_ref().map(|(id, started, expanding)| {
                                        let t = (started.elapsed().as_secs_f32() / 0.16).min(1.);
                                        (id, 1. - (1. - t).powi(3), *expanding)
                                    });
                                let arrow_progress =
                                    transition.filter(|(id, _, _)| **id == session.id).map_or(
                                        if children_expanded { 1. } else { 0. },
                                        |(_, t, expanding)| {
                                            if expanding { t } else { 1. - t }
                                        },
                                    );
                                let reveal = transition
                                    .filter(|(id, _, expanding)| {
                                        *expanding
                                            && session.parent_session_id.as_ref() == Some(*id)
                                    })
                                    .map_or(1., |(_, t, _)| t);
                                let purple = if cx.theme().mode == ThemeMode::Dark {
                                    rgb(0xd8b4fe)
                                } else {
                                    rgb(0x9333ea)
                                };
                                let purple_hover = if cx.theme().mode == ThemeMode::Dark {
                                    Hsla::from(rgb(0x581c87)).opacity(0.4)
                                } else {
                                    rgb(0xf3e8ff).into()
                                };
                                let parent_id = session.id.clone();
                                let title_width = title
                                    .chars()
                                    .map(|character| if character.is_ascii() { 6.5 } else { 12. })
                                    .sum::<f32>();
                                let accessibility_title = if has_title {
                                    title.clone()
                                } else {
                                    generating_title.to_owned()
                                };
                                let marquee_distance = if has_title {
                                    (title_width - 190.).max(0.)
                                } else {
                                    0.
                                };
                                let should_marquee = has_title
                                    && marquee_enabled
                                    && marquee_session_id.as_deref() == Some(session.id.as_str())
                                    && marquee_distance > 0.;
                                let title_element = if !has_title {
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .whitespace_nowrap()
                                        .text_ellipsis()
                                        .debug_selector(|| "session-title-generating".into())
                                        .child(generating_title)
                                        .with_animation(
                                            ("session-title-generating", index),
                                            Animation::new(Duration::from_millis(1400))
                                                .repeat()
                                                .with_max_fps(30.),
                                            |element, phase| {
                                                let wave = (phase * std::f32::consts::TAU).cos()
                                                    * 0.5
                                                    + 0.5;
                                                element.opacity(0.35 + wave * 0.5)
                                            },
                                        )
                                        .into_any_element()
                                } else if should_marquee {
                                    let duration = 3.5 + marquee_distance / 45.;
                                    div()
                                        .w(px(title_width.max(1.)))
                                        .flex_none()
                                        .whitespace_nowrap()
                                        .child(title)
                                        .with_animation(
                                            ("session-title-marquee", index),
                                            Animation::new(Duration::from_secs_f32(duration))
                                                .repeat()
                                                .with_easing(|phase| {
                                                    if phase < 0.15 {
                                                        0.
                                                    } else if phase > 0.85 {
                                                        1.
                                                    } else {
                                                        (phase - 0.15) / 0.7
                                                    }
                                                }),
                                            move |element, phase| {
                                                element
                                                    .relative()
                                                    .left(px(-marquee_distance * phase))
                                            },
                                        )
                                        .into_any_element()
                                } else {
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .whitespace_nowrap()
                                        .text_ellipsis()
                                        .child(title)
                                        .into_any_element()
                                };
                                let row = BaseButton::new(("session", index))
                                    .accessibility_label(accessibility_title)
                                    .relative()
                                    .w_full()
                                    .max_w_full()
                                    .overflow_hidden()
                                    .h(px(36.))
                                    .px_2()
                                    .when(child_count > 0, |view| view.pr(px(48.)))
                                    .flex()
                                    .items_center()
                                    .justify_start()
                                    .gap_2()
                                    .rounded(px(4.))
                                    .when(is_subagent, |view| {
                                        view.rounded_none().border_l_1().border_color(hsla(
                                            270. / 360.,
                                            0.67,
                                            0.65,
                                            0.6,
                                        ))
                                    })
                                    .cursor_pointer()
                                    .when(is_selected, |view| {
                                        view.bg(cx.theme().sidebar_accent)
                                            .text_color(cx.theme().sidebar_accent_foreground)
                                    })
                                    .when(!is_selected, |view| {
                                        view.text_color(cx.theme().muted_foreground)
                                            .hover(|style| style.bg(cx.theme().accent.opacity(0.3)))
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.select_session(id.clone(), cx)
                                    }))
                                    .when(marquee_enabled, |view| {
                                        view.on_hover(cx.listener(
                                            move |this, hovered: &bool, _, cx| {
                                                if *hovered {
                                                    this.marquee_session_id =
                                                        Some(hovered_id.clone());
                                                } else if this.marquee_session_id.as_deref()
                                                    == Some(hovered_id.as_str())
                                                {
                                                    this.marquee_session_id = None;
                                                }
                                                cx.notify();
                                            },
                                        ))
                                    })
                                    .when(is_selected, |view| {
                                        view.child(
                                            div()
                                                .absolute()
                                                .left_0()
                                                .top_0()
                                                .bottom_0()
                                                .w(px(2.))
                                                .rounded_r_full()
                                                .bg(cx.theme().primary),
                                        )
                                    })
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .text_size(px(12.))
                                            .whitespace_nowrap()
                                            .overflow_hidden()
                                            .when(is_subagent, |view| {
                                                view.child(
                                                    Icon::new(IconName::Bot)
                                                        .size(px(14.))
                                                        .text_color(hsla(
                                                            270. / 360.,
                                                            0.67,
                                                            0.55,
                                                            1.,
                                                        )),
                                                )
                                            })
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .line_height(px(20.))
                                                    .py(px(1.))
                                                    .overflow_hidden()
                                                    .child(title_element),
                                            )
                                            .when_some(trailing_agent, |view, agent| {
                                                view.child(
                                                    div()
                                                        .rounded(px(4.))
                                                        .bg(hsla(270. / 360., 0.67, 0.94, 1.))
                                                        .px(px(6.))
                                                        .py(px(2.))
                                                        .text_size(px(10.))
                                                        .text_color(hsla(
                                                            270. / 360.,
                                                            0.67,
                                                            0.42,
                                                            1.,
                                                        ))
                                                        .child(agent),
                                                )
                                            })
                                            .when(session.archived, |view| {
                                                view.child(
                                                    div()
                                                        .rounded(px(4.))
                                                        .bg(cx.theme().muted)
                                                        .px(px(6.))
                                                        .py(px(2.))
                                                        .text_size(px(10.))
                                                        .text_color(cx.theme().muted_foreground)
                                                        .child(tr(language, "sessions.archived")),
                                                )
                                            }),
                                    )
                                    .when(view_mode == SessionViewMode::Directory, |view| {
                                        view.child(
                                            div()
                                                .flex_none()
                                                .rounded(px(4.))
                                                .bg(if is_selected {
                                                    cx.theme().button
                                                } else {
                                                    cx.theme().muted
                                                })
                                                .px(px(6.))
                                                .py(px(2.))
                                                .text_size(px(10.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(if is_selected {
                                                    cx.theme().primary
                                                } else {
                                                    cx.theme().muted_foreground
                                                })
                                                .child(timestamp),
                                        )
                                    })
                                    .when(child_count > 0, |view| {
                                        view.child(
                                            Button::new(("toggle-children", index))
                                                .custom(
                                                    ButtonCustomVariant::new(cx)
                                                        .color(cx.theme().transparent)
                                                        .foreground(purple.into())
                                                        .hover(purple_hover)
                                                        .active(purple_hover),
                                                )
                                                .rounded(px(4.))
                                                .compact()
                                                .absolute()
                                                .right_1()
                                                .h(px(24.))
                                                .px(px(6.))
                                                .text_color(purple)
                                                .child(
                                                    div()
                                                        .flex()
                                                        .items_center()
                                                        .gap_1()
                                                        .child(
                                                            Icon::new(IconName::ChevronRight)
                                                                .size(px(14.))
                                                                .rotate(percentage(
                                                                    arrow_progress * 0.25,
                                                                )),
                                                        )
                                                        .child(
                                                            Icon::new(IconName::Bot).size(px(12.)),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_size(px(10.))
                                                                .child(child_count.to_string()),
                                                        ),
                                                )
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.toggle_parent(&parent_id, cx)
                                                })),
                                        )
                                    });
                                div()
                                    .id(("session-wrapper", index))
                                    .relative()
                                    .left(px((1. - reveal) * -4.))
                                    .opacity(reveal)
                                    .w_full()
                                    .h(px(36.))
                                    .pl(px(16. + (depth.min(4) * 20) as f32))
                                    .pr_2()
                                    .when(unread_count > 0, |view| {
                                        let label = if unread_count > 99 {
                                            "99+".to_string()
                                        } else {
                                            unread_count.to_string()
                                        };
                                        view.child(
                                            div()
                                                .debug_selector(move || {
                                                    unread_selector.clone().into()
                                                })
                                                .absolute()
                                                .left(px(0.))
                                                .top(px(10.))
                                                .min_w(px(16.))
                                                .h(px(16.))
                                                .px(px(3.))
                                                .rounded_full()
                                                .bg(cx.theme().primary)
                                                .text_color(cx.theme().primary_foreground)
                                                .text_size(px(9.))
                                                .font_weight(FontWeight::MEDIUM)
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .with_animation(
                                                    ("session-unread-badge", index),
                                                    Animation::new(Duration::from_millis(180))
                                                        .with_easing(|t| 1. - (1. - t).powi(3)),
                                                    |element, phase| element.opacity(phase),
                                                )
                                                .child(label),
                                        )
                                    })
                                    .child(row)
                            })
                            .collect::<Vec<_>>()
                    }),
                )
                .w_full()
                .min_w_0()
                .h_full()
                .into_any_element()
            })
            .into_any_element()
    }

    fn prepare_mermaid_views(&mut self, cx: &mut Context<Self>) {
        for diagram in self.mermaid_views.values() {
            MermaidDiagram::hide(diagram, cx);
        }
        let Some(detail) = &self.detail else { return };
        if self.mermaid_prepared_for.ptr_eq(&Arc::downgrade(detail)) {
            return;
        }
        self.mermaid_prepared_for = Arc::downgrade(detail);
        let dark = cx.theme().mode == ThemeMode::Dark;
        let mut sources = Vec::new();
        collect_mermaid_sources(&detail.messages, 0, &mut sources);
        for (key, source) in sources {
            if let std::collections::hash_map::Entry::Vacant(entry) = self.mermaid_views.entry(key)
            {
                entry.insert(create_mermaid_diagram(
                    &source,
                    dark,
                    self.settings.language,
                    cx,
                ));
            }
        }
    }

    fn render_user_navigator(
        &self,
        messages: &[yes_core::SessionMessage],
        layout: &ConversationLayout,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.agent_search.input.is_some() {
            return div().into_any_element();
        }
        let user_messages = messages
            .iter()
            .enumerate()
            .filter(|(_, message)| is_navigable_user_message(message))
            .map(|(index, message)| {
                (
                    index,
                    message
                        .content
                        .as_deref()
                        .or(message.redacted_content.as_deref())
                        .filter(|text| !text.trim().is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| {
                            message
                                .attachments
                                .iter()
                                .map(|item| item.name.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        }),
                    layout.turn_index_for_message(index),
                )
            })
            .collect::<Vec<_>>();
        if user_messages.len() <= 1 {
            return div().into_any_element();
        }
        let active_position = self
            .navigator_active_message
            .and_then(|active| {
                user_messages
                    .iter()
                    .position(|(index, _, _)| *index == active)
            })
            .unwrap_or(0);
        let total = user_messages.len();
        let count = total.min(32);
        let start = self
            .navigator_start
            .unwrap_or_else(|| navigator_window(total, active_position, 32).start)
            .min(total - count);
        let height = count as f32 * 10.;
        let focus = self
            .navigator_focus
            .filter(|index| *index >= start && *index < start + count);
        let progress = self.navigator_motion.map_or(1., |started| {
            (started.elapsed().as_secs_f32() / 0.14).min(1.)
        });
        let progress = 1. - (1. - progress).powi(3);
        let language = self.settings.language;
        let sender_label =
            tr(
                language,
                if self.detail.as_ref().is_some_and(|detail| {
                    detail.session.kind == yes_core::model::SessionKind::Subagent
                }) {
                    "message.mainAgent"
                } else {
                    "message.user"
                },
            );
        let mut rail = div()
            .id("user-message-navigator")
            .debug_selector(|| "user-message-navigator".into())
            .absolute()
            .right_3()
            .top(relative(0.5))
            .mt(px(-height / 2.))
            .w(px(300.))
            .h(px(height))
            .v_flex()
            .items_end()
            .when(focus.is_some(), |view| view.occlude())
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if *hovered {
                    this.navigator_start = Some(start);
                } else {
                    this.navigator_previous_focus = this.navigator_focus;
                    this.navigator_focus = None;
                    this.navigator_motion = Some(Instant::now());
                    this.navigator_start = None;
                    this.navigator_wheel = 0.;
                }
                cx.notify();
            }));
        for position in start..start + count {
            let (message_index, _, turn_index) = user_messages[position];
            let active = position == active_position;
            let from = navigator_tick_width(position, self.navigator_previous_focus, active);
            let to = navigator_tick_width(position, focus, active);
            let width = from + (to - from) * progress;
            rail = rail.child(
                div()
                    .id(("navigator-tick", message_index))
                    .debug_selector(move || format!("navigator-tick-{position}").into())
                    .w(px(32.))
                    .h(px(10.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_end()
                    .cursor_pointer()
                    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                        if *hovered && this.navigator_focus != Some(position) {
                            this.navigator_previous_focus = this.navigator_focus;
                            this.navigator_focus = Some(position);
                            this.navigator_motion = Some(Instant::now());
                            cx.notify();
                        }
                    }))
                    .child(
                        Button::new(("navigator-jump", message_index))
                            .custom(
                                ButtonCustomVariant::new(cx)
                                    .color(cx.theme().transparent)
                                    .foreground(cx.theme().foreground)
                                    .hover(cx.theme().transparent)
                                    .active(cx.theme().transparent),
                            )
                            .compact()
                            .rounded_none()
                            .w_full()
                            .h(px(10.))
                            .p_0()
                            .justify_end()
                            .accessibility_label(format!("{} {}", sender_label, position + 1))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.navigator_active_message = Some(message_index);
                                this.conversation_state.update(cx, |state, cx| {
                                    state.scroll_to_item(turn_index, cx);
                                });
                                cx.notify();
                            }))
                            .child(div().w(px(width)).h(px(2.)).rounded_full().bg(
                                if focus == Some(position) || active {
                                    cx.theme().foreground.opacity(0.85)
                                } else {
                                    cx.theme().muted_foreground.opacity(0.30)
                                },
                            )),
                    ),
            );
        }
        rail = rail.child(
            div()
                .id("navigator-scroll-mask")
                .debug_selector(|| "navigator-scroll-mask".into())
                .absolute()
                .right_0()
                .top_0()
                .w(px(32.))
                .h(px(height))
                .on_scroll(cx.listener(move |this, event: &ScrollEvent, window, cx| {
                    if total > count && this.navigator_focus.is_some() {
                        this.navigator_wheel +=
                            f32::from(event.delta.pixel_delta(window.line_height()).y);
                        let steps = (this.navigator_wheel / 24.).trunc() as isize;
                        if steps != 0 {
                            this.navigator_wheel -= steps as f32 * 24.;
                            let previous_start = this.navigator_start.unwrap_or(start);
                            let next_start = (previous_start as isize - steps)
                                .clamp(0, (total - count) as isize)
                                as usize;
                            this.navigator_start = Some(next_start);
                            this.navigator_focus = this.navigator_focus.map(|position| {
                                next_start + position.saturating_sub(previous_start).min(count - 1)
                            });
                            cx.notify();
                        }
                        cx.stop_propagation();
                    }
                })),
        );
        if let Some(position) = focus {
            let (message_index, ref content, turn_index) = user_messages[position];
            let response = messages[message_index + 1..]
                .iter()
                .take_while(|message| !is_navigable_user_message(message))
                .find(|message| {
                    message.message_type == yes_core::MessageType::Assistant
                        && message
                            .content
                            .as_deref()
                            .is_some_and(|text| !text.trim().is_empty())
                })
                .and_then(|message| message.content.as_deref())
                .unwrap_or_default();
            rail = rail.child(
                div()
                    .id("navigator-preview-card")
                    .debug_selector(|| "navigator-preview-card".into())
                    .absolute()
                    .right(px(40.))
                    .top(px(
                        ((position - start) as f32 * 10. - 40.).clamp(0., (height - 106.).max(0.))
                    ))
                    .w(px(260.))
                    .p_3()
                    .rounded_lg()
                    .border_1()
                    .border_color(cx.theme().border.opacity(0.65))
                    .bg(cx.theme().background)
                    .shadow_lg()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.navigator_active_message = Some(message_index);
                        this.conversation_state.update(cx, |state, cx| {
                            state.scroll_to_item(turn_index, cx);
                        });
                        cx.notify();
                    }))
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(navigator_preview(content, 80)),
                    )
                    .when(!response.is_empty(), |view| {
                        view.child(
                            div()
                                .mt_1()
                                .text_size(px(12.))
                                .text_color(cx.theme().muted_foreground)
                                .max_h(px(54.))
                                .overflow_hidden()
                                .whitespace_normal()
                                .child(navigator_preview(response, 140)),
                        )
                    })
                    .child(
                        div()
                            .mt_2()
                            .text_size(px(10.))
                            .text_color(cx.theme().muted_foreground)
                            .child(format!("{} · {} / {}", sender_label, position + 1, total)),
                    ),
            );
        }
        deferred(rail).with_priority(2).into_any_element()
    }

    fn set_preview_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.preview_open != open {
            let from = self.preview_icon_scale();
            self.preview_open = open;
            self.preview_icon_transition = Some((Instant::now(), from));
            cx.notify();
        }
    }

    fn toggle_workspace(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.preview_open {
            self.set_preview_open(false, cx);
            return;
        }
        self.ensure_workspace_preview(window, cx);
        if let Some(preview) = &self.workspace_preview {
            preview.update(cx, |preview, cx| preview.reveal(cx));
            self.set_preview_open(true, cx);
        }
    }

    fn ensure_workspace_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.workspace_preview.is_some() {
            return;
        }
        let Some(root) = self
            .detail
            .as_ref()
            .and_then(|detail| detail.session.directory.clone())
        else {
            return;
        };
        let language = self.settings.language;
        let preview = cx.new(|cx| WorkspacePreview::new(root, language, window, cx));
        self.preview_subscription = Some(cx.observe(&preview, |_, _, cx| cx.notify()));
        self.workspace_preview = Some(preview);
    }

    pub fn has_workspace(&self) -> bool {
        self.detail
            .as_ref()
            .is_some_and(|detail| detail.session.directory.is_some())
    }

    pub fn open_workspace_file(
        &mut self,
        path: PathBuf,
        line: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ensure_workspace_preview(window, cx);
        if let Some(preview) = &self.workspace_preview {
            preview.update(cx, |preview, cx| preview.open_path(path, line, cx));
            self.set_preview_open(true, cx);
        }
    }

    fn render_workspace_preview(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(preview) = self.workspace_preview.clone() else {
            return div().into_any_element();
        };
        div()
            .v_flex()
            .size_full()
            .min_w_0()
            .min_h_0()
            .border_l_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().background)
            .child(div().flex_1().min_h_0().child(preview))
            .child(
                div()
                    .px_3()
                    .py_2()
                    .text_size(px(11.))
                    .text_color(cx.theme().muted_foreground)
                    .child(tr(self.settings.language, "preview.currentWorkspace")),
            )
            .into_any_element()
    }

    fn worktree_badge(
        &self,
        language: Language,
        selector: &'static str,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tooltip = tr(language, "sessions.worktreeTooltip").to_owned();
        let size = if compact { 20. } else { 24. };
        let icon_size = if compact { 12. } else { 14. };
        div()
            .id(selector)
            .debug_selector(move || selector.into())
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .size(px(size))
            .rounded(px(4.))
            .text_color(if cx.theme().mode.is_dark() {
                rgb(0x9ac8ff).into()
            } else {
                hsla(210. / 360., 0.7, 0.36, 1.)
            })
            .child(
                Icon::empty()
                    .path("icons/git-branch.svg")
                    .size(px(icon_size)),
            )
            .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
            .into_any_element()
    }

    fn metadata_button(
        &self,
        id: &'static str,
        title_key: &'static str,
        value: String,
        icon: Option<Icon>,
        label: Option<String>,
        cx: &mut Context<Self>,
    ) -> Button {
        let copied = self.copied_metadata.is_some_and(|(field, _)| field == id);
        let language = self.settings.language;
        let tooltip_value = value.clone();
        Button::new(id)
            .debug_selector(move || id.into())
            .accessibility_label(tr(language, title_key))
            .ghost()
            .compact()
            .h(px(24.))
            .px_1()
            .text_size(px(12.))
            .text_color(cx.theme().muted_foreground)
            .when_some(icon, |button, icon| {
                button.icon(
                    if copied {
                        Icon::new(IconName::Check)
                    } else {
                        icon
                    }
                    .size(px(14.)),
                )
            })
            .when_some(label, |button, label| button.label(label))
            .map(|mut button| {
                button.interactivity().tooltip(move |window, cx| {
                    let value = tooltip_value.clone();
                    Tooltip::element(move |_, cx| {
                        div()
                            .flex()
                            .items_baseline()
                            .gap_1()
                            .child(
                                div()
                                    .flex_none()
                                    .text_size(px(10.))
                                    .text_color(cx.theme().muted_foreground)
                                    .child(format!("{}：", tr(language, title_key))),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .child(value.clone()),
                            )
                    })
                    .build(window, cx)
                });
                button
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(value.clone()));
                crate::toast::copy_success(
                    language,
                    if title_key == "sessions.work" {
                        "copy.path"
                    } else {
                        title_key
                    },
                    window,
                    cx,
                );
                let feedback = (id, Instant::now());
                this.copied_metadata = Some(feedback);
                cx.notify();
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(Duration::from_secs(2)).await;
                    let _ = this.update(cx, |this, cx| {
                        if this.copied_metadata == Some(feedback) {
                            this.copied_metadata = None;
                            cx.notify();
                        }
                    });
                })
                .detach();
            }))
    }

    fn export_session(
        &mut self,
        detail: Arc<SessionDetail>,
        sessions: Arc<Vec<Session>>,
        provider: Arc<dyn SessionProvider>,
        options: session_export::ExportOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let language = options.language;
        let initial = detail
            .session
            .directory
            .clone()
            .filter(|directory| directory.is_dir())
            .unwrap_or_else(|| PathBuf::from("/"));
        let receiver = cx.prompt_for_new_path(
            &initial,
            Some(&session_export::suggested_file_name(&detail)),
        );
        window
            .spawn(cx, async move |cx| {
                let path = match receiver.await {
                    Ok(Ok(Some(path))) => session_export::normalize_destination(&path),
                    Ok(Ok(None)) => return,
                    _ => {
                        let _ = cx.update(|window, cx| {
                            window.push_notification(
                                Notification::error(tr(language, "export.saveError")),
                                cx,
                            );
                        });
                        return;
                    }
                };
                let result = cx
                    .background_executor()
                    .spawn(async move {
                        let bundle = session_export::collect_bundle(detail, sessions, provider)?;
                        session_export::write_bundle(&path, &bundle, options)
                    })
                    .await;
                let _ = cx.update(|window, cx| {
                    let notification = if result.is_ok() {
                        Notification::success(tr(language, "export.saved"))
                    } else {
                        Notification::error(tr(language, "export.saveError"))
                    };
                    window.push_notification(notification, cx);
                });
            })
            .detach();
    }

    fn render_companion(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if let Some(error) = self.error.take() {
            window.defer(cx, move |window, cx| {
                window.push_notification(Notification::error(error).id::<YesSessions>(), cx);
            });
        }
        if window.focused(cx).is_none() {
            self.root_focus.focus(window, cx);
        }
        let language = self.settings.language;
        let detail = self.detail.clone();
        let title = detail
            .as_ref()
            .map(|detail| {
                if detail.session.first_message.is_empty() {
                    detail.session.file_name.clone()
                } else {
                    detail.session.first_message.clone()
                }
            })
            .unwrap_or_else(|| tr(language, "sessions.loadingDetail").to_owned());
        let directory = detail
            .as_ref()
            .and_then(|detail| detail.session.directory.as_ref())
            .map(|directory| detail_directory_label(directory));
        let model = detail.as_ref().and_then(|detail| {
            detail.messages.iter().rev().find_map(|message| {
                let model = message.model.as_deref().filter(|model| !model.is_empty())?;
                Some(crate::model_display::model_badge_label(
                    model,
                    message.model_provider.as_deref(),
                ))
            })
        });
        let usage = detail.as_ref().and_then(|detail| {
            detail.subtree_usage.clone().or_else(|| {
                yes_core::model::TokenUsage::aggregate(
                    detail
                        .messages
                        .iter()
                        .filter_map(|message| message.usage.as_ref()),
                )
            })
        });
        let header = div()
            .min_h(px(50.))
            .flex_none()
            .w_full()
            .flex()
            .items_center()
            .gap_2()
            .pl(px(88.))
            .pr_4()
            .py_2()
            .border_b_1()
            .border_color(cx.theme().border.opacity(0.5))
            .bg(cx.theme().background)
            .child(Icon::new(ProviderIcon::from(self.selected_app)).size(px(16.)))
            .child(
                div()
                    .min_h(px(42.))
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(13.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(cx.theme().foreground)
                            .child(title),
                    ),
            );
        let is_worktree = detail
            .as_ref()
            .is_some_and(|detail| detail.session.is_worktree);
        let worktree_badge = is_worktree
            .then(|| self.worktree_badge(language, "companion-worktree-badge", true, cx));
        let metadata_bar =
            (directory.is_some() || model.is_some() || usage.is_some() || is_worktree).then(|| {
                div()
                    .flex_none()
                    .w_full()
                    .flex()
                    .items_center()
                    .min_w_0()
                    .gap_2()
                    .px_4()
                    .py_2()
                    .border_b_1()
                    .border_color(cx.theme().border.opacity(0.5))
                    .text_size(px(11.))
                    .text_color(cx.theme().muted_foreground)
                    .when_some(worktree_badge, |view, badge| view.child(badge))
                    .when_some(directory, |view, directory| {
                        view.child(div().min_w_0().truncate().child(directory))
                    })
                    .when_some(model, |view, model| {
                        let tooltip = model.clone();
                        view.child(
                            div()
                                .id(("session-model-badge", 0usize))
                                .flex_none()
                                .max_w(px(360.))
                                .truncate()
                                .rounded(px(4.))
                                .bg(cx.theme().muted)
                                .px(px(5.))
                                .py(px(1.))
                                .text_size(px(10.))
                                .text_color(cx.theme().foreground.opacity(0.78))
                                .child(model)
                                .tooltip(move |window, cx| {
                                    Tooltip::new(tooltip.clone()).build(window, cx)
                                }),
                        )
                    })
                    .when_some(usage, |view, usage| {
                        view.child(crate::token_usage::render_compact(
                            ("companion-token-usage", 0usize),
                            &usage,
                            language,
                            cx,
                        ))
                    })
            });
        div()
            .id("yes-sessions-root")
            .debug_selector(|| "yes-sessions-root".into())
            .track_focus(&self.root_focus)
            .when(
                self.root_focus.is_focused(window) && self.detail.is_some(),
                |view| view.key_context("SessionNavigation"),
            )
            .on_action(
                cx.listener(|this, _: &crate::commands::ScrollSessionToTop, _, cx| {
                    this.conversation_state.update(cx, |state, cx| {
                        state.scroll_to_item(0, cx);
                    });
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::commands::ScrollSessionToBottom, _, cx| {
                    this.set_active_unread(0);
                    this.conversation_state
                        .update(cx, |state, cx| state.scroll_to_end(cx));
                    cx.notify();
                }),
            )
            .relative()
            .v_flex()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(header)
            .when_some(metadata_bar, |view, metadata_bar| view.child(metadata_bar))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .p_4()
                    .child(self.render_detail(window, cx)),
            )
            .into_any_element()
    }

    fn render_detail(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let language = self.settings.language;
        let content_max_width = self.settings.content_width.max_width_px();
        if self.loading_detail {
            return div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(14.))
                .text_color(cx.theme().muted_foreground)
                .child(tr(language, "sessions.loadingDetail"))
                .into_any_element();
        }
        let Some(detail) = self.detail.clone() else {
            return div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(14.))
                .text_color(cx.theme().muted_foreground)
                .child(tr(language, "sessions.select"))
                .into_any_element();
        };
        self.ensure_workspace_preview(window, cx);
        let session = &detail.session;
        let usage = detail.subtree_usage.clone().or_else(|| {
            yes_core::model::TokenUsage::aggregate(
                detail
                    .messages
                    .iter()
                    .filter_map(|message| message.usage.as_ref()),
            )
        });
        let updated_date = Local
            .timestamp_millis_opt(session.updated_at)
            .single()
            .map(|value| value.format("%Y.%m.%d").to_string())
            .unwrap_or_default();
        let resume_session_id = session.id.clone();
        let resume_app = session.app_type;
        let resume_dir = session.directory.clone();
        let terminal = self.settings.preferred_terminal;
        let export_detail = detail.clone();
        let export_sessions = self.sessions.clone();
        let export_provider = self.registry.get(session.app_type);
        let export_options = session_export::ExportOptions {
            language,
            chat_bubbles: self.settings.chat_layout == ChatLayout::Bubble,
            show_thinking: self.settings.show_thinking_content,
            collapse_tools: self.settings.collapse_bash_blocks,
        };
        let parent_id = session.parent_session_id.clone();
        let agent_type = session.agent_type.clone();
        let title = if session.first_message.is_empty() {
            session.file_name.clone()
        } else {
            session.first_message.clone()
        };
        let title_id = ElementId::Name(format!("session-detail-title-text-{}", session.id).into());
        // Plain selectable text needs an explicit repaint subscription, unlike TextView.
        // Keep both alive only while this session's title is rendered.
        let title_selection = window.use_keyed_state(title_id.clone(), cx, |window, cx| {
            let handle = gpui_kit::base::TextSelectionHandle::new(title.clone(), cx);
            let subscription = handle.refresh_window_on_change(window, cx);
            (handle, subscription)
        });
        let title_view = div()
            .id("session-detail-title")
            .debug_selector(|| "session-detail-title".into())
            .min_w_0()
            .w_full()
            .whitespace_normal()
            .cursor_text()
            .child(gpui_kit::base::SelectableText::with_handle(
                title_id,
                title_selection.read(cx).0.clone(),
                title,
            ));
        let worktree_badge = session
            .is_worktree
            .then(|| self.worktree_badge(language, "session-worktree-badge", false, cx));
        let layout = self.conversation_cache.get(&detail);
        if self.settings_open || self.session_search.input.is_some() {
            for diagram in self.mermaid_views.values() {
                MermaidDiagram::hide(diagram, cx);
            }
        } else {
            self.prepare_mermaid_views(cx);
        }
        let mermaid_views = if self.settings_open || self.session_search.input.is_some() {
            Arc::new(HashMap::new())
        } else {
            Arc::new(self.mermaid_views.clone())
        };
        let scroller = conversation_scroller(
            layout.clone(),
            self.conversation_state.clone(),
            ConversationOptions {
                language,
                provider: self.selected_app,
                is_subagent: detail.session.kind == yes_core::model::SessionKind::Subagent,
                show_thinking: self.settings.show_thinking_content,
                chat_bubbles: self.settings.chat_layout == ChatLayout::Bubble,
                collapse_tool_blocks: self.settings.collapse_bash_blocks,
                content_max_width,
            },
            self.expanded_messages.clone(),
            mermaid_views,
            cx.weak_entity(),
        );
        let unread = self.unread_message_count;
        let has_navigator = detail
            .messages
            .iter()
            .filter(|message| is_navigable_user_message(message))
            .take(2)
            .count()
            > 1;
        let mut row_style = StyleRefinement::default();
        if has_navigator {
            // Preserve the usual 12px row inset and reserve 44px for navigation.
            row_style.padding.right = Some(px(56.).into());
        }
        let scroller = scroller.jump_button(false).with_row_style(row_style);
        let show_jump = unread > 0 || self.conversation_state.read(cx).is_scrolled_up();
        let navigator = self.render_user_navigator(&detail.messages, &layout, cx);
        let timeline_enabled = self.settings.enable_timeline_switcher;
        let timeline_selected = timeline_enabled && self.detail_view == SessionDetailView::Timeline;
        let timeline_body = timeline_selected.then(|| match self.timeline.as_ref() {
            Some(timeline) => {
                let board = crate::timeline::render_board(
                    timeline.clone(),
                    detail.session.app_type,
                    language,
                    &self.timeline_collapsed,
                    self.timeline_selected
                        .as_ref()
                        .map(|selection| selection.path.as_slice()),
                    &self.timeline_scroll,
                    cx.weak_entity(),
                    content_max_width,
                    cx,
                );
                let panel = self.timeline_selected.as_ref().map(|selection| {
                    crate::timeline::render_detail_panel(
                        selection,
                        Some(detail.as_ref()),
                        &self.timeline_children,
                        language,
                        self.timeline_drawer_generation,
                        cx.weak_entity(),
                        cx,
                    )
                });
                div()
                    .relative()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(board)
                    .when_some(panel, |view, panel| view.child(panel))
                    .into_any_element()
            }
            None => div()
                .flex_1()
                .min_h_0()
                .w_full()
                .debug_selector(|| "timeline-loading".into())
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(13.))
                .text_color(cx.theme().muted_foreground)
                .child(tr(language, "timeline.loading"))
                .into_any_element(),
        });
        let detail_view_toggle = div()
            .debug_selector(|| "session-view-toggle".into())
            .flex_none()
            .h_flex()
            .items_center()
            .gap(px(2.))
            .p(px(2.))
            .rounded(px(8.))
            .bg(cx.theme().muted.opacity(0.65))
            .child(
                Button::new("session-view-conversation")
                    .debug_selector(|| "session-view-conversation".into())
                    .ghost()
                    .compact()
                    .h(px(24.))
                    .px_2()
                    .text_size(px(11.))
                    .selected(!timeline_selected)
                    .label(tr(language, "timeline.viewConversation"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if this.detail_view != SessionDetailView::Conversation {
                            this.detail_view = SessionDetailView::Conversation;
                            cx.notify();
                        }
                    })),
            )
            .child(
                Button::new("session-view-timeline")
                    .debug_selector(|| "session-view-timeline".into())
                    .ghost()
                    .compact()
                    .h(px(24.))
                    .px_2()
                    .text_size(px(11.))
                    .selected(timeline_selected)
                    .label(tr(language, "timeline.viewTimeline"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if this.detail_view != SessionDetailView::Timeline {
                            this.detail_view = SessionDetailView::Timeline;
                            this.ensure_timeline(cx);
                        }
                        cx.notify();
                    })),
            );
        div()
            .flex_1()
            .h_full()
            .min_w_0()
            .v_flex()
            .min_h_0()
            .when(!self.companion_mode, |view| {
                view.child({
                    let header_content = div()
                        .debug_selector(|| "session-detail-header-content".into())
                        .w_full()
                        .min_w_0()
                        .v_flex()
                        .child(
                            div()
                                .min_w_0()
                                .flex()
                                .items_start()
                                .gap_2()
                                .when_some(parent_id, |view, parent_id| {
                                    view.child(
                                        Button::new("back-to-parent")
                                            .debug_selector(|| "back-to-parent".into())
                                            .accessibility_label(tr(
                                                language,
                                                "sessions.backToParent",
                                            ))
                                            .tooltip(tr(language, "sessions.backToParent"))
                                            .ghost()
                                            .compact()
                                            .flex_none()
                                            .size(px(24.))
                                            .icon(Icon::new(IconName::ArrowLeft).size(px(16.)))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.open_sub_agent(&parent_id, cx)
                                            })),
                                    )
                                })
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .items_start()
                                        .gap_1()
                                        .child(
                                            self.metadata_button(
                                                "copy-session-id",
                                                "sessions.sessionId",
                                                session.id.clone(),
                                                Some(Icon::empty().path("icons/session-id.svg")),
                                                None,
                                                cx,
                                            )
                                            .flex_none()
                                            .w(px(16.))
                                            .px_0(),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .text_size(px(16.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .overflow_hidden()
                                                .child(title_view),
                                        )
                                        .when(unread > 0, |view| {
                                            let label = if unread > 99 {
                                                "99+".to_string()
                                            } else {
                                                unread.to_string()
                                            };
                                            view.child(
                                                div()
                                                    .debug_selector(|| {
                                                        "session-detail-unread".into()
                                                    })
                                                    .flex_none()
                                                    .mt(px(2.))
                                                    .min_w(px(20.))
                                                    .h(px(20.))
                                                    .px(px(6.))
                                                    .rounded_full()
                                                    .bg(cx.theme().primary)
                                                    .text_color(cx.theme().primary_foreground)
                                                    .text_size(px(11.))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .child(label),
                                            )
                                        }),
                                )
                                .when(timeline_enabled, |view| view.child(detail_view_toggle)),
                        )
                        .child(
                            div().mt_2().v_flex().gap_1().child(
                                div()
                                    .debug_selector(|| "session-metadata-toolbar".into())
                                    .flex()
                                    .items_center()
                                    .min_w_0()
                                    .gap_1()
                                    .when_some(worktree_badge, |view, badge| view.child(badge))
                                    .when(
                                        session.kind == yes_core::model::SessionKind::Subagent,
                                        |view| {
                                            view.child(
                                                div()
                                                    .debug_selector(|| "session-agent-badge".into())
                                                    .flex_none()
                                                    .flex()
                                                    .items_center()
                                                    .gap_1()
                                                    .rounded(px(4.))
                                                    .bg(if cx.theme().mode.is_dark() {
                                                        rgb(0x292338).into()
                                                    } else {
                                                        hsla(270. / 360., 0.67, 0.94, 1.)
                                                    })
                                                    .px_2()
                                                    .h(px(24.))
                                                    .text_size(px(12.))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(if cx.theme().mode.is_dark() {
                                                        rgb(0xc4b5d9).into()
                                                    } else {
                                                        hsla(270. / 360., 0.67, 0.42, 1.)
                                                    })
                                                    .child(Icon::new(IconName::Bot).size(px(14.)))
                                                    .child(tr(language, "sessions.subAgent"))
                                                    .when_some(agent_type, |view, agent_type| {
                                                        view.child(format!(" · {agent_type}"))
                                                    }),
                                            )
                                        },
                                    )
                                    .when_some(session.directory.as_ref(), |view, directory| {
                                        let label = detail_directory_label(directory);
                                        view.child(
                                            self.metadata_button(
                                                "copy-session-directory",
                                                "sessions.work",
                                                directory.display().to_string(),
                                                None,
                                                Some(label),
                                                cx,
                                            )
                                            .min_w_0()
                                            .flex_shrink_1()
                                            .max_w(relative(0.65)),
                                        )
                                    })
                                    .when(session.directory.is_some(), |view| {
                                        view.child(
                                            div()
                                                .flex_none()
                                                .text_size(px(12.))
                                                .text_color(cx.theme().muted_foreground)
                                                .child("/"),
                                        )
                                    })
                                    .child(
                                        div()
                                            .debug_selector(|| "session-updated-date".into())
                                            .flex_none()
                                            .flex()
                                            .items_center()
                                            .h(px(24.))
                                            .text_size(px(12.))
                                            .text_color(cx.theme().muted_foreground)
                                            .child(updated_date),
                                    )
                                    .when_some(usage.as_ref(), |view, usage| {
                                        view.child(div().ml_2().min_w_0().child(
                                            crate::token_usage::render(
                                                "session-token-usage",
                                                usage,
                                                language,
                                                cx,
                                            ),
                                        ))
                                    })
                                    .child(div().flex_1())
                                    .when(
                                        export_provider.is_some()
                                            && self.settings.show_export_action,
                                        |view| {
                                            view.child(
                                                Button::new("export-session")
                                                    .debug_selector(|| "export-session".into())
                                                    .ghost()
                                                    .compact()
                                                    .flex_none()
                                                    .size(px(24.))
                                                    .icon(
                                                        Icon::new(IconName::ExternalLink)
                                                            .size(px(15.)),
                                                    )
                                                    .tooltip(tr(language, "export.button"))
                                                    .accessibility_label(tr(
                                                        language,
                                                        "export.button",
                                                    ))
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            if let Some(provider) =
                                                                export_provider.clone()
                                                            {
                                                                this.export_session(
                                                                    export_detail.clone(),
                                                                    export_sessions.clone(),
                                                                    provider,
                                                                    export_options,
                                                                    window,
                                                                    cx,
                                                                );
                                                            }
                                                        },
                                                    )),
                                            )
                                        },
                                    )
                                    .when(
                                        session.kind != yes_core::model::SessionKind::Subagent
                                            && !matches!(
                                                session.app_type,
                                                AppType::CodeBuddyCn
                                                    | AppType::WorkBuddy
                                                    | AppType::Cursor
                                            )
                                            && self.settings.show_resume_action,
                                        |view| {
                                            view.child(
                                                Button::new("resume-session")
                                                    .debug_selector(|| "resume-session".into())
                                                    .flex_none()
                                                    .custom(
                                                        ButtonCustomVariant::new(cx)
                                                            .color(cx.theme().foreground)
                                                            .foreground(cx.theme().background)
                                                            .hover(
                                                                cx.theme().foreground.opacity(0.9),
                                                            )
                                                            .active(
                                                                cx.theme().foreground.opacity(0.82),
                                                            ),
                                                    )
                                                    .compact()
                                                    .h(px(24.))
                                                    .px_2()
                                                    .text_size(px(10.))
                                                    .icon(IconName::Play)
                                                    .label(tr(language, "sessions.resume"))
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            if let Err(error) = resume_session(
                                                                resume_app,
                                                                &resume_session_id,
                                                                resume_dir.as_deref(),
                                                                terminal,
                                                            ) {
                                                                this.error =
                                                                    Some(error.to_string());
                                                                cx.notify();
                                                            }
                                                        },
                                                    )),
                                            )
                                        },
                                    ),
                            ),
                        );
                    if let Some(max_width) = content_max_width {
                        div()
                            .flex_none()
                            .min_w_0()
                            .w_full()
                            .p_4()
                            .border_b_1()
                            .border_color(cx.theme().border)
                            .v_flex()
                            .child(
                                div().w_full().flex().justify_center().child(
                                    div()
                                        .w_full()
                                        .max_w(px(max_width))
                                        .min_w_0()
                                        .v_flex()
                                        .child(header_content),
                                ),
                            )
                            .into_any_element()
                    } else {
                        div()
                            .flex_none()
                            .min_w_0()
                            .w_full()
                            .p_4()
                            .border_b_1()
                            .border_color(cx.theme().border)
                            .v_flex()
                            .child(header_content)
                            .into_any_element()
                    }
                })
            })
            .when_some(timeline_body, |view, body| view.child(body))
            .when(!timeline_selected, |view| {
                view.child(
                    div()
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .debug_selector(|| "conversation-viewport".into())
                        .child(scroller.size_full())
                        .child(navigator)
                        .when(show_jump, |view| {
                            view.child(
                                div()
                                    .absolute()
                                    .bottom_4()
                                    .left_0()
                                    .right(px(if has_navigator { 44. } else { 0. }))
                                    .flex()
                                    .justify_center()
                                    .child(
                                        Button::new("conversation-jump-latest")
                                            .debug_selector(|| "conversation-jump-latest".into())
                                            .rounded_full()
                                            .primary()
                                            .h(px(32.))
                                            .px_4()
                                            .py_2()
                                            .shadow_lg()
                                            .when(unread == 0, |button| {
                                                button
                                                    .accessibility_label(tr(
                                                        language,
                                                        "sessions.jumpLatest",
                                                    ))
                                                    .child(
                                                        div()
                                                            .text_size(px(12.))
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .child(tr(
                                                                language,
                                                                "sessions.jumpLatest",
                                                            )),
                                                    )
                                            })
                                            .when(unread > 0, |button| {
                                                button
                                                .accessibility_label(
                                                    tr(language, "sessions.newMessages")
                                                        .replace("{count}", &unread.to_string()),
                                                )
                                                .child(
                                                    div()
                                                        .flex()
                                                        .items_center()
                                                        .gap_2()
                                                        .text_size(px(12.))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .child(
                                                            div()
                                                                .debug_selector(|| {
                                                                    "new-messages-indicator".into()
                                                                })
                                                                .relative()
                                                                .size(px(16.))
                                                                .flex_none()
                                                                .child(
                                                                    div()
                                                                        .absolute()
                                                                        .rounded_full()
                                                                        .bg(cx
                                                                            .theme()
                                                                            .primary_foreground)
                                                                        .with_animation(
                                                                            "new-messages-ping",
                                                                            Animation::new(
                                                                                Duration::from_secs(
                                                                                    1,
                                                                                ),
                                                                            )
                                                                            .repeat()
                                                                            .with_easing(|t| {
                                                                                1. - (1. - t)
                                                                                    .powi(3)
                                                                            }),
                                                                            |dot, phase| {
                                                                                dot.size(px(
                                                                                    8. + phase * 8.
                                                                                ))
                                                                                .left(px(
                                                                                    4. - phase * 4.
                                                                                ))
                                                                                .top(px(
                                                                                    4. - phase * 4.
                                                                                ))
                                                                                .opacity(
                                                                                    0.75 * (1.
                                                                                        - phase),
                                                                                )
                                                                            },
                                                                        ),
                                                                )
                                                                .child(
                                                                    div()
                                                                        .absolute()
                                                                        .left(px(4.))
                                                                        .top(px(4.))
                                                                        .size(px(8.))
                                                                        .rounded_full()
                                                                        .bg(cx
                                                                            .theme()
                                                                            .primary_foreground),
                                                                ),
                                                        )
                                                        .child(
                                                            tr(language, "sessions.newMessages")
                                                                .replace(
                                                                    "{count}",
                                                                    &unread.to_string(),
                                                                ),
                                                        ),
                                                )
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.set_active_unread(0);
                                                this.conversation_state.update(cx, |state, cx| {
                                                    state.scroll_to_end(cx)
                                                });
                                                cx.notify();
                                            })),
                                    ),
                            )
                        }),
                )
            })
            .into_any_element()
    }

    fn visible_apps_setting(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let language = self.settings.language;
        let visible_count = self.settings.visible_apps().len();
        div()
            .id("visible-agents-section")
            .debug_selector(|| "visible-agents-section".into())
            .pt_5()
            .border_t_1()
            .border_color(cx.theme().border.opacity(0.6))
            .v_flex()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .child(
                        div()
                            .v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(tr(language, "settings.visibleApps")),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(tr(language, "settings.visibleAppsDescription")),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .gap_2()
                            .child(self.option_button(
                                "visible-apps-only-installed",
                                tr(language, "settings.visibleAppsOnlyInstalled"),
                                false,
                                |this, _, cx| this.show_only_installed_apps(cx),
                                cx,
                            ))
                            .child(self.option_button(
                                "visible-apps-show-all",
                                tr(language, "settings.visibleAppsShowAll"),
                                self.settings.hidden_apps.is_empty(),
                                |this, _, cx| this.show_all_apps(cx),
                                cx,
                            )),
                    ),
            )
            .child(
                div().w_full().grid().grid_cols(2).gap_2().children(
                    AppType::ALL
                        .into_iter()
                        .enumerate()
                        .map(|(index, app_type)| {
                            let visible = self.settings.is_app_visible(app_type);
                            let available = self.app_is_available(app_type);
                            let locked_off = visible && visible_count <= 1;
                            let keep_one_tooltip = tr(language, "settings.visibleAppsKeepOne");
                            Button::new(("visible-app", index))
                                .debug_selector(move || {
                                    format!("visible-app-{}", app_type.as_str()).into()
                                })
                                .accessibility_label(app_type.display_name())
                                .ghost()
                                .compact()
                                .w_full()
                                .h(px(42.))
                                .px_2()
                                .justify_start()
                                .rounded_md()
                                .border_1()
                                .border_color(if visible {
                                    cx.theme().border
                                } else {
                                    cx.theme().border.opacity(0.45)
                                })
                                .disabled(locked_off)
                                .when(locked_off, |button| button.tooltip(keep_one_tooltip))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_app_visibility(app_type, cx);
                                }))
                                .child(
                                    div()
                                        .w_full()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            Icon::new(ProviderIcon::from(app_type)).size(px(16.)),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .text_size(px(13.))
                                                .text_color(if visible {
                                                    cx.theme().foreground
                                                } else {
                                                    cx.theme().muted_foreground
                                                })
                                                .when(visible, |view| {
                                                    view.font_weight(FontWeight::MEDIUM)
                                                })
                                                .child(app_type.display_name()),
                                        )
                                        .when(!available, |view| {
                                            view.child(
                                                div()
                                                    .flex_none()
                                                    .px_1()
                                                    .py(px(1.))
                                                    .rounded_sm()
                                                    .border_1()
                                                    .border_color(cx.theme().border)
                                                    .text_size(px(10.))
                                                    .text_color(cx.theme().muted_foreground)
                                                    .child(tr(
                                                        language,
                                                        "settings.visibleAppsNotInstalled",
                                                    )),
                                            )
                                        })
                                        .child(
                                            div()
                                                .relative()
                                                .flex_none()
                                                .w(px(32.))
                                                .h(px(18.))
                                                .rounded_full()
                                                .bg(if visible {
                                                    cx.theme().primary
                                                } else {
                                                    cx.theme().muted
                                                })
                                                .child(
                                                    div()
                                                        .absolute()
                                                        .top(px(3.))
                                                        .left(if visible {
                                                            px(17.)
                                                        } else {
                                                            px(3.)
                                                        })
                                                        .size(px(12.))
                                                        .rounded_full()
                                                        .bg(gpui_kit::white()),
                                                ),
                                        ),
                                )
                        }),
                ),
            )
    }

    fn option_button(
        &self,
        id: &'static str,
        label: &'static str,
        selected: bool,
        handler: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> Button {
        Button::new(id)
            .debug_selector(move || id.into())
            .outline()
            .compact()
            .selected(selected)
            .label(label)
            .on_click(cx.listener(move |this, _, window, cx| handler(this, window, cx)))
    }

    fn tab_button(
        &self,
        id: &'static str,
        icon: IconName,
        label: &'static str,
        selected: bool,
        tab: SettingsTab,
        cx: &mut Context<Self>,
    ) -> Button {
        Button::new(id)
            .debug_selector(move || id.into())
            .text()
            .compact()
            .h(px(40.))
            .rounded(px(0.))
            .border_b_2()
            .border_color(if selected {
                cx.theme().primary
            } else {
                cx.theme().transparent
            })
            .text_color(if selected {
                cx.theme().primary
            } else {
                cx.theme().muted_foreground
            })
            .icon(icon)
            .label(label)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.settings_tab = tab;
                cx.notify();
            }))
    }

    fn render_settings(&self, cx: &mut Context<Self>) -> AnyElement {
        let language = self.settings.language;
        let tab = self.settings_tab;
        let effective_default_app = self.settings.effective_default_app();
        let visible_apps = self.settings.visible_apps();
        let default_owner = cx.weak_entity();
        let default_control = Button::new("default-provider")
            .outline()
            .compact()
            .w(px(220.))
            .h(px(32.))
            .icon(ProviderIcon::from(effective_default_app))
            .label(effective_default_app.display_name())
            .dropdown_caret(true)
            .dropdown_menu(move |menu, _, _| {
                visible_apps.iter().copied().fold(menu, |menu, app_type| {
                    let owner = default_owner.clone();
                    menu.item(
                        PopupMenuItem::new(app_type.display_name())
                            .icon(ProviderIcon::from(app_type))
                            .on_click(move |_, _, cx| {
                                let _ =
                                    owner.update(cx, |this, cx| this.set_default_app(app_type, cx));
                            }),
                    )
                })
            });
        div()
            // The modal backdrop must block hit testing, not just cover the content.
            .occlude()
            .absolute()
            .inset_0()
            .bg(gpui_kit::black().opacity(0.8))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .relative()
                    .w(px(576.))
                    .max_h(relative(0.85))
                    .v_flex()
                    .rounded_lg()
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().popover)
                    .shadow_lg()
                    .child(
                        div()
                            .px_6()
                            .pt_6()
                            .pb_2()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(18.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(tr(language, "settings.title")),
                            )
                            .child(
                                Button::new("close-settings")
                                    .ghost()
                                    .compact()
                                    .absolute()
                                    .top_4()
                                    .right_4()
                                    .size(px(32.))
                                    .icon(IconName::Close)
                                    .tooltip(tr(language, "settings.close"))
                                    .accessibility_label(tr(language, "settings.close"))
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.toggle_settings(cx)),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .h(px(40.))
                            .px_6()
                            .flex()
                            .items_center()
                            .gap_6()
                            .border_b_1()
                            .border_color(cx.theme().border)
                            .child(self.tab_button(
                                "tab-general",
                                IconName::Settings,
                                tr(language, "settings.general"),
                                tab == SettingsTab::General,
                                SettingsTab::General,
                                cx,
                            ))
                            .child(self.tab_button(
                                "tab-experience",
                                IconName::Star,
                                tr(language, "settings.experience"),
                                tab == SettingsTab::Experience,
                                SettingsTab::Experience,
                                cx,
                            ))
                            .child(self.tab_button(
                                "tab-terminal",
                                IconName::SquareTerminal,
                                tr(language, "settings.terminal"),
                                tab == SettingsTab::Terminal,
                                SettingsTab::Terminal,
                                cx,
                            ))
                            .child(self.tab_button(
                                "tab-about",
                                IconName::Info,
                                tr(language, "settings.about"),
                                tab == SettingsTab::About,
                                SettingsTab::About,
                                cx,
                            )),
                    )
                    .child(
                        div()
                            .id("settings-content")
                            .debug_selector(|| "settings-content".into())
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .px_6()
                            .pt_4()
                            .pb_8()
                            .v_flex()
                            .gap_6()
                            .when(tab == SettingsTab::About, |view| {
                                view.child(
                                    div()
                                        .id("settings-about")
                                        .debug_selector(|| "settings-about".into())
                                        .v_flex()
                                        .items_center()
                                        .py_4()
                                        .gap_2()
                                        .child(
                                            img(crate::app_assets::APP_LOGO)
                                                .size(px(192.))
                                                .object_fit(ObjectFit::Contain),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(20.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .child("Yes Sessions"),
                                        )
                                        .child(
                                            div()
                                                .text_sm()
                                                .text_color(cx.theme().muted_foreground)
                                                .child(format!(
                                                    "{} {}",
                                                    tr(language, "settings.version"),
                                                    env!("CARGO_PKG_VERSION")
                                                )),
                                        ),
                                )
                            })
                            .when(tab == SettingsTab::General, |view| {
                                view.child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .border_b_1()
                                        .border_color(cx.theme().border.opacity(0.6))
                                        .pb_6()
                                        .child(
                                            div()
                                                .v_flex()
                                                .gap_1()
                                                .child(
                                                    div()
                                                        .text_sm()
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .child(tr(language, "settings.language")),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(cx.theme().muted_foreground)
                                                        .child(tr(
                                                            language,
                                                            "settings.languageDescription",
                                                        )),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .gap_2()
                                                .child(self.option_button(
                                                    "language-en",
                                                    "English",
                                                    language == Language::En,
                                                    |this, _, cx| {
                                                        this.set_language(Language::En, cx)
                                                    },
                                                    cx,
                                                ))
                                                .child(self.option_button(
                                                    "language-zh",
                                                    "简体中文",
                                                    language == Language::Zh,
                                                    |this, _, cx| {
                                                        this.set_language(Language::Zh, cx)
                                                    },
                                                    cx,
                                                )),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .border_b_1()
                                        .border_color(cx.theme().border.opacity(0.6))
                                        .pb_6()
                                        .child(
                                            div()
                                                .v_flex()
                                                .gap_1()
                                                .child(
                                                    div()
                                                        .text_sm()
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .child(tr(language, "settings.theme")),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(cx.theme().muted_foreground)
                                                        .child(tr(
                                                            language,
                                                            "settings.themeDescription",
                                                        )),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .gap_2()
                                                .child(self.option_button(
                                                    "theme-system",
                                                    tr(language, "settings.themeSystem"),
                                                    self.settings.theme == ThemePreference::System,
                                                    |this, window, cx| {
                                                        this.set_theme(
                                                            ThemePreference::System,
                                                            window,
                                                            cx,
                                                        )
                                                    },
                                                    cx,
                                                ))
                                                .child(self.option_button(
                                                    "theme-light",
                                                    tr(language, "settings.themeLight"),
                                                    self.settings.theme == ThemePreference::Light,
                                                    |this, window, cx| {
                                                        this.set_theme(
                                                            ThemePreference::Light,
                                                            window,
                                                            cx,
                                                        )
                                                    },
                                                    cx,
                                                ))
                                                .child(self.option_button(
                                                    "theme-dark",
                                                    tr(language, "settings.themeDark"),
                                                    self.settings.theme == ThemePreference::Dark,
                                                    |this, window, cx| {
                                                        this.set_theme(
                                                            ThemePreference::Dark,
                                                            window,
                                                            cx,
                                                        )
                                                    },
                                                    cx,
                                                )),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .border_b_1()
                                        .border_color(cx.theme().border.opacity(0.6))
                                        .pb_6()
                                        .child(
                                            div()
                                                .min_w_0()
                                                .flex_1()
                                                .pr_4()
                                                .v_flex()
                                                .gap_1()
                                                .child(
                                                    div()
                                                        .text_sm()
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .child(tr(
                                                            language,
                                                            "settings.contentWidth",
                                                        )),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(cx.theme().muted_foreground)
                                                        .child(tr(
                                                            language,
                                                            "settings.contentWidthDescription",
                                                        )),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex_none()
                                                .flex()
                                                .gap_2()
                                                .child(
                                                    self.option_button(
                                                        "content-width-compact",
                                                        tr(
                                                            language,
                                                            "settings.contentWidthCompact",
                                                        ),
                                                        self.settings.content_width
                                                            == ContentWidth::Compact,
                                                        |this, _, cx| {
                                                            this.set_content_width(
                                                                ContentWidth::Compact,
                                                                cx,
                                                            )
                                                        },
                                                        cx,
                                                    )
                                                    .tooltip("760px"),
                                                )
                                                .child(
                                                    self.option_button(
                                                        "content-width-standard",
                                                        tr(
                                                            language,
                                                            "settings.contentWidthStandard",
                                                        ),
                                                        self.settings.content_width
                                                            == ContentWidth::Standard,
                                                        |this, _, cx| {
                                                            this.set_content_width(
                                                                ContentWidth::Standard,
                                                                cx,
                                                            )
                                                        },
                                                        cx,
                                                    )
                                                    .tooltip("960px"),
                                                )
                                                .child(
                                                    self.option_button(
                                                        "content-width-wide",
                                                        tr(language, "settings.contentWidthWide"),
                                                        self.settings.content_width
                                                            == ContentWidth::Wide,
                                                        |this, _, cx| {
                                                            this.set_content_width(
                                                                ContentWidth::Wide,
                                                                cx,
                                                            )
                                                        },
                                                        cx,
                                                    )
                                                    .tooltip("1200px"),
                                                )
                                                .child(
                                                    self.option_button(
                                                        "content-width-full",
                                                        tr(language, "settings.contentWidthFull"),
                                                        self.settings.content_width
                                                            == ContentWidth::Full,
                                                        |this, _, cx| {
                                                            this.set_content_width(
                                                                ContentWidth::Full,
                                                                cx,
                                                            )
                                                        },
                                                        cx,
                                                    )
                                                    .tooltip("100%"),
                                                ),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            div()
                                                .v_flex()
                                                .gap_1()
                                                .child(
                                                    div()
                                                        .text_sm()
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .child(tr(language, "settings.defaultApp")),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(cx.theme().muted_foreground)
                                                        .child(tr(
                                                            language,
                                                            "settings.defaultAppDescription",
                                                        )),
                                                ),
                                        )
                                        .child(default_control),
                                )
                                .child(self.visible_apps_setting(cx))
                            })
                            .when(tab == SettingsTab::Experience, |view| {
                                view.gap_5()
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(tr(language, "settings.experienceDescription")),
                                    )
                                    .child(self.experience_group(
                                        "settings.groupConversation",
                                        "settings.groupConversationDescription",
                                        vec![
                                            self.chat_layout_setting(cx).into_any_element(),
                                            self.boolean_setting(
                                                "show-thinking",
                                                IconName::Asterisk,
                                                tr(language, "settings.showThinking"),
                                                tr(language, "settings.showThinkingDescription"),
                                                self.settings.show_thinking_content,
                                                |settings| &mut settings.show_thinking_content,
                                                Self::ignore_setting_change,
                                                cx,
                                            )
                                            .into_any_element(),
                                            self.boolean_setting(
                                                "collapse-bash",
                                                IconName::SquareTerminal,
                                                tr(language, "settings.collapseBash"),
                                                tr(language, "settings.collapseBashDescription"),
                                                self.settings.collapse_bash_blocks,
                                                |settings| &mut settings.collapse_bash_blocks,
                                                Self::ignore_setting_change,
                                                cx,
                                            )
                                            .into_any_element(),
                                        ],
                                        cx,
                                    ))
                                    .child(self.experience_group(
                                        "settings.groupSessionDetail",
                                        "settings.groupSessionDetailDescription",
                                        vec![
                                            self.boolean_setting(
                                                "timeline-switcher",
                                                IconName::ChartPie,
                                                tr(language, "settings.enableTimelineSwitcher"),
                                                tr(
                                                    language,
                                                    "settings.enableTimelineSwitcherDescription",
                                                ),
                                                self.settings.enable_timeline_switcher,
                                                |settings| &mut settings.enable_timeline_switcher,
                                                Self::apply_timeline_switcher_setting,
                                                cx,
                                            )
                                            .into_any_element(),
                                            self.boolean_setting(
                                                "export-action",
                                                IconName::ExternalLink,
                                                tr(language, "settings.showExportAction"),
                                                tr(
                                                    language,
                                                    "settings.showExportActionDescription",
                                                ),
                                                self.settings.show_export_action,
                                                |settings| &mut settings.show_export_action,
                                                Self::ignore_setting_change,
                                                cx,
                                            )
                                            .into_any_element(),
                                            self.boolean_setting(
                                                "resume-action",
                                                IconName::Play,
                                                tr(language, "settings.showResumeAction"),
                                                tr(
                                                    language,
                                                    "settings.showResumeActionDescription",
                                                ),
                                                self.settings.show_resume_action,
                                                |settings| &mut settings.show_resume_action,
                                                Self::ignore_setting_change,
                                                cx,
                                            )
                                            .into_any_element(),
                                        ],
                                        cx,
                                    ))
                                    .child(self.experience_group(
                                        "settings.groupSessionList",
                                        "settings.groupSessionListDescription",
                                        vec![
                                            self.boolean_setting(
                                                "title-marquee",
                                                IconName::CaseSensitive,
                                                tr(language, "settings.titleMarquee"),
                                                tr(
                                                    language,
                                                    "settings.titleMarqueeDescription",
                                                ),
                                                self.settings.enable_title_marquee,
                                                |settings| &mut settings.enable_title_marquee,
                                                Self::ignore_setting_change,
                                                cx,
                                            )
                                            .into_any_element(),
                                            self.boolean_setting(
                                                "include-archived-sessions",
                                                IconName::Inbox,
                                                tr(language, "settings.includeArchivedSessions"),
                                                tr(
                                                    language,
                                                    "settings.includeArchivedSessionsDescription",
                                                ),
                                                self.settings.include_archived_opencode_sessions,
                                                |settings| {
                                                    &mut settings.include_archived_opencode_sessions
                                                },
                                                Self::apply_archived_sessions_setting,
                                                cx,
                                            )
                                            .into_any_element(),
                                        ],
                                        cx,
                                    ))
                            })
                            .when(tab == SettingsTab::Terminal, |view| {
                                view.gap_4()
                                    .child(
                                        div()
                                            .v_flex()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .child(tr(language, "settings.terminal")),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(cx.theme().muted_foreground)
                                                    .child(tr(
                                                        language,
                                                        "settings.terminalDescription",
                                                    )),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .v_flex()
                                            .gap_2()
                                            .child(self.terminal_setting(
                                                "terminal-auto",
                                                PreferredTerminal::Auto,
                                                IconName::SquareTerminal,
                                                tr(language, "settings.terminalAuto"),
                                                tr(language, "settings.terminalAutoDescription"),
                                                cx,
                                            ))
                                            .when(self.terminal_info.ghostty_installed, |view| {
                                                view.child(self.terminal_setting(
                                                    "terminal-ghostty",
                                                    PreferredTerminal::Ghostty,
                                                    IconName::SquareTerminal,
                                                    "Ghostty",
                                                    tr(
                                                        language,
                                                        "settings.terminalGhosttyDescription",
                                                    ),
                                                    cx,
                                                ))
                                            })
                                            .when(self.terminal_info.kitty_installed, |view| {
                                                view.child(self.terminal_setting(
                                                    "terminal-kitty",
                                                    PreferredTerminal::Kitty,
                                                    IconName::SquareTerminal,
                                                    "Kitty",
                                                    tr(
                                                        language,
                                                        "settings.terminalKittyDescription",
                                                    ),
                                                    cx,
                                                ))
                                            })
                                            .child(self.terminal_setting(
                                                "terminal-macos",
                                                PreferredTerminal::Terminal,
                                                IconName::SquareTerminal,
                                                "Terminal.app",
                                                tr(language, "settings.terminalMacDescription"),
                                                cx,
                                            )),
                                    )
                            }),
                    ),
            )
            .into_any_element()
    }

    fn experience_group(
        &self,
        title: &'static str,
        description: &'static str,
        rows: Vec<AnyElement>,
        cx: &App,
    ) -> AnyElement {
        let language = self.settings.language;
        let mut list = div()
            .w_full()
            .v_flex()
            .rounded_lg()
            .border_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().background)
            .overflow_hidden();
        for (index, row) in rows.into_iter().enumerate() {
            if index > 0 {
                list = list.child(div().w_full().h(px(1.)).bg(cx.theme().border.opacity(0.55)));
            }
            list = list.child(row);
        }
        div()
            .debug_selector(move || format!("settings-group-{title}").into())
            .v_flex()
            .gap_2()
            .w_full()
            .child(
                div()
                    .v_flex()
                    .gap(px(2.))
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(cx.theme().foreground)
                            .child(tr(language, title)),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(tr(language, description)),
                    ),
            )
            .child(list)
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn boolean_setting(
        &self,
        id: &'static str,
        icon: IconName,
        label: &'static str,
        description: &'static str,
        value: bool,
        field: fn(&mut AppSettings) -> &mut bool,
        after_change: fn(&mut Self, &mut Context<Self>),
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        BaseButton::new(id)
            .debug_selector(move || id.into())
            .accessibility_label(label)
            .w_full()
            .flex()
            .items_center()
            .justify_start()
            .gap_3()
            .px_4()
            .py_3()
            .bg(if value {
                cx.theme().button.opacity(0.55)
            } else {
                cx.theme().transparent
            })
            .cursor_pointer()
            .hover(|style| style.bg(cx.theme().accent.opacity(0.35)))
            .on_click(cx.listener(move |this, _, _, cx| {
                let current = field(&mut this.settings);
                *current = !*current;
                this.save_settings();
                after_change(this, cx);
                cx.notify();
            }))
            .child(
                div()
                    .flex_none()
                    .size(px(32.))
                    .rounded_md()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(if value {
                        cx.theme().primary
                    } else {
                        cx.theme().muted
                    })
                    .text_color(if value {
                        cx.theme().primary_foreground
                    } else {
                        cx.theme().muted_foreground
                    })
                    .child(Icon::new(icon).size(px(15.))),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .v_flex()
                    .gap_1()
                    .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(label))
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(description),
                    ),
            )
            .child(
                div()
                    .relative()
                    .flex_none()
                    .w(px(40.))
                    .h(px(20.))
                    .rounded_full()
                    .bg(if value {
                        cx.theme().primary
                    } else {
                        cx.theme().muted
                    })
                    .child(
                        div()
                            .absolute()
                            .top(px(4.))
                            .left(if value { px(24.) } else { px(4.) })
                            .size(px(12.))
                            .rounded_full()
                            .bg(gpui_kit::white()),
                    ),
            )
    }

    fn chat_layout_setting(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let enabled = self.settings.chat_layout == ChatLayout::Bubble;
        BaseButton::new("chat-layout-setting")
            .accessibility_label(tr(self.settings.language, "settings.chatLayout"))
            .w_full()
            .flex()
            .items_center()
            .justify_start()
            .gap_3()
            .px_4()
            .py_3()
            .bg(if enabled {
                cx.theme().button.opacity(0.55)
            } else {
                cx.theme().transparent
            })
            .cursor_pointer()
            .hover(|style| style.bg(cx.theme().accent.opacity(0.35)))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.set_chat_layout(
                    if enabled {
                        ChatLayout::Left
                    } else {
                        ChatLayout::Bubble
                    },
                    cx,
                )
            }))
            .child(
                div()
                    .flex_none()
                    .size(px(32.))
                    .rounded_md()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(if enabled {
                        cx.theme().primary
                    } else {
                        cx.theme().muted
                    })
                    .text_color(if enabled {
                        cx.theme().primary_foreground
                    } else {
                        cx.theme().muted_foreground
                    })
                    .child(Icon::new(IconName::LayoutDashboard).size(px(15.))),
            )
            .child(
                div()
                    .flex_1()
                    .v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child(tr(self.settings.language, "settings.chatLayout")),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(tr(self.settings.language, "settings.chatLayoutDescription")),
                    ),
            )
            .child(
                div()
                    .relative()
                    .flex_none()
                    .w(px(40.))
                    .h(px(20.))
                    .rounded_full()
                    .bg(if enabled {
                        cx.theme().primary
                    } else {
                        cx.theme().muted
                    })
                    .child(
                        div()
                            .absolute()
                            .top(px(4.))
                            .left(if enabled { px(24.) } else { px(4.) })
                            .size(px(12.))
                            .rounded_full()
                            .bg(gpui_kit::white()),
                    ),
            )
    }

    fn terminal_setting(
        &self,
        id: &'static str,
        terminal: PreferredTerminal,
        icon: IconName,
        label: &'static str,
        description: &'static str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let selected = self.settings.preferred_terminal == terminal;
        BaseButton::new(id)
            .accessibility_label(label)
            .w_full()
            .flex()
            .items_center()
            .justify_start()
            .gap_3()
            .p(px(10.))
            .rounded_md()
            .border_1()
            .border_color(if selected {
                cx.theme().list_active_border
            } else {
                cx.theme().border.opacity(0.6)
            })
            .bg(if selected {
                cx.theme().button
            } else {
                cx.theme().background
            })
            .cursor_pointer()
            .hover(|style| {
                style
                    .border_color(cx.theme().list_active_border)
                    .bg(cx.theme().button)
            })
            .on_click(cx.listener(move |this, _, _, cx| this.set_terminal(terminal, cx)))
            .child(
                div()
                    .flex_none()
                    .size(px(32.))
                    .rounded_md()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(if selected {
                        cx.theme().primary
                    } else {
                        cx.theme().muted
                    })
                    .text_color(if selected {
                        cx.theme().primary_foreground
                    } else {
                        cx.theme().muted_foreground
                    })
                    .child(Icon::new(icon).size(px(16.))),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .v_flex()
                    .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(label))
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(description),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .size(px(16.))
                    .rounded_full()
                    .border_2()
                    .border_color(if selected {
                        cx.theme().primary
                    } else {
                        cx.theme().muted_foreground.opacity(0.3)
                    })
                    .bg(if selected {
                        cx.theme().primary
                    } else {
                        cx.theme().transparent
                    })
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(selected, |view| {
                        view.child(div().size(px(6.)).rounded_full().bg(gpui_kit::white()))
                    }),
            )
    }
}

impl Render for YesSessions {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.companion_mode {
            return self.render_companion(window, cx);
        }
        if let Some(error) = self.error.take() {
            // Root owns the notification layer; update it after this render completes.
            window.defer(cx, move |window, cx| {
                window.push_notification(Notification::error(error).id::<YesSessions>(), cx);
            });
        }
        if window.focused(cx).is_none() {
            self.root_focus.focus(window, cx);
        }
        div()
            .id("yes-sessions-root")
            .debug_selector(|| "yes-sessions-root".into())
            .track_focus(&self.root_focus)
            .when(
                self.root_focus.is_focused(window)
                    && self.detail.is_some()
                    && !self.dashboard_open
                    && !self.settings_open
                    && !self.preview_open
                    && self.session_search.input.is_none()
                    && self.agent_search.input.is_none(),
                |view| view.key_context("SessionNavigation"),
            )
            .on_action(
                cx.listener(|this, _: &crate::commands::ScrollSessionToTop, _, cx| {
                    this.conversation_state.update(cx, |state, cx| {
                        state.scroll_to_item(0, cx);
                    });
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::commands::ScrollSessionToBottom, _, cx| {
                    this.set_active_unread(0);
                    this.conversation_state
                        .update(cx, |state, cx| state.scroll_to_end(cx));
                    cx.notify();
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::commands::OpenSettings, _, cx| {
                    this.settings_open = true;
                    cx.notify();
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::commands::FindInSession, window, cx| {
                    if !this.dashboard_open {
                        this.open_session_search(window, cx)
                    }
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::commands::FindInAgent, window, cx| {
                    if !this.dashboard_open {
                        this.open_agent_search(window, cx)
                    }
                }),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" && this.dashboard_open && !this.settings_open {
                    this.dashboard_open = false;
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                if this.agent_search.input.is_some() {
                    match event.keystroke.key.as_str() {
                        "up" | "down" if this.agent_search_query_focused(window, cx) => {
                            this.step_agent_search(event.keystroke.key == "up", cx);
                            cx.stop_propagation();
                            return;
                        }
                        "escape" => {
                            if this.agent_search.filter_open() {
                                return;
                            }
                            this.close_agent_search(window, cx);
                            cx.stop_propagation();
                            return;
                        }
                        _ => {}
                    }
                }
                if this.session_search.input.is_some()
                    && matches!(event.keystroke.key.as_str(), "up" | "down")
                {
                    this.step_session_search(event.keystroke.key == "up", cx);
                    cx.stop_propagation();
                    return;
                }
                if event.keystroke.key == "escape" && this.session_search.input.is_some() {
                    this.session_search = SessionSearch::default();
                    this.root_focus.focus(window, cx);
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                if this.settings.enable_timeline_switcher
                    && this.detail_view == SessionDetailView::Timeline
                    && this.timeline_selected.is_some()
                    && !this.settings_open
                    && !this.dashboard_open
                    && !this.preview_open
                {
                    match event.keystroke.key.as_str() {
                        "up" | "down" => {
                            let delta = if event.keystroke.key == "up" { -1 } else { 1 };
                            this.step_timeline_selection(delta, cx);
                            cx.stop_propagation();
                            return;
                        }
                        "escape" => {
                            this.clear_timeline_selection(cx);
                            cx.stop_propagation();
                            return;
                        }
                        _ => {}
                    }
                }
                if event.keystroke.key == "escape" && this.preview_open && !this.settings_open {
                    let returned = this.workspace_preview.as_ref().is_some_and(|preview| {
                        preview.update(cx, |preview, cx| preview.return_to_list(cx))
                    });
                    if !returned {
                        this.set_preview_open(false, cx);
                    }
                    cx.stop_propagation();
                }
            }))
            .relative()
            .v_flex()
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(self.render_header(window, cx))
            .when(!self.companion_mode && self.tab_order.len() >= 2, |view| {
                view.child(self.render_tab_bar(cx))
            })
            .child(div().flex_1().min_h_0().flex().p_4().child({
                if self.dashboard_open {
                    self.dashboard.as_ref().unwrap().clone().into_any_element()
                } else {
                    let detail = self.render_detail(window, cx);
                    let sessions = if self.settings.sidebar_collapsed {
                        detail
                    } else {
                        div()
                            .id("sessions-workspace")
                            .flex()
                            .size_full()
                            .min_w_0()
                            .on_drag_move(cx.listener(
                                |this, event: &DragMoveEvent<SidebarResize>, _, cx| {
                                    let max_width = (event.bounds.size.width - px(280.))
                                        .clamp(px(160.), px(960.));
                                    this.sidebar_width = (event.event.position.x
                                        - event.bounds.left())
                                    .clamp(px(160.), max_width);
                                    cx.notify();
                                },
                            ))
                            .child(
                                div()
                                    .w(self.sidebar_width)
                                    .flex_shrink_1()
                                    .min_w(px(160.))
                                    .h_full()
                                    .child(self.render_sidebar(cx)),
                            )
                            .child(
                                div()
                                    .debug_selector(|| "sessions-main-content".into())
                                    .relative()
                                    .flex_1()
                                    .min_w(px(280.))
                                    .h_full()
                                    .child(detail)
                                    .child(
                                        gpui_kit::base::resize_handle(
                                            "sidebar-resize",
                                            Axis::Horizontal,
                                        )
                                        .on_drag(
                                            SidebarResize,
                                            |drag, _, _, cx| {
                                                cx.stop_propagation();
                                                cx.new(|_| drag.clone())
                                            },
                                        ),
                                    ),
                            )
                            .into_any_element()
                    };
                    if self.preview_open {
                        h_resizable("app-workspace-preview")
                            .child(
                                resizable_panel()
                                    .size_range(
                                        px(if self.settings.sidebar_collapsed {
                                            280.
                                        } else {
                                            440.
                                        })..px(4000.),
                                    )
                                    .child(sessions),
                            )
                            .child(
                                resizable_panel()
                                    .size(px(400.))
                                    .size_range(px(320.)..px(2400.))
                                    .child(self.render_workspace_preview(cx)),
                            )
                            .into_any_element()
                    } else {
                        sessions
                    }
                }
            }))
            .when(
                self.session_search.input.is_some() && self.detail.is_some(),
                |view| view.child(self.render_session_search(cx)),
            )
            .when(
                self.agent_search.input.is_some() && !self.settings_open,
                |view| view.child(self.render_agent_search(cx)),
            )
            .when(self.settings_open, |view| {
                view.child(self.render_settings(cx))
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, fs, path::PathBuf};

    use super::{
        accumulate_session_unread, ancestor_session_ids, detail_source_signature,
        directory_group_labels, format_count, mermaid_sources_changed, navigator_preview,
        navigator_window, selection_after_refresh, session_directory_group_key,
        session_unread_total, sidebar_session_title, unread_after_refresh,
        update_conversation_scroll,
    };
    use yes_core::{AppType, MessageType, Session, SessionMessage, model::SessionKind};

    #[gpui_kit::test]
    fn text_selection_stays_translucent_across_theme_changes(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{px, size};
        use yes_core::ThemePreference;

        struct ThemeTestView;
        impl gpui_kit::Render for ThemeTestView {
            fn render(
                &mut self,
                _: &mut gpui_kit::Window,
                _: &mut gpui_kit::Context<Self>,
            ) -> impl gpui_kit::IntoElement {
                gpui_kit::div()
            }
        }

        cx.update(gpui_kit::init);
        cx.open_window(size(px(300.), px(200.)), |window, cx| {
            for preference in [
                ThemePreference::Light,
                ThemePreference::Dark,
                ThemePreference::Light,
            ] {
                super::YesSessions::configure_theme(preference, window, cx);
                let theme = super::Theme::global(cx);
                assert!(theme.selection.a > 0.0 && theme.selection.a <= 0.45);
                let overlay = gpui_kit::Rgba::from(theme.selection);
                let background = gpui_kit::Rgba::from(theme.background);
                // Check the visible result of compositing, not just alpha: a
                // translucent pale color can pass the alpha check yet disappear.
                let channel_shift = ((overlay.r - background.r).abs()
                    + (overlay.g - background.g).abs()
                    + (overlay.b - background.b).abs())
                    * overlay.a
                    / 3.0;
                assert!(
                    channel_shift >= 0.1,
                    "selection is too faint: {channel_shift}"
                );
                assert_eq!(theme.list_active.a, 1.0);
                assert_eq!(theme.tokens.selection, theme.selection.into());
                let text_style = gpui_kit::base::text::TextViewStyle::from_theme(
                    &gpui_kit::base::Theme::global(cx),
                );
                assert_eq!(text_style.selection(), theme.selection);
            }
            ThemeTestView
        });
    }

    #[gpui_kit::test]
    fn settings_blocks_underlying_image_attachment_open(cx: &mut gpui_kit::TestAppContext) {
        use base64::Engine as _;
        use gpui_kit::{AppContext as _, px, size};
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(1000.), px(800.)), |window, cx| {
            let app = cx.new(|cx| super::YesSessions::new(window, cx));
            gpui_kit::component::Root::new(app, window, cx)
        });
        let app = window.root(cx).unwrap().read_with(cx, |root, _| {
            root.view()
                .clone()
                .downcast::<super::YesSessions>()
                .unwrap()
        });
        app.update(cx, |app, cx| {
            app.sessions_generation += 1;
            app.loading_sessions = false;
            app.settings_open = false;
            let image = base64::engine::general_purpose::STANDARD.encode(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="320" height="180"><rect width="320" height="180" fill="blue"/></svg>"#,
            );
            let mut message = SessionMessage::text(MessageType::User, "", "Image attachment");
            message.attachments.push(yes_core::SessionAttachment {
                name: "image.svg".into(),
                mime_type: Some("image/svg+xml".into()),
                embedded_fallback: None,
                source: yes_core::AttachmentSource::DataUrl(format!(
                    "data:image/svg+xml;base64,{image}"
                )),
            });
            app.detail = Some(std::sync::Arc::new(yes_core::SessionDetail {
                subtree_usage: None,
                session: session("settings-image", None),
                messages: vec![message],
            }));
            app.conversation_state.update(cx, |state, cx| state.reset(1, cx));
            cx.notify();
        });
        let mut visual = gpui_kit::VisualTestContext::from_window(*window, cx);
        visual.run_until_parked();
        let thumbnail = visual.debug_bounds("attachment-thumbnail").unwrap();
        app.update(cx, |app, cx| {
            app.settings_open = true;
            cx.notify();
        });
        visual.run_until_parked();
        visual.simulate_click(thumbnail.center(), Default::default());
        visual.run_until_parked();
        assert!(app.read_with(cx, |app, _| app.settings_open));
    }

    #[gpui_kit::test]
    fn settings_shortcut_opens_without_toggling_the_panel(cx: &mut gpui_kit::TestAppContext) {
        cx.update(gpui_kit::init);
        cx.update(crate::commands::init);
        let window = cx.open_window(
            gpui_kit::size(gpui_kit::px(1000.), gpui_kit::px(800.)),
            super::YesSessions::new,
        );
        let app = window.root(cx).unwrap();
        app.update(cx, |app, cx| {
            app.sessions_generation += 1;
            app.loading_sessions = false;
            app.settings_open = false;
            cx.notify();
        });
        let mut visual = gpui_kit::VisualTestContext::from_window(*window, cx);
        visual.run_until_parked();
        visual.simulate_keystrokes("cmd-,");
        visual.run_until_parked();
        app.read_with(cx, |app, _| assert!(app.settings_open));
        let about = visual.debug_bounds("tab-about").unwrap().center();
        visual.simulate_click(about, Default::default());
        visual.run_until_parked();
        app.read_with(cx, |app, _| {
            assert_eq!(app.settings_tab, super::SettingsTab::About);
        });
        assert!(visual.debug_bounds("settings-about").is_some());
        let general = visual.debug_bounds("tab-general").unwrap().center();
        visual.simulate_click(general, Default::default());
        visual.run_until_parked();
        app.read_with(cx, |app, _| {
            assert_eq!(app.settings_tab, super::SettingsTab::General);
        });
        visual.simulate_keystrokes("cmd-,");
        visual.run_until_parked();
        app.read_with(cx, |app, _| assert!(app.settings_open));
    }

    #[gpui_kit::test]
    fn content_width_buttons_update_and_persist_setting(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{px, size};
        use yes_core::{ContentWidth, SettingsStore as CoreSettingsStore};

        let root = std::env::temp_dir().join(format!(
            "yes-sessions-content-width-setting-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = CoreSettingsStore::new(root.join("settings.json"));
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(1000.), px(800.)), super::YesSessions::new);
        let app = window.root(cx).unwrap();
        app.update(cx, |app, cx| {
            app.sessions_generation += 1;
            app.loading_sessions = false;
            app.settings_store = CoreSettingsStore::new(root.join("settings.json"));
            app.settings_open = true;
            app.settings_tab = super::SettingsTab::General;
            app.settings.content_width = ContentWidth::Full;
            cx.notify();
        });
        let mut visual = gpui_kit::VisualTestContext::from_window(*window, cx);
        visual.run_until_parked();
        for (id, width) in [
            ("content-width-compact", ContentWidth::Compact),
            ("content-width-standard", ContentWidth::Standard),
            ("content-width-wide", ContentWidth::Wide),
            ("content-width-full", ContentWidth::Full),
        ] {
            let button = visual.debug_bounds(id).unwrap();
            visual.simulate_click(button.center(), Default::default());
            visual.run_until_parked();
            app.read_with(cx, |app, _| assert_eq!(app.settings.content_width, width));
            assert_eq!(store.load().content_width, width);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[gpui_kit::test]
    fn session_action_visibility_tracks_setting_and_persists(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{px, size};
        use std::sync::Arc;
        use yes_core::SettingsStore as CoreSettingsStore;

        let root = std::env::temp_dir().join(format!(
            "yes-sessions-session-actions-setting-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = CoreSettingsStore::new(root.join("settings.json"));
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(1200.), px(800.)), super::YesSessions::new);
        let app = window.root(cx).unwrap();
        app.update(cx, |app, cx| {
            app.sessions_generation += 1;
            app.loading_sessions = false;
            app.settings_store = CoreSettingsStore::new(root.join("settings.json"));
            app.settings_open = false;
            app.preview_open = false;
            app.dashboard_open = false;
            app.settings.sidebar_collapsed = true;
            app.settings.show_export_action = false;
            app.settings.show_resume_action = false;
            app.settings_tab = super::SettingsTab::Experience;
            app.selected_app = AppType::Claude;
            let detail = yes_core::SessionDetail {
                subtree_usage: None,
                session: session("session-actions", None),
                messages: vec![SessionMessage::text(
                    MessageType::User,
                    "2026-09-10T00:00:00Z",
                    "Check the header actions",
                )],
            };
            app.detail = Some(Arc::new(detail));
            app.conversation_state
                .update(cx, |state, cx| state.reset(1, cx));
            cx.notify();
        });
        let mut visual = gpui_kit::VisualTestContext::from_window(*window, cx);
        visual.run_until_parked();
        assert!(
            visual
                .debug_bounds("session-detail-header-content")
                .is_some()
        );
        assert!(visual.debug_bounds("export-session").is_none());
        assert!(visual.debug_bounds("resume-session").is_none());

        // Enabling only the export action persists it and shows only Export.
        app.update(cx, |app, cx| {
            app.settings_open = true;
            cx.notify();
        });
        visual.run_until_parked();
        let toggle = visual.debug_bounds("export-action").unwrap();
        visual.simulate_click(toggle.center(), Default::default());
        visual.run_until_parked();
        app.read_with(cx, |app, _| {
            assert!(app.settings.show_export_action);
            assert!(!app.settings.show_resume_action);
        });
        assert!(store.load().show_export_action);
        assert!(!store.load().show_resume_action);

        app.update(cx, |app, cx| {
            app.settings_open = false;
            cx.notify();
        });
        visual.run_until_parked();
        assert!(visual.debug_bounds("export-session").is_some());
        assert!(visual.debug_bounds("resume-session").is_none());

        // Turning export back off hides it and persists false.
        app.update(cx, |app, cx| {
            app.settings_open = true;
            cx.notify();
        });
        visual.run_until_parked();
        let toggle = visual.debug_bounds("export-action").unwrap();
        visual.simulate_click(toggle.center(), Default::default());
        visual.run_until_parked();
        app.read_with(cx, |app, _| {
            assert!(!app.settings.show_export_action);
            assert!(!app.settings.show_resume_action);
        });
        assert!(!store.load().show_export_action);
        assert!(!store.load().show_resume_action);

        app.update(cx, |app, cx| {
            app.settings_open = false;
            cx.notify();
        });
        visual.run_until_parked();
        assert!(visual.debug_bounds("export-session").is_none());
        assert!(visual.debug_bounds("resume-session").is_none());

        // Enabling only the resume action shows only Resume.
        app.update(cx, |app, cx| {
            app.settings_open = true;
            cx.notify();
        });
        visual.run_until_parked();
        let toggle = visual.debug_bounds("resume-action").unwrap();
        visual.simulate_click(toggle.center(), Default::default());
        visual.run_until_parked();
        app.read_with(cx, |app, _| {
            assert!(!app.settings.show_export_action);
            assert!(app.settings.show_resume_action);
        });
        assert!(!store.load().show_export_action);
        assert!(store.load().show_resume_action);

        app.update(cx, |app, cx| {
            app.settings_open = false;
            cx.notify();
        });
        visual.run_until_parked();
        assert!(visual.debug_bounds("export-session").is_none());
        assert!(visual.debug_bounds("resume-session").is_some());

        // Turning resume back off hides it and persists false.
        app.update(cx, |app, cx| {
            app.settings_open = true;
            cx.notify();
        });
        visual.run_until_parked();
        let toggle = visual.debug_bounds("resume-action").unwrap();
        visual.simulate_click(toggle.center(), Default::default());
        visual.run_until_parked();
        app.read_with(cx, |app, _| {
            assert!(!app.settings.show_export_action);
            assert!(!app.settings.show_resume_action);
        });
        assert!(!store.load().show_export_action);
        assert!(!store.load().show_resume_action);

        app.update(cx, |app, cx| {
            app.settings_open = false;
            cx.notify();
        });
        visual.run_until_parked();
        assert!(visual.debug_bounds("export-session").is_none());
        assert!(visual.debug_bounds("resume-session").is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[gpui_kit::test]
    fn timeline_switcher_setting_controls_header_toggle_and_persists(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::{px, size};
        use std::sync::Arc;
        use yes_core::SettingsStore as CoreSettingsStore;

        let root = std::env::temp_dir().join(format!(
            "yes-sessions-timeline-switcher-setting-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = CoreSettingsStore::new(root.join("settings.json"));
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(1200.), px(800.)), super::YesSessions::new);
        let app = window.root(cx).unwrap();
        app.update(cx, |app, cx| {
            app.sessions_generation += 1;
            app.loading_sessions = false;
            app.settings_store = CoreSettingsStore::new(root.join("settings.json"));
            app.settings_open = false;
            app.preview_open = false;
            app.dashboard_open = false;
            app.settings.sidebar_collapsed = true;
            app.settings.enable_timeline_switcher = false;
            app.settings_tab = super::SettingsTab::Experience;
            app.selected_app = AppType::Claude;
            let detail = yes_core::SessionDetail {
                subtree_usage: None,
                session: session("timeline-switcher-setting", None),
                messages: vec![SessionMessage::text(
                    MessageType::User,
                    "2026-09-10T00:00:00Z",
                    "Check the timeline switcher",
                )],
            };
            app.detail = Some(Arc::new(detail));
            app.conversation_state
                .update(cx, |state, cx| state.reset(1, cx));
            cx.notify();
        });
        let mut visual = gpui_kit::VisualTestContext::from_window(*window, cx);
        visual.run_until_parked();
        assert!(visual.debug_bounds("session-view-toggle").is_none());

        app.update(cx, |app, cx| {
            app.settings_open = true;
            cx.notify();
        });
        visual.run_until_parked();
        assert!(
            visual
                .debug_bounds("settings-group-settings.groupConversation")
                .is_some()
        );
        assert!(
            visual
                .debug_bounds("settings-group-settings.groupSessionDetail")
                .is_some()
        );
        assert!(
            visual
                .debug_bounds("settings-group-settings.groupSessionList")
                .is_some()
        );
        let settings_content = visual.debug_bounds("settings-content").unwrap();
        assert!(settings_content.size.height <= px(800.));
        let toggle = visual.debug_bounds("timeline-switcher").unwrap();
        visual.simulate_click(toggle.center(), Default::default());
        visual.run_until_parked();
        app.read_with(cx, |app, _| {
            assert!(app.settings.enable_timeline_switcher);
        });
        assert!(store.load().enable_timeline_switcher);

        app.update(cx, |app, cx| {
            app.settings_open = false;
            cx.notify();
        });
        visual.run_until_parked();
        assert!(visual.debug_bounds("session-view-toggle").is_some());
        let timeline = visual
            .debug_bounds("session-view-timeline")
            .unwrap()
            .center();
        visual.simulate_click(timeline, Default::default());
        visual.run_until_parked();
        app.read_with(cx, |app, _| {
            assert_eq!(app.detail_view, super::SessionDetailView::Timeline);
        });

        app.update(cx, |app, cx| {
            app.settings_open = true;
            cx.notify();
        });
        visual.run_until_parked();
        let toggle = visual.debug_bounds("timeline-switcher").unwrap();
        visual.simulate_click(toggle.center(), Default::default());
        visual.run_until_parked();
        app.read_with(cx, |app, _| {
            assert!(!app.settings.enable_timeline_switcher);
            assert_eq!(app.detail_view, super::SessionDetailView::Conversation);
            assert!(app.timeline_selected.is_none());
        });
        assert!(!store.load().enable_timeline_switcher);
        app.update(cx, |app, cx| {
            app.settings_open = false;
            cx.notify();
        });
        visual.run_until_parked();
        assert!(visual.debug_bounds("session-view-toggle").is_none());
        assert!(visual.debug_bounds("conversation-viewport").is_some());
        fs::remove_dir_all(root).unwrap();
    }

    #[gpui_kit::test]
    fn worktree_badge_only_renders_in_worktree_sessions(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{px, size};
        use std::sync::Arc;

        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(1200.), px(800.)), super::YesSessions::new);
        let app = window.root(cx).unwrap();
        app.update(cx, |app, cx| {
            app.sessions_generation += 1;
            app.loading_sessions = false;
            app.settings_open = false;
            app.preview_open = false;
            app.dashboard_open = false;
            app.settings.sidebar_collapsed = true;
            app.selected_app = AppType::Claude;
            let mut item = session("worktree-detail", None);
            item.is_worktree = true;
            app.detail = Some(Arc::new(yes_core::SessionDetail {
                subtree_usage: None,
                session: item,
                messages: vec![SessionMessage::text(
                    MessageType::User,
                    "2026-09-10T00:00:00Z",
                    "Check the worktree badge",
                )],
            }));
            app.conversation_state
                .update(cx, |state, cx| state.reset(1, cx));
            cx.notify();
        });
        let mut visual = gpui_kit::VisualTestContext::from_window(*window, cx);
        visual.run_until_parked();
        assert!(visual.debug_bounds("session-metadata-toolbar").is_some());
        assert!(visual.debug_bounds("session-worktree-badge").is_some());

        app.update(cx, |app, cx| {
            let mut detail = (**app.detail.as_ref().unwrap()).clone();
            detail.session.is_worktree = false;
            app.detail = Some(Arc::new(detail));
            cx.notify();
        });
        visual.run_until_parked();
        assert!(visual.debug_bounds("session-worktree-badge").is_none());
    }

    #[gpui_kit::test]
    fn compact_content_width_caps_and_centers_detail_content(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{px, size};
        use std::sync::Arc;
        use yes_core::ContentWidth;
        use yes_core::SettingsStore as CoreSettingsStore;

        let root = std::env::temp_dir().join(format!(
            "yes-sessions-content-width-layout-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(1600.), px(900.)), super::YesSessions::new);
        let app = window.root(cx).unwrap();
        app.update(cx, |app, cx| {
            app.sessions_generation += 1;
            app.loading_sessions = false;
            app.settings_store = CoreSettingsStore::new(root.join("settings.json"));
            app.settings.sidebar_collapsed = true;
            app.settings_open = false;
            app.preview_open = false;
            app.dashboard_open = false;
            app.settings.content_width = ContentWidth::Compact;
            app.selected_app = AppType::Claude;
            let detail = yes_core::SessionDetail {
                subtree_usage: None,
                session: session("content-width-layout", None),
                messages: vec![
                    SessionMessage::text(MessageType::User, "", "Check the content width"),
                    SessionMessage::text(MessageType::Assistant, "", "A centered reply"),
                ],
            };
            let turns = super::conversation_turn_count(&detail.messages, AppType::Claude);
            app.detail = Some(Arc::new(detail));
            app.conversation_state
                .update(cx, |state, cx| state.reset(turns, cx));
            cx.notify();
        });
        let mut visual = gpui_kit::VisualTestContext::from_window(*window, cx);
        visual.run_until_parked();
        let viewport = visual.debug_bounds("conversation-viewport").unwrap();
        let header = visual
            .debug_bounds("session-detail-header-content")
            .unwrap();
        let turn = visual.debug_bounds("conversation-turn-content-0").unwrap();
        let footer = visual.debug_bounds("conversation-end").unwrap();
        for bounds in [header, turn, footer] {
            assert!(bounds.size.width <= px(760.));
            assert!(bounds.size.width >= px(759.));
            assert!((f32::from(bounds.center().x - viewport.center().x)).abs() <= 1.);
        }

        app.update(cx, |app, cx| {
            app.set_content_width(ContentWidth::Full, cx);
        });
        visual.run_until_parked();
        assert!(visual.debug_bounds("conversation-turn-content-0").is_none());
        let viewport = visual.debug_bounds("conversation-viewport").unwrap();
        let header = visual
            .debug_bounds("session-detail-header-content")
            .unwrap();
        let turn = visual.debug_bounds("conversation-turn-0").unwrap();
        assert!(header.size.width > px(760.));
        assert!(turn.size.width > px(760.));
        assert!((header.size.width - (viewport.size.width - px(32.))).abs() <= px(1.));
        assert!((turn.size.width - (viewport.size.width - px(24.))).abs() <= px(1.));
        fs::remove_dir_all(root).unwrap();
    }

    #[gpui_kit::test]
    fn returning_from_nested_subagents_restores_parent_scroll_and_expansion(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::{px, size};
        use std::sync::Arc;
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(1000.), px(800.)), super::YesSessions::new);
        let app = window.root(cx).unwrap();
        app.update(cx, |app, cx| {
            app.sessions_generation += 1;
            app.loading_sessions = false;
            app.selected_app = AppType::Claude;
            let parent = session("parent", None);
            let child = session("child", Some("parent"));
            let grandchild = session("grandchild", Some("child"));
            app.sessions = Arc::new(vec![
                parent.clone(),
                child.clone(),
                grandchild,
                session("sibling", Some("parent")),
            ]);
            app.selected_session_id = Some(parent.id.clone());
            let parent_detail = Arc::new(yes_core::SessionDetail {
                subtree_usage: None,
                session: parent,
                messages: Vec::new(),
            });
            app.detail = Some(parent_detail.clone());
            app.conversation_state.update(cx, |state, cx| {
                state.reset(50, cx);
                state.scroll_to_item(23, cx);
            });
            let parent_scroll = app.conversation_state.clone();
            app.expanded_messages.insert(23);
            app.claude_xml_expanded.insert((23, 1), true);
            app.navigator_active_message = Some(23);
            app.unread_message_count = 4;
            app.select_session("child".into(), cx);
            assert_ne!(app.conversation_state, parent_scroll);
            assert_eq!(parent_scroll.read(cx).item_count(), 50);
            assert!(!parent_scroll.read(cx).is_following_tail());
            assert_eq!(app.parent_conversations.len(), 1);
            // Supply child content before the asynchronous load returns.
            app.detail = Some(Arc::new(yes_core::SessionDetail {
                subtree_usage: None,
                session: child,
                messages: Vec::new(),
            }));
            app.loading_detail = false;
            app.conversation_state.update(cx, |state, cx| {
                state.reset(12, cx);
                state.scroll_to_item(7, cx);
            });
            let child_scroll = app.conversation_state.clone();
            app.expanded_messages.insert(7);
            app.open_sub_agent("grandchild", cx);
            assert_eq!(app.parent_conversations.len(), 2);
            app.open_sub_agent("child", cx);
            assert_eq!(app.conversation_state, child_scroll);
            assert_eq!(app.conversation_state.read(cx).item_count(), 12);
            assert!(app.expanded_messages.contains(&7));
            app.select_session("sibling".into(), cx);
            assert_eq!(app.parent_conversations.len(), 1);
            assert_eq!(app.parent_conversations[0].scroll, parent_scroll);
            app.open_sub_agent("parent", cx);
            assert_eq!(app.conversation_state, parent_scroll);
            assert!(Arc::ptr_eq(app.detail.as_ref().unwrap(), &parent_detail));
            assert!(!app.loading_detail);
            assert!(app.parent_conversations.is_empty());
            assert_eq!(app.expanded_messages, std::collections::HashSet::from([23]));
            assert_eq!(app.claude_xml_expanded.get(&(23, 1)), Some(&true));
            assert_eq!(app.navigator_active_message, Some(23));
            assert_eq!(app.unread_message_count, 4);
            app.open_sub_agent("child", cx);
            app.select_session("unrelated".into(), cx);
            assert!(app.parent_conversations.is_empty());
            // Invalidate outstanding fixture loads; they must not overwrite the restored state.
            app.detail_generation += 1;
        });
    }

    #[gpui_kit::test]
    fn claude_xml_cards_expand_and_collapse_in_message(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{px, size};
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(1000.), px(800.)), super::YesSessions::new);
        let app = window.root(cx).unwrap();
        app.update(cx, |app, cx| {
            app.sessions_generation += 1;
            app.loading_sessions = false;
            app.settings.sidebar_collapsed = true;
            app.settings_open = false;
            app.selected_app = AppType::Claude;
            let mut fixture = session("xml-test", None);
            fixture.app_type = AppType::Claude;
            app.detail = Some(std::sync::Arc::new(yes_core::SessionDetail { subtree_usage: None,
                session: fixture,
                messages: vec![SessionMessage::text(MessageType::Assistant,
                    "2026-09-07T00:00:00Z",
                    "Before\n<path>/src/main.rs</path><type>file</type><content>fn main() {}</content>\nBetween\n<path>/src/</path><type>directory</type><entries>main.rs\nchild/</entries>\nAfter")],
            }));
            app.conversation_state.update(cx, |state, cx| state.reset(1, cx));
            cx.notify();
        });
        let mut visual = gpui_kit::VisualTestContext::from_window(*window, cx);
        assert!(visual.debug_bounds("xml-body-0-1").is_some());
        assert!(visual.debug_bounds("xml-body-0-3").is_none());
        let target = visual.debug_bounds("xml-card-0-3").unwrap().center();
        visual.simulate_click(target, Default::default());
        cx.run_until_parked();
        assert!(visual.debug_bounds("xml-body-0-3").is_some());
        let target = visual.debug_bounds("xml-action-false").unwrap().center();
        visual.simulate_click(target, Default::default());
        cx.run_until_parked();
        assert!(visual.debug_bounds("xml-body-0-1").is_none());
        assert!(visual.debug_bounds("xml-body-0-3").is_none());
        let target = visual.debug_bounds("xml-action-true").unwrap().center();
        visual.simulate_click(target, Default::default());
        cx.run_until_parked();
        assert!(visual.debug_bounds("xml-body-0-1").is_some());
        assert!(visual.debug_bounds("xml-body-0-3").is_some());
        app.update(cx, |app, cx| {
            app.selected_app = AppType::CodeBuddy;
            app.conversation_state
                .update(cx, |state, cx| state.reset(1, cx));
            cx.notify();
        });
        cx.run_until_parked();
        assert!(visual.debug_bounds("xml-card-0-1").is_none());
        app.update(cx, |app, cx| {
            app.selected_app = AppType::Claude;
            std::sync::Arc::make_mut(app.detail.as_mut().unwrap()).messages[0].message_type =
                MessageType::User;
            app.conversation_state
                .update(cx, |state, cx| state.reset(1, cx));
            cx.notify();
        });
        cx.run_until_parked();
        assert!(visual.debug_bounds("xml-card-0-1").is_none());
        app.update(cx, |app, cx| {
            app.reset_detail(cx);
        });
        assert!(app.read_with(cx, |app, _| app.claude_xml_expanded.is_empty()));
    }

    #[gpui_kit::test]
    fn navigator_keeps_its_rail_stable_and_preview_reachable(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{ScrollDelta, ScrollEvent, TouchPhase, point, px, size};
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(1000.), px(600.)), super::YesSessions::new);
        let app = window.root(cx).unwrap();
        app.update(cx, |app, cx| {
            app.sessions_generation += 1;
            app.loading_sessions = false;
            app.settings.sidebar_collapsed = true;
            app.settings_open = false;
            app.detail = Some(std::sync::Arc::new(yes_core::SessionDetail {
                subtree_usage: None,
                session: session("navigator-test", None),
                messages: (0..50)
                    .flat_map(|i| {
                        [
                            SessionMessage::text(
                                MessageType::User,
                                "2026-09-07T00:00:00Z",
                                format!("Question {i}"),
                            ),
                            SessionMessage::text(
                                MessageType::Assistant,
                                "2026-09-07T00:00:00Z",
                                format!("Answer {i}"),
                            ),
                        ]
                    })
                    .collect(),
            }));
            app.conversation_state
                .update(cx, |state, cx| state.reset(50, cx));
            cx.notify();
        });
        let mut visual = gpui_kit::VisualTestContext::from_window(*window, cx);
        let before = visual.debug_bounds("user-message-navigator").unwrap();
        cx.run_until_parked();
        // Select a stable rail window independently of the measured message heights.
        app.update(cx, |app, cx| {
            app.navigator_start = Some(0);
            cx.notify();
        });
        let tick = visual.debug_bounds("navigator-tick-2").unwrap();
        let content = visual.debug_bounds("conversation-end").unwrap();
        assert!(
            content.right() <= tick.left() - px(12.),
            "content must stop before the navigation gutter"
        );

        visual.simulate_mouse_move(tick.center(), None, Default::default());
        cx.run_until_parked();
        assert_eq!(
            before,
            visual.debug_bounds("user-message-navigator").unwrap()
        );
        let card = visual.debug_bounds("navigator-preview-card").unwrap();
        assert!(card.left() >= px(0.));
        visual.simulate_mouse_move(
            point(tick.left() - px(4.), tick.center().y),
            None,
            Default::default(),
        );
        assert!(visual.debug_bounds("navigator-preview-card").is_some());
        visual.simulate_mouse_move(card.center(), None, Default::default());
        assert!(visual.debug_bounds("navigator-preview-card").is_some());
        visual.simulate_click(card.center(), Default::default());
        cx.run_until_parked();
        assert_eq!(
            app.read_with(cx, |app, _| app.navigator_active_message),
            Some(4)
        );
        let tick = visual.debug_bounds("navigator-tick-2").unwrap();
        visual.simulate_mouse_move(tick.center(), None, Default::default());
        visual.simulate_event(ScrollEvent {
            position: tick.center(),
            delta: ScrollDelta::Pixels(point(px(0.), px(-120.))),
            modifiers: Default::default(),
            touch_phase: TouchPhase::Started,
            source: Default::default(),
        });
        cx.run_until_parked();
        assert!(app.read_with(cx, |app, _| app.navigator_start.unwrap_or_default()) > 0);
        assert_eq!(
            before,
            visual.debug_bounds("user-message-navigator").unwrap()
        );
        visual.simulate_event(ScrollEvent {
            position: tick.center(),
            delta: ScrollDelta::Pixels(point(px(0.), px(-120.))),
            modifiers: Default::default(),
            touch_phase: TouchPhase::Moved,
            source: Default::default(),
        });
        cx.run_until_parked();
        assert_eq!(app.read_with(cx, |app, _| app.navigator_start), Some(10));
        assert_eq!(
            app.read_with(cx, |app, _| app.navigator_active_message),
            Some(4)
        );
        visual.simulate_mouse_move(point(px(10.), px(100.)), None, Default::default());
        assert!(visual.debug_bounds("navigator-preview-card").is_none());
        app.update(cx, |app, cx| {
            app.conversation_state.update(cx, |state, cx| {
                state.scroll_to_item(20, cx);
            });
            cx.notify();
        });
        visual.run_until_parked();
        assert_eq!(
            app.read_with(cx, |app, _| app.navigator_active_message),
            Some(40)
        );
        app.update(cx, |app, cx| {
            app.conversation_state.update(cx, |state, cx| {
                state.scroll_to_item(5, cx);
            });
            cx.notify();
        });
        visual.run_until_parked();
        assert_eq!(
            app.read_with(cx, |app, _| app.navigator_active_message),
            Some(10)
        );
        visual.simulate_event(ScrollEvent {
            position: point(px(400.), px(400.)),
            delta: ScrollDelta::Pixels(point(px(0.), px(-600.))),
            modifiers: Default::default(),
            touch_phase: TouchPhase::Started,
            source: Default::default(),
        });
        visual.run_until_parked();
        assert!(app.read_with(cx, |app, _| app.navigator_active_message.unwrap()) > 10);

        app.update(cx, |app, cx| {
            app.reset_detail(cx);
            app.detail = Some(std::sync::Arc::new(yes_core::SessionDetail {
                subtree_usage: None,
                session: session("single-message", None),
                messages: vec![SessionMessage::text(
                    MessageType::User,
                    "2026-09-07T00:00:00Z",
                    "One question",
                )],
            }));
            app.conversation_state
                .update(cx, |state, cx| state.reset(1, cx));
            cx.notify();
        });
        cx.run_until_parked();
        assert!(visual.debug_bounds("user-message-navigator").is_none());
        let single_content = visual.debug_bounds("conversation-end").unwrap();
        assert_eq!(single_content.size.width, content.size.width + px(44.));
    }

    #[gpui_kit::test]
    fn tool_activity_collapses_expands_and_reveals_search_results(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::{px, size};
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(600.), px(600.)), super::YesSessions::new);
        let app = window.root(cx).unwrap();
        app.update(cx, |app, cx| {
            app.sessions_generation += 1;
            app.loading_sessions = false;
            app.settings.sidebar_collapsed = true;
            app.settings_open = false;
            app.selected_app = AppType::Codex;
            app.settings.collapse_bash_blocks = true;
            let messages = (0..6)
                .map(|index| {
                    let mut message = SessionMessage::text(
                        if index % 2 == 0 {
                            MessageType::ToolUse
                        } else {
                            MessageType::ToolResult
                        },
                        "2026-09-09T08:05:00Z",
                        "",
                    );
                    message.tool_name = Some("Exec".into());
                    message.call_id = Some(format!("call-{}", index / 2));
                    message
                })
                .collect();
            app.detail = Some(std::sync::Arc::new(yes_core::SessionDetail {
                subtree_usage: None,
                session: session("tools", None),
                messages,
            }));
            app.conversation_state
                .update(cx, |state, cx| state.reset(1, cx));
            cx.notify();
        });
        let mut visual = gpui_kit::VisualTestContext::from_window(*window, cx);
        let group = visual.debug_bounds("tool-activity-0").unwrap();
        let preview = visual.debug_bounds("tool-activity-preview-0").unwrap();
        assert_eq!(preview.size.height, px(76.));
        assert!(visual.debug_bounds("tool-card-0").is_some());
        assert!(visual.debug_bounds("tool-card-4").is_none());
        visual.simulate_click(group.center(), Default::default());
        assert!(visual.debug_bounds("tool-card-4").is_some());
        assert!(
            visual
                .debug_bounds("tool-activity-preview-0")
                .unwrap()
                .size
                .height
                > preview.size.height
        );
        let collapse = visual.debug_bounds("tool-activity-0").unwrap();
        visual.simulate_click(collapse.center(), Default::default());
        assert!(visual.debug_bounds("tool-card-4").is_none());
        visual.simulate_click(preview.center(), Default::default());
        assert!(visual.debug_bounds("tool-card-4").is_some());
        let collapse = visual.debug_bounds("tool-activity-0").unwrap();
        visual.simulate_click(collapse.center(), Default::default());
        assert!(visual.debug_bounds("tool-card-4").is_none());
        app.update(cx, |app, cx| {
            app.search_landing = Some((5, std::time::Instant::now()));
            cx.notify();
        });
        assert!(visual.debug_bounds("tool-card-4").is_some());
        visual.simulate_resize(size(px(440.), px(600.)));
        assert!(visual.debug_bounds("tool-activity-0").unwrap().right() <= px(440.));
    }

    #[gpui_kit::test]
    fn action_errors_use_a_single_dismissible_toast(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::component::WindowExt as _;
        use gpui_kit::{AppContext as _, px, size};
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(800.), px(600.)), |window, cx| {
            let app = cx.new(|cx| super::YesSessions::new(window, cx));
            gpui_kit::component::Root::new(app, window, cx)
        });
        let root = window.root(cx).unwrap();
        let app = root.read_with(cx, |root, _| {
            root.view()
                .clone()
                .downcast::<super::YesSessions>()
                .unwrap()
        });
        let mut visual = gpui_kit::VisualTestContext::from_window(*window, cx);
        for message in ["First failure", "Next failure"] {
            app.update(cx, |app, cx| {
                app.sessions_generation += 1;
                app.loading_sessions = false;
                // Advancing the toast clock must not refresh real provider files.
                app.refreshing_sessions = true;
                app.error = Some(message.into());
                cx.notify();
            });
            visual.debug_bounds("yes-sessions-root").unwrap();
            cx.run_until_parked();
            assert!(app.read_with(cx, |app, _| app.error.is_none()));
            assert_eq!(
                visual.update(|window, cx| window.notifications(cx).len()),
                1
            );
        }
        app.update(cx, |_, cx| cx.notify());
        visual.debug_bounds("yes-sessions-root").unwrap();
        cx.run_until_parked();
        assert_eq!(
            visual.update(|window, cx| window.notifications(cx).len()),
            1
        );
        cx.background_executor
            .advance_clock(std::time::Duration::from_secs(6));
        cx.run_until_parked();
        cx.background_executor
            .advance_clock(std::time::Duration::from_secs(1));
        cx.run_until_parked();
        assert!(visual.update(|window, cx| window.notifications(cx).is_empty()));
    }

    #[gpui_kit::test]
    fn released_text_selection_does_not_scroll_on_pointer_motion(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::{AppContext as _, MouseButton, point, px, size};
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(1000.), px(600.)), |window, cx| {
            let app = cx.new(|cx| super::YesSessions::new(window, cx));
            gpui_kit::component::Root::new(app, window, cx)
        });
        let app = window.root(cx).unwrap().read_with(cx, |root, _| {
            root.view()
                .clone()
                .downcast::<super::YesSessions>()
                .unwrap()
        });
        app.update(cx, |app, cx| {
            app.sessions_generation += 1;
            app.loading_sessions = false;
            app.settings.sidebar_collapsed = true;
            app.settings_open = false;
            app.detail = Some(std::sync::Arc::new(yes_core::SessionDetail {
                subtree_usage: None,
                session: session("selection-child", Some("parent")),
                messages: vec![SessionMessage::text(
                    MessageType::User,
                    "",
                    "Selectable message content for a scrolling regression.\n\n".repeat(80),
                )],
            }));
            app.conversation_state.update(cx, |state, cx| {
                state.reset(1, cx);
                state.scroll_to_item(0, cx);
            });
            cx.notify();
        });
        let mut visual = gpui_kit::VisualTestContext::from_window(*window, cx);
        visual.run_until_parked();
        app.update(cx, |app, cx| {
            app.conversation_state.update(cx, |state, cx| {
                state.scroll_to_item(0, cx);
            });
        });
        visual.run_until_parked();
        let viewport = visual.debug_bounds("conversation-viewport").unwrap();
        let bubble = visual.debug_bounds("conversation-bubble-0").unwrap();
        let start = point(bubble.left() + px(24.), bubble.top() + px(36.));
        let edge = point(start.x, viewport.bottom() - px(2.));
        visual.simulate_click(start, Default::default());
        visual.simulate_mouse_move(edge, None, Default::default());
        visual
            .executor()
            .advance_clock(std::time::Duration::from_millis(64));
        visual.run_until_parked();
        assert_eq!(
            visual.debug_bounds("conversation-bubble-0").unwrap().top(),
            bubble.top(),
            "a released click must not start edge autoscroll"
        );

        visual.simulate_mouse_down(start, MouseButton::Left, Default::default());
        visual.simulate_mouse_move(edge, Some(MouseButton::Left), Default::default());
        visual
            .executor()
            .advance_clock(std::time::Duration::from_millis(64));
        visual.run_until_parked();
        assert!(
            visual.debug_bounds("conversation-bubble-0").unwrap().top() < bubble.top(),
            "dragging a text selection must still scroll at the edge"
        );
        visual.simulate_mouse_up(edge, MouseButton::Left, Default::default());
        visual.run_until_parked();
        let stopped = visual.debug_bounds("conversation-bubble-0").unwrap().top();
        visual.simulate_mouse_move(edge, None, Default::default());
        visual
            .executor()
            .advance_clock(std::time::Duration::from_millis(64));
        visual.run_until_parked();
        assert_eq!(
            visual.debug_bounds("conversation-bubble-0").unwrap().top(),
            stopped
        );
    }

    #[gpui_kit::test]
    #[ignore = "manual performance probe; set YES_PROFILE_SESSION"]
    fn profile_real_session_render_and_scroll(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{ScrollDelta, ScrollEvent, TouchPhase, point, px, size};
        use std::time::Instant;
        let id = std::env::var("YES_PROFILE_SESSION").expect("set YES_PROFILE_SESSION");
        let provider = yes_core::ProviderRegistry::default()
            .get(AppType::CodeBuddy)
            .unwrap();
        let start = Instant::now();
        let detail = provider.session_detail_with_usage(&id).unwrap().unwrap();
        eprintln!(
            "provider {:?}; messages {}",
            start.elapsed(),
            detail.messages.len()
        );
        let count = super::conversation_turn_count(&detail.messages, AppType::CodeBuddy);
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(1200.), px(800.)), super::YesSessions::new);
        let app = window.root(cx).unwrap();
        app.update(cx, |app, cx| {
            app.sessions_generation += 1;
            app.detail_generation += 1;
            app.loading_sessions = false;
            app.loading_detail = false;
            app.settings.sidebar_collapsed = true;
            app.settings.collapse_bash_blocks = true;
            app.selected_app = AppType::CodeBuddy;
            app.detail = Some(std::sync::Arc::new(detail));
            app.conversation_state.update(cx, |state, cx| {
                state.reset(count, cx);
                state.scroll_to_item(0, cx);
            });
            cx.notify();
        });
        let mut visual = gpui_kit::VisualTestContext::from_window(*window, cx);
        let start = Instant::now();
        visual.run_until_parked();
        eprintln!("first render {:?}", start.elapsed());
        let viewport = visual.debug_bounds("conversation-viewport").unwrap();
        let mut frames = Vec::new();
        for _ in 0..40 {
            let start = Instant::now();
            visual.simulate_event(ScrollEvent {
                position: viewport.center(),
                delta: ScrollDelta::Pixels(point(px(0.), px(-400.))),
                modifiers: Default::default(),
                touch_phase: TouchPhase::Moved,
                source: Default::default(),
            });
            visual.run_until_parked();
            frames.push(start.elapsed());
        }
        frames.sort();
        eprintln!(
            "scroll p50 {:?}; p95 {:?}; max {:?}",
            frames[20], frames[38], frames[39]
        );
    }

    #[gpui_kit::test]
    fn fast_upward_scroll_after_jump_latest_preserves_nearby_history(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::{ScrollDelta, ScrollEvent, TouchPhase, point, px, size};
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(1000.), px(600.)), super::YesSessions::new);
        let app = window.root(cx).unwrap();
        let messages = (0..100)
            .flat_map(|i| {
                let user = SessionMessage::text(
                    MessageType::User,
                    "",
                    format!("Question {i}\n{}", "Historical content\n".repeat(25)),
                );
                let mut tool = SessionMessage::text(MessageType::ToolUse, "", "");
                tool.tool_name = Some("Bash".into());
                tool.call_id = Some(format!("call-{i}"));
                let mut result = SessionMessage::text(
                    MessageType::ToolResult,
                    "",
                    "Long tool output\n".repeat(100),
                );
                result.tool_name = tool.tool_name.clone();
                result.call_id = tool.call_id.clone();
                [user, tool, result]
            })
            .collect::<Vec<_>>();
        let detail = yes_core::SessionDetail {
            subtree_usage: None,
            session: session("scroll-anchor", None),
            messages,
        };
        let count = super::conversation_turn_count(&detail.messages, AppType::CodeBuddy);
        app.update(cx, |app, cx| {
            app.sessions_generation += 1;
            app.loading_sessions = false;
            app.settings.sidebar_collapsed = true;
            app.settings.collapse_bash_blocks = true;
            app.selected_app = AppType::CodeBuddy;
            app.detail = Some(std::sync::Arc::new(detail));
            app.conversation_state.update(cx, |state, cx| {
                state.reset(count, cx);
                state.scroll_to_item(0, cx);
            });
            cx.notify();
        });
        // The visual-test selector API requires static names; allocate them once per test.
        let selectors = (0..count)
            .map(|index| &*Box::leak(format!("conversation-turn-{index}").into_boxed_str()))
            .collect::<Vec<&'static str>>();
        let mut visual = gpui_kit::VisualTestContext::from_window(*window, cx);
        visual.run_until_parked();
        let jump = visual.debug_bounds("conversation-jump-latest").unwrap();
        visual.simulate_click(jump.center(), Default::default());
        visual.run_until_parked();
        assert!(visual.debug_bounds("conversation-end").is_some());
        let viewport = visual.debug_bounds("conversation-viewport").unwrap();
        visual.simulate_event(ScrollEvent {
            position: viewport.center(),
            delta: ScrollDelta::Pixels(point(px(0.), px(1500.))),
            modifiers: Default::default(),
            touch_phase: TouchPhase::Moved,
            source: Default::default(),
        });
        visual.run_until_parked();
        let visible = (0..count)
            .filter(|index| {
                visual
                    .debug_bounds(selectors[*index])
                    .is_some_and(|bounds| bounds.intersects(&viewport))
            })
            .collect::<Vec<_>>();
        assert!(app.read_with(cx, |app, _| app.expanded_messages.is_empty()));
        assert!(!visible.is_empty());
        assert!(
            visible[0] >= count - 10,
            "a 1500px gesture jumped across unmeasured history: {visible:?}, count={count}"
        );
        for _ in 0..30 {
            let before = (0..count)
                .filter_map(|index| {
                    visual
                        .debug_bounds(selectors[index])
                        .filter(|bounds| bounds.intersects(&viewport))
                        .map(|bounds| (index, bounds))
                })
                .collect::<Vec<_>>();
            visual.simulate_event(ScrollEvent {
                position: viewport.center(),
                delta: ScrollDelta::Pixels(point(px(0.), px(80.))),
                modifiers: Default::default(),
                touch_phase: TouchPhase::Moved,
                source: Default::default(),
            });
            visual.run_until_parked();
            let shifts = before
                .iter()
                .filter_map(|(index, bounds)| {
                    visual
                        .debug_bounds(selectors[*index])
                        .map(|next| f32::from(next.top() - bounds.top()))
                })
                .collect::<Vec<_>>();
            assert!(
                !shifts.is_empty(),
                "small gesture lost every visible anchor"
            );
            assert!(
                shifts.iter().all(|shift| *shift >= -1. && *shift <= 97.),
                "unexpected jump: {shifts:?}"
            );
            assert!(app.read_with(cx, |app, _| app.expanded_messages.is_empty()));
        }
    }

    #[gpui_kit::test]
    fn vim_shortcuts_scroll_session_and_preserve_search_input(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{px, size};
        cx.update(gpui_kit::init);
        cx.update(crate::commands::init);
        let window = cx.open_window(size(px(1000.), px(600.)), super::YesSessions::new);
        let app = window.root(cx).unwrap();
        app.update(cx, |app, cx| {
            app.sessions_generation += 1;
            app.loading_sessions = false;
            app.settings.sidebar_collapsed = true;
            app.settings_open = false;
            app.detail = Some(std::sync::Arc::new(yes_core::SessionDetail {
                subtree_usage: None,
                session: session("unread-test", None),
                messages: (0..30)
                    .map(|i| {
                        SessionMessage::text(
                            MessageType::User,
                            "2026-09-07T00:00:00Z",
                            format!("Message {i}\n{}", "History content\n".repeat(10)),
                        )
                    })
                    .collect(),
            }));
            app.conversation_state.update(cx, |state, cx| {
                state.reset(30, cx);
                state.scroll_to_end(cx);
            });
            cx.notify();
        });
        let mut visual = gpui_kit::VisualTestContext::from_window(*window, cx);
        visual.debug_bounds("session-detail-title").unwrap();
        assert!(visual.debug_bounds("conversation-end").is_some());
        visual.simulate_keystrokes("g");
        assert!(visual.debug_bounds("conversation-end").is_some());
        visual.simulate_keystrokes("g");
        assert!(visual.debug_bounds("conversation-end").is_none());
        assert!(visual.debug_bounds("conversation-turn-0").is_some());
        app.update(cx, |app, cx| {
            app.unread_message_count = 3;
            cx.notify();
        });
        visual.simulate_keystrokes("shift-g");
        assert!(visual.debug_bounds("conversation-end").is_some());
        assert_eq!(app.read_with(cx, |app, _| app.unread_message_count), 0);
        visual.simulate_keystrokes("cmd-f");
        visual.simulate_keystrokes("g g shift-g");
        app.read_with(cx, |app, cx| {
            assert_eq!(
                app.session_search.input.as_ref().unwrap().read(cx).value(),
                "ggG"
            );
        });
        assert!(visual.debug_bounds("conversation-end").is_some());
        visual.simulate_keystrokes("escape");
        app.update(cx, |app, cx| {
            app.settings_open = true;
            cx.notify();
        });
        visual.simulate_keystrokes("g g");
        app.read_with(cx, |app, cx| {
            assert!(app.conversation_state.read(cx).is_following_tail());
        });
    }

    #[gpui_kit::test]
    fn unread_button_keeps_count_through_layout_and_clears_on_click(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::{px, size};
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(1000.), px(600.)), super::YesSessions::new);
        let app = window.root(cx).unwrap();
        app.update(cx, |app, cx| {
            app.sessions_generation += 1;
            app.loading_sessions = false;
            app.settings.sidebar_collapsed = true;
            app.settings_open = false;
            app.detail = Some(std::sync::Arc::new(yes_core::SessionDetail {
                subtree_usage: None,
                session: session("unread-test", None),
                messages: (0..30)
                    .map(|i| {
                        SessionMessage::text(
                            MessageType::User,
                            "2026-09-07T00:00:00Z",
                            format!("Message {i}\n{}", "History content\n".repeat(10)),
                        )
                    })
                    .collect(),
            }));
            app.conversation_state.update(cx, |state, cx| {
                state.reset(30, cx);
                state.scroll_to_end(cx);
            });
            cx.notify();
        });
        let mut visual = gpui_kit::VisualTestContext::from_window(*window, cx);
        visual.debug_bounds("session-detail-title").unwrap();
        assert!(visual.debug_bounds("conversation-end").is_some());
        // Scroll state alone must update the parent overlay, without unread messages
        // or an explicit notification on the app entity.
        app.update(cx, |app, cx| {
            app.conversation_state.update(cx, |state, cx| {
                state.scroll_to_item(0, cx);
            });
        });
        cx.run_until_parked();
        assert!(visual.debug_bounds("conversation-jump-latest").is_some());
        assert!(visual.debug_bounds("conversation-end").is_none());
        app.update(cx, |app, cx| {
            app.conversation_state
                .update(cx, |state, cx| state.scroll_to_end(cx));
        });
        cx.run_until_parked();
        assert!(visual.debug_bounds("conversation-jump-latest").is_none());
        app.update(cx, |app, cx| {
            app.conversation_state.update(cx, |state, cx| {
                state.scroll_to_item(0, cx);
            });
            app.unread_message_count = 3;
            app.conversation_state.update(cx, |state, cx| {
                state.remeasure_items(0..30, cx);
            });
            cx.notify();
        });
        cx.run_until_parked();
        visual.debug_bounds("session-detail-title").unwrap();
        app.read_with(cx, |app, cx| {
            assert!(
                app.conversation_state.read(cx).is_scrolled_up(),
                "expected history position; following={}, count={}",
                app.conversation_state.read(cx).is_following_tail(),
                app.unread_message_count
            );
        });
        let button = visual.debug_bounds("conversation-jump-latest").unwrap();
        assert!(button.size.width > px(80.));
        assert_eq!(app.read_with(cx, |app, _| app.unread_message_count), 3);
        assert!(visual.debug_bounds("session-detail-unread").is_some());
        visual.simulate_click(button.center(), Default::default());
        cx.run_until_parked();
        assert_eq!(app.read_with(cx, |app, _| app.unread_message_count), 0);
        assert!(visual.debug_bounds("session-detail-unread").is_none());
        assert!(visual.debug_bounds("conversation-end").is_some());
    }

    #[gpui_kit::test]
    fn live_updates_preserve_manual_scroll_and_follow_only_at_tail(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::AppContext as _;
        use gpui_kit::component::message_scroller::MessageScrollerState;
        let state = cx.new(|cx| MessageScrollerState::new(10, cx));
        state.update(cx, |state, cx| {
            state.scroll_to_item(2, cx);
            assert!(!state.is_following_tail());
            update_conversation_scroll(state, 10, 12, cx);
            assert_eq!(state.item_count(), 12);
            assert!(!state.is_following_tail());
            update_conversation_scroll(state, 12, 12, cx);
            assert!(!state.is_following_tail());
            update_conversation_scroll(state, 12, 8, cx);
            assert!(!state.is_following_tail());
            state.scroll_to_end(cx);
            update_conversation_scroll(state, 8, 9, cx);
            assert!(state.is_following_tail());
        });
    }

    #[test]
    fn sidebar_subagent_title_prefixes_agent_type() {
        let mut child = session("child", Some("root"));
        assert_eq!(
            sidebar_session_title(&child, "Investigate layout".into()),
            "Investigate layout"
        );
        child.agent_type = Some("explorer".into());
        assert_eq!(
            sidebar_session_title(&child, "Investigate layout".into()),
            "[explorer] Investigate layout"
        );
        let mut main = session("root", None);
        main.agent_type = Some("Planner".into());
        assert_eq!(
            sidebar_session_title(&main, "Main task".into()),
            "Main task"
        );
    }

    #[test]
    fn sidebar_titles_collapse_multiline_whitespace() {
        let mut main = session("root", None);
        assert_eq!(
            sidebar_session_title(&main, "First line\nsecond line\r\nthird".into()),
            "First line second line third"
        );
        let mut child = session("child", Some("root"));
        child.agent_type = Some("explorer".into());
        assert_eq!(
            sidebar_session_title(&child, "First line\n\n  second\tline".into()),
            "[explorer] First line second line"
        );
        main.agent_type = Some("Planner".into());
        assert_eq!(
            sidebar_session_title(&main, "Only\r\none".into()),
            "Only one"
        );
    }

    #[test]
    fn unread_counts_messages_only_while_reading_history() {
        assert_eq!(unread_after_refresh(0, 10, 12, true), 2);
        assert_eq!(unread_after_refresh(2, 12, 15, true), 5);
        // Streaming an existing message and a compacted history add no messages.
        assert_eq!(unread_after_refresh(5, 15, 15, true), 5);
        assert_eq!(unread_after_refresh(5, 15, 10, true), 5);
        assert_eq!(unread_after_refresh(5, 15, 16, false), 0);
    }

    #[test]
    fn session_unread_tracks_each_sessions_message_growth() {
        let mut first = session("a", None);
        first.message_count = 10;
        let mut second = session("b", None);
        second.message_count = 4;
        let baseline = vec![first.clone(), second.clone()];
        let mut unread = HashMap::new();

        let mut round1 = baseline.clone();
        round1[0].message_count = 13;
        let mut brand_new = session("c", None);
        brand_new.message_count = 7;
        round1.push(brand_new);
        accumulate_session_unread(&baseline, &round1, &mut unread, None);
        assert_eq!(unread.get("a"), Some(&3));
        assert_eq!(unread.get("b"), None);
        assert_eq!(unread.get("c"), Some(&7));
        assert_eq!(session_unread_total(&unread), 10);

        let mut round2 = round1.clone();
        round2[0].message_count = 15;
        round2[1].message_count = 6;
        accumulate_session_unread(&round1, &round2, &mut unread, None);
        assert_eq!(unread.get("a"), Some(&5));
        assert_eq!(unread.get("b"), Some(&2));
        assert_eq!(session_unread_total(&unread), 14);

        let mut round3 = round2.clone();
        round3[0].message_count = 16;
        accumulate_session_unread(&round2, &round3, &mut unread, Some("a"));
        assert_eq!(unread.get("a"), Some(&5));

        accumulate_session_unread(&round3, &round3[..1], &mut unread, None);
        assert_eq!(unread.get("a"), Some(&5));
        assert_eq!(unread.get("b"), None);
        assert_eq!(unread.get("c"), None);
        assert_eq!(session_unread_total(&unread), 5);
    }

    fn session(id: &str, parent_session_id: Option<&str>) -> Session {
        Session {
            id: id.into(),
            app_type: AppType::Claude,
            file_name: format!("{id}.jsonl"),
            file_path: PathBuf::from(format!("/{id}.jsonl")),
            created_at: 0,
            updated_at: 0,
            message_count: 0,
            first_message: String::new(),
            last_message: String::new(),
            directory: None,
            uuid: None,
            kind: if parent_session_id.is_some() {
                SessionKind::Subagent
            } else {
                SessionKind::Main
            },
            parent_session_id: parent_session_id.map(str::to_owned),
            agent_type: None,
            archived: false,
            is_worktree: false,
        }
    }

    #[test]
    fn refresh_preserves_selection_and_handles_new_or_deleted_sessions() {
        let old = vec![session("old", None)];
        let next = vec![session("new", None), session("old", None)];
        assert_eq!(
            selection_after_refresh(&old, &next, Some("old")).as_deref(),
            Some("old")
        );
        assert_eq!(
            selection_after_refresh(&[], &next, None).as_deref(),
            Some("new")
        );
        assert_eq!(
            selection_after_refresh(&old, &next[..1], Some("old")).as_deref(),
            Some("new")
        );
        assert_eq!(selection_after_refresh(&old, &[], Some("old")), None);
        assert_eq!(
            selection_after_refresh(&old, &next, Some("hidden-subagent")).as_deref(),
            Some("hidden-subagent")
        );
        assert_eq!(selection_after_refresh(&[], &[], None), None);
    }

    #[test]
    fn mermaid_cache_invalidates_changed_removed_and_reindexed_diagrams() {
        let message = |text: &str| SessionMessage::text(MessageType::Assistant, "", text);
        let old = vec![message("```mermaid\ngraph TD\nA-->B\n```")];
        assert!(!mermaid_sources_changed(&old, &old));
        let edited = vec![message("```mermaid\ngraph TD\nA-->C\n```")];
        assert!(mermaid_sources_changed(&old, &edited));
        assert!(mermaid_sources_changed(&old, &[]));
        assert!(mermaid_sources_changed(
            &old,
            &[message("new text"), old[0].clone()]
        ));
        assert!(!mermaid_sources_changed(
            &old,
            &[old[0].clone(), message("extra prose")]
        ));
    }

    #[test]
    fn selected_subagent_expands_every_ancestor() {
        let sessions = vec![
            session("root", None),
            session("child", Some("root")),
            session("grandchild", Some("child")),
        ];

        assert_eq!(
            ancestor_session_ids(&sessions, "grandchild"),
            vec!["child", "root"]
        );
        assert!(ancestor_session_ids(&sessions, "root").is_empty());
    }

    #[test]
    fn cyclic_parent_data_does_not_loop() {
        let sessions = vec![
            session("first", Some("second")),
            session("second", Some("first")),
        ];

        assert_eq!(ancestor_session_ids(&sessions, "first"), vec!["second"]);
    }

    #[test]
    fn detail_directory_keeps_last_three_levels() {
        for (path, expected) in [
            (
                "/Users/krabswang/Workspaces/gc-homepage",
                "…/krabswang/Workspaces/gc-homepage",
            ),
            ("/a/b/c", "/a/b/c"),
            ("a/b/c/d", "…/b/c/d"),
            ("/项目/工作区/会话/", "/项目/工作区/会话/"),
            ("/", "/"),
        ] {
            assert_eq!(
                super::detail_directory_label(std::path::Path::new(path)),
                expected
            );
        }
    }

    #[gpui_kit::test]
    fn detail_title_supports_partial_and_full_copy(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{AppContext as _, MouseButton, point, px, size};
        use std::sync::Arc;
        const TITLE: &str = "检查标题复制 🦀 **literal** [session](title) 完整内容";
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(900.), px(600.)), |window, cx| {
            let app = cx.new(|cx| super::YesSessions::new(window, cx));
            gpui_kit::component::Root::new(app, window, cx)
        });
        let app = window.root(cx).unwrap().read_with(cx, |root, _| {
            root.view()
                .clone()
                .downcast::<super::YesSessions>()
                .unwrap()
        });
        app.update(cx, |app, cx| {
            app.sessions_generation += 1;
            app.loading_sessions = false;
            app.settings.sidebar_collapsed = true;
            app.settings_open = false;
            let mut item = session("title-copy", None);
            item.first_message = TITLE.into();
            app.detail = Some(Arc::new(yes_core::SessionDetail {
                subtree_usage: None,
                session: item,
                messages: vec![],
            }));
            cx.notify();
        });
        let mut visual = gpui_kit::VisualTestContext::from_window(*window, cx);
        let bounds = visual.debug_bounds("session-detail-title").unwrap();
        let start = point(bounds.left() + px(1.), bounds.top() + px(8.));
        let end = point(start.x + px(64.), start.y);
        visual.simulate_mouse_down(start, MouseButton::Left, Default::default());
        visual.simulate_mouse_move(end, Some(MouseButton::Left), Default::default());
        let dragging =
            visual.update(|window, cx| gpui_kit::base::TextSelection::selected_text(window, cx));
        assert!(
            !dragging.is_empty(),
            "selection must repaint before mouse-up"
        );
        let extended = point(end.x + px(60.), end.y);
        visual.simulate_mouse_move(extended, Some(MouseButton::Left), Default::default());
        let extended_text =
            visual.update(|window, cx| gpui_kit::base::TextSelection::selected_text(window, cx));
        assert!(
            extended_text.len() > dragging.len(),
            "dragging must extend the painted selection"
        );
        visual.simulate_mouse_move(end, Some(MouseButton::Left), Default::default());
        visual.update(|window, cx| {
            assert_eq!(
                gpui_kit::base::TextSelection::selected_text(window, cx),
                dragging
            );
        });
        visual.simulate_mouse_up(end, MouseButton::Left, Default::default());
        visual.simulate_keystrokes("cmd-c");
        let partial = cx.update(|cx| cx.read_from_clipboard().unwrap().text().unwrap());
        assert!(!partial.is_empty());
        assert!(partial.len() < TITLE.len());
        assert!(TITLE.starts_with(&partial));

        // Select across wrapped lines without interpreting Markdown punctuation.
        visual.simulate_resize(size(px(340.), px(600.)));
        let wrapped = visual.debug_bounds("session-detail-title").unwrap();
        assert!(wrapped.size.height > bounds.size.height);
        let start = point(wrapped.left() + px(1.), wrapped.top() + px(8.));
        let end = point(wrapped.right() - px(1.), wrapped.bottom() - px(4.));
        visual.simulate_mouse_down(start, MouseButton::Left, Default::default());
        visual.simulate_mouse_move(end, Some(MouseButton::Left), Default::default());
        visual.simulate_mouse_up(end, MouseButton::Left, Default::default());
        visual.simulate_keystrokes("cmd-c");
        assert_eq!(
            cx.update(|cx| cx.read_from_clipboard().unwrap().text().unwrap()),
            TITLE
        );

        // Switching sessions must not keep the previous title's selection.
        app.update(cx, |app, cx| {
            let mut item = session("title-fallback", None);
            item.file_name = "fallback session.jsonl".into();
            app.detail = Some(Arc::new(yes_core::SessionDetail {
                subtree_usage: None,
                session: item,
                messages: vec![],
            }));
            cx.notify();
        });
        let fallback = visual.debug_bounds("session-detail-title").unwrap();
        visual.update(|window, cx| {
            assert!(gpui_kit::base::TextSelection::selected_text(window, cx).is_empty());
        });
        let start = point(fallback.left() + px(1.), fallback.top() + px(8.));
        let end = point(fallback.right() - px(1.), fallback.bottom() - px(4.));
        visual.simulate_mouse_down(start, MouseButton::Left, Default::default());
        visual.simulate_mouse_move(end, Some(MouseButton::Left), Default::default());
        visual.simulate_mouse_up(end, MouseButton::Left, Default::default());
        visual.simulate_keystrokes("cmd-c");
        assert_eq!(
            cx.update(|cx| cx.read_from_clipboard().unwrap().text().unwrap()),
            "fallback session.jsonl"
        );
    }

    #[gpui_kit::test]
    fn detail_title_wraps_as_available_width_shrinks(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::component::WindowExt as _;
        use gpui_kit::{AppContext as _, px, size};
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(1200.), px(700.)), |window, cx| {
            let app = cx.new(|cx| super::YesSessions::new(window, cx));
            gpui_kit::component::Root::new(app, window, cx)
        });
        let root = window.root(cx).unwrap();
        let app = root.read_with(cx, |root, _| {
            root.view()
                .clone()
                .downcast::<super::YesSessions>()
                .unwrap()
        });
        app.update(cx, |app, cx| {
            app.sessions_generation += 1;
            app.loading_sessions = false;
            app.settings.sidebar_collapsed = true;
            app.settings.enable_timeline_switcher = true;
            app.settings_open = false;
            let mut item = session("title-wrap", Some("parent"));
            item.agent_type = Some("Plan".into());
            item.directory = Some(PathBuf::from("/tmp/a-long-workspace-directory-for-header-layout"));
            item.first_message = "检查文件预览和差异对比面板的布局，确保缩小会话区域后标题能够自动换行并完整显示。 Review the workspace preview layout and preserve the full session title.".into();
            app.detail = Some(std::sync::Arc::new(yes_core::SessionDetail { subtree_usage: None, session: item, messages: vec![] }));
            cx.notify();
        });
        let mut visual = gpui_kit::VisualTestContext::from_window(*window, cx);
        let wide = visual.debug_bounds("session-detail-title").unwrap();
        visual.simulate_resize(size(px(440.), px(700.)));
        let narrow = visual.debug_bounds("session-detail-title").unwrap();
        assert!(narrow.size.height > wide.size.height);
        let toggle = visual.debug_bounds("session-view-toggle").unwrap();
        assert!(narrow.right() <= toggle.left());
        assert!(toggle.right() <= px(440.));
        let back = visual.debug_bounds("back-to-parent").unwrap();
        assert!(back.left() < narrow.left());
        assert_eq!(back.top(), narrow.top());
        assert_eq!(back.size.width, px(24.));
        assert!(back.right() < narrow.left());
        let toolbar = visual.debug_bounds("session-metadata-toolbar").unwrap();
        assert_eq!(toolbar.size.height, px(24.));
        assert!(toolbar.right() <= px(440.));
        let badge = visual.debug_bounds("session-agent-badge").unwrap();
        let directory = visual.debug_bounds("copy-session-directory").unwrap();
        let date = visual.debug_bounds("session-updated-date").unwrap();
        assert!(toolbar.top() >= narrow.bottom());
        assert_eq!(badge.top(), toolbar.top());
        assert!(directory.left() >= badge.right());
        assert!(date.left() >= directory.right());
        assert!(date.right() <= toolbar.right());
        cx.update(|cx| {
            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("unchanged".into()))
        });
        visual.simulate_click(date.center(), Default::default());
        assert_eq!(
            cx.update(|cx| cx.read_from_clipboard().unwrap().text().unwrap()),
            "unchanged"
        );
        assert!(app.read_with(cx, |app, _| app.copied_metadata.is_none()));
        assert!(visual.update(|window, cx| window.notifications(cx).is_empty()));
        for (id, expected) in [
            ("copy-session-id", "title-wrap".to_owned()),
            (
                "copy-session-directory",
                "/tmp/a-long-workspace-directory-for-header-layout".to_owned(),
            ),
        ] {
            let button = visual.debug_bounds(id).unwrap();
            assert!(button.right() <= toolbar.right());
            if id == "copy-session-id" {
                assert_eq!(button.top(), narrow.top());
                assert!(((narrow.left() - button.right()) - px(4.)).abs() <= px(1.));
                assert!(button.left() >= back.right());
            } else {
                assert_eq!(button.top(), toolbar.top());
            }
            visual.simulate_click(button.center(), Default::default());
            assert_eq!(
                cx.update(|cx| cx.read_from_clipboard().unwrap().text().unwrap()),
                expected
            );
            assert_eq!(
                app.read_with(cx, |app, _| app.copied_metadata.map(|(id, _)| id)),
                Some(id)
            );
            assert_eq!(visual.debug_bounds(id).unwrap().size, button.size);
            assert_eq!(
                visual.update(|window, cx| window.notifications(cx).len()),
                1
            );
        }
    }

    #[gpui_kit::test]
    fn session_groups_show_ten_more_at_a_time(cx: &mut gpui_kit::TestAppContext) {
        use super::SessionListRow;
        use gpui_kit::{px, size};
        let provider_root = std::env::temp_dir().join(format!(
            "yes-sessions-pagination-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(provider_root.join("projects")).unwrap();
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(1100.), px(1100.)), super::YesSessions::new);
        let app = window.root(cx).unwrap();
        app.update(cx, |app, cx| {
            app.sessions_generation += 1;
            app.loading_sessions = false;
            app.selected_app = AppType::Claude;
            app.settings.sidebar_collapsed = false;
            let mut registry = yes_core::providers::ProviderRegistry::default();
            registry.register(std::sync::Arc::new(
                yes_core::providers::ClaudeProvider::with_root(provider_root.clone()),
            ));
            app.registry = std::sync::Arc::new(registry);
            cx.notify();
        });
        let mut visual = gpui_kit::VisualTestContext::from_window(*window, cx);
        for mode in [
            super::SessionViewMode::Date,
            super::SessionViewMode::Directory,
        ] {
            app.update(cx, |app, cx| {
                app.session_view_mode = mode;
                app.group_visible_counts.clear();
                app.collapsed_groups.clear();
                app.selected_session_id = None;
                app.sessions = std::sync::Arc::new(
                    (0..25)
                        .map(|index| {
                            let mut item = session(&format!("item-{index:02}"), None);
                            item.created_at = 1_700_000_000_000 - index;
                            item.updated_at = 1_700_000_000_000 - index;
                            item.directory = Some(PathBuf::from("/workspace/project"));
                            item
                        })
                        .collect(),
                );
                cx.notify();
            });
            for (visible, more) in [(5, true), (15, true), (25, false)] {
                app.read_with(cx, |app, _| {
                    let rows = app.session_rows();
                    assert_eq!(
                        rows.iter()
                            .filter(|row| matches!(row, SessionListRow::Session { .. }))
                            .count(),
                        visible
                    );
                    assert_eq!(
                        rows.iter()
                            .any(|row| matches!(row, SessionListRow::ShowMore { .. })),
                        more
                    );
                });
                if more {
                    let button = visual
                        .debug_bounds(if visible == 5 {
                            "session-show-more-6"
                        } else {
                            "session-show-more-16"
                        })
                        .unwrap();
                    visual.simulate_click(button.center(), Default::default());
                }
            }
            app.update(cx, |app, cx| {
                let key = app.session_group_key(&app.sessions[0]);
                app.toggle_group(&key, cx);
                assert_eq!(app.session_rows().len(), 1);
                app.toggle_group(&key, cx);
                assert_eq!(app.session_rows().len(), 26);
                app.group_visible_counts.clear();
                app.selected_session_id = Some("item-24".into());
                assert_eq!(app.session_rows().len(), 26);
                app.collapse_all_groups(cx);
                assert_eq!(app.session_rows().len(), 1);
                app.expand_all_groups(cx);
                assert_eq!(app.session_rows().len(), 7);
                assert_eq!(app.selected_session_id.as_deref(), Some("item-24"));
                app.selected_session_id = None;
                // A second group gets its own initial page.
                let mut sessions = app.sessions.as_ref().clone();
                let mut other = session("other", None);
                other.updated_at = 1_600_000_000_000;
                other.directory = Some(PathBuf::from("/workspace/other"));
                sessions.push(other);
                app.sessions = std::sync::Arc::new(sessions);
                assert_eq!(app.session_rows().len(), 9);
                // Expanded children do not consume the main-session page budget.
                let mut sessions = app.sessions.as_ref().clone();
                sessions.push(session("child", Some("item-00")));
                app.sessions = std::sync::Arc::new(sessions);
                app.expanded_parents.insert("item-00".into());
                assert_eq!(app.session_rows().len(), 10);
                cx.notify();
            });
        }
        fs::remove_dir_all(provider_root).unwrap();
    }

    #[gpui_kit::test]
    fn sidebar_keeps_dragged_width_when_window_resizes(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{MouseButton, point, px, size};
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(1100.), px(700.)), super::YesSessions::new);
        let app = window.root(cx).unwrap();
        app.update(cx, |app, cx| {
            app.sessions_generation += 1;
            app.loading_sessions = false;
            app.settings.sidebar_collapsed = false;
            app.settings_open = false;
            app.dashboard_open = false;
            app.preview_open = false;
            cx.notify();
        });
        let mut visual = gpui_kit::VisualTestContext::from_window(*window, cx);
        let sidebar = visual.debug_bounds("sessions-sidebar").unwrap();
        assert_eq!(sidebar.size.width, super::SIDEBAR_DEFAULT_WIDTH);
        let start = point(sidebar.right() - px(2.), sidebar.center().y);
        let end = point(sidebar.left() + px(420.), start.y);
        visual.simulate_mouse_down(start, MouseButton::Left, Default::default());
        visual.simulate_mouse_move(
            start + point(px(12.), px(0.)),
            Some(MouseButton::Left),
            Default::default(),
        );
        visual.simulate_mouse_move(end, Some(MouseButton::Left), Default::default());
        visual.simulate_mouse_up(end, MouseButton::Left, Default::default());
        visual.run_until_parked();
        assert_eq!(
            visual.debug_bounds("sessions-sidebar").unwrap().size.width,
            px(420.)
        );
        let content = visual.debug_bounds("sessions-main-content").unwrap();
        for width in [1920., 900., 1100.] {
            visual.simulate_resize(size(px(width), px(900.)));
            visual.run_until_parked();
            assert_eq!(
                visual.debug_bounds("sessions-sidebar").unwrap().size.width,
                px(420.)
            );
            let resized = visual.debug_bounds("sessions-main-content").unwrap();
            assert_eq!(resized.size.width, content.size.width + px(width - 1100.));
        }
    }

    #[gpui_kit::test]
    fn group_toolbar_clicks_do_not_toggle_the_first_group(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{px, size};
        let provider_root = std::env::temp_dir().join(format!(
            "yes-sessions-group-toolbar-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(provider_root.join("projects")).unwrap();
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(1100.), px(700.)), super::YesSessions::new);
        let app = window.root(cx).unwrap();
        app.update(cx, |app, cx| {
            app.sessions_generation += 1;
            app.loading_sessions = false;
            app.settings.sidebar_collapsed = false;
            app.selected_app = AppType::Claude;
            // Availability must not depend on CLI data installed on the test host.
            let mut registry = yes_core::providers::ProviderRegistry::default();
            registry.register(std::sync::Arc::new(
                yes_core::providers::ClaudeProvider::with_root(provider_root.clone()),
            ));
            app.registry = std::sync::Arc::new(registry);
            cx.notify();
        });
        let mut visual = gpui_kit::VisualTestContext::from_window(*window, cx);
        for mode in [
            super::SessionViewMode::Directory,
            super::SessionViewMode::Date,
        ] {
            for count in [1, 2] {
                app.update(cx, |app, cx| {
                    app.session_view_mode = mode;
                    app.sessions = std::sync::Arc::new(
                        (0..count)
                            .map(|index| {
                                let mut item = session(&format!("item-{index}"), None);
                                item.directory =
                                    Some(PathBuf::from(format!("/workspace/gamecenter-pc-official-account-with-long-name-{index}")));
                                item.updated_at = 1_700_000_000_000 + index * 86_400_000;
                                item
                            })
                            .collect(),
                    );
                    app.collapsed_groups.clear();
                    cx.notify();
                });
                let collapse = visual.debug_bounds("collapse-all-groups").unwrap();
                let header = visual.debug_bounds("session-group-0").unwrap();
                assert_eq!(collapse.center().y, header.center().y);
                let sidebar = visual.debug_bounds("sessions-sidebar").unwrap();
                assert!(header.right() <= sidebar.right());
                assert!(collapse.right() <= sidebar.right() - px(16.));
                assert!((header.right() - collapse.right() - px(16.)).abs() <= px(1.));
                visual.simulate_click(collapse.center(), Default::default());
                app.read_with(cx, |app, _| {
                    assert_eq!(app.session_rows().len(), count as usize);
                    assert_eq!(app.collapsed_groups.len(), count as usize);
                });
                let expand = visual.debug_bounds("expand-all-groups").unwrap();
                visual.simulate_click(expand.center(), Default::default());
                app.read_with(cx, |app, _| {
                    assert!(app.collapsed_groups.is_empty());
                    assert_eq!(app.session_rows().len(), count as usize * 2);
                });
            }
        }
        fs::remove_dir_all(provider_root).unwrap();
    }

    #[test]
    fn directory_labels_remove_shared_workspace_and_keep_nearest_parents() {
        let paths = [
            "/Users/me/Workspaces/client/app",
            "/Users/me/Workspaces/server/app",
            "/Users/me/Workspaces/project",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let root = super::directory_group_root(&paths).unwrap();
        assert_eq!(root, PathBuf::from("/Users/me/Workspaces"));
        assert_eq!(
            directory_group_labels("/Users/me/Workspaces/client/app", Some(&root)),
            ("app".into(), Some("client".into()))
        );
        assert_eq!(
            directory_group_labels("/Users/me/Workspaces/server/app", Some(&root)),
            ("app".into(), Some("server".into()))
        );
        assert_eq!(
            directory_group_labels("/Users/me/Workspaces/project", Some(&root)),
            ("project".into(), None)
        );
        assert_eq!(
            directory_group_labels("/Users/me/Workspaces/a/b/父目录/project", Some(&root)),
            ("project".into(), Some("b/父目录".into()))
        );
        assert_eq!(
            directory_group_labels("project", None),
            ("project".into(), None)
        );
    }

    #[test]
    fn directory_group_falls_back_to_session_file_parent() {
        let mut item = session("fallback", None);
        item.file_path = PathBuf::from("/Users/me/.claude/projects/fallback.jsonl");
        assert_eq!(
            session_directory_group_key(&item, "no directory"),
            "/Users/me/.claude/projects"
        );

        item.directory = Some(PathBuf::from("/Users/me/Workspace/project"));
        assert_eq!(
            session_directory_group_key(&item, "no directory"),
            "/Users/me/Workspace/project"
        );
    }

    #[test]
    fn navigator_preview_normalizes_and_truncates_unicode() {
        assert_eq!(navigator_preview("  first\n   second ", 28), "first second");
        assert_eq!(navigator_preview("", 28), "...");
        assert_eq!(navigator_preview("你好世界", 3), "你好世...");
    }

    #[test]
    fn navigator_window_stays_centered_and_in_bounds() {
        assert_eq!(navigator_window(6, 3, 8), 0..6);
        assert_eq!(navigator_window(20, 0, 8), 0..8);
        assert_eq!(navigator_window(20, 10, 8), 6..14);
        assert_eq!(navigator_window(20, 19, 8), 12..20);
    }

    #[gpui_kit::test]
    fn session_timeline_view_renders_and_collapses_subagent_groups(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        cx.update(crate::commands::init);
        let window = cx.open_window(
            gpui_kit::size(gpui_kit::px(1100.), gpui_kit::px(800.)),
            super::YesSessions::new,
        );
        let app = window.root(cx).unwrap();
        app.update(cx, |app, cx| {
            app.sessions_generation += 1;
            app.loading_sessions = false;
            app.settings_open = false;
            app.settings.sidebar_collapsed = true;
            app.settings.enable_timeline_switcher = true;
            app.selected_app = AppType::Claude;
            let mut root_messages = Vec::new();
            let mut user = SessionMessage::text(
                MessageType::User,
                "2026-09-07T00:00:00Z",
                "Investigate the bug",
            );
            user.content = Some("Investigate the bug".into());
            root_messages.push(user);
            let mut assistant = SessionMessage::text(
                MessageType::Assistant,
                "2026-09-07T00:00:04Z",
                "Checking the files",
            );
            assistant.usage = Some(yes_core::model::TokenUsage {
                input_tokens: Some(1200),
                output_tokens: Some(200),
                total_tokens: Some(1400),
                cache_read_tokens: Some(1000),
            });
            root_messages.push(assistant);
            let mut tool_use =
                SessionMessage::text(MessageType::ToolUse, "2026-09-07T00:00:05Z", "");
            tool_use.tool_name = Some("read".into());
            tool_use.call_id = Some("call-1".into());
            tool_use.tool_input = Some(
                serde_json::json!({"file_path": "/repo/src/main.rs"})
                    .as_object()
                    .unwrap()
                    .clone(),
            );
            root_messages.push(tool_use);
            let mut tool_result =
                SessionMessage::text(MessageType::ToolResult, "2026-09-07T00:00:07Z", "");
            tool_result.call_id = Some("call-1".into());
            root_messages.push(tool_result);
            let mut sub_use =
                SessionMessage::text(MessageType::ToolUse, "2026-09-07T00:00:08Z", "");
            sub_use.tool_name = Some("task".into());
            sub_use.call_id = Some("call-2".into());
            sub_use.tool_input = Some(
                serde_json::json!({"description": "Review the fix"})
                    .as_object()
                    .unwrap()
                    .clone(),
            );
            sub_use.sub_agent_session_id = Some("child".into());
            root_messages.push(sub_use);
            let mut sub_result =
                SessionMessage::text(MessageType::ToolResult, "2026-09-07T00:00:18Z", "");
            sub_result.call_id = Some("call-2".into());
            sub_result.sub_agent_session_id = Some("child".into());
            root_messages.push(sub_result);
            let mut root = session("timeline-root", None);
            root.first_message = "Timeline root".into();
            let root_detail = yes_core::SessionDetail {
                subtree_usage: None,
                session: root,
                messages: root_messages,
            };
            let mut child = session("child", Some("timeline-root"));
            child.first_message = "Review the fix".into();
            let child_detail = yes_core::SessionDetail {
                subtree_usage: None,
                session: child,
                messages: vec![SessionMessage::text(
                    MessageType::Assistant,
                    "2026-09-07T00:00:15Z",
                    "Looks good",
                )],
            };
            let timeline = yes_core::timeline::build_timeline(&root_detail, [&child_detail]);
            let detail = std::sync::Arc::new(root_detail);
            app.detail_view = super::SessionDetailView::Timeline;
            app.timeline_source = Some(std::sync::Arc::downgrade(&detail));
            app.timeline = Some(std::sync::Arc::new(timeline));
            app.detail = Some(detail);
            app.conversation_state
                .update(cx, |state, cx| state.reset(6, cx));
            cx.notify();
        });
        let mut visual = gpui_kit::VisualTestContext::from_window(*window, cx);
        visual.run_until_parked();
        assert!(visual.debug_bounds("session-timeline").is_some());
        assert!(visual.debug_bounds("timeline-summary").is_some());
        assert!(visual.debug_bounds("timeline-total-bar").is_some());
        assert!(visual.debug_bounds("timeline-step-0").is_some());
        assert!(visual.debug_bounds("timeline-step-3").is_some());
        assert!(visual.debug_bounds("timeline-group-child").is_some());
        assert!(visual.debug_bounds("timeline-step-5").is_some());
        let toggle = visual
            .debug_bounds("timeline-group-toggle-child")
            .unwrap()
            .center();
        visual.simulate_click(toggle, Default::default());
        visual.run_until_parked();
        app.read_with(cx, |app, _| {
            assert!(app.timeline_collapsed.contains("child"));
            assert!(app.timeline_selected.is_none());
        });
        assert!(visual.debug_bounds("timeline-group-child").is_some());
        assert!(visual.debug_bounds("timeline-step-5").is_none());
        visual.simulate_click(toggle, Default::default());
        visual.run_until_parked();
        assert!(visual.debug_bounds("timeline-step-5").is_some());
        let row = visual.debug_bounds("timeline-step-1").unwrap().center();
        visual.simulate_click(row, Default::default());
        visual.run_until_parked();
        app.read_with(cx, |app, _| {
            assert_eq!(
                app.timeline_selected.as_ref().map(|s| s.path.clone()),
                Some(vec![1])
            );
        });
        assert!(visual.debug_bounds("timeline-detail-panel").is_some());
        app.update(cx, |app, cx| app.step_timeline_selection(1, cx));
        visual.run_until_parked();
        app.read_with(cx, |app, _| {
            assert_eq!(
                app.timeline_selected.as_ref().map(|s| s.path.clone()),
                Some(vec![2])
            );
        });
        app.update(cx, |app, cx| app.clear_timeline_selection(cx));
        visual.run_until_parked();
        app.read_with(cx, |app, _| {
            assert!(app.timeline_selected.is_none());
        });
        assert!(visual.debug_bounds("timeline-detail-panel").is_none());
        let conversation = visual
            .debug_bounds("session-view-conversation")
            .unwrap()
            .center();
        visual.simulate_click(conversation, Default::default());
        visual.run_until_parked();
        app.read_with(cx, |app, _| {
            assert_eq!(app.detail_view, super::SessionDetailView::Conversation);
        });
        assert!(visual.debug_bounds("conversation-viewport").is_some());
        let timeline_button = visual
            .debug_bounds("session-view-timeline")
            .unwrap()
            .center();
        visual.simulate_click(timeline_button, Default::default());
        visual.run_until_parked();
        app.read_with(cx, |app, _| {
            assert_eq!(app.detail_view, super::SessionDetailView::Timeline);
        });
        assert!(visual.debug_bounds("session-timeline").is_some());
    }

    #[test]
    fn counts_are_grouped_for_stats_tooltip() {
        assert_eq!(format_count(12), "12");
        assert_eq!(format_count(1_234), "1,234");
        assert_eq!(format_count(9_876_543), "9,876,543");
    }

    #[test]
    fn subtree_signature_tracks_child_changes_additions_and_removals() {
        let directory =
            std::env::temp_dir().join(format!("yes-subtree-signature-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        let mut root = session("root", None);
        root.file_path = directory.join("root");
        let mut child = session("child", Some("root"));
        child.file_path = directory.join("child");
        fs::write(&root.file_path, "root").unwrap();
        fs::write(&child.file_path, "child").unwrap();
        let sessions = vec![root.clone(), child.clone()];
        let before = super::subtree_source_signature(&root, &sessions);
        fs::write(&child.file_path, "child with more tokens").unwrap();
        let after = super::subtree_source_signature(&root, &sessions);
        assert!(before != after);
        assert!(after != super::subtree_source_signature(&root, &[root.clone()]));
        fs::remove_file(&child.file_path).unwrap();
        assert!(after != super::subtree_source_signature(&root, &sessions));
        fs::remove_dir_all(directory).unwrap();
    }

    #[gpui_kit::test]
    fn agent_visibility_toggle_and_default_fallback_persist(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{px, size};
        use yes_core::SettingsStore as CoreSettingsStore;

        let root = std::env::temp_dir().join(format!(
            "yes-sessions-agent-visibility-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = CoreSettingsStore::new(root.join("settings.json"));
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(1200.), px(900.)), super::YesSessions::new);
        let app = window.root(cx).unwrap();
        app.update(cx, |app, cx| {
            app.sessions_generation += 1;
            app.loading_sessions = false;
            app.settings_store = CoreSettingsStore::new(root.join("settings.json"));
            app.settings = yes_core::AppSettings::default();
            app.settings.default_app = Some(AppType::Claude);
            app.selected_app = AppType::CodeBuddy;
            app.settings_open = true;
            app.settings_tab = super::SettingsTab::General;
            cx.notify();
        });
        let mut visual = gpui_kit::VisualTestContext::from_window(*window, cx);
        visual.run_until_parked();
        assert!(visual.debug_bounds("visible-agents-section").is_some());
        assert!(visual.debug_bounds("visible-app-claude").is_some());

        app.update(cx, |app, cx| {
            app.toggle_app_visibility(AppType::Claude, cx);
        });
        app.read_with(cx, |app, _| {
            assert!(!app.settings.is_app_visible(AppType::Claude));
            assert!(app.settings.hidden_apps.contains(&AppType::Claude));
            assert_eq!(app.settings.default_app, Some(AppType::CodeBuddy));
        });
        let loaded = store.load();
        assert_eq!(loaded.hidden_apps, vec![AppType::Claude]);
        assert_eq!(loaded.default_app, Some(AppType::CodeBuddy));

        app.update(cx, |app, cx| {
            app.toggle_app_visibility(AppType::Claude, cx);
        });
        app.read_with(cx, |app, _| {
            assert!(app.settings.is_app_visible(AppType::Claude));
            assert!(app.settings.hidden_apps.is_empty());
        });
        fs::remove_dir_all(root).unwrap();
    }

    #[gpui_kit::test]
    fn agent_visibility_keeps_one_visible_and_show_all_restores(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{px, size};
        use yes_core::SettingsStore as CoreSettingsStore;

        let root = std::env::temp_dir().join(format!(
            "yes-sessions-agent-visibility-guard-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = CoreSettingsStore::new(root.join("settings.json"));
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(1200.), px(900.)), super::YesSessions::new);
        let app = window.root(cx).unwrap();
        let hidden = AppType::ALL
            .into_iter()
            .filter(|app| *app != AppType::CodeBuddy)
            .collect::<Vec<_>>();
        app.update(cx, |app, cx| {
            app.sessions_generation += 1;
            app.loading_sessions = false;
            app.settings_store = CoreSettingsStore::new(root.join("settings.json"));
            app.settings = yes_core::AppSettings::default();
            app.settings.default_app = Some(AppType::CodeBuddy);
            app.settings.hidden_apps = hidden.clone();
            app.selected_app = AppType::CodeBuddy;
            cx.notify();
        });
        app.update(cx, |app, cx| {
            assert_eq!(app.settings.visible_apps(), vec![AppType::CodeBuddy]);
            app.toggle_app_visibility(AppType::CodeBuddy, cx);
        });
        app.read_with(cx, |app, _| {
            assert!(app.settings.is_app_visible(AppType::CodeBuddy));
            assert_eq!(app.settings.hidden_apps, hidden);
            assert_eq!(app.settings.default_app, Some(AppType::CodeBuddy));
        });

        app.update(cx, |app, cx| app.show_all_apps(cx));
        app.read_with(cx, |app, _| {
            assert!(app.settings.hidden_apps.is_empty());
            assert_eq!(app.settings.visible_apps(), AppType::ALL.to_vec());
            assert_eq!(app.settings.effective_default_app(), AppType::CodeBuddy);
        });
        assert!(store.load().hidden_apps.is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn opencode_detail_signature_tracks_the_sqlite_wal() {
        let directory = std::env::temp_dir().join(format!(
            "yes-sessions-signature-test-{}",
            std::process::id()
        ));
        let database = directory.join("opencode.db");
        let wal = directory.join("opencode.db-wal");
        fs::create_dir_all(&directory).unwrap();
        fs::write(&database, b"database").unwrap();

        let mut item = session("opencode", None);
        item.app_type = AppType::OpenCode;
        item.file_path = database;
        assert!(detail_source_signature(&item).unwrap().sqlite_wal.is_none());

        fs::write(&wal, b"pending transaction").unwrap();
        assert!(detail_source_signature(&item).unwrap().sqlite_wal.is_some());

        fs::remove_dir_all(directory).unwrap();
    }

    fn tab_test_root(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "yes-sessions-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    fn quiesce_session_loads(app: &mut super::YesSessions) {
        app.sessions_generation = app.sessions_generation.wrapping_add(1);
        app.detail_generation = app.detail_generation.wrapping_add(1);
        app.loading_sessions = false;
        app.loading_detail = false;
        for tab in app.inactive_tabs.values_mut() {
            tab.sessions_generation = tab.sessions_generation.wrapping_add(1);
            tab.detail_generation = tab.detail_generation.wrapping_add(1);
            tab.loading_sessions = false;
            tab.loading_detail = false;
        }
    }

    #[gpui_kit::test]
    fn tab_bar_visibility_and_open_new_tab_button_disabling(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{px, size};
        use yes_core::SettingsStore as CoreSettingsStore;

        let root = tab_test_root("tab-bar-visibility");
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(1200.), px(900.)), super::YesSessions::new);
        let app = window.root(cx).unwrap();
        app.update(cx, |app, cx| {
            let hidden = AppType::ALL
                .into_iter()
                .filter(|app| !matches!(app, AppType::Claude | AppType::CodeBuddy))
                .collect::<Vec<_>>();
            app.settings_store = CoreSettingsStore::new(root.join("settings.json"));
            app.settings = yes_core::AppSettings::default();
            app.settings.default_app = Some(AppType::Claude);
            app.settings.hidden_apps = hidden;
            app.selected_app = AppType::Claude;
            quiesce_session_loads(app);
            cx.notify();
        });
        let mut visual = gpui_kit::VisualTestContext::from_window(*window, cx);
        visual.run_until_parked();
        assert!(visual.debug_bounds("open-new-tab").is_some());
        assert!(visual.debug_bounds("agent-tab-bar").is_none());
        assert!(app.read_with(cx, |app, _| app.tab_order.len() == 1));

        app.update(cx, |app, cx| {
            app.open_tab(AppType::CodeBuddy, cx);
            quiesce_session_loads(app);
        });
        visual.run_until_parked();
        assert!(visual.debug_bounds("agent-tab-bar").is_some());
        assert!(visual.debug_bounds("agent-tab-claude").is_some());
        assert!(visual.debug_bounds("agent-tab-codebuddy").is_some());
        app.read_with(cx, |app, _| {
            assert_eq!(app.tab_order.len(), 2);
            assert!(app.unopened_visible_apps().is_empty());
        });
        // Every visible agent is already open, so both new-tab affordances are hidden.
        assert!(visual.debug_bounds("open-new-tab").is_none());
        assert!(visual.debug_bounds("add-tab-button").is_none());

        app.update(cx, |app, cx| {
            app.settings.sidebar_collapsed = true;
            cx.notify();
        });
        visual.run_until_parked();
        assert!(visual.debug_bounds("open-new-tab").is_none());
        assert!(visual.debug_bounds("add-tab-button").is_none());

        app.update(cx, |app, cx| {
            app.settings.hidden_apps.clear();
            cx.notify();
        });
        visual.run_until_parked();
        assert!(visual.debug_bounds("add-tab-button").is_some());

        app.update(cx, |app, cx| {
            app.settings.sidebar_collapsed = false;
            cx.notify();
        });
        visual.run_until_parked();
        assert!(visual.debug_bounds("open-new-tab").is_some());
        assert!(visual.debug_bounds("add-tab-button").is_none());

        let _ = fs::remove_dir_all(root);
    }

    #[gpui_kit::test]
    fn tabs_enforce_one_tab_per_agent(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{px, size};
        use yes_core::SettingsStore as CoreSettingsStore;

        let root = tab_test_root("tabs-unique-agent");
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(1200.), px(900.)), super::YesSessions::new);
        let app = window.root(cx).unwrap();
        let first_tab_id = app.update(cx, |app, cx| {
            app.settings_store = CoreSettingsStore::new(root.join("settings.json"));
            app.settings = yes_core::AppSettings::default();
            app.selected_app = AppType::Claude;
            quiesce_session_loads(app);
            let first_tab_id = app.active_tab_id;
            app.open_tab(AppType::Claude, cx);
            quiesce_session_loads(app);
            assert_eq!(app.tab_order, vec![first_tab_id]);
            assert_eq!(app.active_tab_id, first_tab_id);
            assert_eq!(app.selected_app, AppType::Claude);

            app.open_tab(AppType::CodeBuddy, cx);
            quiesce_session_loads(app);
            assert_eq!(app.tab_order.len(), 2);
            let second_tab_id = app.active_tab_id;
            assert_ne!(second_tab_id, first_tab_id);
            assert_eq!(app.selected_app, AppType::CodeBuddy);
            assert_eq!(app.find_tab_by_app(AppType::Claude), Some(first_tab_id));
            assert_eq!(app.find_tab_by_app(AppType::CodeBuddy), Some(second_tab_id));

            app.open_tab(AppType::Claude, cx);
            quiesce_session_loads(app);
            assert_eq!(app.tab_order.len(), 2);
            assert_eq!(app.active_tab_id, first_tab_id);
            assert_eq!(app.selected_app, AppType::Claude);

            app.select_app(AppType::CodeBuddy, cx);
            quiesce_session_loads(app);
            assert_eq!(app.tab_order.len(), 2);
            assert_eq!(app.active_tab_id, second_tab_id);
            assert_eq!(app.selected_app, AppType::CodeBuddy);

            app.select_app(AppType::Codex, cx);
            quiesce_session_loads(app);
            assert_eq!(app.tab_order.len(), 2);
            assert_eq!(app.selected_app, AppType::Codex);
            assert_eq!(app.find_tab_by_app(AppType::Codex), Some(second_tab_id));
            assert!(app.find_tab_by_app(AppType::CodeBuddy).is_none());
            let open_apps = app
                .tab_order
                .iter()
                .map(|tab_id| {
                    if *tab_id == app.active_tab_id {
                        app.selected_app
                    } else {
                        app.inactive_tabs[tab_id].selected_app
                    }
                })
                .collect::<Vec<_>>();
            assert_eq!(open_apps, vec![AppType::Claude, AppType::Codex]);

            app.open_tab(AppType::Codex, cx);
            quiesce_session_loads(app);
            assert_eq!(app.tab_order.len(), 2);
            first_tab_id
        });
        assert_eq!(first_tab_id, 1);
        let _ = fs::remove_dir_all(root);
    }

    #[gpui_kit::test]
    fn tabs_isolate_state_across_switches(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{px, size};
        use std::collections::HashSet;
        use yes_core::SettingsStore as CoreSettingsStore;

        let root = tab_test_root("tabs-isolation");
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(1200.), px(900.)), super::YesSessions::new);
        let app = window.root(cx).unwrap();
        app.update(cx, |app, cx| {
            app.settings_store = CoreSettingsStore::new(root.join("settings.json"));
            app.settings = yes_core::AppSettings::default();
            app.selected_app = AppType::Claude;
            quiesce_session_loads(app);
            let a_id = app.active_tab_id;
            let session_a = session("a", None);
            app.sessions = std::sync::Arc::new(vec![session_a.clone()]);
            app.selected_session_id = Some("a".into());
            app.detail = Some(std::sync::Arc::new(yes_core::SessionDetail {
                subtree_usage: None,
                session: session_a,
                messages: Vec::new(),
            }));
            app.expanded_messages = HashSet::from([1]);
            app.user_context_expanded = HashSet::from([2]);
            app.claude_xml_expanded.insert((0, 1), true);
            app.collapsed_groups.insert("a-group".into());
            app.group_visible_counts.insert("a-group".into(), 4);
            app.timeline_collapsed.insert("a-step".into());
            app.session_view_mode = super::SessionViewMode::Directory;
            app.detail_view = super::SessionDetailView::Timeline;
            app.set_active_unread(2);
            app.stats_hovered = true;

            app.open_tab(AppType::CodeBuddy, cx);
            quiesce_session_loads(app);
            let b_id = app.active_tab_id;
            assert_eq!(app.tab_order, vec![a_id, b_id]);
            assert!(app.sessions.is_empty());
            assert!(app.selected_session_id.is_none());
            assert!(app.expanded_messages.is_empty());
            assert!(!app.stats_hovered);
            assert_eq!(app.unread_message_count, 0);
            assert_eq!(app.session_view_mode, super::SessionViewMode::Date);
            assert_eq!(app.detail_view, super::SessionDetailView::Conversation);

            app.sessions = std::sync::Arc::new(vec![session("b", None)]);
            app.selected_session_id = Some("b".into());
            app.expanded_messages = HashSet::from([3]);
            app.user_context_expanded = HashSet::from([4]);
            app.claude_xml_expanded.insert((2, 3), false);
            app.collapsed_groups.insert("b-group".into());
            app.group_visible_counts.insert("b-group".into(), 6);
            app.timeline_collapsed.insert("b-step".into());
            app.session_view_mode = super::SessionViewMode::Directory;
            app.set_active_unread(5);
            app.stats_hovered = true;

            app.switch_to_tab(a_id, cx);
            assert_eq!(app.active_tab_id, a_id);
            assert_eq!(app.selected_app, AppType::Claude);
            assert_eq!(app.sessions[0].id, "a");
            assert_eq!(app.selected_session_id.as_deref(), Some("a"));
            assert_eq!(app.expanded_messages, HashSet::from([1]));
            assert_eq!(app.user_context_expanded, HashSet::from([2]));
            assert_eq!(app.claude_xml_expanded.get(&(0, 1)), Some(&true));
            assert_eq!(app.collapsed_groups, HashSet::from(["a-group".into()]));
            assert_eq!(app.group_visible_counts.get("a-group"), Some(&4));
            assert_eq!(app.timeline_collapsed, HashSet::from(["a-step".into()]));
            assert_eq!(app.session_view_mode, super::SessionViewMode::Directory);
            assert_eq!(app.detail_view, super::SessionDetailView::Timeline);
            assert_eq!(app.unread_message_count, 2);
            assert!(app.stats_hovered);
            let b_tab = app.inactive_tabs.get(&b_id).unwrap();
            assert_eq!(b_tab.sessions[0].id, "b");
            assert_eq!(b_tab.selected_session_id.as_deref(), Some("b"));
            assert_eq!(b_tab.expanded_messages, HashSet::from([3]));
            assert_eq!(b_tab.group_visible_counts.get("b-group"), Some(&6));
            assert_eq!(b_tab.unread_message_count, 5);
            assert_eq!(b_tab.session_unread.get("b"), Some(&5));
            assert!(b_tab.stats_hovered);

            app.switch_to_tab(b_id, cx);
            assert_eq!(app.active_tab_id, b_id);
            assert_eq!(app.selected_app, AppType::CodeBuddy);
            assert_eq!(app.sessions[0].id, "b");
            assert_eq!(app.selected_session_id.as_deref(), Some("b"));
            assert_eq!(app.expanded_messages, HashSet::from([3]));
            assert_eq!(app.claude_xml_expanded.get(&(2, 3)), Some(&false));
            assert!(app.stats_hovered);
            let a_tab = app.inactive_tabs.get(&a_id).unwrap();
            assert_eq!(a_tab.sessions[0].id, "a");
            assert_eq!(a_tab.selected_session_id.as_deref(), Some("a"));
            assert_eq!(a_tab.expanded_messages, HashSet::from([1]));
            assert!(a_tab.stats_hovered);
        });
        let _ = fs::remove_dir_all(root);
    }

    #[gpui_kit::test]
    fn inactive_tab_tracks_and_restores_per_session_unread(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{px, size};
        use yes_core::SettingsStore as CoreSettingsStore;

        let root = tab_test_root("tabs-session-unread");
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(1200.), px(900.)), super::YesSessions::new);
        let app = window.root(cx).unwrap();
        app.update(cx, |app, cx| {
            app.settings_store = CoreSettingsStore::new(root.join("settings.json"));
            app.settings = yes_core::AppSettings::default();
            app.selected_app = AppType::Claude;
            quiesce_session_loads(app);
            let a_id = app.active_tab_id;
            app.sessions = std::sync::Arc::new(vec![session("a", None)]);
            app.selected_session_id = Some("a".into());
            app.set_active_unread(1);

            app.open_tab(AppType::CodeBuddy, cx);
            quiesce_session_loads(app);
            let b_id = app.active_tab_id;
            let mut first = session("b1", None);
            first.message_count = 4;
            let mut second = session("b2", None);
            second.message_count = 2;
            app.sessions = std::sync::Arc::new(vec![first.clone(), second.clone()]);
            app.selected_session_id = Some("b1".into());
            app.conversation_state.update(cx, |state, cx| {
                state.reset(10, cx);
                state.scroll_to_item(2, cx);
            });

            app.switch_to_tab(a_id, cx);
            let generation = app.inactive_tabs.get(&b_id).unwrap().sessions_generation;
            let mut first_next = first.clone();
            first_next.message_count = 6;
            let mut second_next = second.clone();
            second_next.message_count = 5;
            app.handle_sessions_refresh_result(
                b_id,
                generation,
                Ok(vec![first_next, second_next]),
                cx,
            );
            let b_tab = app.inactive_tabs.get(&b_id).unwrap();
            assert_eq!(b_tab.session_unread.get("b1"), Some(&2));
            assert_eq!(b_tab.session_unread.get("b2"), Some(&3));
            assert_eq!(b_tab.unread_message_count, 5);

            app.switch_to_tab(b_id, cx);
            assert_eq!(app.unread_message_count, 2);
            assert_eq!(app.session_unread.get("b1"), Some(&2));
            assert_eq!(app.session_unread.get("b2"), Some(&3));
            assert!(app.pending_unread_reveal);

            app.select_session("b2".into(), cx);
            assert!(!app.session_unread.contains_key("b2"));
            assert_eq!(app.session_unread.get("b1"), Some(&2));
            assert!(app.pending_unread_reveal);
            app.sessions_generation += 1;
            app.detail_generation += 1;
        });
        let _ = fs::remove_dir_all(root);
    }

    #[gpui_kit::test]
    fn closing_active_tab_selects_neighbor_and_hides_bar_at_one_tab(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::{px, size};
        use yes_core::SettingsStore as CoreSettingsStore;

        let root = tab_test_root("tabs-close");
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(1200.), px(900.)), super::YesSessions::new);
        let app = window.root(cx).unwrap();
        app.update(cx, |app, cx| {
            app.settings_store = CoreSettingsStore::new(root.join("settings.json"));
            app.settings = yes_core::AppSettings::default();
            app.selected_app = AppType::Claude;
            quiesce_session_loads(app);
            app.open_tab(AppType::CodeBuddy, cx);
            quiesce_session_loads(app);
            app.open_tab(AppType::Codex, cx);
            quiesce_session_loads(app);
        });
        let mut visual = gpui_kit::VisualTestContext::from_window(*window, cx);
        visual.run_until_parked();
        let (a_id, b_id, c_id) = app.read_with(cx, |app, _| {
            assert_eq!(app.tab_order.len(), 3);
            assert_eq!(app.selected_app, AppType::Codex);
            (app.tab_order[0], app.tab_order[1], app.tab_order[2])
        });
        assert!(visual.debug_bounds("agent-tab-bar").is_some());

        let claude_tab = visual.debug_bounds("agent-tab-claude").unwrap();
        visual.simulate_click(claude_tab.center(), Default::default());
        visual.run_until_parked();
        app.read_with(cx, |app, _| {
            assert_eq!(app.active_tab_id, a_id);
            assert_eq!(app.selected_app, AppType::Claude);
        });

        let codebuddy_tab = visual.debug_bounds("agent-tab-codebuddy").unwrap();
        visual.simulate_click(codebuddy_tab.center(), Default::default());
        visual.run_until_parked();
        app.read_with(cx, |app, _| {
            assert_eq!(app.active_tab_id, b_id);
            assert_eq!(app.selected_app, AppType::CodeBuddy);
        });

        let close_codex = visual.debug_bounds("close-tab-codex").unwrap();
        visual.simulate_click(close_codex.center(), Default::default());
        visual.run_until_parked();
        app.read_with(cx, |app, _| {
            assert_eq!(app.tab_order, vec![a_id, b_id]);
            assert_eq!(app.active_tab_id, b_id);
            assert_eq!(app.selected_app, AppType::CodeBuddy);
            assert!(!app.inactive_tabs.contains_key(&c_id));
            assert!(!app.inactive_tabs.contains_key(&b_id));
        });
        assert!(visual.debug_bounds("agent-tab-bar").is_some());

        let close_codebuddy = visual.debug_bounds("close-tab-codebuddy").unwrap();
        visual.simulate_click(close_codebuddy.center(), Default::default());
        visual.run_until_parked();
        app.read_with(cx, |app, _| {
            assert_eq!(app.tab_order, vec![a_id]);
            assert_eq!(app.active_tab_id, a_id);
            assert_eq!(app.selected_app, AppType::Claude);
            assert!(app.inactive_tabs.is_empty());
        });
        assert!(visual.debug_bounds("agent-tab-bar").is_none());

        app.update(cx, |app, cx| app.close_tab(a_id, cx));
        app.read_with(cx, |app, _| {
            assert_eq!(app.tab_order, vec![a_id]);
            assert_eq!(app.active_tab_id, a_id);
        });
        let _ = fs::remove_dir_all(root);
    }

    #[gpui_kit::test]
    fn global_sidebar_collapse_persists_across_tabs(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{px, size};
        use yes_core::SettingsStore as CoreSettingsStore;

        let root = tab_test_root("tabs-sidebar-collapse");
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(1200.), px(900.)), super::YesSessions::new);
        let app = window.root(cx).unwrap();
        app.update(cx, |app, cx| {
            app.settings_store = CoreSettingsStore::new(root.join("settings.json"));
            app.settings = yes_core::AppSettings::default();
            app.selected_app = AppType::Claude;
            quiesce_session_loads(app);
            app.open_tab(AppType::CodeBuddy, cx);
            quiesce_session_loads(app);
        });
        let mut visual = gpui_kit::VisualTestContext::from_window(*window, cx);
        visual.run_until_parked();
        let (a_id, b_id) = app.read_with(cx, |app, _| (app.tab_order[0], app.tab_order[1]));
        assert!(visual.debug_bounds("agent-tab-bar").is_some());
        assert!(visual.debug_bounds("collapsed-agent-label").is_none());

        let toggle = visual.debug_bounds("toggle-sidebar").unwrap();
        visual.simulate_click(toggle.center(), Default::default());
        visual.run_until_parked();
        app.read_with(cx, |app, _| assert!(app.settings.sidebar_collapsed));
        assert!(visual.debug_bounds("agent-tab-bar").is_some());
        assert!(visual.debug_bounds("collapsed-agent-label").is_none());

        app.update(cx, |app, cx| app.switch_to_tab(a_id, cx));
        visual.run_until_parked();
        app.read_with(cx, |app, _| {
            assert!(app.settings.sidebar_collapsed);
            assert_eq!(app.active_tab_id, a_id);
            assert_eq!(app.selected_app, AppType::Claude);
        });
        assert!(visual.debug_bounds("agent-tab-bar").is_some());
        assert!(visual.debug_bounds("collapsed-agent-label").is_none());

        app.update(cx, |app, cx| app.close_tab(b_id, cx));
        visual.run_until_parked();
        app.read_with(cx, |app, _| {
            assert!(app.settings.sidebar_collapsed);
            assert_eq!(app.tab_order, vec![a_id]);
        });
        assert!(visual.debug_bounds("agent-tab-bar").is_none());
        assert!(visual.debug_bounds("collapsed-agent-label").is_some());
        let _ = fs::remove_dir_all(root);
    }

    #[gpui_kit::test]
    fn hiding_agent_keeps_multi_tab_workspaces_but_single_tab_falls_back(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::{px, size};
        use yes_core::SettingsStore as CoreSettingsStore;

        let root = tab_test_root("tabs-visibility");
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(1200.), px(900.)), super::YesSessions::new);
        let app = window.root(cx).unwrap();
        app.update(cx, |app, cx| {
            app.settings_store = CoreSettingsStore::new(root.join("settings.json"));
            app.settings = yes_core::AppSettings::default();
            app.settings.default_app = Some(AppType::CodeBuddy);
            app.selected_app = AppType::Claude;
            quiesce_session_loads(app);
            app.open_tab(AppType::CodeBuddy, cx);
            quiesce_session_loads(app);
            let a_id = app.tab_order[0];
            let b_id = app.tab_order[1];
            app.switch_to_tab(a_id, cx);
            quiesce_session_loads(app);
            assert_eq!(app.selected_app, AppType::Claude);

            app.set_app_visibility(AppType::Claude, false, cx);
            quiesce_session_loads(app);
            assert_eq!(app.tab_order, vec![a_id, b_id]);
            assert_eq!(app.active_tab_id, a_id);
            assert_eq!(app.selected_app, AppType::Claude);
            assert_eq!(app.inactive_tabs[&b_id].selected_app, AppType::CodeBuddy);

            app.show_all_apps(cx);
            quiesce_session_loads(app);
            app.close_tab(b_id, cx);
            quiesce_session_loads(app);
            assert_eq!(app.tab_order, vec![a_id]);
            assert_eq!(app.selected_app, AppType::Claude);

            app.set_app_visibility(AppType::Claude, false, cx);
            quiesce_session_loads(app);
            assert_eq!(app.tab_order, vec![a_id]);
            assert_eq!(app.selected_app, AppType::CodeBuddy);
            assert_eq!(app.inactive_tabs.len(), 0);
        });
        let _ = fs::remove_dir_all(root);
    }

    #[gpui_kit::test]
    fn async_callbacks_route_to_inactive_tabs_and_ignore_closed_tabs(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::{px, size};
        use std::sync::Arc;
        use yes_core::SettingsStore as CoreSettingsStore;

        let root = tab_test_root("tabs-async-routing");
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(1000.), px(800.)), super::YesSessions::new);
        let app = window.root(cx).unwrap();
        app.update(cx, |app, cx| {
            app.settings_store = CoreSettingsStore::new(root.join("settings.json"));
            app.settings = yes_core::AppSettings::default();
            app.selected_app = AppType::Claude;
            quiesce_session_loads(app);
            let active_id = app.active_tab_id;
            app.sessions = Arc::new(vec![session("active-a", None)]);
            app.selected_session_id = Some("active-a".into());
            let active_sessions_generation = app.sessions_generation;

            app.open_tab(AppType::CodeBuddy, cx);
            quiesce_session_loads(app);
            let closed_id = app.active_tab_id;
            let closed_generation = app.sessions_generation;
            app.close_tab(closed_id, cx);

            // A late callback for the closed tab must be ignored.
            app.handle_sessions_result(
                closed_id,
                closed_generation,
                Ok(vec![session("ghost", None)]),
                false,
                cx,
            );
            assert_eq!(app.active_tab_id, active_id);
            assert_eq!(app.sessions[0].id, "active-a");
            assert!(!app.inactive_tabs.contains_key(&closed_id));

            // Open a fresh tab, then switch back so it becomes inactive.
            app.open_tab(AppType::CodeBuddy, cx);
            quiesce_session_loads(app);
            let inactive_id = app.active_tab_id;
            app.switch_to_tab(active_id, cx);
            let inactive_sessions_generation = app.inactive_tabs[&inactive_id].sessions_generation;
            assert_eq!(app.active_tab_id, active_id);
            assert_eq!(app.sessions[0].id, "active-a");
            assert_eq!(app.selected_session_id.as_deref(), Some("active-a"));
            assert!(app.detail.is_none());

            app.inactive_tabs
                .get_mut(&inactive_id)
                .unwrap()
                .loading_sessions = true;
            app.handle_sessions_result(
                inactive_id,
                inactive_sessions_generation,
                Ok(vec![session("inactive-b", None)]),
                false,
                cx,
            );
            assert_eq!(app.sessions[0].id, "active-a");
            assert_eq!(app.selected_session_id.as_deref(), Some("active-a"));
            assert!(app.detail.is_none());
            {
                let tab = app.inactive_tabs.get(&inactive_id).unwrap();
                assert!(!tab.loading_sessions);
                assert_eq!(tab.sessions[0].id, "inactive-b");
            }

            // A stale session-list result must not overwrite the inactive tab.
            app.handle_sessions_result(
                inactive_id,
                inactive_sessions_generation.wrapping_sub(1),
                Ok(vec![session("stale", None)]),
                false,
                cx,
            );
            assert_eq!(app.inactive_tabs[&inactive_id].sessions[0].id, "inactive-b");

            let inactive_detail_generation = app.inactive_tabs[&inactive_id].detail_generation;
            let inactive_tab = app.inactive_tabs.get_mut(&inactive_id).unwrap();
            inactive_tab.loading_detail = true;
            inactive_tab.selected_session_id = Some("inactive-b".into());
            let detail = yes_core::SessionDetail {
                subtree_usage: None,
                session: session("inactive-b", None),
                messages: Vec::new(),
            };
            app.handle_inactive_detail_result(
                inactive_id,
                inactive_detail_generation,
                None,
                Ok(Some(detail.clone())),
                true,
                cx,
            );
            let tab = app.inactive_tabs.get(&inactive_id).unwrap();
            assert!(!tab.loading_detail);
            assert_eq!(tab.detail.as_ref().unwrap().session.id, "inactive-b");
            assert!(app.detail.is_none());
            assert_eq!(app.sessions[0].id, "active-a");
            assert_eq!(app.selected_session_id.as_deref(), Some("active-a"));
            drop(detail);

            // A stale detail callback must not replace the inactive tab detail.
            app.handle_inactive_detail_result(
                inactive_id,
                inactive_detail_generation.wrapping_sub(1),
                None,
                Ok(Some(yes_core::SessionDetail {
                    subtree_usage: None,
                    session: session("stale-detail", None),
                    messages: Vec::new(),
                })),
                true,
                cx,
            );
            assert_eq!(
                app.inactive_tabs[&inactive_id]
                    .detail
                    .as_ref()
                    .unwrap()
                    .session
                    .id,
                "inactive-b"
            );
            let _ = active_sessions_generation;
            cx.notify();
        });
        let _ = fs::remove_dir_all(root);
    }
}
