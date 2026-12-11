mod store;

#[cfg(test)]
mod tests;

use std::{
    io::{self, IsTerminal},
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use ratatui::{
    DefaultTerminal, Frame,
    crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Cell, Clear, Paragraph, Row, Table, TableState, Wrap},
};

use self::store::{Dashboard, DashboardReader, Recent, SessionSummary, Totals};
use crate::{
    config::{Budget, BudgetAction},
    locale::Language,
};

const REFRESH_INTERVAL: Duration = Duration::from_secs(1);
const HEADER: Style = Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD);
const SELECTED: Style = Style::new()
    .bg(Color::DarkGray)
    .add_modifier(Modifier::BOLD);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum MiddleTab {
    #[default]
    Channels,
    Models,
}

impl MiddleTab {
    const fn toggle(self) -> Self {
        match self {
            Self::Channels => Self::Models,
            Self::Models => Self::Channels,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
enum Overlay {
    #[default]
    None,
    RequestDetail,
    SessionPicker {
        selected: usize,
        filter: String,
    },
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum TimeRange {
    #[default]
    Today,
    Days7,
    Days30,
}

impl TimeRange {
    const fn days(self) -> u32 {
        match self {
            Self::Today => 1,
            Self::Days7 => 7,
            Self::Days30 => 30,
        }
    }

    const fn next(self) -> Self {
        match self {
            Self::Today => Self::Days7,
            Self::Days7 => Self::Days30,
            Self::Days30 => Self::Today,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct UiState {
    session: Option<String>,
    time_range: TimeRange,
    budget: Option<Budget>,
    middle_tab: MiddleTab,
    selected_recent: usize,
    selected_recent_id: Option<i64>,
    overlay: Overlay,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum KeyAction {
    None,
    Quit,
    ClearTerminal,
    RefreshNow,
}

impl UiState {
    fn new(session: Option<String>, budget: Option<Budget>) -> Self {
        Self {
            session,
            budget: budget.filter(Budget::is_enabled),
            ..Self::default()
        }
    }

    fn sync_with_dashboard(&mut self, data: &Dashboard) {
        if data.recent.is_empty() {
            self.selected_recent = 0;
            self.selected_recent_id = None;
            if matches!(self.overlay, Overlay::RequestDetail) {
                self.overlay = Overlay::None;
            }
        } else if let Some(id) = self.selected_recent_id
            && let Some(position) = data.recent.iter().position(|request| request.id == id)
        {
            self.selected_recent = position;
        } else {
            self.selected_recent = self.selected_recent.min(data.recent.len() - 1);
            self.selected_recent_id = Some(data.recent[self.selected_recent].id);
        }

        if let Overlay::SessionPicker { selected, filter } = &mut self.overlay {
            let count = session_picker_items(&data.sessions, filter).len();
            *selected = (*selected).min(count.saturating_sub(1));
        }
    }

    fn select_recent_delta(&mut self, delta: isize, recent: &[Recent]) {
        if recent.is_empty() {
            self.selected_recent = 0;
            self.selected_recent_id = None;
            return;
        }
        let max_index = recent.len() - 1;
        let next = if delta < 0 {
            self.selected_recent.saturating_sub(delta.unsigned_abs())
        } else {
            self.selected_recent
                .saturating_add(delta as usize)
                .min(max_index)
        };
        self.selected_recent = next;
        self.selected_recent_id = Some(recent[next].id);
    }

    fn selected_request<'a>(&self, data: &'a Dashboard) -> Option<&'a Recent> {
        data.recent.get(self.selected_recent)
    }
}

pub fn run(db_path: &Path) -> Result<()> {
    run_session(db_path, None)
}

pub fn run_session(db_path: &Path, session: Option<&str>) -> Result<()> {
    run_session_with_language(db_path, session, Language::detect())
}

pub fn run_session_with_language(
    db_path: &Path,
    session: Option<&str>,
    language: Language,
) -> Result<()> {
    run_session_with_options(db_path, session, language, None)
}

pub fn run_session_with_options(
    db_path: &Path,
    session: Option<&str>,
    language: Language,
    budget: Option<Budget>,
) -> Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        bail!(language.text(
            "slim top requires an interactive terminal",
            "slim top 需要交互式终端",
        ));
    }

    let mut terminal = match ratatui::try_init() {
        Ok(terminal) => terminal,
        Err(error) => {
            let _ = ratatui::try_restore();
            return Err(error)
                .context(language.text("Could not open the dashboard", "无法打开终端看板"));
        }
    };
    let result = monitor(&mut terminal, db_path, session, language, budget);
    let restored = ratatui::try_restore()
        .context(language.text("Could not restore the terminal", "无法恢复终端"));
    result.and(restored)
}

fn monitor(
    terminal: &mut DefaultTerminal,
    db_path: &Path,
    session: Option<&str>,
    mut language: Language,
    budget: Option<Budget>,
) -> Result<()> {
    let mut state = UiState::new(session.map(str::to_owned), budget);
    let mut next_refresh = Instant::now();
    let mut dashboard = Ok(None);
    let mut reader = DashboardReader::new(db_path);
    loop {
        let now = Instant::now();
        if now >= next_refresh {
            dashboard = reader.read(state.session.as_deref(), state.time_range.days());
            if let Ok(Some(ref data)) = dashboard {
                state.sync_with_dashboard(data);
            }
            next_refresh = now + REFRESH_INTERVAL;
        }
        terminal.draw(|frame| draw(frame, &dashboard, &state, language))?;
        if event::poll(next_refresh.saturating_duration_since(Instant::now()))?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            let data = dashboard.as_ref().ok().and_then(Option::as_ref);
            match handle_key(&mut state, &mut language, key, data) {
                KeyAction::None => {}
                KeyAction::Quit => return Ok(()),
                KeyAction::ClearTerminal => terminal.clear()?,
                KeyAction::RefreshNow => next_refresh = Instant::now(),
            }
        }
    }
}

fn handle_key(
    state: &mut UiState,
    language: &mut Language,
    key: KeyEvent,
    dashboard: Option<&Dashboard>,
) -> KeyAction {
    if matches!(key.code, KeyCode::Char('c' | 'C')) && key.modifiers.contains(KeyModifiers::CONTROL)
    {
        return KeyAction::Quit;
    }

    if let Overlay::SessionPicker { selected, filter } = &mut state.overlay {
        let sessions = dashboard.map_or(&[][..], |d| d.sessions.as_slice());
        match key.code {
            KeyCode::Esc => {
                state.overlay = Overlay::None;
            }
            KeyCode::Up => {
                *selected = selected.saturating_sub(1);
            }
            KeyCode::Down => {
                let count = session_picker_items(sessions, filter).len();
                if count > 0 {
                    *selected = (*selected + 1).min(count - 1);
                }
            }
            KeyCode::Backspace => {
                filter.pop();
                let count = session_picker_items(sessions, filter).len();
                *selected = (*selected).min(count.saturating_sub(1));
            }
            KeyCode::Enter => {
                let items = session_picker_items(sessions, filter);
                if let Some(&choice) = items.get(*selected) {
                    state.session = choice.map(|item| item.session_id.clone());
                    state.selected_recent = 0;
                    state.selected_recent_id = None;
                    state.overlay = Overlay::None;
                    return KeyAction::RefreshNow;
                }
            }
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::ALT) => {
                filter.push(ch);
                let count = session_picker_items(sessions, filter).len();
                *selected = (*selected).min(count.saturating_sub(1));
            }
            _ => {}
        }
        return KeyAction::None;
    }

    match key.code {
        KeyCode::Char('q' | 'Q') => return KeyAction::Quit,
        KeyCode::Char('l' | 'L') => {
            *language = language.toggle();
            return KeyAction::ClearTerminal;
        }
        _ => {}
    }

    let recent = dashboard.map_or(&[][..], |d| d.recent.as_slice());

    if matches!(state.overlay, Overlay::RequestDetail) {
        match key.code {
            KeyCode::Esc | KeyCode::Enter | KeyCode::Backspace | KeyCode::Char('d' | 'D') => {
                state.overlay = Overlay::None;
            }
            KeyCode::Up | KeyCode::Char('k' | 'K') => state.select_recent_delta(-1, recent),
            KeyCode::Down | KeyCode::Char('j' | 'J') => state.select_recent_delta(1, recent),
            _ => {}
        }
        return KeyAction::None;
    }

    match key.code {
        KeyCode::Up | KeyCode::Char('k' | 'K') => state.select_recent_delta(-1, recent),
        KeyCode::Down | KeyCode::Char('j' | 'J') => state.select_recent_delta(1, recent),
        KeyCode::Home => {
            if !recent.is_empty() {
                state.selected_recent = 0;
                state.selected_recent_id = Some(recent[0].id);
            }
        }
        KeyCode::End => {
            if let Some(last) = recent.last() {
                state.selected_recent = recent.len() - 1;
                state.selected_recent_id = Some(last.id);
            }
        }
        KeyCode::Enter | KeyCode::Char('d' | 'D') => {
            if !recent.is_empty() {
                state.overlay = Overlay::RequestDetail;
            }
        }
        KeyCode::Tab | KeyCode::Char('m' | 'M') => {
            state.middle_tab = state.middle_tab.toggle();
        }
        KeyCode::Char('t' | 'T') if state.session.is_none() => {
            state.time_range = state.time_range.next();
            return KeyAction::RefreshNow;
        }
        KeyCode::Char('s' | 'S' | '/') => {
            let sessions = dashboard.map_or(&[][..], |d| d.sessions.as_slice());
            let initial = state
                .session
                .as_deref()
                .and_then(|active| {
                    sessions
                        .iter()
                        .position(|item| item.session_id == active)
                        .map(|index| index + 1)
                })
                .unwrap_or(0);
            state.overlay = Overlay::SessionPicker {
                selected: initial,
                filter: String::new(),
            };
        }
        KeyCode::Char('c' | 'C') | KeyCode::Esc if state.session.is_some() => {
            state.session = None;
            state.selected_recent = 0;
            state.selected_recent_id = None;
            return KeyAction::RefreshNow;
        }
        _ => {}
    }
    KeyAction::None
}

fn session_picker_items<'a>(
    sessions: &'a [SessionSummary],
    filter: &str,
) -> Vec<Option<&'a SessionSummary>> {
    let query = filter.trim().to_ascii_lowercase();
    let mut items = Vec::with_capacity(sessions.len() + 1);
    if query.is_empty() {
        items.push(None);
    }
    for session in sessions {
        if query.is_empty() || session.session_id.to_ascii_lowercase().contains(&query) {
            items.push(Some(session));
        }
    }
    items
}

