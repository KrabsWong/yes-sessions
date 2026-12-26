use std::collections::HashSet;

use std::sync::Arc;
use std::time::Duration;

use chrono::{Local, TimeZone as _};
use gpui_kit::base::StyledExt as _;
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName,
    button::{Button, ButtonVariants as _},
    scroll::{Scrollbar, ScrollbarMode},
    text::TextView,
    tooltip::Tooltip,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use yes_core::model::TokenUsage;
use yes_core::timeline::{SessionTimeline, TimelineGroup, TimelineStep, TimelineStepKind};
use yes_core::{AppType, Language, SessionDetail, SessionMessage};

use crate::app::YesSessions;
use crate::i18n::tr;
use crate::model_display::model_badge_label;

const INFO_WIDTH: f32 = 264.0;
const TRACK_MIN_WIDTH: f32 = 200.0;
const CONTENT_MIN_WIDTH: f32 = 720.0;
const TOKENS_COLUMN_WIDTH: f32 = 144.0;
const ROW_HEIGHT: f32 = 48.0;
const INDENT_STEP: f32 = 18.0;
const MAX_INDENT: f32 = 72.0;
const BAR_HEIGHT: f32 = 22.0;
const BAR_TOP: f32 = 13.0;
const LINE_TOP: f32 = 14.0;
const LINE_HEIGHT: f32 = 20.0;
const LABEL_TOP: f32 = 16.0;

const TOTAL_BAR_COLOR: u32 = 0x4ea8f0;
const USER_BAR_COLOR: u32 = 0x4ea8f0;
const ASSISTANT_BAR_COLOR: u32 = 0xf58b92;
const TOOL_BAR_COLOR: u32 = 0x3cb58c;
const SUBAGENT_BAR_COLOR: u32 = 0x8b63c7;
const SYSTEM_BAR_COLOR: u32 = 0x9aa7b8;
const BAR_TEXT_COLOR: u32 = 0x15202b;
const DETAIL_PANEL_WIDTH: f32 = 360.0;
const DETAIL_PANEL_RIGHT: f32 = -16.0;
const DETAIL_PANEL_BOTTOM: f32 = -16.0;
const DETAIL_TEXT_LIMIT: usize = 8_000;

#[derive(Clone)]
pub(crate) struct TimelineSelection {
    pub path: Vec<usize>,
    pub step: TimelineStep,
    pub provider: AppType,
}

/// Visible step paths in render order, respecting collapsed sub-agent groups.
pub(crate) fn visible_step_paths(
    timeline: &SessionTimeline,
    collapsed: &HashSet<String>,
) -> Vec<Vec<usize>> {
    fn walk(
        steps: &[TimelineStep],
        prefix: &[usize],
        collapsed: &HashSet<String>,
        paths: &mut Vec<Vec<usize>>,
    ) {
        for (index, step) in steps.iter().enumerate() {
            let mut path = prefix.to_vec();
            path.push(index);
            paths.push(path.clone());
            for (group_index, group) in step.children.iter().enumerate() {
                if collapsed.contains(&group.session_id) {
                    continue;
                }
                let mut group_prefix = path.clone();
                group_prefix.push(group_index);
                walk(&group.steps, &group_prefix, collapsed, paths);
            }
        }
    }
    let mut paths = Vec::new();
    walk(&timeline.steps, &[], collapsed, &mut paths);
    paths
}

/// Resolve a timeline step by its render path: step index, then repeated group/step pairs.
pub(crate) fn resolve_step<'a>(
    timeline: &'a SessionTimeline,
    path: &[usize],
) -> Option<&'a TimelineStep> {
    let mut steps = timeline.steps.as_slice();
    let mut indices = path.iter();
    let mut step_index = *indices.next()?;
    loop {
        let step = steps.get(step_index)?;
        let Some(&group_index) = indices.next() else {
            return Some(step);
        };
        let Some(&child_index) = indices.next() else {
            return None;
        };
        let group = step.children.get(group_index)?;
        steps = group.steps.as_slice();
        step_index = child_index;
    }
}

pub(crate) fn compact_count(value: u64) -> String {
    if value >= 999_995_000 {
        format!("{:.2}B", value as f64 / 1_000_000_000.0)
    } else if value >= 999_995 {
        format!("{:.2}M", value as f64 / 1_000_000.0)
    } else if value >= 1_000 {
        format!("{:.1}K", value as f64 / 1_000.0)
    } else {
        value.to_string()
    }
}

pub(crate) fn format_duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{:.2}ms", ms as f64)
    } else if ms < 60_000 {
        format!("{:.2}s", ms as f64 / 1_000.0)
    } else {
        let minutes = ms / 60_000;
        let seconds = (ms % 60_000) as f64 / 1_000.0;
        format!("{minutes}m {seconds:.2}s")
    }
}

fn format_axis_tick(ms: u64, total_ms: u64) -> String {
    if total_ms >= 60_000 {
        if ms == 0 {
            "0m".into()
        } else {
            format!("{:.2}m", ms as f64 / 60_000.0)
        }
    } else if total_ms >= 1_000 {
        if ms == 0 {
            "0s".into()
        } else {
            format!("{:.2}s", ms as f64 / 1_000.0)
        }
    } else {
        format!("{ms}ms")
    }
}

pub(crate) fn timeline_ticks(total_ms: Option<u64>) -> Vec<(f32, String)> {
    let total = total_ms.unwrap_or(0);
    (0..=4)
        .map(|index| {
            let fraction = index as f32 / 4.0;
            let tick_ms = (total as f64 * fraction as f64).round() as u64;
            (fraction, format_axis_tick(tick_ms, total))
        })
        .collect()
}

fn token_total(usage: &TokenUsage) -> Option<u64> {
    usage
        .total_tokens
        .or_else(|| Some(usage.input_tokens?.saturating_add(usage.output_tokens?)))
}

fn token_breakdown(usage: &TokenUsage) -> String {
    let count = |value: Option<u64>| value.map_or_else(|| "—".into(), compact_count);
    let total = token_total(usage).map_or_else(|| "—".into(), compact_count);
    format!(
        "↑{} ↓{} · {}",
        count(usage.input_tokens),
        count(usage.output_tokens),
        total
    )
}

fn duration_label(step: &TimelineStep) -> String {
    if step.is_instant() {
        return "—".into();
    }
    step.duration_ms
        .map(format_duration_ms)
        .unwrap_or_else(|| "—".into())
}

fn range_for(timeline: &SessionTimeline) -> Option<(i64, i64)> {
    Some((timeline.start_ms?, timeline.end_ms?))
}

fn fractions(
    start_ms: Option<i64>,
    end_ms: Option<i64>,
    range: Option<(i64, i64)>,
) -> Option<(f32, f32)> {
    let (origin, range_end) = range?;
    let start = start_ms?;
    let span = (range_end - origin).max(1) as f64;
    let left = ((start - origin) as f64 / span).clamp(0.0, 1.0) as f32;
    let end = end_ms.unwrap_or(start).max(start);
    let width = (((end - start) as f64 / span).clamp(0.0, 1.0) as f32).min(1.0 - left);
    Some((left.min(0.992), width))
}

fn bar_color(step: &TimelineStep, cx: &App) -> Hsla {
    if step.failed {
        return cx.theme().danger;
    }
    rgb(match step.kind {
        TimelineStepKind::User => USER_BAR_COLOR,
        TimelineStepKind::Assistant => ASSISTANT_BAR_COLOR,
        TimelineStepKind::Tool => TOOL_BAR_COLOR,
        TimelineStepKind::Subagent => SUBAGENT_BAR_COLOR,
        TimelineStepKind::System => SYSTEM_BAR_COLOR,
    })
    .into()
}

