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
    crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Cell, Paragraph, Row, Table, Wrap},
};

use self::store::{Dashboard, DashboardReader, Totals};
use crate::locale::Language;

const REFRESH_INTERVAL: Duration = Duration::from_secs(1);
const HEADER: Style = Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD);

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
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        bail!(language.text(
            "slimgate top requires an interactive terminal",
            "slimgate top 需要交互式终端",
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
    let result = monitor(&mut terminal, db_path, session, language);
    let restored = ratatui::try_restore()
        .context(language.text("Could not restore the terminal", "无法恢复终端"));
    result.and(restored)
}

fn monitor(
    terminal: &mut DefaultTerminal,
    db_path: &Path,
    session: Option<&str>,
    mut language: Language,
) -> Result<()> {
    let mut next_refresh = Instant::now();
    let mut dashboard = Ok(None);
    let mut reader = DashboardReader::new(db_path);
    loop {
        let now = Instant::now();
        if now >= next_refresh {
            dashboard = reader.read(session);
            next_refresh = now + REFRESH_INTERVAL;
        }
        terminal.draw(|frame| draw(frame, &dashboard, session, language))?;
        if event::poll(next_refresh.saturating_duration_since(Instant::now()))?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            match key.code {
                KeyCode::Char('q' | 'Q') => return Ok(()),
                KeyCode::Char('c' | 'C') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Ok(());
                }
                KeyCode::Char('l' | 'L') => {
                    language = language.toggle();
                    terminal.clear()?;
                }
                _ => {}
            }
        }
    }
}

fn draw(
    frame: &mut Frame<'_>,
    dashboard: &Result<Option<Dashboard>>,
    session: Option<&str>,
    language: Language,
) {
    let area = frame.area();
    let [main, footer] = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(area);
    frame.render_widget(
        Paragraph::new(language.text(
            "L switches to Chinese · Q or Ctrl+C quits",
            "L 切换到英文 · Q 或 Ctrl+C 退出",
        ))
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
                    "Waiting for telemetry. Start SlimGate with `slimgate start` or `slimgate wrap`.",
                    "正在等待统计数据。请运行 slimgate start 或 slimgate wrap 启动 SlimGate。",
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

    let channel_height =
        (data.channels.len().min(12) as u16 + 3).clamp(4, (main.height - 10).max(4));
    let [summary, channels, recent] = Layout::vertical([
        Constraint::Length(5),
        Constraint::Length(channel_height),
        Constraint::Min(5),
    ])
    .areas(main);
    draw_summary(frame, summary, &data.totals, session, language);
    draw_channels(frame, channels, data, language);
    draw_recent(frame, recent, data, session.is_some(), language);
}

fn draw_summary(
    frame: &mut Frame<'_>,
    area: Rect,
    totals: &Totals,
    session: Option<&str>,
    language: Language,
) {
    let title = session.map_or_else(
        || {
            language
                .text(
                    " SlimGate · Today (local) ",
                    " SlimGate · 今日（本地时间） ",
                )
                .into()
        },
        |id| {
            let scope = language.text("Session (all time)", "会话累计");
            format!(" SlimGate · {scope} {} ", safe_text(id))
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
    frame.render_widget(
        Paragraph::new(vec![
            Line::styled(spend, HEADER),
            Line::raw(savings_line),
            Line::raw(format!(
                "{} {cache}",
                language.text("Prompt cache read", "提示词缓存读取比例")
            )),
        ])
        .block(Block::bordered().title(title)),
        area,
    );
}

fn draw_channels(frame: &mut Frame<'_>, area: Rect, data: &Dashboard, language: Language) {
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
    let channel_title = language.text("All upstreams · today", "今日上游概况");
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

fn draw_recent(
    frame: &mut Frame<'_>,
    area: Rect,
    data: &Dashboard,
    session_filtered: bool,
    language: Language,
) {
    let show_session = !session_filtered && area.width >= 92;
    let rows = data.recent.iter().map(|request| {
        let status = if request.cancelled {
            language.text("Cancel", "已取消").into()
        } else {
            match (request.status, request.failed) {
                (Some(status), true) => format!("{status} !"),
                (Some(status), false) => status.to_string(),
                (None, true) => language.text("Error", "错误").into(),
                (None, false) => "—".into(),
            }
        };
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
        language.text(" Recent attempts in this session ", " 本会话最近的请求 ")
    } else {
        language.text(" Recent upstream attempts ", " 最近的上游请求 ")
    };
    let table = Table::new(rows, columns)
        .header(Row::new(headings).style(HEADER))
        .block(Block::bordered().title(title));
    frame.render_widget(table, area);
}

fn message(frame: &mut Frame<'_>, area: Rect, message: impl Into<String>) {
    frame.render_widget(
        Paragraph::new(Span::raw(message.into()))
            .block(Block::bordered().title(" SlimGate "))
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

fn ratio(part: u64, total: u64) -> Option<f64> {
    (total != 0).then(|| 100.0 * part as f64 / total as f64)
}

fn reduction(before: u64, after: u64) -> Option<f64> {
    ratio(before.saturating_sub(after), before)
}
