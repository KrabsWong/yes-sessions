use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
    sync::Arc,
};

use chrono::{Days, Local, NaiveDate};
use gpui_kit::base::{Selectable as _, StyledExt};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    calendar::{Calendar, CalendarState, Date},
    chart::LineChart,
    plot::{
        AxisText, Grid, IntoPlot, Plot, PlotAxis, PlotHover, PlotLabel, axis_gutter,
        label::{TEXT_SIZE, Text, measure_text_width},
        scale::{Scale, ScaleBand, ScaleLinear},
        tooltip::{CrossLine, Dot, Tooltip, TooltipState},
    },
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use yes_core::usage::{
    UsageCache, UsageDailyBreakdown, UsageDataset, UsageDimension, UsageFilter, UsageReport,
    UsageTotals,
};
use yes_core::{AppType, Language, ProviderRegistry};

use crate::date_time_range::{civil_date, naive_date};
use crate::i18n::tr;

pub(crate) enum DashboardEvent {
    OpenSession(AppType, String),
    Close,
}

pub(crate) struct Dashboard {
    language: Language,
    registry: Arc<ProviderRegistry>,
    cache: Option<UsageCache>,
    cache_path: Option<PathBuf>,
    cache_loaded: bool,
    has_snapshot: bool,
    cache_save_failed: bool,
    dataset: UsageDataset,
    report: UsageReport,
    filter: UsageFilter,
    dimension: UsageDimension,
    trend_kind: TrendChartKind,
    trend_breakdown: TrendBreakdown,
    loading: bool,
    custom: bool,
    custom_open: bool,
    range_days: Option<u64>,
    calendars: [Entity<CalendarState>; 2],
    visible_groups: usize,
    _subscriptions: Vec<Subscription>,
}
impl EventEmitter<DashboardEvent> for Dashboard {}