fn subagent_color(cx: &App) -> Hsla {
    crate::conversation::tool_visual("task", cx).1
}

fn step_heading(step: &TimelineStep, _provider: AppType, language: Language) -> String {
    match step.kind {
        TimelineStepKind::User => tr(language, "timeline.opUser").to_owned(),
        TimelineStepKind::Assistant => tr(language, "timeline.opAssistant").to_owned(),
        TimelineStepKind::Tool => match step.title.as_deref().filter(|title| !title.is_empty()) {
            Some(title) => format!(
                "{} · {}",
                tr(language, "timeline.opTool"),
                crate::conversation::export_tool_title(title)
            ),
            None => tr(language, "timeline.opTool").to_owned(),
        },
        TimelineStepKind::Subagent => tr(language, "timeline.opSubagent").to_owned(),
        TimelineStepKind::System => match step.title.as_deref().filter(|title| !title.is_empty()) {
            Some(title) => format!("{} · {title}", tr(language, "timeline.opSystem")),
            None => tr(language, "timeline.opSystem").to_owned(),
        },
    }
}

fn icon_slot(child: impl IntoElement) -> Div {
    div()
        .flex_none()
        .size(px(26.))
        .flex()
        .items_center()
        .justify_center()
        .child(child)
}

fn step_leading(step: &TimelineStep, provider: AppType, cx: &App) -> Div {
    match step.kind {
        TimelineStepKind::User => {
            let (background, foreground) = crate::conversation::user_avatar_colors(cx);
            icon_slot(
                div()
                    .size(px(26.))
                    .rounded_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(background)
                    .child(
                        Icon::new(IconName::User)
                            .size(px(14.))
                            .text_color(foreground),
                    ),
            )
        }
        TimelineStepKind::Assistant => icon_slot(
            div()
                .size(px(26.))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(cx.theme().button)
                .child(
                    Icon::new(crate::app_assets::ProviderIcon::from(provider))
                        .size(px(14.))
                        .text_color(cx.theme().foreground),
                ),
        ),
        TimelineStepKind::Tool => {
            let (icon, color) =
                crate::conversation::tool_visual(step.title.as_deref().unwrap_or_default(), cx);
            icon_slot(Icon::new(icon).size(px(17.)).text_color(color))
        }
        TimelineStepKind::Subagent => icon_slot(
            Icon::new(crate::conversation::tool_visual("task", cx).0)
                .size(px(17.))
                .text_color(subagent_color(cx)),
        ),
        TimelineStepKind::System => icon_slot(
            Icon::new(IconName::Info)
                .size(px(16.))
                .text_color(cx.theme().muted_foreground),
        ),
    }
}

fn usage_chip(
    id: (&'static str, usize),
    usage: &TokenUsage,
    language: Language,
    cx: &App,
) -> impl IntoElement {
    crate::token_usage::with_tooltip(
        div()
            .id(id)
            .flex_none()
            .whitespace_nowrap()
            .text_size(px(10.))
            .text_color(cx.theme().muted_foreground)
            .child(token_breakdown(usage)),
        usage,
        language,
    )
}

fn hover_row_background(cx: &App) -> Hsla {
    if cx.theme().mode.is_dark() {
        cx.theme().primary.opacity(0.12)
    } else {
        rgb(0xe8f2fd).into()
    }
}

fn model_badge(model: String, cx: &App) -> Div {
    div()
        .flex_none()
        .max_w(px(220.))
        .truncate()
        .rounded(px(4.))
        .bg(cx.theme().muted)
        .px(px(5.))
        .py(px(1.))
        .text_size(px(10.))
        .font_weight(FontWeight::NORMAL)
        .text_color(cx.theme().muted_foreground)
        .child(model)
}

fn with_step_tooltip(
    view: Stateful<Div>,
    step: &TimelineStep,
    provider: AppType,
    language: Language,
    duration: String,
    usage: Option<TokenUsage>,
    toggle_hint: Option<&'static str>,
) -> Stateful<Div> {
    let heading = step_heading(step, provider, language);
    let summary = step.summary.clone().or_else(|| {
        (step.kind == TimelineStepKind::Subagent
            && step.child_session_id.is_some()
            && step.children.is_empty())
        .then(|| tr(language, "timeline.missingChild").to_owned())
    });
    let model = step
        .model
        .as_deref()
        .filter(|model| !model.is_empty())
        .map(|model| model_badge_label(model, step.model_provider.as_deref()));
    let duration_row = format!("{}  {}", tr(language, "timeline.stepDuration"), duration);
    let token_row = usage.as_ref().map(|usage| {
        format!(
            "{}  {}",
            tr(language, "timeline.tokens"),
            token_breakdown(usage)
        )
    });
    view.hoverable_tooltip(move |window, cx| {
        let heading = heading.clone();
        let summary = summary.clone();
        let model = model.clone();
        let duration_row = duration_row.clone();
        let token_row = token_row.clone();
        Tooltip::element(move |_, cx| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .max_w(px(380.))
                .text_size(px(12.))
                .child(
                    div()
                        .h_flex()
                        .items_center()
                        .gap_2()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(cx.theme().popover_foreground)
                        .child(heading.clone())
                        .when_some(model.clone(), |view, model| {
                            view.child(
                                div()
                                    .rounded(px(4.))
                                    .bg(cx.theme().muted)
                                    .px(px(5.))
                                    .py(px(1.))
                                    .text_size(px(10.))
                                    .font_weight(FontWeight::NORMAL)
                                    .text_color(cx.theme().muted_foreground)
                                    .child(model),
                            )
                        }),
                )
                .when_some(summary.clone(), |view, summary| {
                    view.child(div().text_color(cx.theme().muted_foreground).child(summary))
                })
                .child(
                    div()
                        .text_color(cx.theme().muted_foreground)
                        .child(duration_row.clone()),
                )
                .when_some(token_row.clone(), |view, token_row| {
                    view.child(
                        div()
                            .text_color(cx.theme().muted_foreground)
                            .child(token_row),
                    )
                })
                .when_some(toggle_hint, |view, hint| {
                    view.child(
                        div()
                            .text_size(px(11.))
                            .text_color(cx.theme().muted_foreground)
                            .child(hint),
                    )
                })
        })
        .build(window, cx)
    })
}

