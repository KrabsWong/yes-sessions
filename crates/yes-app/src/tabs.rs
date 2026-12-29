//! Inactive tab state and active/inactive state swapping.
//!
//! The active tab keeps its fields directly on `YesSessions` so existing views
//! and helpers can continue to read them. Inactive tabs store the same fields
//! in `InactiveTabState`; switching tabs swaps the two field sets.

use super::*;

pub(super) struct InactiveTabState {
    pub(super) id: u64,
    pub(super) selected_app: AppType,
    pub(super) sessions: Arc<Vec<Session>>,
    pub(super) selected_session_id: Option<String>,
    pub(super) detail: Option<Arc<SessionDetail>>,
    pub(super) detail_view: SessionDetailView,
    pub(super) timeline: Option<Arc<yes_core::timeline::SessionTimeline>>,
    pub(super) timeline_source: Option<std::sync::Weak<SessionDetail>>,
    pub(super) timeline_children: Vec<Arc<SessionDetail>>,
    pub(super) timeline_children_signature: Option<DetailSourceSignature>,
    pub(super) timeline_children_loaded: bool,
    pub(super) timeline_loading: bool,
    pub(super) timeline_collapsed: HashSet<String>,
    pub(super) timeline_selected: Option<crate::timeline::TimelineSelection>,
    pub(super) timeline_drawer_generation: u64,
    pub(super) timeline_scroll: UniformListScrollHandle,
    pub(super) conversation_cache: ConversationCache,
    pub(super) conversation_state: Entity<MessageScrollerState>,
    pub(super) scroll_subscription: Option<Subscription>,
    pub(super) parent_conversations: Vec<ParentConversation>,
    pub(super) unread_message_count: usize,
    pub(super) session_unread: HashMap<String, usize>,
    pub(super) skip_session_unread_once: bool,
    pub(super) pending_unread_reveal: bool,
    pub(super) loading_sessions: bool,
    pub(super) refreshing_sessions: bool,
    pub(super) loading_detail: bool,
    pub(super) refreshing_detail: bool,
    pub(super) error: Option<String>,
    pub(super) workspace_preview: Option<Entity<WorkspacePreview>>,
    pub(super) preview_subscription: Option<Subscription>,
    pub(super) preview_open: bool,
    pub(super) preview_icon_transition: Option<(Instant, f32)>,
    pub(super) session_view_mode: SessionViewMode,
    pub(super) collapsed_groups: HashSet<String>,
    pub(super) group_visible_counts: HashMap<String, usize>,
    pub(super) expanded_parents: HashSet<String>,
    pub(super) parent_transition: Option<(String, Instant, bool)>,
    pub(super) expanded_messages: HashSet<usize>,
    pub(super) user_context_expanded: HashSet<usize>,
    pub(super) claude_xml_expanded: HashMap<(usize, usize), bool>,
    pub(super) marquee_session_id: Option<String>,
    pub(super) stats_hovered: bool,
    pub(super) navigator_active_message: Option<usize>,
    pub(super) navigator_focus: Option<usize>,
    pub(super) navigator_previous_focus: Option<usize>,
    pub(super) navigator_motion: Option<Instant>,
    pub(super) navigator_start: Option<usize>,
    pub(super) navigator_wheel: f32,
    pub(super) mermaid_views: HashMap<(usize, usize), Entity<MermaidDiagram>>,
    pub(super) mermaid_prepared_for: std::sync::Weak<SessionDetail>,
    pub(super) sessions_generation: u64,
    pub(super) detail_generation: u64,
    pub(super) detail_source_signature: Option<DetailSourceSignature>,
    pub(super) session_search: SessionSearch,
    pub(super) agent_search: AgentSearch,
    pub(super) agent_search_landing: Option<AgentSearchLanding>,
    pub(super) search_landing: Option<(usize, Instant)>,
    pub(super) search_landing_scroll_pending: bool,
    pub(super) copied_metadata: Option<(&'static str, Instant)>,
    pub(super) active_linked_session: Option<(AppType, String)>,
}

impl InactiveTabState {
    pub(super) fn fresh(id: u64, selected_app: AppType, cx: &mut Context<YesSessions>) -> Self {
        Self {
            id,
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
            refreshing_detail: false,
            error: None,
            workspace_preview: None,
            preview_subscription: None,
            preview_open: false,
            preview_icon_transition: None,
            session_view_mode: SessionViewMode::Date,
            collapsed_groups: HashSet::new(),
            group_visible_counts: HashMap::new(),
            expanded_parents: HashSet::new(),
            parent_transition: None,
            expanded_messages: HashSet::new(),
            user_context_expanded: HashSet::new(),
            claude_xml_expanded: HashMap::new(),
            marquee_session_id: None,
            stats_hovered: false,
            navigator_active_message: None,
            navigator_focus: None,
            navigator_previous_focus: None,
            navigator_motion: None,
            navigator_start: None,
            navigator_wheel: 0.,
            mermaid_views: HashMap::new(),
            mermaid_prepared_for: Default::default(),
            sessions_generation: 0,
            detail_generation: 0,
            detail_source_signature: None,
            session_search: SessionSearch::default(),
            agent_search: AgentSearch::default(),
            agent_search_landing: None,
            search_landing: None,
            search_landing_scroll_pending: false,
            copied_metadata: None,
            active_linked_session: None,
        }
    }
}

impl YesSessions {
    pub(super) fn swap_active_tab_state(&mut self, tab: &mut InactiveTabState) {
        std::mem::swap(&mut self.selected_app, &mut tab.selected_app);
        std::mem::swap(&mut self.sessions, &mut tab.sessions);
        std::mem::swap(&mut self.selected_session_id, &mut tab.selected_session_id);
        std::mem::swap(&mut self.detail, &mut tab.detail);
        std::mem::swap(&mut self.detail_view, &mut tab.detail_view);
        std::mem::swap(&mut self.timeline, &mut tab.timeline);
        std::mem::swap(&mut self.timeline_source, &mut tab.timeline_source);
        std::mem::swap(&mut self.timeline_children, &mut tab.timeline_children);
        std::mem::swap(
            &mut self.timeline_children_signature,
            &mut tab.timeline_children_signature,
        );
        std::mem::swap(
            &mut self.timeline_children_loaded,
            &mut tab.timeline_children_loaded,
        );
        std::mem::swap(&mut self.timeline_loading, &mut tab.timeline_loading);
        std::mem::swap(&mut self.timeline_collapsed, &mut tab.timeline_collapsed);
        std::mem::swap(&mut self.timeline_selected, &mut tab.timeline_selected);
        std::mem::swap(
            &mut self.timeline_drawer_generation,
            &mut tab.timeline_drawer_generation,
        );
        std::mem::swap(&mut self.timeline_scroll, &mut tab.timeline_scroll);
        std::mem::swap(&mut self.conversation_cache, &mut tab.conversation_cache);
        std::mem::swap(&mut self.conversation_state, &mut tab.conversation_state);
        std::mem::swap(&mut self.scroll_subscription, &mut tab.scroll_subscription);
        std::mem::swap(
            &mut self.parent_conversations,
            &mut tab.parent_conversations,
        );
        std::mem::swap(
            &mut self.unread_message_count,
            &mut tab.unread_message_count,
        );
        std::mem::swap(&mut self.session_unread, &mut tab.session_unread);
        std::mem::swap(
            &mut self.skip_session_unread_once,
            &mut tab.skip_session_unread_once,
        );
        std::mem::swap(
            &mut self.pending_unread_reveal,
            &mut tab.pending_unread_reveal,
        );
        std::mem::swap(&mut self.loading_sessions, &mut tab.loading_sessions);
        std::mem::swap(&mut self.refreshing_sessions, &mut tab.refreshing_sessions);
        std::mem::swap(&mut self.loading_detail, &mut tab.loading_detail);
        std::mem::swap(&mut self.refreshing_detail, &mut tab.refreshing_detail);
        std::mem::swap(&mut self.error, &mut tab.error);
        std::mem::swap(&mut self.workspace_preview, &mut tab.workspace_preview);
        std::mem::swap(
            &mut self.preview_subscription,
            &mut tab.preview_subscription,
        );
        std::mem::swap(&mut self.preview_open, &mut tab.preview_open);
        std::mem::swap(
            &mut self.preview_icon_transition,
            &mut tab.preview_icon_transition,
        );
        std::mem::swap(&mut self.session_view_mode, &mut tab.session_view_mode);
        std::mem::swap(&mut self.collapsed_groups, &mut tab.collapsed_groups);
        std::mem::swap(
            &mut self.group_visible_counts,
            &mut tab.group_visible_counts,
        );
        std::mem::swap(&mut self.expanded_parents, &mut tab.expanded_parents);
        std::mem::swap(&mut self.parent_transition, &mut tab.parent_transition);
        std::mem::swap(&mut self.expanded_messages, &mut tab.expanded_messages);
        std::mem::swap(
            &mut self.user_context_expanded,
            &mut tab.user_context_expanded,
        );
        std::mem::swap(&mut self.claude_xml_expanded, &mut tab.claude_xml_expanded);
        std::mem::swap(&mut self.marquee_session_id, &mut tab.marquee_session_id);
        std::mem::swap(&mut self.stats_hovered, &mut tab.stats_hovered);
        std::mem::swap(
            &mut self.navigator_active_message,
            &mut tab.navigator_active_message,
        );
        std::mem::swap(&mut self.navigator_focus, &mut tab.navigator_focus);
        std::mem::swap(
            &mut self.navigator_previous_focus,
            &mut tab.navigator_previous_focus,
        );
        std::mem::swap(&mut self.navigator_motion, &mut tab.navigator_motion);
        std::mem::swap(&mut self.navigator_start, &mut tab.navigator_start);
        std::mem::swap(&mut self.navigator_wheel, &mut tab.navigator_wheel);
        std::mem::swap(&mut self.mermaid_views, &mut tab.mermaid_views);
        std::mem::swap(
            &mut self.mermaid_prepared_for,
            &mut tab.mermaid_prepared_for,
        );
        std::mem::swap(&mut self.sessions_generation, &mut tab.sessions_generation);
        std::mem::swap(&mut self.detail_generation, &mut tab.detail_generation);
        std::mem::swap(
            &mut self.detail_source_signature,
            &mut tab.detail_source_signature,
        );
        std::mem::swap(&mut self.session_search, &mut tab.session_search);
        std::mem::swap(&mut self.agent_search, &mut tab.agent_search);
        std::mem::swap(
            &mut self.agent_search_landing,
            &mut tab.agent_search_landing,
        );
        std::mem::swap(&mut self.search_landing, &mut tab.search_landing);
        std::mem::swap(
            &mut self.search_landing_scroll_pending,
            &mut tab.search_landing_scroll_pending,
        );
        std::mem::swap(&mut self.copied_metadata, &mut tab.copied_metadata);
        std::mem::swap(
            &mut self.active_linked_session,
            &mut tab.active_linked_session,
        );
    }
}