fn number(value: u64, known: usize) -> String {
    if known == 0 {
        return "···".into();
    }
    let digits = value.to_string();
    let mut result = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            result.push(',');
        }
        result.push(digit);
    }
    result
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum TrendChartKind {
    Line,
    #[default]
    Bar,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum TrendBreakdown {
    Total,
    #[default]
    Model,
    Cache,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CacheMetric {
    Cached,
    UncachedInput,
    UnknownCache,
    Output,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SeriesKey {
    Total,
    Model(String),
    Others,
    Cache(CacheMetric),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ChartSeries {
    key: SeriesKey,
    values: Vec<u64>,
    total: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ChartBucket {
    label: String,
    axis_label: String,
    total: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ChartData {
    buckets: Vec<ChartBucket>,
    series: Vec<ChartSeries>,
    max_value: u64,
}

struct RawBucket {
    start: NaiveDate,
    end: NaiveDate,
    models: BTreeMap<String, u64>,
    cached: u64,
    uncached: u64,
    unknown_cache: u64,
    output: u64,
}

const BAR_MAX_BUCKETS: u64 = 90;
const LINE_MAX_BUCKETS: u64 = 366;
const TOP_MODEL_SERIES: usize = 9;
const Y_TICK_COUNT: usize = 5;
const TREND_CHART_HEIGHT: f32 = 268.0;
const X_AXIS_GUTTER: f32 = 26.0;
const PLOT_TOP: f32 = 10.0;
const MAX_BAR_WIDTH: f32 = 44.0;
const BAR_PADDING_INNER: f32 = 0.28;

const TOOLTIP_WIDTH: f32 = 236.0;
const TOOLTIP_MARGIN: f32 = 6.0;
const TOOLTIP_PILL_HEIGHT: f32 = 22.0;
const TOOLTIP_GAP: f32 = 6.0;
const TOOLTIP_CARD_PADDING: f32 = 8.0;
const TOOLTIP_ROW_HEIGHT: f32 = 18.0;
const TOOLTIP_DIVIDER_HEIGHT: f32 = 9.0;

const MODEL_PALETTE: [u32; TOP_MODEL_SERIES] = [
    0x10b981, 0xf43f5e, 0xfb923c, 0x3b82f6, 0x8b5cf6, 0xf59e0b, 0x06b6d4, 0x6366f1, 0xd946ef,
];
const OTHERS_COLOR: u32 = 0x94a3b8;
const CACHE_CACHED_COLOR: u32 = 0x10b981;
const CACHE_UNCACHED_COLOR: u32 = 0x3b82f6;
const CACHE_UNKNOWN_COLOR: u32 = 0x94a3b8;
const CACHE_OUTPUT_COLOR: u32 = 0xf97316;
const TOOLTIP_DARK: u32 = 0x18181b;
const TOOLTIP_LIGHT: u32 = 0xfafafa;

fn format_compact(value: f64) -> String {
    if !value.is_finite() {
        return "0".into();
    }
    let abs = value.abs();
    if abs < 1_000.0 {
        if (value - value.round()).abs() < 0.05 {
            return format!("{:.0}", value);
        }
        let text = format!("{:.1}", value);
        return text.trim_end_matches('0').trim_end_matches('.').to_owned();
    }
    let (divisor, suffix) = if abs >= 1_000_000_000_000.0 {
        (1_000_000_000_000.0, "T")
    } else if abs >= 1_000_000_000.0 {
        (1_000_000_000.0, "B")
    } else if abs >= 1_000_000.0 {
        (1_000_000.0, "M")
    } else {
        (1_000.0, "K")
    };
    let scaled = value / divisor;
    let formatted = if scaled.abs() >= 100.0 {
        format!("{:.0}", scaled)
    } else {
        format!("{:.1}", scaled)
    };
    let trimmed = if formatted.contains('.') {
        formatted.trim_end_matches('0').trim_end_matches('.')
    } else {
        formatted.as_str()
    };
    format!("{trimmed}{suffix}")
}

fn nice_axis(max_value: f64, tick_count: usize) -> (f64, Vec<f64>) {
    let tick_count = tick_count.max(2);
    let intervals = (tick_count - 1) as f64;
    if !max_value.is_finite() || max_value <= 0.0 {
        return (1.0, vec![0.0, 1.0]);
    }
    let max_value = max_value.ceil();
    if max_value <= intervals {
        let top = max_value.max(1.0);
        let ticks = (0..=top as usize).map(|i| i as f64).collect();
        return (top, ticks);
    }
    let raw_step = max_value / intervals;
    let magnitude = 10f64.powf(raw_step.log10().floor());
    let normalized = raw_step / magnitude;
    let nice = [1.0, 2.0, 2.5, 5.0, 10.0]
        .into_iter()
        .find(|candidate| *candidate >= normalized - 1e-9)
        .unwrap_or(10.0);
    let step = (nice * magnitude).max(1.0);
    let steps = (max_value / step).ceil().max(1.0) as usize;
    let top = step * steps as f64;
    let ticks = (0..=steps).map(|i| step * i as f64).collect();
    (top, ticks)
}

fn series_label(language: Language, key: &SeriesKey) -> String {
    match key {
        SeriesKey::Total => tr(language, "dashboard.breakdownTotal").to_owned(),
        SeriesKey::Model(name) if name.is_empty() => tr(language, "dashboard.unknown").to_owned(),
        SeriesKey::Model(name) => name.clone(),
        SeriesKey::Others => tr(language, "dashboard.others").to_owned(),
        SeriesKey::Cache(metric) => tr(
            language,
            match metric {
                CacheMetric::Cached => "dashboard.seriesCached",
                CacheMetric::UncachedInput => "dashboard.seriesUncachedInput",
                CacheMetric::UnknownCache => "dashboard.seriesUnknownCache",
                CacheMetric::Output => "dashboard.seriesOutput",
            },
        )
        .to_owned(),
    }
}

fn series_color(index: usize, key: &SeriesKey, cx: &App) -> Hsla {
    match key {
        SeriesKey::Total => cx.theme().primary,
        SeriesKey::Model(_) => rgb(MODEL_PALETTE[index % MODEL_PALETTE.len()]).into(),
        SeriesKey::Others => rgb(OTHERS_COLOR).into(),
        SeriesKey::Cache(CacheMetric::Cached) => rgb(CACHE_CACHED_COLOR).into(),
        SeriesKey::Cache(CacheMetric::UncachedInput) => rgb(CACHE_UNCACHED_COLOR).into(),
        SeriesKey::Cache(CacheMetric::UnknownCache) => rgb(CACHE_UNKNOWN_COLOR).into(),
        SeriesKey::Cache(CacheMetric::Output) => rgb(CACHE_OUTPUT_COLOR).into(),
    }
}

fn sum(values: impl IntoIterator<Item = u64>) -> u64 {
    values.into_iter().fold(0u64, u64::saturating_add)
}

fn build_chart_series(
    daily: &BTreeMap<NaiveDate, UsageDailyBreakdown>,
    from: Option<NaiveDate>,
    until: Option<NaiveDate>,
    breakdown: TrendBreakdown,
    kind: TrendChartKind,
) -> ChartData {
    let from = from.or_else(|| daily.keys().next().copied());
    let until = until.or_else(|| daily.keys().next_back().copied());
    let (Some(mut day), Some(until)) = (from, until) else {
        return ChartData::default();
    };
    if day > until {
        return ChartData::default();
    }
    let max_buckets = match kind {
        TrendChartKind::Bar => BAR_MAX_BUCKETS,
        TrendChartKind::Line => LINE_MAX_BUCKETS,
    };
    let span = u64::try_from((until - day).num_days()).unwrap_or(0) + 1;
    let stride = span.div_ceil(max_buckets).max(1);
    let mut raw_buckets = Vec::new();
    let mut model_totals: BTreeMap<String, u64> = BTreeMap::new();
    while day <= until {
        let end = day
            .checked_add_days(Days::new(stride - 1))
            .unwrap_or(until)
            .min(until);
        let mut models: BTreeMap<String, u64> = BTreeMap::new();
        let mut cached = 0u64;
        let mut uncached = 0u64;
        let mut unknown_cache = 0u64;
        let mut output = 0u64;
        for (_, entry) in daily.range(day..=end) {
            cached = cached.saturating_add(entry.cache_read_tokens);
            uncached = uncached.saturating_add(entry.uncached_input_tokens);
            unknown_cache = unknown_cache.saturating_add(entry.unknown_cache_input_tokens);
            output = output.saturating_add(entry.output_tokens);
            for (model, total) in &entry.by_model {
                let slot = models.entry(model.clone()).or_default();
                *slot = slot.saturating_add(*total);
            }
        }
        for (model, total) in &models {
            let slot = model_totals.entry(model.clone()).or_default();
            *slot = slot.saturating_add(*total);
        }
        raw_buckets.push(RawBucket {
            start: day,
            end,
            models,
            cached,
            uncached,
            unknown_cache,
            output,
        });
        let Some(next) = end.succ_opt() else { break };
        day = next;
    }
    let mut buckets = raw_buckets
        .iter()
        .map(|bucket| ChartBucket {
            label: if bucket.start == bucket.end {
                bucket.start.to_string()
            } else {
                format!("{} / {}", bucket.start, bucket.end)
            },
            axis_label: bucket.start.to_string(),
            total: 0,
        })
        .collect::<Vec<_>>();
    let mut series = Vec::new();
    match breakdown {
        TrendBreakdown::Total => {
            let values = raw_buckets
                .iter()
                .map(|bucket| sum(bucket.models.values().copied()))
                .collect::<Vec<_>>();
            let total = sum(values.iter().copied());
            series.push(ChartSeries {
                key: SeriesKey::Total,
                values,
                total,
            });
        }
        TrendBreakdown::Model => {
            let mut ranked = model_totals.into_iter().collect::<Vec<_>>();
            ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let has_others = ranked.len() > TOP_MODEL_SERIES;
            let top = ranked
                .into_iter()
                .take(TOP_MODEL_SERIES)
                .collect::<Vec<_>>();
            let top_names = top
                .iter()
                .map(|(name, _)| name.clone())
                .collect::<HashSet<_>>();
            for (name, total) in top {
                let values = raw_buckets
                    .iter()
                    .map(|bucket| bucket.models.get(&name).copied().unwrap_or(0))
                    .collect::<Vec<_>>();
                series.push(ChartSeries {
                    key: SeriesKey::Model(name),
                    values,
                    total,
                });
            }
            if has_others {
                let values = raw_buckets
                    .iter()
                    .map(|bucket| {
                        sum(bucket
                            .models
                            .iter()
                            .filter(|(name, _)| !top_names.contains(*name))
                            .map(|(_, value)| *value))
                    })
                    .collect::<Vec<_>>();
                let total = sum(values.iter().copied());
                series.push(ChartSeries {
                    key: SeriesKey::Others,
                    values,
                    total,
                });
            }
        }
        TrendBreakdown::Cache => {
            let cached = raw_buckets
                .iter()
                .map(|bucket| bucket.cached)
                .collect::<Vec<_>>();
            let uncached = raw_buckets
                .iter()
                .map(|bucket| bucket.uncached)
                .collect::<Vec<_>>();
            let output = raw_buckets
                .iter()
                .map(|bucket| bucket.output)
                .collect::<Vec<_>>();
            for (metric, values) in [
                (CacheMetric::Cached, cached),
                (CacheMetric::UncachedInput, uncached),
                (CacheMetric::Output, output),
            ] {
                let total = sum(values.iter().copied());
                series.push(ChartSeries {
                    key: SeriesKey::Cache(metric),
                    values,
                    total,
                });
            }
            if raw_buckets.iter().any(|bucket| bucket.unknown_cache > 0) {
                let values = raw_buckets
                    .iter()
                    .map(|bucket| bucket.unknown_cache)
                    .collect::<Vec<_>>();
                let total = sum(values.iter().copied());
                series.push(ChartSeries {
                    key: SeriesKey::Cache(CacheMetric::UnknownCache),
                    values,
                    total,
                });
            }
        }
    }
    for (index, bucket) in buckets.iter_mut().enumerate() {
        bucket.total = sum(series
            .iter()
            .map(|series| series.values.get(index).copied().unwrap_or(0)));
    }
    let max_value = match kind {
        TrendChartKind::Bar => buckets.iter().map(|bucket| bucket.total).max().unwrap_or(0),
        TrendChartKind::Line => series
            .iter()
            .flat_map(|series| series.values.iter().copied())
            .max()
            .unwrap_or(0),
    };
    ChartData {
        buckets,
        series,
        max_value,
    }
}

// Keep the native chart's hover positioning, but format token counts as integers.
#[derive(IntoPlot)]
struct UsageTrend {
    chart: LineChart<(String, u64), String, f64>,
    data: Vec<(String, u64)>,
    language: Language,
}

impl Plot for UsageTrend {
    fn paint(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        Plot::paint(&mut self.chart, bounds, window, cx);
    }

    fn id(&self) -> Option<ElementId> {
        Plot::id(&self.chart)
    }

    fn tooltip_state(
        &self,
        position: Point<Pixels>,
        bounds: Bounds<Pixels>,
        cx: &App,
    ) -> Option<TooltipState> {
        self.chart.tooltip_state(position, bounds, cx)
    }

    fn tooltip(
        &self,
        state: &TooltipState,
        cursor: Point<Pixels>,
        bounds: Bounds<Pixels>,
        _: &mut Window,
        cx: &mut App,
    ) -> Option<AnyElement> {
        let (date, value) = self.data.get(state.index)?;
        let stroke = cx.theme().primary;
        Some(
            Tooltip::new(cursor, bounds.size)
                .gap(px(8.))
                .cross_line(
                    CrossLine::new(state.cross_line)
                        .height(bounds.size.height.as_f32() - axis_gutter(px(TEXT_SIZE))),
                )
                .dots(
                    state
                        .dots
                        .iter()
                        .map(|point| Dot::new(*point).stroke(cx.theme().background).fill(stroke)),
                )
                .title(date.clone())
                .row(stroke, tr(self.language, "usage.total"), number(*value, 1))
                .into_any_element(),
        )
    }
}

#[derive(Clone, Copy)]
struct ChartHover {
    index: usize,
    progress: f32,
    center: f32,
}

struct ChartGeometry {
    plot_left: f32,
    plot_right: f32,
    plot_top: f32,
    plot_bottom: f32,
    band_width: f32,
    bar_width: f32,
    band_scale: ScaleBand<String>,
    y_ticks: Vec<f64>,
    y_scale: ScaleLinear<f64>,
}

#[derive(IntoPlot)]
struct StackedBarChart {
    data: ChartData,
    kind: TrendChartKind,
    breakdown: TrendBreakdown,
    colors: Vec<Hsla>,
    language: Language,
    id: ElementId,
    y_gutter: f32,
    x_label_step: usize,
    hover: Option<ChartHover>,
}

impl StackedBarChart {
    fn new(
        data: ChartData,
        kind: TrendChartKind,
        breakdown: TrendBreakdown,
        colors: Vec<Hsla>,
        language: Language,
    ) -> Self {
        Self {
            data,
            kind,
            breakdown,
            colors,
            language,
            id: "dashboard-trend-chart".into(),
            y_gutter: 34.0,
            x_label_step: 1,
            hover: None,
        }
    }

    fn geometry(&self, bounds: Bounds<Pixels>) -> ChartGeometry {
        let width = bounds.size.width.as_f32();
        let height = bounds.size.height.as_f32();
        let plot_left = self.y_gutter;
        let plot_right = (width - 2.0).max(plot_left + 1.0);
        let plot_top = PLOT_TOP;
        let plot_bottom = (height - X_AXIS_GUTTER).max(plot_top + 1.0);
        let labels = self
            .data
            .buckets
            .iter()
            .map(|bucket| bucket.label.clone())
            .collect::<Vec<_>>();
        let band_scale = ScaleBand::new(labels, [plot_left + 2.0, plot_right])
            .padding_inner(BAR_PADDING_INNER)
            .padding_outer(0.0);
        let band_width = band_scale.band_width();
        let bar_width = band_width.min(MAX_BAR_WIDTH);
        let (y_top, y_ticks) = nice_axis(self.data.max_value as f64, Y_TICK_COUNT);
        let y_scale = ScaleLinear::new([0.0_f64, y_top], [plot_bottom, plot_top]);
        ChartGeometry {
            plot_left,
            plot_right,
            plot_top,
            plot_bottom,
            band_width,
            bar_width,
            band_scale,
            y_ticks,
            y_scale,
        }
    }

    fn paint_hover_band(
        &self,
        bounds: Bounds<Pixels>,
        geo: &ChartGeometry,
        window: &mut Window,
        cx: &App,
    ) {
        let Some(hover) = self.hover else { return };
        if hover.progress <= 0.0 {
            return;
        }
        let step = geo.band_scale.step().max(f32::EPSILON);
        let width = (geo.bar_width + 10.0).min((step * 0.95).max(geo.bar_width + 1.5));
        let left_min = geo.plot_left + 1.0;
        let left_max = (geo.plot_right - width).max(left_min);
        let left = (hover.center - width / 2.0).clamp(left_min, left_max);
        let height = (geo.plot_bottom - geo.plot_top).max(0.0);
        let rect = Bounds::new(
            bounds.origin + point(px(left), px(geo.plot_top)),
            size(px(width), px(height)),
        );
        window.paint_quad(
            fill(rect, cx.theme().foreground.opacity(0.055 * hover.progress)).corner_radii(px(4.0)),
        );
    }

    fn paint_bars(
        &self,
        bounds: Bounds<Pixels>,
        geo: &ChartGeometry,
        window: &mut Window,
        cx: &App,
    ) {
        let hover = self.hover;
        let dim = hover.map_or(1.0, |hover| 1.0 - 0.55 * hover.progress);
        for (index, bucket) in self.data.buckets.iter().enumerate() {
            if bucket.total == 0 {
                continue;
            }
            let Some(tick) = geo.band_scale.tick(&bucket.label) else {
                continue;
            };
            let left = tick + (geo.band_width - geo.bar_width) / 2.0;
            let opacity = hover.map_or(1.0, |hover| if hover.index == index { 1.0 } else { dim });
            let mut cumulative = 0u64;
            for (series_index, series) in self.data.series.iter().enumerate() {
                let value = series.values.get(index).copied().unwrap_or(0);
                if value == 0 {
                    continue;
                }
                let previous = cumulative;
                cumulative = cumulative.saturating_add(value);
                let Some(bottom) = geo.y_scale.tick(&(previous as f64)) else {
                    continue;
                };
                let Some(top) = geo.y_scale.tick(&(cumulative as f64)) else {
                    continue;
                };
                let height = (bottom - top).abs();
                if height <= 0.0 {
                    continue;
                }
                let color = self
                    .colors
                    .get(series_index)
                    .copied()
                    .unwrap_or_else(|| cx.theme().primary)
                    .opacity(opacity);
                let rect = Bounds::new(
                    point(
                        bounds.origin.x + px(left),
                        bounds.origin.y + px(top.min(bottom)),
                    ),
                    size(px(geo.bar_width), px(height)),
                );
                let quad = fill(rect, color);
                window.paint_quad(quad);
            }
        }
    }

    fn paint_lines(
        &self,
        bounds: Bounds<Pixels>,
        geo: &ChartGeometry,
        window: &mut Window,
        cx: &App,
    ) {
        for (series_index, series) in self.data.series.iter().enumerate() {
            let color = self
                .colors
                .get(series_index)
                .copied()
                .unwrap_or_else(|| cx.theme().primary);
            let mut builder = PathBuilder::stroke(px(2.0));
            let mut started = false;
            let mut first_point = None;
            for (index, bucket) in self.data.buckets.iter().enumerate() {
                let Some(tick) = geo.band_scale.tick(&bucket.label) else {
                    continue;
                };
                let value = series.values.get(index).copied().unwrap_or(0) as f64;
                let Some(y) = geo.y_scale.tick(&value) else {
                    continue;
                };
                let x = bounds.origin.x + px(tick + geo.band_width / 2.0);
                let y = bounds.origin.y + px(y);
                let point = point(x, y);
                if started {
                    builder.line_to(point);
                } else {
                    builder.move_to(point);
                    started = true;
                    first_point = Some(point);
                }
            }
            if self.data.buckets.len() == 1 {
                if let Some(first) = first_point {
                    let rect = Bounds::new(
                        point(first.x - px(3.5), first.y - px(3.5)),
                        size(px(7.0), px(7.0)),
                    );
                    window.paint_quad(fill(rect, color).corner_radii(px(3.5)));
                }
            } else if let Ok(path) = builder.build() {
                let background: Background = color.into();
                window.paint_path(path, background);
            }
        }
    }

    fn paint_hover_dots(
        &self,
        bounds: Bounds<Pixels>,
        geo: &ChartGeometry,
        window: &mut Window,
        cx: &App,
    ) {
        let Some(hover) = self.hover else { return };
        if self.kind != TrendChartKind::Line || hover.progress <= 0.0 {
            return;
        }
        let Some(bucket) = self.data.buckets.get(hover.index) else {
            return;
        };
        let Some(tick) = geo.band_scale.tick(&bucket.label) else {
            return;
        };
        let x = bounds.origin.x + px(tick + geo.band_width / 2.0);
        for (series_index, series) in self.data.series.iter().enumerate() {
            let value = series.values.get(hover.index).copied().unwrap_or(0);
            if value == 0 {
                continue;
            }
            let Some(y) = geo.y_scale.tick(&(value as f64)) else {
                continue;
            };
            let color = self
                .colors
                .get(series_index)
                .copied()
                .unwrap_or_else(|| cx.theme().primary)
                .opacity(hover.progress);
            let y = bounds.origin.y + px(y);
            let outer = Bounds::new(point(x - px(4.5), y - px(4.5)), size(px(9.0), px(9.0)));
            window.paint_quad(
                fill(outer, cx.theme().background.opacity(hover.progress)).corner_radii(px(4.5)),
            );
            let inner = Bounds::new(point(x - px(3.0), y - px(3.0)), size(px(6.0), px(6.0)));
            window.paint_quad(fill(inner, color).corner_radii(px(3.0)));
        }
    }

    fn tooltip_content(
        &self,
        state: &TooltipState,
        cursor: Point<Pixels>,
        bounds: Bounds<Pixels>,
        cx: &App,
    ) -> Option<AnyElement> {
        let bucket = self.data.buckets.get(state.index)?;
        let lang = self.language;
        let mut segments = self
            .data
            .series
            .iter()
            .enumerate()
            .filter_map(|(index, series)| {
                let value = series.values.get(state.index).copied().unwrap_or(0);
                (value > 0).then(|| {
                    (
                        index,
                        series_label(lang, &series.key),
                        self.colors
                            .get(index)
                            .copied()
                            .unwrap_or_else(|| cx.theme().primary),
                        value,
                    )
                })
            })
            .collect::<Vec<_>>();
        segments.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| a.0.cmp(&b.0)));
        let show_breakdown = self.breakdown != TrendBreakdown::Total && !segments.is_empty();
        let total = bucket.total;
        let card_height = TOOLTIP_CARD_PADDING * 2.0
            + if show_breakdown {
                segments.len() as f32 * TOOLTIP_ROW_HEIGHT
                    + TOOLTIP_DIVIDER_HEIGHT
                    + TOOLTIP_ROW_HEIGHT
            } else {
                TOOLTIP_ROW_HEIGHT
            };
        let tooltip_height = TOOLTIP_PILL_HEIGHT + TOOLTIP_GAP + card_height;
        let max_x =
            (bounds.size.width.as_f32() - TOOLTIP_WIDTH - TOOLTIP_MARGIN).max(TOOLTIP_MARGIN);
        let preferred_x = if cursor.x.as_f32() + 14.0 + TOOLTIP_WIDTH
            <= bounds.size.width.as_f32() - TOOLTIP_MARGIN
        {
            cursor.x.as_f32() + 14.0
        } else {
            cursor.x.as_f32() - 14.0 - TOOLTIP_WIDTH
        };
        let x = preferred_x.clamp(TOOLTIP_MARGIN, max_x);
        let max_y =
            (bounds.size.height.as_f32() - tooltip_height - TOOLTIP_MARGIN).max(TOOLTIP_MARGIN);
        let preferred_y = cursor.y.as_f32() - tooltip_height / 2.0;
        let y = preferred_y.clamp(TOOLTIP_MARGIN, max_y);
        let dark: Hsla = rgb(TOOLTIP_DARK).into();
        let light: Hsla = rgb(TOOLTIP_LIGHT).into();
        let foreground = cx.theme().popover_foreground;
        let border = cx.theme().border;
        let shadow: Hsla = rgb(0x000000).into();
        let rows = if show_breakdown {
            segments
                .into_iter()
                .map(|(_, label, color, value)| {
                    div()
                        .h_flex()
                        .items_center()
                        .gap_2()
                        .h(px(TOOLTIP_ROW_HEIGHT))
                        .child(div().w(px(3.0)).h(px(14.0)).rounded(px(1.5)).bg(color))
                        .child(
                            div()
                                .flex_1()
                                .min_w(px(0.0))
                                .overflow_hidden()
                                .text_ellipsis()
                                .text_xs()
                                .text_color(foreground)
                                .child(label),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_xs()
                                .text_color(foreground)
                                .child(format_compact(value as f64)),
                        )
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let divider = show_breakdown.then(|| {
            div()
                .h(px(1.0))
                .mt(px(4.0))
                .mb(px(4.0))
                .bg(border.opacity(0.7))
        });
        let total_row = div()
            .h_flex()
            .items_center()
            .justify_between()
            .h(px(TOOLTIP_ROW_HEIGHT))
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(foreground)
                    .child(tr(lang, "usage.total")),
            )
            .child(
                div()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(foreground)
                    .child(format_compact(total as f64)),
            );
        let card = div()
            .w_full()
            .v_flex()
            .p(px(TOOLTIP_CARD_PADDING))
            .bg(cx.theme().popover)
            .text_color(foreground)
            .border_1()
            .border_color(border.opacity(0.8))
            .rounded(px(12.0))
            .shadow(vec![BoxShadow {
                color: shadow.opacity(0.18),
                offset: point(px(0.0), px(6.0)),
                blur_radius: px(16.0),
                spread_radius: px(0.0),
                inset: false,
            }])
            .children(rows)
            .children(divider)
            .child(total_row);
        let pill = div().h_flex().justify_start().child(
            div()
                .h_flex()
                .items_center()
                .h(px(TOOLTIP_PILL_HEIGHT))
                .px_2()
                .rounded(px(999.0))
                .bg(dark)
                .text_color(light)
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .child(bucket.label.clone()),
        );
        Some(
            div()
                .size_full()
                .absolute()
                .top_0()
                .left_0()
                .child(
                    div()
                        .absolute()
                        .left(px(x))
                        .top(px(y))
                        .w(px(TOOLTIP_WIDTH))
                        .v_flex()
                        .gap(px(TOOLTIP_GAP))
                        .font_features(FontFeatures(Arc::new(vec![("tnum".into(), 1)])))
                        .child(pill)
                        .child(card),
                )
                .into_any_element(),
        )
    }
}

impl Plot for StackedBarChart {
    fn prepaint(
        &mut self,
        bounds: Bounds<Pixels>,
        window: &mut Window,
        _cx: &mut App,
    ) -> Vec<AnyElement> {
        let (_, ticks) = nice_axis(self.data.max_value as f64, Y_TICK_COUNT);
        let widest_y = ticks
            .iter()
            .map(|tick| {
                measure_text_width(
                    &SharedString::from(format_compact(*tick)),
                    px(TEXT_SIZE),
                    window,
                )
            })
            .fold(0.0_f32, f32::max);
        self.y_gutter = (widest_y + 12.0).max(30.0);
        let plot_width = (bounds.size.width.as_f32() - self.y_gutter - 4.0).max(1.0);
        let widest_x = self
            .data
            .buckets
            .iter()
            .map(|bucket| {
                measure_text_width(
                    &SharedString::from(bucket.axis_label.clone()),
                    px(TEXT_SIZE),
                    window,
                )
            })
            .fold(0.0_f32, f32::max)
            .max(1.0);
        let max_labels = ((plot_width / (widest_x + 18.0)).floor() as usize).max(1);
        self.x_label_step = self.data.buckets.len().max(1).div_ceil(max_labels).max(1);
        vec![]
    }

    fn paint(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        if self.data.buckets.is_empty() {
            return;
        }
        let geo = self.geometry(bounds);
        let muted = cx.theme().muted_foreground;
        let grid_positions = geo
            .y_ticks
            .iter()
            .skip(1)
            .filter_map(|tick| geo.y_scale.tick(tick))
            .collect::<Vec<_>>();
        let plot_bounds = Bounds {
            origin: bounds.origin + point(px(geo.plot_left), px(0.0)),
            size: size(
                px((geo.plot_right - geo.plot_left).max(0.0)),
                bounds.size.height,
            ),
        };
        Grid::new()
            .y(grid_positions)
            .stroke(cx.theme().chart_grid.opacity(0.75))
            .dash_array(&[px(3.0), px(3.0)])
            .paint(&plot_bounds, window);
        Grid::new()
            .y([geo.plot_bottom])
            .stroke(cx.theme().border.opacity(0.7))
            .paint(&plot_bounds, window);
        self.paint_hover_band(bounds, &geo, window, cx);
        match self.kind {
            TrendChartKind::Bar => self.paint_bars(bounds, &geo, window, cx),
            TrendChartKind::Line => {
                self.paint_lines(bounds, &geo, window, cx);
                self.paint_hover_dots(bounds, &geo, window, cx);
            }
        }
        let y_labels = geo
            .y_ticks
            .iter()
            .filter_map(|tick| {
                geo.y_scale.tick(tick).map(|y| {
                    AxisText::new(format_compact(*tick), px(y), muted).align(TextAlign::Right)
                })
            })
            .collect::<Vec<_>>();
        PlotAxis::new()
            .y(px(self.y_gutter - 10.0))
            .y_label(y_labels)
            .paint(&bounds, window, cx);
        let x_labels = self
            .data
            .buckets
            .iter()
            .enumerate()
            .filter(|(index, _)| index % self.x_label_step == 0)
            .filter_map(|(_, bucket)| {
                let tick = geo.band_scale.tick(&bucket.label)?;
                let label_width = measure_text_width(
                    &SharedString::from(bucket.axis_label.clone()),
                    px(TEXT_SIZE),
                    window,
                );
                let half = label_width / 2.0;
                let min_center = half + 2.0;
                let max_center = (bounds.size.width.as_f32() - half - 2.0).max(min_center);
                let center = (tick + geo.band_width / 2.0).clamp(min_center, max_center);
                Some(
                    Text::new(
                        bucket.axis_label.clone(),
                        point(px(center), px(geo.plot_bottom + 7.0)),
                        muted,
                    )
                    .font_size(px(TEXT_SIZE))
                    .align(TextAlign::Center),
                )
            })
            .collect::<Vec<_>>();
        PlotLabel::new(x_labels).paint(&bounds, window, cx);
    }

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn hover(&mut self, hover: Option<&PlotHover>, window: &mut Window, cx: &mut App) {
        self.hover = hover.map(|hover| {
            let target = hover.state().cross_line.x;
            let center = hover.glide(("stacked-bar-chart", "band"), target, window, cx);
            ChartHover {
                index: hover.state().index,
                progress: hover.progress(),
                center: center.as_f32(),
            }
        });
    }

    fn tooltip_state(
        &self,
        position: Point<Pixels>,
        bounds: Bounds<Pixels>,
        _cx: &App,
    ) -> Option<TooltipState> {
        if self.data.buckets.is_empty() {
            return None;
        }
        let geo = self.geometry(bounds);
        let x = position.x.as_f32();
        let y = position.y.as_f32();
        if x < geo.plot_left || x > geo.plot_right || y < 0.0 || y > geo.plot_bottom {
            return None;
        }
        let index = geo.band_scale.nearest_index(x);
        let bucket = self.data.buckets.get(index)?;
        let tick = geo.band_scale.tick(&bucket.label)?;
        let center = tick + geo.band_width / 2.0;
        Some(TooltipState::new(
            index,
            point(px(center), position.y),
            Vec::new(),
        ))
    }

    fn tooltip(
        &self,
        state: &TooltipState,
        cursor: Point<Pixels>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        cx: &mut App,
    ) -> Option<AnyElement> {
        self.tooltip_content(state, cursor, bounds, cx)
    }
}

fn day_range(days: u64, today: NaiveDate) -> (Option<NaiveDate>, Option<NaiveDate>) {
    (
        today.checked_sub_days(Days::new(days.saturating_sub(1))),
        Some(today),
    )
}

impl Dashboard {
    pub(crate) fn new(
        registry: Arc<ProviderRegistry>,
        language: Language,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        gpui_kit::component::set_locale(if language == Language::Zh {
            "zh-CN"
        } else {
            "en"
        });
        let (from, until) = day_range(30, Local::now().date_naive());
        let filter = UsageFilter {
            from,
            until,
            ..Default::default()
        };
        let dataset = UsageDataset::default();
        let report = dataset.aggregate(&filter, UsageDimension::Tool);
        let calendars = [from, until].map(|date| {
            cx.new(|cx| {
                let mut calendar = CalendarState::new(window, cx);
                calendar.set_date(Date::Single(date.map(civil_date)), window, cx);
                calendar
            })
        });
        let subscriptions = calendars
            .iter()
            .map(|calendar| {
                cx.observe(calendar, |this, _, cx| {
                    if this.custom {
                        let from = this.calendars[0]
                            .read(cx)
                            .date()
                            .start()
                            .and_then(naive_date);
                        let until = this.calendars[1]
                            .read(cx)
                            .date()
                            .start()
                            .and_then(naive_date);
                        if (from, until) != (this.filter.from, this.filter.until) {
                            this.filter.from = from;
                            this.filter.until = until;
                            this.recompute(cx);
                        }
                    }
                })
            })
            .collect();
        Self {
            language,
            registry,
            cache: Some(UsageCache::default()),
            cache_path: UsageCache::default_path(),
            cache_loaded: false,
            has_snapshot: false,
            cache_save_failed: false,
            dataset,
            report,
            filter,
            dimension: UsageDimension::Tool,
            trend_kind: TrendChartKind::default(),
            trend_breakdown: TrendBreakdown::default(),
            loading: false,
            custom: false,
            custom_open: false,
            range_days: Some(30),
            calendars,
            visible_groups: 50,
            _subscriptions: subscriptions,
        }
    }

    pub(crate) fn set_language(&mut self, language: Language, cx: &mut Context<Self>) {
        if self.language != language {
            gpui_kit::component::set_locale(if language == Language::Zh {
                "zh-CN"
            } else {
                "en"
            });
            self.language = language;
            cx.notify();
        }
    }

    pub(crate) fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(mut cache) = self.cache.take() else {
            return;
        };
        self.loading = true;
        let load_cache = !self.cache_loaded;
        let cache_path = self.cache_path.clone();
        let registry = self.registry.clone();
        cx.spawn(async move |this, cx| {
            if load_cache {
                let path = cache_path.clone();
                let restored = cx
                    .background_executor()
                    .spawn(async move {
                        let cache = path.as_deref().and_then(UsageCache::load)?;
                        let dataset = cache.snapshot();
                        Some((cache, dataset))
                    })
                    .await;
                let snapshot = restored.map(|(restored, dataset)| {
                    cache = restored;
                    dataset
                });
                if this
                    .update(cx, |this, cx| {
                        this.cache_loaded = true;
                        if let Some(dataset) = snapshot {
                            this.dataset = dataset;
                            this.has_snapshot = true;
                            this.recompute(cx);
                        }
                        cx.notify();
                    })
                    .is_err()
                {
                    return;
                }
            }
            let task = cx.background_executor().spawn(async move {
                let dataset = cache.refresh(&registry);
                let save_failed = cache_path
                    .as_deref()
                    .is_none_or(|path| cache.save(path).is_err());
                (cache, dataset, save_failed)
            });
            let (cache, dataset, save_failed) = task.await;
            let _ = this.update(cx, |this, cx| {
                this.cache = Some(cache);
                this.dataset = dataset;
                this.loading = false;
                this.has_snapshot = true;
                this.cache_save_failed = save_failed;
                if !this.custom
                    && let Some(days) = this.range_days
                {
                    (this.filter.from, this.filter.until) =
                        day_range(days, Local::now().date_naive());
                }
                this.recompute(cx);
            });
        })
        .detach();
        cx.notify();
    }

    fn refresh_label(&self) -> &'static str {
        if !self.loading {
            "dashboard.refresh"
        } else if !self.cache_loaded {
            "dashboard.readingCache"
        } else if self.has_snapshot {
            "dashboard.updating"
        } else {
            "dashboard.loading"
        }
    }

    fn recompute(&mut self, cx: &mut Context<Self>) {
        self.report = self.dataset.aggregate(&self.filter, self.dimension);
        self.visible_groups = 50;
        cx.notify();
    }

    fn choose_range(&mut self, days: Option<u64>, cx: &mut Context<Self>) {
        self.custom = false;
        self.custom_open = false;
        self.range_days = days;
        (self.filter.from, self.filter.until) = days
            .map(|days| day_range(days, Local::now().date_naive()))
            .unwrap_or((None, None));
        self.recompute(cx);
    }

    fn has_active_filters(&self) -> bool {
        self.active_filter_count() > 0
    }

    fn active_filter_count(&self) -> usize {
        [
            self.filter.app_type.is_some(),
            self.filter.project.is_some(),
            self.filter.model.is_some(),
        ]
        .into_iter()
        .filter(|active| *active)
        .count()
    }

    fn clear_filters(&mut self, cx: &mut Context<Self>) {
        self.filter.app_type = None;
        self.filter.project = None;
        self.filter.model = None;
        self.recompute(cx);
    }

    fn clear_filter_dimension(&mut self, dimension: UsageDimension, cx: &mut Context<Self>) {
        match dimension {
            UsageDimension::Tool => self.filter.app_type = None,
            UsageDimension::Project => self.filter.project = None,
            UsageDimension::Model => self.filter.model = None,
            UsageDimension::Session | UsageDimension::Kind => return,
        }
        self.recompute(cx);
    }

    fn toggle_tool_filter(&mut self, app: AppType, cx: &mut Context<Self>) {
        if self.filter.app_type == Some(app) {
            self.filter.app_type = None;
        } else {
            self.filter.app_type = Some(app);
        }
        self.recompute(cx);
    }

    fn toggle_project_filter(&mut self, project: &str, cx: &mut Context<Self>) {
        if self.filter.project.as_deref() == Some(project) {
            self.filter.project = None;
        } else {
            self.filter.project = Some(project.to_owned());
        }
        self.recompute(cx);
    }

    fn toggle_model_filter(&mut self, model: &str, cx: &mut Context<Self>) {
        if self.filter.model.as_deref() == Some(model) {
            self.filter.model = None;
        } else {
            self.filter.model = Some(model.to_owned());
        }
        self.recompute(cx);
    }

    fn filter_value_label(&self, value: &str) -> String {
        if value.is_empty() {
            tr(self.language, "dashboard.unknown").to_owned()
        } else {
            value.to_owned()
        }
    }

    fn filter_dimension_text(&self, dimension: UsageDimension) -> Option<String> {
        let lang = self.language;
        match dimension {
            UsageDimension::Tool => self.filter.app_type.map(|app| {
                format!(
                    "{} · {}",
                    tr(lang, "dashboard.filterTool"),
                    app.display_name()
                )
            }),
            UsageDimension::Project => self.filter.project.as_deref().map(|project| {
                format!(
                    "{} · {}",
                    tr(lang, "dashboard.filterProject"),
                    self.filter_value_label(project)
                )
            }),
            UsageDimension::Model => self.filter.model.as_deref().map(|model| {
                format!(
                    "{} · {}",
                    tr(lang, "dashboard.filterModel"),
                    self.filter_value_label(model)
                )
            }),
            UsageDimension::Session | UsageDimension::Kind => None,
        }
    }

    fn active_scope_summary(&self) -> String {
        [
            UsageDimension::Tool,
            UsageDimension::Project,
            UsageDimension::Model,
        ]
        .into_iter()
        .filter_map(|dimension| self.filter_dimension_text(dimension))
        .collect::<Vec<_>>()
        .join(" / ")
    }

    fn metric(&self, label: &'static str, value: String, cx: &App) -> impl IntoElement {
        div()
            .v_flex()
            .gap_2()
            .min_w(px(150.))
            .flex_1()
            .child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(tr(self.language, label)),
            )
            .child(
                div()
                    .text_size(px(24.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(value),
            )
    }

    fn legend(
        &self,
        data: &ChartData,
        colors: &[Hsla],
        language: Language,
        cx: &App,
    ) -> AnyElement {
        let items = data
            .series
            .iter()
            .enumerate()
            .filter(|(_, series)| series.total > 0)
            .map(|(index, series)| {
                let color = colors
                    .get(index)
                    .copied()
                    .unwrap_or_else(|| cx.theme().primary);
                let label = series_label(language, &series.key);
                div()
                    .h_flex()
                    .items_center()
                    .gap_1p5()
                    .child(div().size(px(8.0)).rounded(px(2.5)).bg(color))
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(label),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(cx.theme().foreground)
                            .child(format_compact(series.total as f64)),
                    )
            })
            .collect::<Vec<_>>();
        div()
            .h_flex()
            .flex_wrap()
            .gap_2()
            .pt_1()
            .children(items)
            .into_any_element()
    }

    fn trend(&self, cx: &App) -> AnyElement {
        let lang = self.language;
        let data = build_chart_series(
            &self.report.daily_breakdown,
            self.filter.from,
            self.filter.until,
            self.trend_breakdown,
            self.trend_kind,
        );
        if data.buckets.is_empty() || self.report.totals.total_records == 0 {
            return div()
                .h(px(150.))
                .flex()
                .items_center()
                .justify_center()
                .text_color(cx.theme().muted_foreground)
                .child(tr(lang, "dashboard.noUsage"))
                .into_any_element();
        }
        if self.trend_kind == TrendChartKind::Line && self.trend_breakdown == TrendBreakdown::Total
        {
            let values = data
                .series
                .first()
                .map(|series| series.values.clone())
                .unwrap_or_default();
            let line_data = data
                .buckets
                .iter()
                .zip(values)
                .map(|(bucket, value)| (bucket.label.clone(), value))
                .collect::<Vec<_>>();
            let tick_margin = line_data.len().div_ceil(6).max(1);
            return div()
                .h(px(TREND_CHART_HEIGHT))
                .w_full()
                .child(UsageTrend {
                    chart: LineChart::new(line_data.clone())
                        .id("dashboard-trend-chart")
                        .x(|item| item.0.clone())
                        .y(|item| item.1 as f64)
                        .stroke(cx.theme().primary)
                        .linear()
                        .dot()
                        .tick_margin(tick_margin),
                    data: line_data,
                    language: lang,
                })
                .into_any_element();
        }
        let colors = data
            .series
            .iter()
            .enumerate()
            .map(|(index, series)| series_color(index, &series.key, cx))
            .collect::<Vec<_>>();
        let legend = (self.trend_breakdown != TrendBreakdown::Total)
            .then(|| self.legend(&data, &colors, lang, cx));
        let chart = StackedBarChart::new(data, self.trend_kind, self.trend_breakdown, colors, lang);
        div()
            .v_flex()
            .gap_2()
            .w_full()
            .child(div().h(px(TREND_CHART_HEIGHT)).w_full().child(chart))
            .children(legend)
            .into_any_element()
    }
}

impl Render for Dashboard {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let lang = self.language;
        let totals = &self.report.totals;
        let invalid_range = matches!((self.filter.from, self.filter.until), (Some(from), Some(until)) if from > until);
        let incomplete = totals.incomplete()
            || self.dataset.failed_sessions > 0
            || self.dataset.failed_providers > 0;
        let header = div()
            .h_flex()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .v_flex()
                    .gap_1()
                    .child(
                        div()
                            .text_xl()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(tr(lang, "dashboard.title")),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(tr(lang, "dashboard.basis")),
                    ),
            )
            .child(
                div()
                    .h_flex()
                    .gap_2()
                    .child(
                        Button::new("dashboard-refresh")
                            .outline()
                            .small()
                            .label(tr(lang, self.refresh_label()))
                            .disabled(self.loading)
                            .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                    )
                    .child(
                        Button::new("dashboard-close")
                            .ghost()
                            .small()
                            .label(tr(lang, "dashboard.back"))
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DashboardEvent::Close))),
                    ),
            );
        let periods = div()
            .h_flex()
            .flex_wrap()
            .gap_2()
            .children(
                [
                    (Some(1), "timeRange.today"),
                    (Some(7), "dashboard.week"),
                    (Some(30), "timeRange.last30Days"),
                    (None, "dashboard.allTime"),
                ]
                .into_iter()
                .enumerate()
                .map(|(index, (days, key))| {
                    Button::new(("dashboard-period", index))
                        .debug_selector(move || format!("dashboard-period-{index}").into())
                        .small()
                        .ghost()
                        .selected(!self.custom && self.range_days == days)
                        .label(tr(lang, key))
                        .on_click(cx.listener(move |this, _, _, cx| this.choose_range(days, cx)))
                }),
            )
            .child(
                Button::new("dashboard-custom")
                    .debug_selector(|| "dashboard-custom".into())
                    .small()
                    .ghost()
                    .label(tr(lang, "timeRange.custom"))
                    .selected(self.custom)
                    .on_click(cx.listener(|this, _, window, cx| {
                        if !this.custom {
                            this.custom = true;
                            for (calendar, date) in this
                                .calendars
                                .iter()
                                .zip([this.filter.from, this.filter.until])
                            {
                                calendar.update(cx, |state, cx| {
                                    state.set_date(Date::Single(date.map(civil_date)), window, cx)
                                });
                            }
                        }
                        this.custom_open = !this.custom_open;
                        cx.notify();
                    })),
            );
        let active_filter_count = self.active_filter_count();
        let metrics = div()
            .h_flex()
            .flex_wrap()
            .gap_4()
            .pt_4()
            .pb_4()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(self.metric(
                "usage.total",
                number(totals.total_tokens, totals.total_records),
                cx,
            ))
            .child(self.metric(
                "usage.input",
                number(totals.input_tokens, totals.input_records),
                cx,
            ))
            .child(self.metric(
                "usage.output",
                number(totals.output_tokens, totals.output_records),
                cx,
            ))
            .child(self.metric(
                "usage.cached",
                number(totals.cache_read_tokens, totals.cache_records),
                cx,
            ))
            .child(
                self.metric(
                    "usage.hitRate",
                    totals
                        .cache_hit_rate()
                        .map(|rate| format!("{rate:.1}%"))
                        .unwrap_or_else(|| "···".into()),
                    cx,
                ),
            );
        let dimensions = [
            (UsageDimension::Tool, "dashboard.byTool"),
            (UsageDimension::Project, "dashboard.byProject"),
            (UsageDimension::Model, "dashboard.byModel"),
            (UsageDimension::Session, "dashboard.sessions"),
            (UsageDimension::Kind, "dashboard.agents"),
        ];
        let tabs = div()
            .v_flex()
            .gap_1()
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(tr(lang, "dashboard.groupBy")),
            )
            .child(
                div().h_flex().flex_wrap().gap_2().children(
                    dimensions
                        .into_iter()
                        .enumerate()
                        .map(|(index, (dimension, key))| {
                            Button::new(("dashboard-dimension", index))
                                .debug_selector(move || {
                                    format!("dashboard-dimension-{index}").into()
                                })
                                .small()
                                .ghost()
                                .selected(self.dimension == dimension)
                                .label(tr(lang, key))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.dimension = dimension;
                                    this.recompute(cx);
                                }))
                        }),
                ),
            );
        let inline_filters = self.has_active_filters().then(|| {
            let chips = [
                UsageDimension::Tool,
                UsageDimension::Project,
                UsageDimension::Model,
            ]
            .into_iter()
            .filter_map(|dimension| {
                let text = self.filter_dimension_text(dimension)?;
                let selector = match dimension {
                    UsageDimension::Tool => "dashboard-chip-tool",
                    UsageDimension::Project => "dashboard-chip-project",
                    _ => "dashboard-chip-model",
                };
                Some(
                    div()
                        .id(selector)
                        .debug_selector(move || selector.into())
                        .cursor_pointer()
                        .px_2()
                        .py_1()
                        .rounded_full()
                        .border_1()
                        .border_color(cx.theme().primary.opacity(0.3))
                        .bg(cx.theme().primary.opacity(0.10))
                        .text_xs()
                        .text_color(cx.theme().primary)
                        .hover(|style| style.bg(cx.theme().primary.opacity(0.20)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.clear_filter_dimension(dimension, cx);
                        }))
                        .child(format!("{text} ×")),
                )
            });
            div()
                .h_flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .w_full()
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(tr(lang, "dashboard.activeFilters")),
                )
                .children(chips)
                .child(
                    Button::new("dashboard-clear-inline")
                        .debug_selector(|| "dashboard-clear-inline".into())
                        .small()
                        .ghost()
                        .label(format!(
                            "{} ({})",
                            tr(lang, "dashboard.clear"),
                            active_filter_count
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.clear_filters(cx))),
                )
        });
        let table_header = div()
            .h_flex()
            .gap_4()
            .pl_2()
            .py_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .child(div().flex_1().child(tr(lang, "dashboard.group")))
            .children(
                [
                    "usage.input",
                    "usage.output",
                    "usage.total",
                    "usage.hitRate",
                ]
                .map(|key| div().w(px(120.)).text_right().child(tr(lang, key))),
            );
        let rows = self
            .report
            .groups
            .iter()
            .take(self.visible_groups)
            .enumerate()
            .map(|(index, group)| {
                let label = if group.label.is_empty() {
                    tr(lang, "dashboard.unknown").to_owned()
                } else if self.dimension == UsageDimension::Kind {
                    tr(
                        lang,
                        if group.key == "main" {
                            "dashboard.main"
                        } else {
                            "dashboard.subagent"
                        },
                    )
                    .to_owned()
                } else {
                    group.label.clone()
                };
                let app_type = group.app_type;
                let session_id = group.session_id.clone();
                let key = group.key.clone();
                let dimension = self.dimension;
                let selected = match dimension {
                    UsageDimension::Tool => self
                        .filter
                        .app_type
                        .is_some_and(|app| app.as_str() == group.key),
                    UsageDimension::Project => {
                        self.filter.project.as_deref() == Some(group.key.as_str())
                    }
                    UsageDimension::Model => {
                        self.filter.model.as_deref() == Some(group.key.as_str())
                    }
                    UsageDimension::Session | UsageDimension::Kind => false,
                };
                let interactive = dimension != UsageDimension::Kind;
                let label = if selected {
                    format!("✓ {label}")
                } else {
                    label
                };
                let values: &UsageTotals = &group.totals;
                let share = values.total_tokens as f64 / totals.total_tokens.max(1) as f64;
                let percent_label = if values.total_records > 0 && totals.total_tokens > 0 {
                    format!("{:.1}%", share * 100.)
                } else {
                    "···".into()
                };
                div()
                    .id(("dashboard-row", index))
                    .debug_selector(move || format!("dashboard-row-{index}").into())
                    .relative()
                    .h_flex()
                    .gap_4()
                    .pl_2()
                    .py_2()
                    .border_b_1()
                    .border_color(cx.theme().border.opacity(0.5))
                    .when(selected, |view| {
                        view.bg(cx.theme().primary.opacity(0.10)).child(
                            div()
                                .absolute()
                                .left_0()
                                .top_0()
                                .bottom_0()
                                .w(px(2.))
                                .bg(cx.theme().primary),
                        )
                    })
                    .when(interactive && !selected, |view| {
                        view.hover(|style| style.bg(cx.theme().muted.opacity(0.35)))
                    })
                    .when(interactive, |view| {
                        view.cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| match dimension {
                                UsageDimension::Session => {
                                    if let (Some(app), Some(id)) = (app_type, session_id.clone()) {
                                        cx.emit(DashboardEvent::OpenSession(app, id));
                                    }
                                }
                                UsageDimension::Tool => {
                                    if let Ok(app) = key.parse() {
                                        this.toggle_tool_filter(app, cx);
                                    }
                                }
                                UsageDimension::Project => this.toggle_project_filter(&key, cx),
                                UsageDimension::Model => this.toggle_model_filter(&key, cx),
                                UsageDimension::Kind => {}
                            }))
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(240.))
                            .h_flex()
                            .w_full()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .w(px(140.))
                                    .flex_none()
                                    .h_flex()
                                    .items_center()
                                    .overflow_hidden()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .max_w(px(140.))
                                            .overflow_hidden()
                                            .text_ellipsis()
                                            .when(selected, |view| {
                                                view.text_color(cx.theme().primary)
                                                    .font_weight(FontWeight::SEMIBOLD)
                                            })
                                            .child(label),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(48.))
                                    .h(px(8.))
                                    .overflow_hidden()
                                    .rounded_full()
                                    .bg(cx.theme().muted)
                                    .child(
                                        div()
                                            .h_full()
                                            .w(relative(share as f32))
                                            .rounded_full()
                                            .bg(cx.theme().primary.opacity(0.6)),
                                    ),
                            )
                            .child(
                                div()
                                    .w(px(44.))
                                    .flex_none()
                                    .text_right()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(percent_label),
                            ),
                    )
                    .children(
                        [
                            number(values.input_tokens, values.input_records),
                            number(values.output_tokens, values.output_records),
                            number(values.total_tokens, values.total_records),
                            values
                                .cache_hit_rate()
                                .map(|rate| format!("{rate:.1}%"))
                                .unwrap_or_else(|| "···".into()),
                        ]
                        .map(|value| {
                            div()
                                .w(px(120.))
                                .flex_none()
                                .text_right()
                                .text_sm()
                                .child(value)
                        }),
                    )
            })
            .collect::<Vec<_>>();
        let trend_hint = if self.has_active_filters() {
            format!(
                "{} · {}: {}",
                tr(lang, "dashboard.trendHint"),
                tr(lang, "dashboard.activeFilters"),
                self.active_scope_summary()
            )
        } else {
            tr(lang, "dashboard.trendHint").to_owned()
        };
        let fixed = div()
            .id("dashboard-chrome")
            .flex_none()
            .w_full()
            .max_h(relative(0.55))
            .overflow_y_scroll()
            .v_flex()
            .gap_3()
            .p_4()
            .pb_3()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(header)
            .child(periods)
            .when(self.custom_open, |view| {
                view.child(div().h_flex().flex_wrap().gap_4().children(
                    self.calendars.iter().enumerate().map(|(i, calendar)| {
                        div()
                            .v_flex()
                            .gap_2()
                            .child(tr(
                                lang,
                                if i == 0 {
                                    "timeRange.from"
                                } else {
                                    "timeRange.until"
                                },
                            ))
                            .child(Calendar::new(calendar).small())
                    }),
                ))
            })
            .when(invalid_range, |view| {
                view.child(
                    div()
                        .text_color(cx.theme().danger)
                        .child(tr(lang, "timeRange.invalidOrder")),
                )
            });
        let body = div()
            .w_full()
            .flex_none()
            .font_features(FontFeatures(Arc::new(vec![("tnum".into(), 1)])))
            .v_flex()
            .gap_4()
            .px_4()
            .pb_4()
            .child(metrics)
            .when(self.has_snapshot && self.loading, |view| {
                view.child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(tr(lang, "dashboard.cachedSnapshot")),
                )
            })
            .when(self.cache_save_failed, |view| {
                view.child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(tr(lang, "dashboard.cacheSaveFailed")),
                )
            })
            .when(incomplete, |view| {
                view.child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(format!(
                            "{} · {}/{} · {} {} / {} {}",
                            tr(lang, "dashboard.incomplete"),
                            totals.usage_records,
                            totals.records,
                            self.dataset.failed_sessions,
                            tr(lang, "dashboard.failedSessions"),
                            self.dataset.failed_providers,
                            tr(lang, "dashboard.failedProviders")
                        )),
                )
            })
            .when(self.report.unknown_date_records > 0, |view| {
                view.child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(format!(
                            "{}: {}",
                            tr(lang, "dashboard.unknownDates"),
                            self.report.unknown_date_records
                        )),
                )
            })
            .child(
                div()
                    .h_flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .v_flex()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(tr(lang, "dashboard.trend")),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(trend_hint),
                            ),
                    )
                    .child(
                        div()
                            .h_flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .h_flex()
                                    .items_center()
                                    .gap(px(2.0))
                                    .p(px(2.0))
                                    .rounded(px(9.0))
                                    .bg(cx.theme().muted.opacity(0.55))
                                    .child(
                                        Button::new("dashboard-chart-bar-button")
                                            .debug_selector(|| "dashboard-chart-bar".into())
                                            .ghost()
                                            .small()
                                            .selected(self.trend_kind == TrendChartKind::Bar)
                                            .label(tr(lang, "dashboard.chartBar"))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if this.trend_kind != TrendChartKind::Bar {
                                                    this.trend_kind = TrendChartKind::Bar;
                                                    cx.notify();
                                                }
                                            })),
                                    )
                                    .child(
                                        Button::new("dashboard-chart-line-button")
                                            .debug_selector(|| "dashboard-chart-line".into())
                                            .ghost()
                                            .small()
                                            .selected(self.trend_kind == TrendChartKind::Line)
                                            .label(tr(lang, "dashboard.chartLine"))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if this.trend_kind != TrendChartKind::Line {
                                                    this.trend_kind = TrendChartKind::Line;
                                                    cx.notify();
                                                }
                                            })),
                                    ),
                            )
                            .child(
                                div()
                                    .h_flex()
                                    .items_center()
                                    .gap(px(2.0))
                                    .p(px(2.0))
                                    .rounded(px(9.0))
                                    .bg(cx.theme().muted.opacity(0.55))
                                    .child(
                                        Button::new("dashboard-breakdown-total-button")
                                            .debug_selector(|| "dashboard-breakdown-total".into())
                                            .ghost()
                                            .small()
                                            .selected(self.trend_breakdown == TrendBreakdown::Total)
                                            .label(tr(lang, "dashboard.breakdownTotal"))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if this.trend_breakdown != TrendBreakdown::Total {
                                                    this.trend_breakdown = TrendBreakdown::Total;
                                                    cx.notify();
                                                }
                                            })),
                                    )
                                    .child(
                                        Button::new("dashboard-breakdown-model-button")
                                            .debug_selector(|| "dashboard-breakdown-model".into())
                                            .ghost()
                                            .small()
                                            .selected(self.trend_breakdown == TrendBreakdown::Model)
                                            .label(tr(lang, "dashboard.breakdownModel"))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if this.trend_breakdown != TrendBreakdown::Model {
                                                    this.trend_breakdown = TrendBreakdown::Model;
                                                    cx.notify();
                                                }
                                            })),
                                    )
                                    .child(
                                        Button::new("dashboard-breakdown-cache-button")
                                            .debug_selector(|| "dashboard-breakdown-cache".into())
                                            .ghost()
                                            .small()
                                            .selected(self.trend_breakdown == TrendBreakdown::Cache)
                                            .label(tr(lang, "dashboard.breakdownCache"))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                if this.trend_breakdown != TrendBreakdown::Cache {
                                                    this.trend_breakdown = TrendBreakdown::Cache;
                                                    cx.notify();
                                                }
                                            })),
                                    ),
                            ),
                    ),
            )
            .child(self.trend(cx))
            .child(tabs)
            .children(inline_filters)
            .when(self.report.groups.is_empty() && !self.loading, |view| {
                view.child(
                    div()
                        .h_flex()
                        .flex_wrap()
                        .items_center()
                        .gap_3()
                        .py_4()
                        .text_color(cx.theme().muted_foreground)
                        .child(tr(lang, "dashboard.empty"))
                        .when(active_filter_count > 0, |view| {
                            view.child(
                                Button::new("dashboard-clear-empty")
                                    .debug_selector(|| "dashboard-clear-empty".into())
                                    .small()
                                    .ghost()
                                    .label(format!(
                                        "{} ({})",
                                        tr(lang, "dashboard.clear"),
                                        active_filter_count
                                    ))
                                    .on_click(cx.listener(|this, _, _, cx| this.clear_filters(cx))),
                            )
                        }),
                )
            })
            .child(
                div().id("dashboard-table").overflow_x_scroll().child(
                    div()
                        .v_flex()
                        .min_w(px(760.))
                        .child(table_header)
                        .children(rows),
                ),
            )
            .when(self.report.groups.len() > self.visible_groups, |view| {
                view.child(
                    Button::new("dashboard-more")
                        .ghost()
                        .label(tr(lang, "dashboard.more"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.visible_groups += 50;
                            cx.notify();
                        })),
                )
            });
        let scroll = div()
            .id("dashboard-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .child(body);
        div()
            .id("usage-dashboard")
            .debug_selector(|| "usage-dashboard".into())
            .size_full()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .v_flex()
            .overflow_hidden()
            .child(fixed)
            .child(scroll)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CacheMetric, Dashboard, DashboardEvent, SeriesKey, TrendBreakdown, TrendChartKind,
        build_chart_series, day_range, format_compact, number, series_label,
    };
    use chrono::{Days, Local, NaiveDate};
    use gpui_kit::{TestAppContext, VisualTestContext, px, size};
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use yes_core::usage::UsageDailyBreakdown;
    use yes_core::{AppType, Language, ProviderRegistry, usage::UsageDimension};
    use yes_core::{
        model::{SessionKind, TokenUsage},
        usage::UsageRecord,
    };

    #[test]
    fn date_presets_and_unknown_numbers_are_explicit() {
        let today = NaiveDate::from_ymd_opt(2026, 1, 3).unwrap();
        assert_eq!(day_range(1, today), (Some(today), Some(today)));
        assert_eq!(day_range(7, today).0, NaiveDate::from_ymd_opt(2025, 12, 28));
        assert_eq!(number(0, 0), "···");
        assert_eq!(number(0, 1), "0");
        assert_eq!(number(1234567, 1), "1,234,567");
        assert_eq!(number(325078092, 1), "325,078,092");
        assert_eq!(number(9_007_199_254_740_993, 1), "9,007,199,254,740,993");
    }

    #[test]
    fn compact_formatting_covers_chart_ticks() {
        assert_eq!(format_compact(0.0), "0");
        assert_eq!(format_compact(999.0), "999");
        assert_eq!(format_compact(1_000.0), "1K");
        assert_eq!(format_compact(12_300.0), "12.3K");
        assert_eq!(format_compact(80_000.0), "80K");
        assert_eq!(format_compact(125_000.0), "125K");
        assert_eq!(format_compact(1_200_000.0), "1.2M");
        assert_eq!(format_compact(3_400_000_000.0), "3.4B");
    }

    #[test]
    fn chart_buckets_respect_bar_and_line_stride_caps() {
        let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let end = start.checked_add_days(Days::new(179)).unwrap();
        let mut daily = BTreeMap::new();
        let mut day = start;
        let mut index = 0u64;
        while day <= end {
            let mut breakdown = UsageDailyBreakdown::default();
            breakdown
                .by_model
                .insert("model-a".into(), (index + 1) * 10);
            daily.insert(day, breakdown);
            day = day.succ_opt().unwrap();
            index += 1;
        }
        let bar = build_chart_series(
            &daily,
            Some(start),
            Some(end),
            TrendBreakdown::Total,
            TrendChartKind::Bar,
        );
        assert_eq!(bar.buckets.len(), 90);
        assert_eq!(bar.buckets[0].label, "2026-01-01 / 2026-01-02");
        assert_eq!(bar.buckets[0].total, 30);
        assert_eq!(bar.series.len(), 1);
        assert_eq!(bar.series[0].values.len(), 90);
        assert_eq!(bar.series[0].total, 162_900);
        let line = build_chart_series(
            &daily,
            Some(start),
            Some(end),
            TrendBreakdown::Total,
            TrendChartKind::Line,
        );
        assert_eq!(line.buckets.len(), 180);
        assert_eq!(line.buckets[0].label, "2026-01-01");
        assert_eq!(line.buckets[179].label, "2026-06-29");
        assert_eq!(line.series[0].total, bar.series[0].total);
        assert_eq!(line.max_value, 1_800);
    }

    #[test]
    fn model_breakdown_keeps_top_nine_and_folds_the_rest_into_others() {
        let day = NaiveDate::from_ymd_opt(2026, 3, 1).unwrap();
        let mut breakdown = UsageDailyBreakdown::default();
        breakdown.by_model.insert(String::new(), 5_000);
        for rank in 1..=12u64 {
            breakdown
                .by_model
                .insert(format!("model-{rank:02}"), rank * 100);
        }
        let mut daily = BTreeMap::new();
        daily.insert(day, breakdown);
        let data = build_chart_series(
            &daily,
            Some(day),
            Some(day),
            TrendBreakdown::Model,
            TrendChartKind::Bar,
        );
        assert_eq!(data.series.len(), 10);
        assert!(matches!(
            &data.series[0].key,
            SeriesKey::Model(name) if name.is_empty()
        ));
        assert_eq!(series_label(Language::En, &data.series[0].key), "Unknown");
        assert_eq!(series_label(Language::Zh, &data.series[0].key), "未知");
        assert!(matches!(
            &data.series[1].key,
            SeriesKey::Model(name) if name == "model-12"
        ));
        assert_eq!(data.series[9].key, SeriesKey::Others);
        assert_eq!(data.series[9].total, 1_000);
        assert_eq!(data.series[9].values, vec![1_000]);
        assert_eq!(data.buckets[0].total, 12_800);
        assert_eq!(
            data.series.iter().map(|series| series.total).sum::<u64>(),
            data.buckets[0].total
        );
        assert_eq!(series_label(Language::En, &data.series[9].key), "Others");
    }

    #[test]
    fn cache_breakdown_tracks_split_series_and_hides_empty_unknown_cache() {
        let first = NaiveDate::from_ymd_opt(2026, 4, 1).unwrap();
        let second = first.succ_opt().unwrap();
        let mut daily = BTreeMap::new();
        let mut one = UsageDailyBreakdown::default();
        one.cache_read_tokens = 120;
        one.uncached_input_tokens = 80;
        one.output_tokens = 50;
        daily.insert(first, one);
        let without_unknown = build_chart_series(
            &daily,
            Some(first),
            Some(second),
            TrendBreakdown::Cache,
            TrendChartKind::Bar,
        );
        assert_eq!(without_unknown.buckets.len(), 2);
        assert_eq!(without_unknown.series.len(), 3);
        assert_eq!(
            without_unknown
                .series
                .iter()
                .map(|series| series.key.clone())
                .collect::<Vec<_>>(),
            vec![
                SeriesKey::Cache(CacheMetric::Cached),
                SeriesKey::Cache(CacheMetric::UncachedInput),
                SeriesKey::Cache(CacheMetric::Output),
            ]
        );
        assert_eq!(without_unknown.series[0].values, vec![120, 0]);
        assert_eq!(without_unknown.series[1].values, vec![80, 0]);
        assert_eq!(without_unknown.series[2].values, vec![50, 0]);
        assert_eq!(without_unknown.buckets[0].total, 250);
        assert_eq!(without_unknown.buckets[1].total, 0);
        let mut two = UsageDailyBreakdown::default();
        two.unknown_cache_input_tokens = 300;
        two.output_tokens = 25;
        daily.insert(second, two);
        let with_unknown = build_chart_series(
            &daily,
            Some(first),
            Some(second),
            TrendBreakdown::Cache,
            TrendChartKind::Bar,
        );
        assert_eq!(with_unknown.series.len(), 4);
        assert_eq!(
            with_unknown.series[3].key,
            SeriesKey::Cache(CacheMetric::UnknownCache)
        );
        assert_eq!(with_unknown.series[3].values, vec![0, 300]);
        assert_eq!(with_unknown.buckets[1].total, 325);
        assert_eq!(with_unknown.max_value, 325);
        assert_eq!(
            series_label(Language::En, &SeriesKey::Cache(CacheMetric::UnknownCache)),
            "Input (cache unknown)"
        );
    }

    #[gpui_kit::test]
    fn restart_restores_usage_before_refresh_and_write_failure_keeps_results(
        cx: &mut TestAppContext,
    ) {
        use std::{
            cell::Cell,
            rc::Rc,
            sync::atomic::{AtomicUsize, Ordering},
            time::{SystemTime, UNIX_EPOCH},
        };
        use yes_core::{
            MessageType, Session, SessionDetail, SessionMessage, SessionProvider, usage::UsageCache,
        };
        struct Provider {
            app: AppType,
            detail: SessionDetail,
            reads: Arc<AtomicUsize>,
        }
        impl SessionProvider for Provider {
            fn app_type(&self) -> AppType {
                self.app
            }
            fn is_available(&self) -> bool {
                self.app == AppType::Codex
            }
            fn sessions(&self) -> anyhow::Result<Vec<Session>> {
                Ok(vec![self.detail.session.clone()])
            }
            fn session_detail(&self, _: &str) -> anyhow::Result<Option<SessionDetail>> {
                self.reads.fetch_add(1, Ordering::SeqCst);
                Ok(Some(self.detail.clone()))
            }
        }
        let root = std::env::temp_dir().join(format!(
            "yes-dashboard-cache-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("session.jsonl");
        std::fs::write(&source, "source").unwrap();
        let mut message =
            SessionMessage::text(MessageType::Assistant, Local::now().to_rfc3339(), "reply");
        message.usage = Some(TokenUsage {
            input_tokens: Some(100),
            output_tokens: Some(20),
            total_tokens: Some(120),
            cache_read_tokens: Some(50),
        });
        let detail = SessionDetail {
            subtree_usage: None,
            session: Session {
                id: "cached-session".into(),
                app_type: AppType::Codex,
                file_name: "session.jsonl".into(),
                file_path: source,
                created_at: 0,
                updated_at: 0,
                message_count: 1,
                first_message: "Cached session".into(),
                last_message: String::new(),
                directory: None,
                uuid: None,
                kind: SessionKind::Main,
                parent_session_id: None,
                agent_type: None,
                archived: false,
                is_worktree: false,
            },
            messages: vec![message],
        };
        let reads = Arc::new(AtomicUsize::new(0));
        let mut registry = ProviderRegistry::default();
        for app in AppType::ALL {
            registry.register(Arc::new(Provider {
                app,
                detail: detail.clone(),
                reads: reads.clone(),
            }));
        }
        let mut cache = UsageCache::default();
        cache.refresh(&registry);
        let path = root.join("usage.json");
        cache.save(&path).unwrap();
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(1000.), px(900.)), |window, cx| {
            Dashboard::new(Arc::new(registry), Language::En, window, cx)
        });
        let dashboard = window.root(cx).unwrap();
        let saw_cached = Rc::new(Cell::new(false));
        let observed = saw_cached.clone();
        let _subscription = cx.update(|cx| {
            cx.observe(&dashboard, move |dashboard, cx| {
                let dashboard = dashboard.read(cx);
                if dashboard.loading
                    && dashboard.has_snapshot
                    && dashboard.report.totals.total_tokens == 120
                {
                    assert_eq!(dashboard.refresh_label(), "dashboard.updating");
                    observed.set(true);
                }
            })
        });
        dashboard.update(cx, |dashboard, cx| {
            dashboard.cache_path = Some(path);
            dashboard.refresh(cx);
            assert_eq!(dashboard.refresh_label(), "dashboard.readingCache");
        });
        cx.run_until_parked();
        assert!(saw_cached.get());
        assert_eq!(
            reads.load(Ordering::SeqCst),
            1,
            "unchanged source must not be reparsed after restart"
        );
        dashboard.read_with(cx, |dashboard, _| {
            assert!(!dashboard.loading);
            assert!(dashboard.has_snapshot);
            assert!(!dashboard.cache_save_failed);
            assert_eq!(dashboard.report.totals.total_tokens, 120);
            assert_eq!(dashboard.refresh_label(), "dashboard.refresh");
        });
        dashboard.update(cx, |dashboard, cx| {
            dashboard.cache_path = Some(root.clone()); // A directory cannot be replaced by the cache file.
            dashboard.refresh(cx);
            assert_eq!(dashboard.refresh_label(), "dashboard.updating");
        });
        cx.run_until_parked();
        dashboard.read_with(cx, |dashboard, _| {
            assert!(dashboard.cache_save_failed);
            assert_eq!(dashboard.report.totals.total_tokens, 120);
        });
        std::fs::remove_dir_all(root).unwrap();
    }

    fn usage_record(
        app_type: AppType,
        project: Option<&str>,
        model: Option<&str>,
        session_id: &str,
        total: u64,
    ) -> UsageRecord {
        UsageRecord {
            date: Some(Local::now().date_naive()),
            app_type,
            project: project.map(str::to_owned),
            model: model.map(str::to_owned),
            session_id: session_id.into(),
            session_title: session_id.into(),
            kind: SessionKind::Main,
            usage: Some(TokenUsage {
                input_tokens: Some(total - 25),
                output_tokens: Some(25),
                total_tokens: Some(total),
                cache_read_tokens: Some(50),
            }),
        }
    }

    #[gpui_kit::test]
    fn filters_are_independent_and_clear_preserves_date_range(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(1000.), px(900.)), |window, cx| {
            Dashboard::new(
                Arc::new(ProviderRegistry::default()),
                Language::En,
                window,
                cx,
            )
        });
        let dashboard = window.root(cx).unwrap();
        dashboard.update(cx, |dashboard, cx| {
            let date = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
            dashboard.filter.from = Some(date);
            dashboard.filter.until = Some(date);
            dashboard.toggle_project_filter("/work/project", cx);
            dashboard.toggle_model_filter("shared-model", cx);
            assert_eq!(dashboard.filter.app_type, None);
            assert_eq!(dashboard.filter.model.as_deref(), Some("shared-model"));
            dashboard.toggle_tool_filter(AppType::Codex, cx);
            assert_eq!(dashboard.filter.project.as_deref(), Some("/work/project"));
            assert_eq!(dashboard.filter.model.as_deref(), Some("shared-model"));
            dashboard.toggle_tool_filter(AppType::Claude, cx);
            assert_eq!(dashboard.filter.app_type, Some(AppType::Claude));
            assert_eq!(dashboard.filter.project.as_deref(), Some("/work/project"));
            assert_eq!(dashboard.filter.model.as_deref(), Some("shared-model"));
            assert_eq!(dashboard.active_filter_count(), 3);
            assert!(dashboard.has_active_filters());
            dashboard.clear_filter_dimension(UsageDimension::Model, cx);
            assert_eq!(dashboard.filter.model, None);
            assert_eq!(dashboard.filter.app_type, Some(AppType::Claude));
            assert_eq!(dashboard.active_filter_count(), 2);
            dashboard.toggle_tool_filter(AppType::Claude, cx);
            assert_eq!(dashboard.filter.app_type, None);
            dashboard.toggle_tool_filter(AppType::Claude, cx);
            dashboard.clear_filters(cx);
            assert_eq!(dashboard.active_filter_count(), 0);
            assert!(!dashboard.has_active_filters());
            assert_eq!(dashboard.filter.app_type, None);
            assert_eq!(dashboard.filter.project, None);
            assert_eq!(dashboard.filter.model, None);
            assert_eq!(dashboard.filter.from, Some(date));
            assert_eq!(dashboard.filter.until, Some(date));
            assert_eq!(dashboard.filter_value_label("shared-model"), "shared-model");
            assert_eq!(dashboard.filter_value_label(""), "Unknown");
            dashboard.set_language(Language::Zh, cx);
            assert_eq!(dashboard.filter_value_label(""), "未知");
        });
    }

    #[gpui_kit::test]
    fn toggles_and_dimension_clear_filter_unknown_values(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(1000.), px(900.)), |window, cx| {
            Dashboard::new(
                Arc::new(ProviderRegistry::default()),
                Language::En,
                window,
                cx,
            )
        });
        let dashboard = window.root(cx).unwrap();
        dashboard.update(cx, |dashboard, cx| {
            dashboard.dataset.records = vec![
                usage_record(
                    AppType::Codex,
                    Some("/work/a"),
                    Some("model-a"),
                    "session-a",
                    125,
                ),
                usage_record(AppType::Claude, None, None, "session-b", 375),
            ];
            dashboard.recompute(cx);
            assert_eq!(dashboard.report.groups.len(), 2);
            dashboard.toggle_tool_filter(AppType::Codex, cx);
            assert_eq!(dashboard.filter.app_type, Some(AppType::Codex));
            assert_eq!(dashboard.report.groups.len(), 1);
            assert_eq!(dashboard.report.groups[0].key, "codex");
            dashboard.toggle_tool_filter(AppType::Codex, cx);
            assert_eq!(dashboard.filter.app_type, None);
            assert_eq!(dashboard.report.groups.len(), 2);
            dashboard.toggle_project_filter("", cx);
            assert_eq!(dashboard.filter.project.as_deref(), Some(""));
            dashboard.toggle_model_filter("", cx);
            assert_eq!(dashboard.filter.model.as_deref(), Some(""));
            assert_eq!(dashboard.active_filter_count(), 2);
            assert_eq!(
                dashboard.active_scope_summary(),
                "Project · Unknown / Model · Unknown"
            );
            dashboard.clear_filter_dimension(UsageDimension::Project, cx);
            assert_eq!(dashboard.filter.project, None);
            assert_eq!(dashboard.filter.model.as_deref(), Some(""));
            assert_eq!(dashboard.active_filter_count(), 1);
            dashboard.clear_filter_dimension(UsageDimension::Session, cx);
            assert_eq!(dashboard.filter.model.as_deref(), Some(""));
            dashboard.toggle_model_filter("", cx);
            assert_eq!(dashboard.filter.model, None);
            dashboard.toggle_project_filter("/work/a", cx);
            assert_eq!(dashboard.filter.project.as_deref(), Some("/work/a"));
            dashboard.toggle_project_filter("/work/a", cx);
            assert_eq!(dashboard.filter.project, None);
        });
    }

    #[gpui_kit::test]
    fn dashboard_row_click_toggles_and_inline_filters_clear(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(1000.), px(900.)), |window, cx| {
            Dashboard::new(
                Arc::new(ProviderRegistry::default()),
                Language::En,
                window,
                cx,
            )
        });
        let dashboard = window.root(cx).unwrap();
        dashboard.update(cx, |dashboard, cx| {
            dashboard.dataset.records = vec![
                usage_record(
                    AppType::Codex,
                    Some("/work/dashboard"),
                    Some("test-model"),
                    "new",
                    375,
                ),
                usage_record(
                    AppType::Claude,
                    Some("/work/other"),
                    Some("other-model"),
                    "old",
                    125,
                ),
            ];
            dashboard.recompute(cx);
        });
        cx.run_until_parked();
        let mut visual = VisualTestContext::from_window(*window, cx);
        assert!(visual.debug_bounds("dashboard-chip-tool").is_none());
        assert!(visual.debug_bounds("dashboard-clear-inline").is_none());
        assert!(visual.debug_bounds("dashboard-tool").is_none());
        assert!(visual.debug_bounds("dashboard-project").is_none());
        assert!(visual.debug_bounds("dashboard-model").is_none());
        assert!(visual.debug_bounds("dashboard-clear").is_none());
        let row = visual.debug_bounds("dashboard-row-0").unwrap().center();
        visual.simulate_click(row, Default::default());
        cx.run_until_parked();
        dashboard.read_with(cx, |dashboard, _| {
            assert_eq!(dashboard.filter.app_type, Some(AppType::Codex));
            assert_eq!(dashboard.report.groups.len(), 1);
        });
        assert!(visual.debug_bounds("dashboard-chip-tool").is_some());
        assert!(visual.debug_bounds("dashboard-clear-inline").is_some());
        let row = visual.debug_bounds("dashboard-row-0").unwrap().center();
        visual.simulate_click(row, Default::default());
        cx.run_until_parked();
        dashboard.read_with(cx, |dashboard, _| {
            assert_eq!(dashboard.filter.app_type, None);
            assert_eq!(dashboard.report.groups.len(), 2);
        });
        dashboard.update(cx, |dashboard, cx| {
            dashboard.toggle_tool_filter(AppType::Codex, cx);
            dashboard.toggle_project_filter("/work/dashboard", cx);
            dashboard.toggle_model_filter("test-model", cx);
        });
        cx.run_until_parked();
        dashboard.read_with(cx, |dashboard, _| {
            assert_eq!(dashboard.active_filter_count(), 3)
        });
        let chip = visual
            .debug_bounds("dashboard-chip-project")
            .unwrap()
            .center();
        visual.simulate_click(chip, Default::default());
        cx.run_until_parked();
        dashboard.read_with(cx, |dashboard, _| {
            assert_eq!(dashboard.filter.project, None);
            assert_eq!(dashboard.filter.app_type, Some(AppType::Codex));
            assert_eq!(dashboard.filter.model.as_deref(), Some("test-model"));
            assert_eq!(dashboard.active_filter_count(), 2);
        });
        let clear = visual
            .debug_bounds("dashboard-clear-inline")
            .unwrap()
            .center();
        visual.simulate_click(clear, Default::default());
        cx.run_until_parked();
        dashboard.read_with(cx, |dashboard, _| {
            assert_eq!(dashboard.active_filter_count(), 0);
            assert!(!dashboard.has_active_filters());
        });
        dashboard.update(cx, |dashboard, cx| {
            dashboard.toggle_tool_filter(AppType::Codex, cx);
            dashboard.toggle_model_filter("test-model", cx);
        });
        cx.run_until_parked();
        let chip_tool = visual.debug_bounds("dashboard-chip-tool").unwrap().center();
        visual.simulate_click(chip_tool, Default::default());
        cx.run_until_parked();
        dashboard.read_with(cx, |dashboard, _| {
            assert_eq!(dashboard.filter.app_type, None);
            assert_eq!(dashboard.filter.model.as_deref(), Some("test-model"));
            assert_eq!(dashboard.active_filter_count(), 1);
        });
        let clear = visual
            .debug_bounds("dashboard-clear-inline")
            .unwrap()
            .center();
        visual.simulate_click(clear, Default::default());
        cx.run_until_parked();
        dashboard.read_with(cx, |dashboard, _| {
            assert_eq!(dashboard.active_filter_count(), 0)
        });
        for (tab_selector, expected_dimension, expected_filter) in [
            (
                "dashboard-dimension-1",
                UsageDimension::Project,
                "/work/dashboard",
            ),
            ("dashboard-dimension-2", UsageDimension::Model, "test-model"),
        ] {
            let tab = visual.debug_bounds(tab_selector).unwrap().center();
            visual.simulate_click(tab, Default::default());
            cx.run_until_parked();
            dashboard.read_with(cx, |dashboard, _| {
                assert_eq!(dashboard.dimension, expected_dimension);
                assert_eq!(dashboard.report.groups.len(), 2);
            });
            let row = visual.debug_bounds("dashboard-row-0").unwrap().center();
            visual.simulate_click(row, Default::default());
            cx.run_until_parked();
            dashboard.read_with(cx, |dashboard, _| {
                assert_eq!(dashboard.active_filter_count(), 1);
                assert_eq!(dashboard.report.groups.len(), 1);
                match expected_dimension {
                    UsageDimension::Project => {
                        assert_eq!(dashboard.filter.project.as_deref(), Some(expected_filter))
                    }
                    UsageDimension::Model => {
                        assert_eq!(dashboard.filter.model.as_deref(), Some(expected_filter))
                    }
                    _ => unreachable!(),
                }
            });
            let row = visual.debug_bounds("dashboard-row-0").unwrap().center();
            visual.simulate_click(row, Default::default());
            cx.run_until_parked();
            dashboard.read_with(cx, |dashboard, _| {
                assert_eq!(dashboard.active_filter_count(), 0);
                assert_eq!(dashboard.report.groups.len(), 2);
            });
        }
        dashboard.update(cx, |dashboard, cx| {
            dashboard.toggle_project_filter("/missing", cx);
        });
        cx.run_until_parked();
        dashboard.read_with(cx, |dashboard, _| {
            assert_eq!(dashboard.active_filter_count(), 1);
            assert!(dashboard.report.groups.is_empty());
        });
        let clear_empty = visual
            .debug_bounds("dashboard-clear-empty")
            .unwrap()
            .center();
        visual.simulate_click(clear_empty, Default::default());
        cx.run_until_parked();
        dashboard.read_with(cx, |dashboard, _| {
            assert_eq!(dashboard.active_filter_count(), 0);
            assert_eq!(dashboard.report.groups.len(), 2);
        });
    }

    #[gpui_kit::test]
    fn dashboard_filters_render_and_drill_down(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let window = cx.open_window(size(px(1000.), px(900.)), |window, cx| {
            Dashboard::new(
                Arc::new(ProviderRegistry::default()),
                Language::En,
                window,
                cx,
            )
        });
        let dashboard = window.root(cx).unwrap();
        dashboard.update(cx, |dashboard, cx| {
            let today = Local::now().date_naive();
            dashboard.dataset.records =
                [(today, "new", 125), (today.pred_opt().unwrap(), "old", 375)]
                    .map(|(date, id, total)| UsageRecord {
                        date: Some(date),
                        app_type: AppType::Codex,
                        project: Some("/work/dashboard".into()),
                        model: Some("test-model".into()),
                        session_id: id.into(),
                        session_title: id.into(),
                        kind: SessionKind::Main,
                        usage: Some(TokenUsage {
                            input_tokens: Some(total - 25),
                            output_tokens: Some(25),
                            total_tokens: Some(total),
                            cache_read_tokens: Some(50),
                        }),
                    })
                    .to_vec();
            dashboard.recompute(cx);
        });
        cx.run_until_parked();
        let mut visual = VisualTestContext::from_window(*window, cx);
        assert!(visual.debug_bounds("usage-dashboard").is_some());
        let today = visual.debug_bounds("dashboard-period-0").unwrap().center();
        visual.simulate_click(today, Default::default());
        cx.run_until_parked();
        dashboard.read_with(cx, |dashboard, _| {
            assert_eq!(dashboard.report.totals.total_tokens, 125)
        });
        let sessions = visual
            .debug_bounds("dashboard-dimension-3")
            .unwrap()
            .center();
        visual.simulate_click(sessions, Default::default());
        cx.run_until_parked();
        dashboard.read_with(cx, |dashboard, _| {
            assert_eq!(dashboard.dimension, UsageDimension::Session);
            assert_eq!(
                dashboard.report.groups[0].session_id.as_deref(),
                Some("new")
            );
        });
        let opened = std::rc::Rc::new(std::cell::RefCell::new(None));
        let captured = opened.clone();
        let _subscription = cx.update(|cx| {
            cx.subscribe(&dashboard, move |_, event, _| {
                if let DashboardEvent::OpenSession(app, id) = event {
                    *captured.borrow_mut() = Some((*app, id.clone()));
                }
            })
        });
        let row = visual.debug_bounds("dashboard-row-0").unwrap().center();
        visual.simulate_click(row, Default::default());
        cx.run_until_parked();
        assert_eq!(*opened.borrow(), Some((AppType::Codex, "new".into())));
        // Keeping a custom range selected while closing its calendar must survive refreshes.
        let custom = visual.debug_bounds("dashboard-custom").unwrap().center();
        visual.simulate_click(custom, Default::default());
        cx.run_until_parked();
        let custom = visual.debug_bounds("dashboard-custom").unwrap().center();
        visual.simulate_click(custom, Default::default());
        cx.run_until_parked();
        dashboard.read_with(cx, |dashboard, _| {
            assert!(dashboard.custom);
            assert!(!dashboard.custom_open);
        });
        dashboard.update(cx, |dashboard, cx| {
            dashboard.set_language(Language::Zh, cx);
        });
        cx.run_until_parked();
        assert!(visual.debug_bounds("dashboard-period-0").is_some());
    }
}