fn with_group_tooltip(
    view: Stateful<Div>,
    group: &TimelineGroup,
    language: Language,
    duration: String,
    collapsed: bool,
) -> Stateful<Div> {
    let title = format!(
        "{} · {}",
        tr(language, "timeline.subagentSession"),
        tr(language, "timeline.stepsOf").replace("{count}", &group.step_count.to_string())
    );
    let group_title = group.title.clone();
    let agent_type = group.agent_type.clone().filter(|value| !value.is_empty());
    let token_row = group.tokens.as_ref().map(|usage| {
        format!(
            "{}  {}",
            tr(language, "timeline.tokens"),
            token_breakdown(usage)
        )
    });
    let duration_row = format!("{}  {}", tr(language, "timeline.stepDuration"), duration);
    let hint = tr(
        language,
        if collapsed {
            "timeline.toggleGroupHintCollapsed"
        } else {
            "timeline.toggleGroupHint"
        },
    );
    view.hoverable_tooltip(move |window, cx| {
        let title = title.clone();
        let group_title = group_title.clone();
        let agent_type = agent_type.clone();
        let token_row = token_row.clone();
        let duration_row = duration_row.clone();
        let hint = hint.to_owned();
        Tooltip::element(move |_, cx| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .max_w(px(380.))
                .text_size(px(12.))
                .child(
                    div()
                        .h_flex()
                        .items_center()
                        .gap_2()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(cx.theme().popover_foreground)
                        .child(title.clone())
                        .when_some(agent_type.clone(), |view, agent_type| {
                            view.child(
                                div()
                                    .rounded(px(4.))
                                    .bg(cx.theme().muted)
                                    .px(px(5.))
                                    .py(px(1.))
                                    .text_size(px(10.))
                                    .font_weight(FontWeight::NORMAL)
                                    .text_color(cx.theme().muted_foreground)
                                    .child(agent_type),
                            )
                        }),
                )
                .when(!group_title.is_empty(), |view| {
                    view.child(
                        div()
                            .text_color(cx.theme().muted_foreground)
                            .child(group_title.clone()),
                    )
                })
                .child(
                    div()
                        .text_color(cx.theme().muted_foreground)
                        .child(duration_row.clone()),
                )
                .when_some(token_row.clone(), |view, token_row| {
                    view.child(
                        div()
                            .text_color(cx.theme().muted_foreground)
                            .child(token_row),
                    )
                })
                .child(
                    div()
                        .text_size(px(11.))
                        .text_color(cx.theme().muted_foreground)
                        .child(hint.clone()),
                )
        })
        .build(window, cx)
    })
}