fn draw(
    frame: &mut Frame<'_>,
    dashboard: &Result<Option<Dashboard>>,
    state: &UiState,
    language: Language,
) {
    let area = frame.area();
    let [main, footer] = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(area);
    frame.render_widget(
        Paragraph::new(footer_hint(&state.overlay, main.width, language))
            .style(Style::new().fg(Color::DarkGray)),
        footer,
    );
    if main.width < 60 || main.height < 14 {
        message(
            frame,
            main,
            language.text(
                "Resize the terminal to at least 60 × 15.",
                "请将终端调整到至少 60 列、15 行。",
            ),
        );
        return;
    }
    let data = match dashboard {
        Ok(Some(data)) => data,
        Ok(None) => {
            message(
                frame,
                main,
                language.text(
                    "Waiting for telemetry. Start Slim with `slim start` or `slim wrap`.",
                    "正在等待统计数据。请运行 slim start 或 slim wrap 启动 Slim。",
                ),
            );
            return;
        }
        Err(error) => {
            message(
                frame,
                main,
                format!(
                    "{} {}",
                    language.text("Could not read telemetry.", "无法读取统计数据。"),
                    safe_text(&error.to_string())
                ),
            );
            return;
        }
    };

    let has_budget = state.budget.as_ref().is_some_and(Budget::is_enabled);
    let summary_height = if has_budget { 6 } else { 5 };
    let recent_min = if has_budget { 4 } else { 5 };
    let middle_rows = match state.middle_tab {
        MiddleTab::Channels => data.channels.len(),
        MiddleTab::Models => data.models.len(),
    };
    let reserved = summary_height + recent_min;
    let middle_height =
        (middle_rows.min(12) as u16 + 3).clamp(4, main.height.saturating_sub(reserved).max(4));
    let [summary, middle, recent] = Layout::vertical([
        Constraint::Length(summary_height),
        Constraint::Length(middle_height),
        Constraint::Min(recent_min),
    ])
    .areas(main);

    let session = state.session.as_deref();
    draw_summary(
        frame,
        summary,
        &data.totals,
        data.today_cost_usd,
        session,
        state.time_range,
        state.budget.as_ref(),
        language,
    );
    match state.middle_tab {
        MiddleTab::Channels => draw_channels(frame, middle, data, state.time_range, language),
        MiddleTab::Models => draw_models(
            frame,
            middle,
            data,
            session.is_some(),
            state.time_range,
            language,
        ),
    }
    draw_recent(frame, recent, data, state, language);

    match &state.overlay {
        Overlay::None => {}
        Overlay::RequestDetail => {
            if let Some(request) = state.selected_request(data) {
                draw_request_detail(frame, main, request, language);
            }
        }
        Overlay::SessionPicker { selected, filter } => {
            draw_session_picker(frame, main, &data.sessions, *selected, filter, language);
        }
    }
}