#[allow(clippy::too_many_arguments)]
fn toggle_button(
    element_id: (&'static str, usize),
    debug_selector: Option<String>,
    collapsed: bool,
    session_id: String,
    owner: WeakEntity<YesSessions>,
    language: Language,
) -> Button {
    let label = tr(
        language,
        if collapsed {
            "timeline.expandGroup"
        } else {
            "timeline.collapseGroup"
        },
    );
    let mut button = Button::new(element_id)
        .ghost()
        .compact()
        .flex_none()
        .size(px(18.))
        .icon(
            Icon::new(if collapsed {
                IconName::ChevronRight
            } else {
                IconName::ChevronDown
            })
            .size(px(12.)),
        )
        .tooltip(label)
        .accessibility_label(label);
    if let Some(selector) = debug_selector {
        button = button.debug_selector(move || selector.clone().into());
    }
    button.on_click(move |_, _, cx| {
        cx.stop_propagation();
        let _ = owner.update(cx, |this, cx| this.toggle_timeline_group(&session_id, cx));
    })
}

fn render_track(
    step: &TimelineStep,
    color: Hsla,
    range: Option<(i64, i64)>,
    duration: &str,
    cx: &App,
) -> Div {
    let geometry = fractions(step.start_ms, step.end_ms, range);
    let mut track = div().relative().w_full().h_full();
    if let Some((left, width)) = geometry {
        let is_line =
            step.is_instant() || step.duration_ms.is_none_or(|ms| ms < 1_000) || width < 0.006;
        if is_line {
            track = track.child(
                div()
                    .absolute()
                    .top(px(LINE_TOP))
                    .left(relative(left))
                    .w(px(4.))
                    .h(px(LINE_HEIGHT))
                    .rounded_full()
                    .bg(color),
            );
            if !step.is_instant() && step.duration_ms.is_some() {
                let label_left = left.min(0.94);
                track = track.child(
                    div()
                        .absolute()
                        .top(px(LABEL_TOP))
                        .left(relative(label_left))
                        .ml(px(10.))
                        .whitespace_nowrap()
                        .text_size(px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(cx.theme().foreground.opacity(0.72))
                        .child(duration.to_owned()),
                );
            }
        } else {
            let left = left.min(0.988);
            let width = width.max(0.012).min((1.0 - left).max(0.006));
            let label_inside = width >= 0.24 || (width >= 0.12 && left + width >= 0.90);
            let bar = div()
                .absolute()
                .top(px(BAR_TOP))
                .left(relative(left))
                .w(relative(width))
                .h(px(BAR_HEIGHT))
                .rounded(px(4.))
                .bg(color);
            if label_inside {
                track = track.child(
                    bar.flex().items_center().justify_end().pr(px(8.)).child(
                        div()
                            .whitespace_nowrap()
                            .text_size(px(11.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(BAR_TEXT_COLOR))
                            .child(duration.to_owned()),
                    ),
                );
            } else {
                track = track.child(bar);
                let label_left = (left + width).min(0.95);
                track = track.child(
                    div()
                        .absolute()
                        .top(px(LABEL_TOP))
                        .left(relative(label_left))
                        .ml(px(8.))
                        .whitespace_nowrap()
                        .text_size(px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(cx.theme().foreground.opacity(0.72))
                        .child(duration.to_owned()),
                );
            }
        }
    } else {
        track = track.child(
            div()
                .absolute()
                .left(px(0.))
                .top(px(LABEL_TOP))
                .text_size(px(11.))
                .text_color(cx.theme().muted_foreground.opacity(0.6))
                .child("—"),
        );
    }
    track
}

#[allow(clippy::too_many_arguments)]
fn render_group_row(
    group: &TimelineGroup,
    language: Language,
    collapsed: &HashSet<String>,
    owner: WeakEntity<YesSessions>,
    current_row: usize,
    depth: usize,
    cx: &App,
) -> AnyElement {
    let is_collapsed = collapsed.contains(&group.session_id);
    let accent = subagent_color(cx);
    let indent = (depth as f32 * INDENT_STEP).min(MAX_INDENT);
    let session_id = group.session_id.clone();
    let button = toggle_button(
        ("timeline-group-toggle", current_row),
        Some(format!("timeline-group-toggle-{}", group.session_id)),
        is_collapsed,
        group.session_id.clone(),
        owner.clone(),
        language,
    );
    let title = format!(
        "{} · {}",
        tr(language, "timeline.subagentSession"),
        tr(language, "timeline.stepsOf").replace("{count}", &group.step_count.to_string())
    );
    let info = div()
        .w(px(INFO_WIDTH))
        .flex_none()
        .h_full()
        .pl(px(indent))
        .pr(px(10.))
        .h_flex()
        .items_center()
        .gap(px(8.))
        .child(button)
        .child(icon_slot(
            Icon::new(crate::conversation::tool_visual("task", cx).0)
                .size(px(15.))
                .text_color(accent),
        ))
        .child(
            div()
                .min_w(px(0.))
                .flex_1()
                .v_flex()
                .gap(px(2.))
                .child(
                    div()
                        .h_flex()
                        .items_center()
                        .gap_1()
                        .min_w(px(0.))
                        .child(
                            div()
                                .min_w(px(0.))
                                .truncate()
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(accent)
                                .child(title),
                        )
                        .when_some(group.agent_type.clone(), |view, agent_type| {
                            view.child(model_badge(agent_type, cx))
                        }),
                )
                .child(
                    div()
                        .min_w(px(0.))
                        .truncate()
                        .text_size(px(11.))
                        .text_color(cx.theme().muted_foreground)
                        .child(group.title.clone()),
                ),
        );
    let group_duration = match (group.start_ms, group.end_ms) {
        (Some(start), Some(end)) => {
            format_duration_ms(u64::try_from(end.saturating_sub(start)).unwrap_or(0))
        }
        _ => "—".into(),
    };
    let track = div().relative().w_full().h_full().child(
        div()
            .absolute()
            .left_0()
            .right_0()
            .top(px(BAR_TOP))
            .h(px(BAR_HEIGHT))
            .rounded(px(4.))
            .bg(accent.opacity(0.16))
            .flex()
            .items_center()
            .justify_end()
            .pr(px(8.))
            .child(
                div()
                    .whitespace_nowrap()
                    .text_size(px(10.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(cx.theme().foreground.opacity(0.6))
                    .child(group_duration.clone()),
            ),
    );
    let header = div()
        .id(("timeline-group", current_row))
        .debug_selector(move || format!("timeline-group-{}", session_id).into())
        .h_flex()
        .items_center()
        .w_full()
        .h(px(ROW_HEIGHT))
        .rounded(px(4.))
        .border_b_1()
        .border_color(cx.theme().border.opacity(0.25))
        .bg(cx.theme().muted.opacity(0.18))
        .child(info)
        .child(
            div()
                .flex_1()
                .min_w(px(TRACK_MIN_WIDTH))
                .h_full()
                .pl(px(indent))
                .child(track),
        )
        .child(
            div()
                .w(px(TOKENS_COLUMN_WIDTH))
                .flex_none()
                .h_full()
                .pr(px(4.))
                .flex()
                .items_center()
                .justify_end()
                .when_some(group.tokens.as_ref(), |view, usage| {
                    view.child(usage_chip(
                        ("timeline-usage", current_row),
                        usage,
                        language,
                        cx,
                    ))
                }),
        );
    with_group_tooltip(
        header,
        group,
        language,
        group_duration.clone(),
        is_collapsed,
    )
    .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_step_row(
    step: &TimelineStep,
    provider: AppType,
    language: Language,
    collapsed: &HashSet<String>,
    owner: WeakEntity<YesSessions>,
    range: Option<(i64, i64)>,
    current_row: usize,
    depth: usize,
    path: Vec<usize>,
    selected_path: Option<&[usize]>,
    cx: &App,
) -> AnyElement {
    let is_selected = selected_path.is_some_and(|selected| selected == path.as_slice());
    let color = bar_color(step, cx);
    let duration = duration_label(step);
    let tokens = step
        .tokens
        .clone()
        .or_else(|| step.children.first().and_then(|group| group.tokens.clone()));
    let toggle_key = step
        .children
        .iter()
        .find(|group| !group.steps.is_empty())
        .map(|group| group.session_id.clone());
    let is_collapsed = toggle_key
        .as_deref()
        .is_some_and(|key| collapsed.contains(key));
    let indent = (depth as f32 * INDENT_STEP).min(MAX_INDENT);
    let heading = step_heading(step, provider, language);
    let heading_color = match step.kind {
        TimelineStepKind::Tool => {
            crate::conversation::tool_visual(step.title.as_deref().unwrap_or_default(), cx).1
        }
        TimelineStepKind::Subagent => subagent_color(cx),
        _ => cx.theme().foreground,
    };
    let summary = match (step.kind, step.summary.as_deref()) {
        (TimelineStepKind::Subagent, None)
            if step.child_session_id.is_some() && step.children.is_empty() =>
        {
            Some(tr(language, "timeline.missingChild").to_owned())
        }
        (_, Some(summary)) => Some(summary.to_owned()),
        _ => None,
    };
    let leading = step_leading(step, provider, cx);

    let collapse_control = toggle_key.as_ref().map(|key| {
        toggle_button(
            ("timeline-step-toggle", current_row),
            Some(format!("timeline-step-toggle-{current_row}")),
            is_collapsed,
            key.clone(),
            owner.clone(),
            language,
        )
    });

    let info = div()
        .w(px(INFO_WIDTH))
        .flex_none()
        .h_full()
        .pl(px(indent))
        .pr(px(10.))
        .h_flex()
        .items_center()
        .gap(px(8.))
        .when_some(collapse_control, |view, button| view.child(button))
        .child(leading)
        .child(
            div()
                .min_w(px(0.))
                .flex_1()
                .v_flex()
                .gap(px(2.))
                .child(
                    div()
                        .h_flex()
                        .items_center()
                        .gap_1()
                        .min_w(px(0.))
                        .child(
                            div()
                                .min_w(px(0.))
                                .truncate()
                                .text_size(px(12.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(heading_color)
                                .child(heading.clone()),
                        )
                        .when_some(
                            (step.kind == TimelineStepKind::Assistant)
                                .then_some(step.model.as_deref().filter(|model| !model.is_empty()))
                                .flatten()
                                .map(|model| {
                                    model_badge_label(model, step.model_provider.as_deref())
                                }),
                            |view, model| view.child(model_badge(model, cx)),
                        )
                        .when(step.failed, |view| {
                            view.child(
                                div()
                                    .flex_none()
                                    .rounded(px(4.))
                                    .bg(cx.theme().danger.opacity(0.12))
                                    .px(px(5.))
                                    .py(px(1.))
                                    .text_size(px(9.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(cx.theme().danger)
                                    .child(tr(language, "timeline.failed")),
                            )
                        }),
                )
                .when_some(summary, |view, summary| {
                    view.child(
                        div()
                            .min_w(px(0.))
                            .truncate()
                            .text_size(px(11.))
                            .text_color(cx.theme().muted_foreground)
                            .child(summary),
                    )
                }),
        );

    let track = render_track(step, color, range, &duration, cx);
    let row = div()
        .id(("timeline-step", current_row))
        .debug_selector(move || format!("timeline-step-{current_row}").into())
        .h_flex()
        .items_center()
        .w_full()
        .h(px(ROW_HEIGHT))
        .rounded(px(4.))
        .border_b_1()
        .border_color(cx.theme().border.opacity(0.25))
        .hover(move |style| style.bg(hover_row_background(cx)))
        .when(is_selected, move |view| {
            view.bg(hover_row_background(cx))
                .border_color(cx.theme().primary.opacity(0.45))
        })
        .cursor_pointer()
        .on_click({
            let owner = owner.clone();
            let path = path.clone();
            move |_, _, cx| {
                let path = path.clone();
                let _ = owner.update(cx, |this, cx| this.select_timeline_step(path, provider, cx));
            }
        })
        .child(info)
        .child(
            div()
                .flex_1()
                .min_w(px(TRACK_MIN_WIDTH))
                .h_full()
                .pl(px(indent))
                .child(track),
        )
        .child(
            div()
                .w(px(TOKENS_COLUMN_WIDTH))
                .flex_none()
                .h_full()
                .pr(px(4.))
                .flex()
                .items_center()
                .justify_end()
                .when_some(tokens.clone(), |view, usage| {
                    view.child(usage_chip(
                        ("timeline-usage", current_row),
                        &usage,
                        language,
                        cx,
                    ))
                }),
        );
    let toggle_hint = toggle_key.as_ref().map(|_| {
        tr(
            language,
            if is_collapsed {
                "timeline.toggleGroupHintCollapsed"
            } else {
                "timeline.toggleGroupHint"
            },
        )
    });
    with_step_tooltip(row, step, provider, language, duration, tokens, toggle_hint)
        .into_any_element()
}

fn render_total_bar(timeline: &SessionTimeline, language: Language, cx: &App) -> AnyElement {
    let total = timeline
        .total_duration_ms
        .map(format_duration_ms)
        .unwrap_or_else(|| "—".into());
    div()
        .debug_selector(|| "timeline-total-bar".into())
        .h_flex()
        .items_center()
        .w_full()
        .h(px(ROW_HEIGHT))
        .child(
            div()
                .w(px(INFO_WIDTH))
                .flex_none()
                .pr(px(10.))
                .text_size(px(11.))
                .text_color(cx.theme().muted_foreground)
                .child(tr(language, "timeline.overview")),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(TRACK_MIN_WIDTH))
                .h_full()
                .relative()
                .child(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .top(px(BAR_TOP))
                        .h(px(BAR_HEIGHT))
                        .rounded(px(4.))
                        .bg(rgb(TOTAL_BAR_COLOR))
                        .flex()
                        .items_center()
                        .justify_end()
                        .pr(px(8.))
                        .child(
                            div()
                                .whitespace_nowrap()
                                .text_size(px(11.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(BAR_TEXT_COLOR))
                                .child(total),
                        ),
                ),
        )
        .child(
            div()
                .w(px(TOKENS_COLUMN_WIDTH))
                .flex_none()
                .h_full()
                .pr(px(4.))
                .flex()
                .items_center()
                .justify_end()
                .when_some(timeline.tokens.as_ref(), |view, usage| {
                    view.child(usage_chip(("timeline-total-usage", 0), usage, language, cx))
                }),
        )
        .into_any_element()
}

fn render_axis(language: Language, range: Option<(i64, i64)>, cx: &App) -> AnyElement {
    let span = range.map(|(start, end)| u64::try_from(end.saturating_sub(start)).unwrap_or(0));
    let ticks = timeline_ticks(span);
    let labels = div()
        .h_flex()
        .justify_between()
        .w_full()
        .text_size(px(11.))
        .text_color(cx.theme().muted_foreground)
        .children(
            ticks
                .into_iter()
                .map(|(_, label)| div().whitespace_nowrap().child(label)),
        );
    let mut tick_row = div().relative().w_full().h(px(12.));
    for index in 0..=20 {
        let fraction = index as f32 / 20.0;
        let major = index % 5 == 0;
        tick_row = tick_row.child(
            div()
                .absolute()
                .bottom_0()
                .left(relative(fraction))
                .w(px(1.))
                .h(px(if major { 8. } else { 4. }))
                .bg(cx.theme().border.opacity(if major { 0.9 } else { 0.45 })),
        );
    }
    tick_row = tick_row.child(
        div().absolute().left_0().bottom(px(8.)).ml(px(-4.)).child(
            Icon::new(IconName::ChevronDown)
                .size(px(10.))
                .text_color(rgb(TOTAL_BAR_COLOR)),
        ),
    );
    div()
        .h_flex()
        .items_end()
        .w_full()
        .pb(px(2.))
        .child(
            div()
                .w(px(INFO_WIDTH))
                .flex_none()
                .pr(px(10.))
                .text_size(px(11.))
                .text_color(cx.theme().muted_foreground)
                .child(tr(language, "timeline.stepsColumn")),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(TRACK_MIN_WIDTH))
                .v_flex()
                .child(labels)
                .child(tick_row),
        )
        .child(
            div()
                .w(px(TOKENS_COLUMN_WIDTH))
                .flex_none()
                .pr(px(4.))
                .pb(px(2.))
                .text_right()
                .text_size(px(10.))
                .text_color(cx.theme().muted_foreground)
                .child(tr(language, "timeline.tokens")),
        )
        .into_any_element()
}

fn collect_group_ids(steps: &[TimelineStep], ids: &mut Vec<String>) {
    for step in steps {
        for group in &step.children {
            if !group.steps.is_empty() && !ids.contains(&group.session_id) {
                ids.push(group.session_id.clone());
            }
            collect_group_ids(&group.steps, ids);
        }
    }
}

fn metric(label: &str, value: String, cx: &App) -> Div {
    div()
        .v_flex()
        .gap_1()
        .min_w(px(112.))
        .flex_1()
        .child(
            div()
                .text_size(px(11.))
                .text_color(cx.theme().muted_foreground)
                .child(label.to_owned()),
        )
        .child(
            div()
                .text_size(px(22.))
                .font_weight(FontWeight::SEMIBOLD)
                .child(value),
        )
}

#[allow(clippy::too_many_arguments)]
fn render_summary(
    timeline: &SessionTimeline,
    language: Language,
    group_ids: &[String],
    all_collapsed: bool,
    owner: WeakEntity<YesSessions>,
    cx: &App,
) -> AnyElement {
    let total_duration = timeline
        .total_duration_ms
        .map(format_duration_ms)
        .unwrap_or_else(|| "—".into());
    let token_value = timeline
        .tokens
        .as_ref()
        .and_then(token_total)
        .map_or_else(|| "—".into(), compact_count);
    let token_breakdown = timeline.tokens.as_ref().map(token_breakdown);
    let collapse_button = (!group_ids.is_empty()).then(|| {
        let ids = group_ids.to_vec();
        let collapse = !all_collapsed;
        Button::new("timeline-toggle-all-groups")
            .debug_selector(|| "timeline-toggle-all-groups".into())
            .ghost()
            .compact()
            .flex_none()
            .h(px(24.))
            .px_2()
            .text_size(px(11.))
            .label(tr(
                language,
                if all_collapsed {
                    "timeline.expandAllGroups"
                } else {
                    "timeline.collapseAllGroups"
                },
            ))
            .on_click(move |_, _, cx| {
                let ids = ids.clone();
                let _ = owner.update(cx, |this, cx| {
                    this.set_timeline_groups_collapsed(collapse, ids, cx)
                });
            })
    });
    div()
        .debug_selector(|| "timeline-summary".into())
        .v_flex()
        .gap_3()
        .w_full()
        .child(
            div()
                .h_flex()
                .items_center()
                .justify_between()
                .gap_3()
                .child(
                    div()
                        .v_flex()
                        .gap_1()
                        .child(
                            div()
                                .text_size(px(18.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(tr(language, "timeline.title")),
                        )
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(cx.theme().muted_foreground)
                                .child(tr(language, "timeline.basis")),
                        ),
                )
                .when_some(collapse_button, |view, button| view.child(button)),
        )
        .child(
            div()
                .h_flex()
                .flex_wrap()
                .gap_4()
                .py_3()
                .border_y_1()
                .border_color(cx.theme().border)
                .child(metric(
                    tr(language, "timeline.totalDuration"),
                    total_duration,
                    cx,
                ))
                .child(metric(
                    tr(language, "timeline.steps"),
                    timeline.step_count.to_string(),
                    cx,
                ))
                .child(metric(
                    tr(language, "timeline.tools"),
                    timeline.tool_count.to_string(),
                    cx,
                ))
                .child(metric(
                    tr(language, "timeline.subagents"),
                    timeline.subagent_count.to_string(),
                    cx,
                ))
                .child(
                    metric(tr(language, "timeline.tokens"), token_value, cx).when_some(
                        token_breakdown,
                        |view, breakdown| {
                            view.child(
                                div()
                                    .text_size(px(10.))
                                    .text_color(cx.theme().muted_foreground)
                                    .child(breakdown),
                            )
                        },
                    ),
                ),
        )
        .into_any_element()
}

#[derive(Clone)]
enum FlatTimelineRow {
    Step {
        path: Vec<usize>,
        provider: AppType,
        range: Option<(i64, i64)>,
        depth: usize,
    },
    Group {
        parent_path: Vec<usize>,
        group_index: usize,
        depth: usize,
    },
}

fn flatten_visible_rows(
    timeline: &SessionTimeline,
    provider: AppType,
    collapsed: &HashSet<String>,
) -> Vec<FlatTimelineRow> {
    fn walk(
        steps: &[TimelineStep],
        prefix: &[usize],
        provider: AppType,
        range: Option<(i64, i64)>,
        depth: usize,
        collapsed: &HashSet<String>,
        rows: &mut Vec<FlatTimelineRow>,
    ) {
        for (index, step) in steps.iter().enumerate() {
            let mut path = prefix.to_vec();
            path.push(index);
            rows.push(FlatTimelineRow::Step {
                path: path.clone(),
                provider,
                range,
                depth,
            });
            for (group_index, group) in step.children.iter().enumerate() {
                rows.push(FlatTimelineRow::Group {
                    parent_path: path.clone(),
                    group_index,
                    depth: depth + 1,
                });
                if collapsed.contains(&group.session_id) {
                    continue;
                }
                let mut group_prefix = path.clone();
                group_prefix.push(group_index);
                let child_range = match (group.start_ms, group.end_ms) {
                    (Some(start), Some(end)) => Some((start, end)),
                    _ => None,
                };
                walk(
                    &group.steps,
                    &group_prefix,
                    group.app_type,
                    child_range,
                    depth + 1,
                    collapsed,
                    rows,
                );
            }
        }
    }
    let mut rows = Vec::new();
    walk(
        &timeline.steps,
        &[],
        provider,
        range_for(timeline),
        0,
        collapsed,
        &mut rows,
    );
    rows
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_board(
    timeline: Arc<SessionTimeline>,
    provider: AppType,
    language: Language,
    collapsed: &HashSet<String>,
    selected_path: Option<&[usize]>,
    scroll_handle: &UniformListScrollHandle,
    owner: WeakEntity<YesSessions>,
    content_max_width: Option<f32>,
    cx: &App,
) -> AnyElement {
    let range = range_for(&timeline);
    let mut group_ids = Vec::new();
    collect_group_ids(&timeline.steps, &mut group_ids);
    let all_collapsed = !group_ids.is_empty() && group_ids.iter().all(|id| collapsed.contains(id));
    let header = div()
        .w_full()
        .min_w(px(CONTENT_MIN_WIDTH))
        .px_4()
        .pt_4()
        .pb_2()
        .v_flex()
        .gap_4()
        .child(render_summary(
            &timeline,
            language,
            &group_ids,
            all_collapsed,
            owner.clone(),
            cx,
        ));
    let mut inner = div()
        .w_full()
        .min_w(px(CONTENT_MIN_WIDTH))
        .h_full()
        .min_h_0()
        .v_flex()
        .child(header);
    if timeline.steps.is_empty() {
        inner = inner.child(
            div()
                .px_4()
                .py_8()
                .text_size(px(13.))
                .text_color(cx.theme().muted_foreground)
                .child(tr(language, "timeline.empty")),
        );
    } else {
        let chart_header = div()
            .debug_selector(|| "timeline-chart".into())
            .w_full()
            .min_w_0()
            .px_4()
            .v_flex()
            .child(render_axis(language, range, cx))
            .child(render_total_bar(&timeline, language, cx))
            .child(div().h_flex().w_full().h(px(10.)));
        inner = inner.child(chart_header);

        let rows = flatten_visible_rows(&timeline, provider, collapsed);
        let row_count = rows.len();
        let list_timeline = timeline.clone();
        let list_owner = owner.clone();
        let list_collapsed = collapsed.clone();
        let list_selected = selected_path.map(|path| path.to_vec());
        let list = uniform_list("timeline-rows", row_count, move |range, _, cx| {
            range
                .map(|row_index| match &rows[row_index] {
                    FlatTimelineRow::Step {
                        path,
                        provider,
                        range,
                        depth,
                    } => resolve_step(&list_timeline, path).map_or_else(
                        || div().h(px(ROW_HEIGHT)).into_any_element(),
                        |step| {
                            render_step_row(
                                step,
                                *provider,
                                language,
                                &list_collapsed,
                                list_owner.clone(),
                                *range,
                                row_index,
                                *depth,
                                path.clone(),
                                list_selected.as_deref(),
                                cx,
                            )
                        },
                    ),
                    FlatTimelineRow::Group {
                        parent_path,
                        group_index,
                        depth,
                    } => resolve_step(&list_timeline, parent_path)
                        .and_then(|step| step.children.get(*group_index))
                        .map_or_else(
                            || div().h(px(ROW_HEIGHT)).into_any_element(),
                            |group| {
                                render_group_row(
                                    group,
                                    language,
                                    &list_collapsed,
                                    list_owner.clone(),
                                    row_index,
                                    *depth,
                                    cx,
                                )
                            },
                        ),
                })
                .collect::<Vec<AnyElement>>()
        })
        .track_scroll(scroll_handle)
        .size_full();
        inner = inner.child(
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .w_full()
                .px_4()
                .pb_4()
                .child(list)
                .child(Scrollbar::vertical(scroll_handle).mode(ScrollbarMode::Always)),
        );
    }
    let inner = if let Some(max_width) = content_max_width {
        div()
            .w_full()
            .h_full()
            .flex()
            .justify_center()
            .child(inner.max_w(px(max_width)))
    } else {
        inner
    };
    div()
        .id("session-timeline")
        .debug_selector(|| "session-timeline".into())
        .flex_1()
        .min_h_0()
        .w_full()
        .overflow_x_scroll()
        .child(inner)
        .into_any_element()
}

fn grouped_count(value: u64) -> String {
    let digits = value.to_string();
    let mut result = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            result.push(',');
        }
        result.push(digit);
    }
    result
}

fn usage_detail_value(value: Option<u64>) -> String {
    value.map_or_else(
        || "—".into(),
        |value| {
            if value >= 1_000 {
                format!("{} ({})", compact_count(value), grouped_count(value))
            } else {
                value.to_string()
            }
        },
    )
}

fn format_timestamp_ms(ms: i64) -> String {
    Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|value| value.format("%Y-%m-%d %H:%M:%S%.3f").to_string())
        .unwrap_or_else(|| ms.to_string())
}

fn bounded_text(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let mut bounded = text.chars().take(limit).collect::<String>();
    bounded.push('…');
    bounded
}

fn find_raw_message<'a>(
    selection: &TimelineSelection,
    detail: Option<&'a SessionDetail>,
    children: &'a [Arc<SessionDetail>],
) -> Option<&'a SessionMessage> {
    let index = selection.step.message_index?;
    let session_id = selection.step.session_id.as_str();
    let matches = |detail: &&SessionDetail| {
        detail.session.id == session_id || detail.session.uuid.as_deref() == Some(session_id)
    };
    let detail = detail
        .filter(matches)
        .or_else(|| children.iter().map(|child| child.as_ref()).find(matches))?;
    detail.messages.get(index)
}

fn detail_row(label: String, value: String, cx: &App) -> Div {
    div()
        .h_flex()
        .items_start()
        .justify_between()
        .gap_3()
        .w_full()
        .text_size(px(11.))
        .child(
            div()
                .flex_none()
                .text_color(cx.theme().muted_foreground)
                .child(label),
        )
        .child(
            div()
                .min_w(px(0.))
                .flex_1()
                .text_right()
                .whitespace_normal()
                .text_color(cx.theme().foreground.opacity(0.88))
                .child(value),
        )
}

fn detail_section(label: String, body: AnyElement, cx: &App) -> AnyElement {
    div()
        .v_flex()
        .gap_1()
        .w_full()
        .min_w(px(0.))
        .child(
            div()
                .text_size(px(10.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(cx.theme().muted_foreground)
                .child(label),
        )
        .child(body)
        .into_any_element()
}

fn detail_markdown_block(id: (&'static str, usize), text: String) -> AnyElement {
    div()
        .w_full()
        .min_w(px(0.))
        .child(
            TextView::markdown(id, SharedString::from(text))
                .selectable(true)
                .text_size(px(12.)),
        )
        .into_any_element()
}

fn detail_code_block(text: String, cx: &App) -> AnyElement {
    div()
        .w_full()
        .min_w(px(0.))
        .rounded(px(4.))
        .bg(cx.theme().muted.opacity(0.45))
        .p_2()
        .child(
            div()
                .w_full()
                .min_w(px(0.))
                .whitespace_normal()
                .font_family(cx.theme().mono_font_family.clone())
                .text_size(px(11.))
                .text_color(cx.theme().foreground.opacity(0.88))
                .child(text),
        )
        .into_any_element()
}

pub(crate) fn render_detail_panel(
    selection: &TimelineSelection,
    detail: Option<&SessionDetail>,
    children: &[Arc<SessionDetail>],
    language: Language,
    animation_generation: u64,
    owner: WeakEntity<YesSessions>,
    cx: &App,
) -> AnyElement {
    let step = &selection.step;
    let heading = step_heading(step, selection.provider, language);
    let leading = step_leading(step, selection.provider, cx);
    let compact = |value: Option<u64>| value.map_or_else(|| "—".into(), compact_count);
    let token_summary = step
        .tokens
        .as_ref()
        .map(|usage| {
            format!(
                "↑{} ↓{} · {}",
                compact(usage.input_tokens),
                compact(usage.output_tokens),
                compact(token_total(usage))
            )
        })
        .unwrap_or_else(|| "—".into());
    let duration_text = duration_label(step);
    let header_model = step
        .model
        .as_deref()
        .filter(|model| !model.is_empty())
        .map(|model| model_badge_label(model, step.model_provider.as_deref()));
    let previous_owner = owner.clone();
    let previous = Button::new("timeline-detail-previous")
        .debug_selector(|| "timeline-detail-previous".into())
        .ghost()
        .compact()
        .flex_none()
        .size(px(24.))
        .icon(Icon::new(IconName::ChevronUp).size(px(14.)))
        .tooltip(tr(language, "timeline.previousStep"))
        .accessibility_label(tr(language, "timeline.previousStep"))
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            let _ = previous_owner.update(cx, |this, cx| this.step_timeline_selection(-1, cx));
        });
    let next_owner = owner.clone();
    let next = Button::new("timeline-detail-next")
        .debug_selector(|| "timeline-detail-next".into())
        .ghost()
        .compact()
        .flex_none()
        .size(px(24.))
        .icon(Icon::new(IconName::ChevronDown).size(px(14.)))
        .tooltip(tr(language, "timeline.nextStep"))
        .accessibility_label(tr(language, "timeline.nextStep"))
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            let _ = next_owner.update(cx, |this, cx| this.step_timeline_selection(1, cx));
        });
    let close_owner = owner.clone();
    let close = Button::new("timeline-detail-close")
        .debug_selector(|| "timeline-detail-close".into())
        .ghost()
        .compact()
        .flex_none()
        .size(px(24.))
        .icon(Icon::new(IconName::Close).size(px(14.)))
        .tooltip(tr(language, "timeline.detailClose"))
        .accessibility_label(tr(language, "timeline.detailClose"))
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            let _ = close_owner.update(cx, |this, cx| this.clear_timeline_selection(cx));
        });
    let header = div()
        .flex_none()
        .w_full()
        .min_w(px(0.))
        .v_flex()
        .gap_2()
        .px_4()
        .py_3()
        .border_b_1()
        .border_color(cx.theme().border)
        .child(
            div()
                .h_flex()
                .items_center()
                .gap_2()
                .w_full()
                .min_w(px(0.))
                .child(leading)
                .child(
                    div()
                        .min_w(px(0.))
                        .flex_1()
                        .h_flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .min_w(px(0.))
                                .truncate()
                                .text_size(px(13.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(cx.theme().foreground)
                                .child(heading),
                        )
                        .when_some(header_model, |view, model| {
                            let tooltip = model.clone();
                            view.child(
                                div()
                                    .id(("timeline-detail-model", 0usize))
                                    .flex_none()
                                    .max_w(px(260.))
                                    .truncate()
                                    .rounded(px(4.))
                                    .bg(cx.theme().muted)
                                    .px(px(5.))
                                    .py(px(1.))
                                    .text_size(px(10.))
                                    .font_weight(FontWeight::NORMAL)
                                    .text_color(cx.theme().muted_foreground)
                                    .child(model)
                                    .tooltip(move |window, cx| {
                                        Tooltip::new(tooltip.clone()).build(window, cx)
                                    }),
                            )
                        }),
                )
                .child(previous)
                .child(next)
                .child(close),
        )
        .child(
            div()
                .h_flex()
                .items_center()
                .gap_2()
                .w_full()
                .min_w(px(0.))
                .text_size(px(11.))
                .text_color(cx.theme().muted_foreground)
                .child(div().flex_none().whitespace_nowrap().child(format!(
                    "{} {}",
                    tr(language, "timeline.stepDuration"),
                    duration_text.clone()
                )))
                .child(div().flex_none().text_color(cx.theme().border).child("·"))
                .child(
                    div()
                        .min_w(px(0.))
                        .truncate()
                        .whitespace_nowrap()
                        .text_color(cx.theme().foreground.opacity(0.78))
                        .child(token_summary),
                ),
        );

    let mut sections: Vec<AnyElement> = Vec::new();
    if let Some(summary) = step.summary.as_deref().filter(|value| !value.is_empty()) {
        sections.push(detail_section(
            tr(language, "timeline.detailSummary").to_owned(),
            detail_markdown_block(("timeline-detail-summary", 0usize), summary.to_owned()),
            cx,
        ));
    }
    let raw = find_raw_message(selection, detail, children);
    if let Some(raw) = raw {
        let content = raw
            .content
            .as_deref()
            .filter(|text| !text.trim().is_empty())
            .or_else(|| {
                raw.redacted_content
                    .as_deref()
                    .filter(|text| !text.trim().is_empty())
            });
        if let Some(content) = content
            && Some(content) != step.summary.as_deref()
        {
            sections.push(detail_section(
                tr(language, "timeline.detailContent").to_owned(),
                detail_markdown_block(
                    ("timeline-detail-content", 0usize),
                    bounded_text(content, DETAIL_TEXT_LIMIT),
                ),
                cx,
            ));
        }
        if let Some(reasoning) = raw
            .reasoning_content
            .as_deref()
            .filter(|text| !text.trim().is_empty())
        {
            sections.push(detail_section(
                tr(language, "timeline.detailReasoning").to_owned(),
                detail_markdown_block(
                    ("timeline-detail-reasoning", 0usize),
                    bounded_text(reasoning, DETAIL_TEXT_LIMIT),
                ),
                cx,
            ));
        }
        if let Some(input) = raw.tool_input.as_ref().filter(|input| !input.is_empty()) {
            let pretty = serde_json::to_string_pretty(input).unwrap_or_default();
            sections.push(detail_section(
                tr(language, "timeline.detailInput").to_owned(),
                detail_code_block(bounded_text(&pretty, DETAIL_TEXT_LIMIT), cx),
                cx,
            ));
        }
        if let Some(output) = raw
            .tool_output
            .as_ref()
            .and_then(|output| output.output.as_deref())
            .filter(|text| !text.trim().is_empty())
        {
            sections.push(detail_section(
                tr(language, "timeline.detailOutput").to_owned(),
                detail_code_block(bounded_text(output, DETAIL_TEXT_LIMIT), cx),
                cx,
            ));
        }
    }

    let mut metadata_rows: Vec<AnyElement> = Vec::new();
    if let Some(model) = step.model.as_deref().filter(|model| !model.is_empty()) {
        metadata_rows.push(
            detail_row(
                tr(language, "timeline.detailModel").to_owned(),
                model_badge_label(model, step.model_provider.as_deref()),
                cx,
            )
            .into_any_element(),
        );
    }
    if let Some(start) = step.start_ms {
        metadata_rows.push(
            detail_row(
                tr(language, "timeline.detailStart").to_owned(),
                format_timestamp_ms(start),
                cx,
            )
            .into_any_element(),
        );
    }
    if let Some(end) = step.end_ms {
        metadata_rows.push(
            detail_row(
                tr(language, "timeline.detailEnd").to_owned(),
                format_timestamp_ms(end),
                cx,
            )
            .into_any_element(),
        );
    }
    metadata_rows.push(
        detail_row(
            tr(language, "timeline.stepDuration").to_owned(),
            duration_text.clone(),
            cx,
        )
        .into_any_element(),
    );
    metadata_rows.push(
        detail_row(
            tr(language, "timeline.detailSession").to_owned(),
            step.session_id.clone(),
            cx,
        )
        .into_any_element(),
    );
    sections.push(detail_section(
        tr(language, "timeline.detailTitle").to_owned(),
        div()
            .v_flex()
            .gap_1()
            .w_full()
            .children(metadata_rows)
            .into_any_element(),
        cx,
    ));

    let mut token_rows: Vec<AnyElement> = Vec::new();
    if let Some(usage) = step.tokens.as_ref() {
        for (key, value) in [
            ("usage.input", usage.input_tokens),
            ("usage.output", usage.output_tokens),
            ("usage.total", usage.total_tokens),
            ("usage.cached", usage.cache_read_tokens),
        ] {
            token_rows.push(
                detail_row(tr(language, key).to_owned(), usage_detail_value(value), cx)
                    .into_any_element(),
            );
        }
        token_rows.push(
            detail_row(
                tr(language, "usage.hitRate").to_owned(),
                usage
                    .cache_hit_rate()
                    .map_or_else(|| "—".into(), |rate| format!("{rate:.2}%")),
                cx,
            )
            .into_any_element(),
        );
    } else {
        token_rows.push(
            detail_row(tr(language, "usage.total").to_owned(), "—".into(), cx).into_any_element(),
        );
    }
    sections.push(detail_section(
        tr(language, "usage.label").to_owned(),
        div()
            .v_flex()
            .gap_1()
            .w_full()
            .children(token_rows)
            .into_any_element(),
        cx,
    ));

    if !step.children.is_empty() {
        let mut groups = Vec::new();
        for group in &step.children {
            let group_title = format!(
                "{} · {}",
                group.title,
                tr(language, "timeline.stepsOf").replace("{count}", &group.step_count.to_string())
            );
            groups.push(
                div()
                    .v_flex()
                    .gap(px(1.))
                    .w_full()
                    .child(
                        div()
                            .w_full()
                            .whitespace_normal()
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(cx.theme().foreground)
                            .child(group_title),
                    )
                    .child(
                        div()
                            .w_full()
                            .text_size(px(10.))
                            .text_color(cx.theme().muted_foreground)
                            .child(group.session_id.clone()),
                    )
                    .into_any_element(),
            );
        }
        sections.push(detail_section(
            tr(language, "timeline.subagentSession").to_owned(),
            div()
                .v_flex()
                .gap_2()
                .w_full()
                .children(groups)
                .into_any_element(),
            cx,
        ));
    }

    let child_target = step
        .children
        .first()
        .map(|group| group.session_id.clone())
        .or_else(|| step.child_session_id.clone());
    if let Some(child_id) = child_target {
        let child_owner = owner.clone();
        sections.push(
            Button::new("timeline-detail-open-child")
                .debug_selector(|| "timeline-detail-open-child".into())
                .outline()
                .compact()
                .h(px(30.))
                .w_full()
                .icon(IconName::ArrowRight)
                .label(tr(language, "sessions.viewSubAgentSession"))
                .on_click(move |_, _, cx| {
                    let child_id = child_id.clone();
                    let _ = child_owner.update(cx, |this, cx| this.open_sub_agent(&child_id, cx));
                })
                .into_any_element(),
        );
    }

    let body = div()
        .id("timeline-detail-scroll")
        .flex_1()
        .min_h_0()
        .w_full()
        .overflow_y_scroll()
        .child(
            div()
                .w_full()
                .min_w(px(0.))
                .v_flex()
                .gap_3()
                .p_4()
                .children(sections),
        );
    let panel = div()
        .id("timeline-detail-panel")
        .debug_selector(|| "timeline-detail-panel".into())
        .w_full()
        .h_full()
        .min_h_0()
        .occlude()
        .border_l_1()
        .border_color(cx.theme().border)
        .bg(cx.theme().background)
        .v_flex()
        .child(header)
        .child(body);
    div()
        .absolute()
        .top_0()
        .bottom(px(DETAIL_PANEL_BOTTOM))
        .right(px(DETAIL_PANEL_RIGHT))
        .w(px(DETAIL_PANEL_WIDTH))
        .shadow_lg()
        .child(panel)
        .with_animation(
            (
                "timeline-detail-drawer-animation",
                animation_generation as usize,
            ),
            Animation::new(Duration::from_millis(200))
                .with_easing(|delta| 1. - (1. - delta).powi(3)),
            |drawer, delta| {
                drawer
                    .right(px(DETAIL_PANEL_RIGHT - (1.0 - delta) * DETAIL_PANEL_WIDTH))
                    .opacity(0.4 + 0.6 * delta)
            },
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::{format_duration_ms, timeline_ticks};

    #[test]
    fn duration_formatting_matches_waterfall_labels() {
        assert_eq!(format_duration_ms(0), "0.00ms");
        assert_eq!(format_duration_ms(11), "11.00ms");
        assert_eq!(format_duration_ms(999), "999.00ms");
        assert_eq!(format_duration_ms(1_000), "1.00s");
        assert_eq!(format_duration_ms(33_610), "33.61s");
        assert_eq!(format_duration_ms(60_000), "1m 0.00s");
        assert_eq!(format_duration_ms(80_060), "1m 20.06s");
        assert_eq!(format_duration_ms(442_330), "7m 22.33s");
    }

    #[test]
    fn ticks_cover_the_whole_range() {
        let ticks = timeline_ticks(Some(442_330));
        assert_eq!(ticks.len(), 5);
        assert_eq!(ticks[0], (0.0, "0m".into()));
        assert_eq!(ticks[2], (0.5, "3.69m".into()));
        assert_eq!(ticks[4], (1.0, "7.37m".into()));
        let short = timeline_ticks(Some(40_000));
        assert_eq!(short[0], (0.0, "0s".into()));
        assert_eq!(short[2], (0.5, "20.00s".into()));
    }
}