fn footer_hint(overlay: &Overlay, width: u16, language: Language) -> &'static str {
    match overlay {
        Overlay::RequestDetail => language.text(
            "↑↓ Prev/Next · Esc/Enter Close · L 中文 · Q Quit",
            "↑↓ 上/下条 · Esc/Enter 关闭 · L EN · Q 退出",
        ),
        Overlay::SessionPicker { .. } => language.text(
            "Type to filter · ↑↓ Select · Enter Apply · Esc Cancel",
            "输入筛选 · ↑↓ 选择 · Enter 应用 · Esc 取消",
        ),
        Overlay::None if width < 82 => language.text(
            "↑↓ Enter:Detail M:Models T:Range S:Session L:中文 Q:Quit",
            "↑↓ Enter:明细 M:模型 T:周期 S:会话 L:EN Q:退出",
        ),
        Overlay::None => language.text(
            "↑↓ Select · Enter Detail · M Models · T 1d/7d/30d · S Session · L 中文 · Q Quit",
            "↑↓ 选择 · Enter 明细 · M 模型/渠道 · T 1/7/30天 · S 会话 · L EN · Q 退出",
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_summary(
    frame: &mut Frame<'_>,
    area: Rect,
    totals: &Totals,
    today_cost_usd: f64,
    session: Option<&str>,
    time_range: TimeRange,
    budget: Option<&Budget>,
    language: Language,
) {
    let title = session.map_or_else(
        || match time_range {
            TimeRange::Today => language
                .text(
                    " Slim · Today (local) [T:7d] ",
                    " Slim · 今日（本地时间）[T:7天] ",
                )
                .into(),
            TimeRange::Days7 => language
                .text(
                    " Slim · Last 7 days [T:30d] ",
                    " Slim · 最近 7 天 [T:30天] ",
                )
                .into(),
            TimeRange::Days30 => language
                .text(
                    " Slim · Last 30 days [T:1d] ",
                    " Slim · 最近 30 天 [T:今日] ",
                )
                .into(),
        },
        |id| {
            let scope = language.text("Session (all time)", "会话累计");
            format!(" Slim · {scope} {} ", safe_text(id))
        },
    );
    let cost = dollars(totals.cost_usd);
    let spend = match (language, totals.unpriced) {
        (Language::English, 0) => format!("Spend {cost}   {} upstream attempts", totals.attempts),
        (Language::English, count) => format!("Spend {cost}   {count} with usage but no price"),
        (Language::SimplifiedChinese, 0) => {
            format!("花费 {cost}   上游请求 {} 次", totals.attempts)
        }
        (Language::SimplifiedChinese, count) => format!("花费 {cost}   {count} 条用量暂无定价"),
    };
    let compression = reduction(totals.bytes_before, totals.bytes_after)
        .map_or_else(|| "—".into(), |percent| format!("{percent:.1}%"));
    let savings = dollars(totals.estimated_savings_usd);
    let cache = ratio(totals.cache_read, totals.prompt_tokens)
        .map_or_else(|| "—".into(), |percent| format!("{percent:.1}%"));
    let saved_tokens = totals.estimated_tokens_saved;
    let savings_line = match language {
        Language::English => {
            format!("Est. saved {savings} · {saved_tokens} tokens · {compression} fewer bytes")
        }
        Language::SimplifiedChinese => {
            format!("预计节省 {savings} · {saved_tokens} 个词元 · 字节减少 {compression}")
        }
    };
    let mut lines = vec![
        Line::styled(spend, HEADER),
        Line::raw(savings_line),
        Line::raw(format!(
            "{} {cache}",
            language.text("Prompt cache read", "提示词缓存读取比例")
        )),
    ];
    if let Some(budget) = budget.filter(|b| b.is_enabled()) {
        lines.push(budget_progress_line(
            budget,
            today_cost_usd,
            totals.cost_usd.unwrap_or(0.0),
            session.is_some(),
            area.width,
            language,
        ));
    }
    frame.render_widget(
        Paragraph::new(lines).block(Block::bordered().title(title)),
        area,
    );
}

fn budget_progress_line(
    budget: &Budget,
    today_cost_usd: f64,
    session_cost_usd: f64,
    session_active: bool,
    width: u16,
    language: Language,
) -> Line<'static> {
    let action_label = match budget.action {
        BudgetAction::Warn => language.text("warn", "告警"),
        BudgetAction::FallbackTier => language.text("fallback", "降级"),
        BudgetAction::Block => language.text("block", "阻断"),
    };
    let active_gauge = if session_active {
        budget
            .session_usd
            .map(|limit| {
                (
                    language.text("Session budget", "会话预算"),
                    session_cost_usd,
                    limit,
                )
            })
            .or_else(|| {
                budget.daily_usd.map(|limit| {
                    (
                        language.text("Daily budget", "今日预算"),
                        today_cost_usd,
                        limit,
                    )
                })
            })
    } else {
        budget.daily_usd.map(|limit| {
            (
                language.text("Daily budget", "今日预算"),
                today_cost_usd,
                limit,
            )
        })
    };

    let Some((label, spent, limit)) = active_gauge else {
        let cap = budget.session_usd.unwrap_or(0.0);
        return Line::styled(
            format!(
                "{} ${cap:.2} ({action_label})",
                language.text("Session budget cap", "会话预算上限")
            ),
            Style::new().fg(Color::DarkGray),
        );
    };

    let pct = if limit > 0.0 {
        (spent / limit) * 100.0
    } else {
        0.0
    };
    let bar_slots: usize = if width >= 74 { 12 } else { 8 };
    let filled = ((pct / 100.0).clamp(0.0, 1.0) * bar_slots as f64).round() as usize;
    let bar = format!(
        "[{}{}]",
        "█".repeat(filled.min(bar_slots)),
        "░".repeat(bar_slots.saturating_sub(filled))
    );
    let style = if pct >= 100.0 {
        Style::new().fg(Color::Red).add_modifier(Modifier::BOLD)
    } else if pct >= 80.0 {
        Style::new().fg(Color::Yellow)
    } else {
        Style::new().fg(Color::Green)
    };
    Line::from(vec![
        Span::raw(format!("{label} ")),
        Span::styled(bar, style),
        Span::styled(format!(" {pct:.0}%"), style),
        Span::raw(format!(" · ${spent:.2}/${limit:.2} ({action_label})")),
    ])
}

fn draw_channels(
    frame: &mut Frame<'_>,
    area: Rect,
    data: &Dashboard,
    time_range: TimeRange,
    language: Language,
) {
    let rows = data.channels.iter().map(|channel| {
        let health = health_cell(channel.health.as_deref(), language);
        let unit = language.text("ms", "毫秒");
        let latency = channel
            .p95_ms
            .map_or_else(|| "—".into(), |ms| format!("{ms} {unit}"));
        let errors = ratio(
            channel.failed,
            channel.attempts.saturating_sub(channel.cancelled),
        )
        .map_or_else(|| "—".into(), |percent| format!("{percent:.1}%"));
        Row::new([
            Cell::from(safe_text(&channel.provider)),
            health,
            Cell::from(latency),
            Cell::from(errors),
            Cell::from(channel.attempts.to_string()),
        ])
    });
    let shown = usize::from(area.height.saturating_sub(3));
    let channel_title = match time_range {
        TimeRange::Today => language.text(
            "All upstreams · today [M: Models]",
            "今日上游概况 [M: 按模型费用]",
        ),
        TimeRange::Days7 => language.text(
            "All upstreams · 7d [M: Models]",
            "近 7 天上游概况 [M: 按模型费用]",
        ),
        TimeRange::Days30 => language.text(
            "All upstreams · 30d [M: Models]",
            "近 30 天上游概况 [M: 按模型费用]",
        ),
    };
    let title = if data.channels.len() > shown {
        format!(" {channel_title} ({shown}/{}) ", data.channels.len())
    } else {
        format!(" {channel_title} ")
    };
    let headings = [
        language.text("Channel", "渠道"),
        language.text("Circuit", "状态"),
        language.text("P95", "P95 延迟"),
        language.text("Errors", "错误率"),
        language.text("Attempts", "请求数"),
    ];
    let table = Table::new(
        rows,
        [
            Constraint::Fill(1),
            Constraint::Length(10),
            Constraint::Length(10),
            Constraint::Length(7),
            Constraint::Length(8),
        ],
    )
    .header(Row::new(headings).style(HEADER))
    .block(Block::bordered().title(title));
    frame.render_widget(table, area);
}

fn draw_models(
    frame: &mut Frame<'_>,
    area: Rect,
    data: &Dashboard,
    session_filtered: bool,
    time_range: TimeRange,
    language: Language,
) {
    let show_saved = area.width >= 82;
    let shown = usize::from(area.height.saturating_sub(3));
    let base_title = if session_filtered {
        language.text(
            "Spend by model · session [M: Channels]",
            "按模型费用聚合 · 本会话 [M: 上游渠道]",
        )
    } else {
        match time_range {
            TimeRange::Today => language.text(
                "Spend by model · today [M: Channels]",
                "按模型费用聚合 · 今日 [M: 上游渠道]",
            ),
            TimeRange::Days7 => language.text(
                "Spend by model · 7d [M: Channels]",
                "按模型费用聚合 · 近 7 天 [M: 上游渠道]",
            ),
            TimeRange::Days30 => language.text(
                "Spend by model · 30d [M: Channels]",
                "按模型费用聚合 · 近 30 天 [M: 上游渠道]",
            ),
        }
    };
    let title = if data.models.len() > shown {
        format!(" {base_title} ({shown}/{}) ", data.models.len())
    } else {
        format!(" {base_title} ")
    };
    if data.models.is_empty() {
        frame.render_widget(
            Paragraph::new(language.text(
                "No model usage recorded in this scope.",
                "当前范围内暂无模型用量记录。",
            ))
            .style(Style::new().fg(Color::DarkGray))
            .block(Block::bordered().title(title)),
            area,
        );
        return;
    }

    let rows = data.models.iter().map(|model| {
        let mut cells = vec![
            Cell::from(safe_text(&model.model)),
            Cell::from(model.attempts.to_string()),
            Cell::from(format!(
                "{}/{}",
                compact_tokens(model.input_tokens),
                compact_tokens(model.output_tokens)
            )),
            Cell::from(compact_tokens(model.cache_read)),
            Cell::from(dollars(model.cost_usd)),
        ];
        if show_saved {
            cells.push(Cell::from(dollars(model.estimated_savings_usd)));
        }
        Row::new(cells)
    });
    let mut columns = vec![
        Constraint::Fill(2),
        Constraint::Length(6),
        Constraint::Length(13),
        Constraint::Length(7),
        Constraint::Length(9),
    ];
    let mut headings = vec![
        language.text("Model", "模型"),
        language.text("Reqs", "请求"),
        language.text("In/Out", "输入/输出"),
        language.text("Cache", "缓存读"),
        language.text("Spend", "花费"),
    ];
    if show_saved {
        columns.push(Constraint::Length(9));
        headings.push(language.text("Est.Saved", "预计省"));
    }
    let table = Table::new(rows, columns)
        .header(Row::new(headings).style(HEADER))
        .block(Block::bordered().title(title));
    frame.render_widget(table, area);
}

fn draw_recent(
    frame: &mut Frame<'_>,
    area: Rect,
    data: &Dashboard,
    state: &UiState,
    language: Language,
) {
    let session_filtered = state.session.is_some();
    let show_session = !session_filtered && area.width >= 92;
    let rows = data.recent.iter().map(|request| {
        let status = request_status_label(request, language);
        let style = if request.failed {
            Style::new().fg(Color::Red)
        } else {
            Style::new()
        };
        let saved = reduction(request.bytes_before, request.bytes_after)
            .map_or_else(|| "—".into(), |percent| format!("{percent:.1}%"));
        let mut cells = vec![
            Cell::from(request.time.as_str()),
            Cell::from(safe_text(&request.provider)),
            Cell::from(safe_text(&request.model)),
            Cell::from(status).style(style),
            Cell::from(saved),
        ];
        if show_session {
            let id = request.session_id.as_deref().unwrap_or("—");
            cells.push(Cell::from(safe_text(id)));
        }
        Row::new(cells)
    });
    let mut columns = vec![
        Constraint::Length(11),
        Constraint::Fill(1),
        Constraint::Fill(2),
        Constraint::Length(6),
        Constraint::Length(6),
    ];
    let mut headings = vec![
        language.text("Local time", "本地时间"),
        language.text("Channel", "渠道"),
        language.text("Model", "模型"),
        language.text("Result", "结果"),
        language.text("Saved", "压缩率"),
    ];
    if show_session {
        columns.push(Constraint::Fill(2));
        headings.push(language.text("Session", "会话"));
    }
    let title = if session_filtered {
        language.text(
            " Recent attempts in this session [Enter: Detail] ",
            " 本会话最近的请求 [Enter: 明细] ",
        )
    } else {
        language.text(
            " Recent upstream attempts [Enter: Detail] ",
            " 最近的上游请求 [Enter: 明细] ",
        )
    };
    let table = Table::new(rows, columns)
        .header(Row::new(headings).style(HEADER))
        .row_highlight_style(SELECTED)
        .highlight_symbol("▸ ")
        .block(Block::bordered().title(title));
    let mut table_state = TableState::default().with_selected(
        (!data.recent.is_empty()).then(|| state.selected_recent.min(data.recent.len() - 1)),
    );
    frame.render_stateful_widget(table, area, &mut table_state);
}

fn draw_request_detail(frame: &mut Frame<'_>, area: Rect, request: &Recent, language: Language) {
    let popup = centered_rect(area, 90, 86, 56, 12);
    frame.render_widget(Clear, popup);

    let status = request_status_label(request, language);
    let session = request.session_id.as_deref().unwrap_or("—");
    let input = opt_u64(request.input_tokens);
    let output = opt_u64(request.output_tokens);
    let cache_read = opt_u64(request.cache_read_input_tokens);
    let cache_write = opt_u64(request.cache_creation_input_tokens);
    let prompt_total = request.input_tokens.unwrap_or(0)
        + if request.protocol == "anthropic" {
            request.cache_read_input_tokens.unwrap_or(0)
                + request.cache_creation_input_tokens.unwrap_or(0)
        } else {
            0
        };
    let cache_hit = ratio(request.cache_read_input_tokens.unwrap_or(0), prompt_total)
        .map_or_else(|| "—".into(), |percent| format!("{percent:.1}%"));
    let compression = if request.bytes_before > 0 {
        let pct = reduction(request.bytes_before, request.bytes_after)
            .map_or_else(|| "0.0%".into(), |percent| format!("{percent:.1}%"));
        format!(
            "{} -> {} B ({pct}, ~{} tokens)",
            request.bytes_before, request.bytes_after, request.estimated_tokens_saved
        )
    } else {
        language.text("None", "未触发").into()
    };

    let mut lines = vec![
        Line::styled(
            format!(
                "{} · {} ({}) · {status} · {} ms",
                safe_text(&request.provider),
                safe_text(&request.model),
                safe_text(&request.protocol),
                request.latency_ms
            ),
            HEADER,
        ),
        Line::raw(format!(
            "{} {}   {} {}",
            language.text("Time:", "时间："),
            request.time,
            language.text("Session:", "会话："),
            safe_text(session),
        )),
        Line::raw(format!(
            "{} in {input} · out {output} · cache_r {cache_read} · cache_w {cache_write} ({cache_hit})",
            language.text("Tokens:", "词元："),
        )),
        Line::raw(format!(
            "{} {}   {} {}",
            language.text("Cost:", "费用："),
            dollars(request.cost_usd),
            language.text("Est. saved:", "预计节省："),
            dollars(request.estimated_savings_usd),
        )),
        Line::raw(format!(
            "{} {compression}",
            language.text("Compression:", "压缩："),
        )),
        Line::styled(
            language.text("Overflow snapshots (blobs/):", "原文快照（blobs/）："),
            Style::new().fg(Color::Yellow),
        ),
    ];
    if request.blob_paths.is_empty() {
        lines.push(Line::styled("  —", Style::new().fg(Color::DarkGray)));
    } else {
        for path in &request.blob_paths {
            lines.push(Line::raw(format!("  {}", safe_text(path))));
        }
    }

    let title = language.text(
        " Request Detail [↑↓ Navigate · Esc Close] ",
        " 请求明细 [↑↓ 切换 · Esc 关闭] ",
    );
    frame.render_widget(
        Paragraph::new(lines)
            .block(Block::bordered().title(title))
            .wrap(Wrap { trim: false }),
        popup,
    );
}

fn draw_session_picker(
    frame: &mut Frame<'_>,
    area: Rect,
    sessions: &[SessionSummary],
    selected: usize,
    filter: &str,
    language: Language,
) {
    let popup = centered_rect(area, 84, 78, 52, 10);
    frame.render_widget(Clear, popup);

    let title = language.text(" Filter by Session ", " 交互式会话筛选 ");
    let block = Block::bordered().title(title);
    let inner = block.inner(popup);
    frame.render_widget(block, popup);

    let [search_area, list_area] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(3)]).areas(inner);
    let search_line = format!(
        "{} {}_",
        language.text("Filter:", "筛选："),
        safe_text(filter)
    );
    frame.render_widget(
        Paragraph::new(search_line).style(Style::new().fg(Color::Yellow)),
        search_area,
    );

    let items = session_picker_items(sessions, filter);
    if items.is_empty() {
        frame.render_widget(
            Paragraph::new(language.text("No matching sessions.", "没有匹配的会话。"))
                .style(Style::new().fg(Color::DarkGray)),
            list_area,
        );
        return;
    }

    let rows = items.iter().map(|entry| match entry {
        None => Row::new([
            Cell::from(language.text("All · Today (local)", "全部 · 今日（本地时间）")),
            Cell::from("—"),
            Cell::from("—"),
            Cell::from("—"),
        ]),
        Some(session) => Row::new([
            Cell::from(safe_text(&session.session_id)),
            Cell::from(session.attempts.to_string()),
            Cell::from(dollars(session.cost_usd)),
            Cell::from(session.last_seen.as_str()),
        ]),
    });
    let headings = [
        language.text("Session", "会话 ID"),
        language.text("Reqs", "请求"),
        language.text("Spend", "花费"),
        language.text("Last active", "最近活跃"),
    ];
    let table = Table::new(
        rows,
        [
            Constraint::Fill(2),
            Constraint::Length(6),
            Constraint::Length(9),
            Constraint::Length(11),
        ],
    )
    .header(Row::new(headings).style(HEADER))
    .row_highlight_style(SELECTED)
    .highlight_symbol("▸ ");
    let mut table_state =
        TableState::default().with_selected(Some(selected.min(items.len().saturating_sub(1))));
    frame.render_stateful_widget(table, list_area, &mut table_state);
}

fn centered_rect(
    area: Rect,
    width_percent: u16,
    height_percent: u16,
    min_width: u16,
    min_height: u16,
) -> Rect {
    let width = ((u32::from(area.width) * u32::from(width_percent)) / 100) as u16;
    let width = width.max(min_width).min(area.width);
    let height = ((u32::from(area.height) * u32::from(height_percent)) / 100) as u16;
    let height = height.max(min_height).min(area.height);
    let x = area.x + area.width.saturating_sub(width) / 2;
    let y = area.y + area.height.saturating_sub(height) / 2;
    Rect::new(x, y, width, height)
}

fn request_status_label(request: &Recent, language: Language) -> String {
    if request.cancelled {
        language.text("Cancel", "已取消").into()
    } else {
        match (request.status, request.failed) {
            (Some(status), true) => format!("{status} !"),
            (Some(status), false) => status.to_string(),
            (None, true) => language.text("Error", "错误").into(),
            (None, false) => "—".into(),
        }
    }
}

fn message(frame: &mut Frame<'_>, area: Rect, message: impl Into<String>) {
    frame.render_widget(
        Paragraph::new(Span::raw(message.into()))
            .block(Block::bordered().title(" Slim "))
            .wrap(Wrap { trim: true }),
        area,
    );
}

fn health_cell(health: Option<&str>, language: Language) -> Cell<'static> {
    let key = health.unwrap_or_default().to_ascii_lowercase();
    let (label, color) = match key.as_str() {
        "closed" | "healthy" => (language.text("Closed", "正常"), Color::Green),
        "cooldown" | "cooling" => (language.text("Cooldown", "冷却中"), Color::Yellow),
        "open" => (language.text("Open", "熔断中"), Color::Red),
        "halfopen" | "half-open" | "half_open" => (language.text("Probing", "探测中"), Color::Cyan),
        _ => ("—", Color::DarkGray),
    };
    Cell::from(label).style(Style::new().fg(color))
}

fn safe_text(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect()
}

fn dollars(amount: Option<f64>) -> String {
    amount.map_or_else(|| "—".into(), |value| format!("${value:.4}"))
}

fn opt_u64(value: Option<u64>) -> String {
    value.map_or_else(|| "—".into(), |n| n.to_string())
}

fn compact_tokens(value: u64) -> String {
    if value >= 1_000_000 {
        format!("{:.1}M", value as f64 / 1_000_000.0)
    } else if value >= 1_000 {
        format!("{:.1}k", value as f64 / 1_000.0)
    } else {
        value.to_string()
    }
}

fn ratio(part: u64, total: u64) -> Option<f64> {
    (total != 0).then(|| 100.0 * part as f64 / total as f64)
}

fn reduction(before: u64, after: u64) -> Option<f64> {
    ratio(before.saturating_sub(after), before)
}
