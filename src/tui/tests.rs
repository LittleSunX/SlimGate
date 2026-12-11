use ratatui::{
    Terminal,
    backend::TestBackend,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
};

use super::{
    KeyAction, Language, MiddleTab, Overlay, TimeRange, UiState, draw, handle_key,
    store::{Channel, Dashboard, ModelCost, Recent, SessionSummary, Totals},
};
use crate::config::{Budget, BudgetAction};

fn sample_dashboard() -> Dashboard {
    Dashboard {
        totals: Totals {
            attempts: 2,
            cost_usd: None,
            unpriced: 1,
            estimated_savings_usd: None,
            estimated_tokens_saved: 22,
            bytes_before: 100,
            bytes_after: 12,
            prompt_tokens: 1_000,
            cache_read: 250,
        },
        today_cost_usd: 8.5,
        channels: vec![Channel {
            provider: "upstream".into(),
            health: Some("cooldown".into()),
            attempts: 2,
            failed: 1,
            cancelled: 0,
            p95_ms: Some(38),
        }],
        models: vec![
            ModelCost {
                model: "claude-sonnet-4-6".into(),
                attempts: 3,
                input_tokens: 12_500,
                output_tokens: 900,
                cache_read: 8_000,
                cost_usd: Some(0.0525),
                estimated_savings_usd: Some(0.012),
            },
            ModelCost {
                model: "gemini-2.5-pro".into(),
                attempts: 1,
                input_tokens: 4_000,
                output_tokens: 200,
                cache_read: 1_000,
                cost_usd: Some(0.007),
                estimated_savings_usd: Some(0.002),
            },
        ],
        recent: vec![
            Recent {
                id: 2,
                time: "12-01 12:30".into(),
                provider: "upstream".into(),
                protocol: "anthropic".into(),
                model: "test-model".into(),
                status: Some(200),
                failed: false,
                cancelled: true,
                latency_ms: 42,
                bytes_before: 100,
                bytes_after: 12,
                estimated_tokens_saved: 22,
                estimated_savings_usd: Some(0.0012),
                input_tokens: Some(600),
                output_tokens: Some(80),
                cache_read_input_tokens: Some(400),
                cache_creation_input_tokens: Some(100),
                cost_usd: Some(0.0045),
                session_id: Some("example".into()),
                blob_paths: vec!["/home/user/.slim/blobs/deadbeef.txt".into()],
            },
            Recent {
                id: 1,
                time: "12-01 12:25".into(),
                provider: "gemini-main".into(),
                protocol: "gemini".into(),
                model: "gemini-2.5-pro".into(),
                status: Some(200),
                failed: false,
                cancelled: false,
                latency_ms: 180,
                bytes_before: 5000,
                bytes_after: 1000,
                estimated_tokens_saved: 1000,
                estimated_savings_usd: Some(0.003),
                input_tokens: Some(2000),
                output_tokens: Some(150),
                cache_read_input_tokens: Some(500),
                cache_creation_input_tokens: None,
                cost_usd: Some(0.0055),
                session_id: Some("debug-session".into()),
                blob_paths: Vec::new(),
            },
        ],
        sessions: vec![
            SessionSummary {
                session_id: "example".into(),
                attempts: 3,
                cost_usd: Some(0.0123),
                last_seen: "12-01 12:30".into(),
            },
            SessionSummary {
                session_id: "debug-session".into(),
                attempts: 1,
                cost_usd: Some(0.0055),
                last_seen: "12-01 12:25".into(),
            },
        ],
    }
}

fn render_text(terminal: &Terminal<TestBackend>) -> String {
    terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .filter_map(|cell| (cell.symbol() != " ").then_some(cell.symbol()))
        .collect()
}

fn press(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

#[test]
fn renders_complete_bilingual_labels_at_minimum_terminal_size() {
    let dashboard = Ok(Some(sample_dashboard()));
    let state = UiState::default();
    let mut terminal = Terminal::new(TestBackend::new(60, 15)).unwrap();
    for (language, labels) in [
        (
            Language::English,
            [
                "Today (local)",
                "Cooldown",
                "Est. saved",
                "88.0% fewer bytes",
            ],
        ),
        (
            Language::SimplifiedChinese,
            ["今日（本地时间）", "冷却中", "预计节省", "字节减少 88.0%"],
        ),
    ] {
        terminal.clear().unwrap();
        terminal
            .draw(|frame| draw(frame, &dashboard, &state, language))
            .unwrap();
        let text = render_text(&terminal);
        for label in labels {
            assert!(text.contains(&label.replace(' ', "")), "{label}\n{text}");
        }
        assert!(text.contains("test-model"), "{text}");
        assert!(text.contains(language.text("Cancel", "已取消")), "{text}");
    }
}

#[test]
fn supports_request_detail_models_tab_and_interactive_session_filter() {
    let data = sample_dashboard();
    let mut state = UiState::default();
    state.sync_with_dashboard(&data);
    let mut lang = Language::English;

    // 1) Open request detail on row 0 and verify tokens, compression, and blob path render.
    assert_eq!(
        handle_key(&mut state, &mut lang, press(KeyCode::Enter), Some(&data)),
        KeyAction::None
    );
    assert_eq!(state.overlay, Overlay::RequestDetail);

    let wrapped = Ok(Some(sample_dashboard()));
    let mut terminal = Terminal::new(TestBackend::new(90, 24)).unwrap();
    terminal
        .draw(|frame| draw(frame, &wrapped, &state, lang))
        .unwrap();
    let detail_text = render_text(&terminal);
    assert!(detail_text.contains("deadbeef.txt"), "{detail_text}");
    assert!(detail_text.contains("100->12B"), "{detail_text}");
    assert!(detail_text.contains("in600"), "{detail_text}");
    assert!(detail_text.contains("cache_r400"), "{detail_text}");

    // Navigate down inside detail overlay to second request (gemini-2.5-pro).
    handle_key(&mut state, &mut lang, press(KeyCode::Down), Some(&data));
    assert_eq!(state.selected_recent, 1);
    assert_eq!(state.selected_recent_id, Some(1));
    terminal
        .draw(|frame| draw(frame, &wrapped, &state, lang))
        .unwrap();
    assert!(render_text(&terminal).contains("gemini-2.5-pro"));

    // Close detail overlay and switch middle tab to Models cost aggregation.
    handle_key(&mut state, &mut lang, press(KeyCode::Esc), Some(&data));
    assert_eq!(state.overlay, Overlay::None);
    handle_key(
        &mut state,
        &mut lang,
        press(KeyCode::Char('m')),
        Some(&data),
    );
    assert_eq!(state.middle_tab, MiddleTab::Models);
    terminal.clear().unwrap();
    terminal
        .draw(|frame| draw(frame, &wrapped, &state, Language::SimplifiedChinese))
        .unwrap();
    let models_text = render_text(&terminal);
    assert!(models_text.contains("按模型费用聚合"), "{models_text}");
    assert!(models_text.contains("claude-sonnet-4-6"), "{models_text}");
    assert!(models_text.contains("$0.0525"), "{models_text}");

    // Open interactive session picker, type filter "debug", and apply with Enter.
    handle_key(
        &mut state,
        &mut lang,
        press(KeyCode::Char('s')),
        Some(&data),
    );
    assert!(matches!(state.overlay, Overlay::SessionPicker { .. }));
    for ch in "debug".chars() {
        handle_key(&mut state, &mut lang, press(KeyCode::Char(ch)), Some(&data));
    }
    terminal.clear().unwrap();
    terminal
        .draw(|frame| draw(frame, &wrapped, &state, Language::English))
        .unwrap();
    let picker_text = render_text(&terminal);
    assert!(picker_text.contains("debug-session"), "{picker_text}");
    assert!(!picker_text.contains("example"), "{picker_text}");

    assert_eq!(
        handle_key(&mut state, &mut lang, press(KeyCode::Enter), Some(&data)),
        KeyAction::RefreshNow
    );
    assert_eq!(state.session.as_deref(), Some("debug-session"));
    assert_eq!(state.overlay, Overlay::None);

    // Pressing 'c' clears active session filter.
    assert_eq!(
        handle_key(
            &mut state,
            &mut lang,
            press(KeyCode::Char('c')),
            Some(&data)
        ),
        KeyAction::RefreshNow
    );
    assert_eq!(state.session, None);
}

#[test]
fn toggles_time_range_and_renders_live_budget_progress_bar() {
    let data = sample_dashboard();
    let budget = Budget {
        daily_usd: Some(10.0),
        session_usd: Some(2.0),
        action: BudgetAction::FallbackTier,
        fallback_min_tier: 2,
    };
    let mut state = UiState::new(None, Some(budget));
    state.sync_with_dashboard(&data);
    let mut lang = Language::English;

    assert_eq!(state.time_range, TimeRange::Today);
    assert_eq!(
        handle_key(
            &mut state,
            &mut lang,
            press(KeyCode::Char('t')),
            Some(&data)
        ),
        KeyAction::RefreshNow
    );
    assert_eq!(state.time_range, TimeRange::Days7);

    let wrapped = Ok(Some(sample_dashboard()));
    let mut terminal = Terminal::new(TestBackend::new(86, 20)).unwrap();
    terminal
        .draw(|frame| draw(frame, &wrapped, &state, Language::English))
        .unwrap();
    let en = render_text(&terminal);
    assert!(en.contains("Last7days"), "{en}");
    assert!(en.contains("Dailybudget"), "{en}");
    assert!(en.contains("85%"), "{en}");
    assert!(en.contains("$8.50/$10.00"), "{en}");
    assert!(en.contains("fallback"), "{en}");

    assert_eq!(
        handle_key(
            &mut state,
            &mut lang,
            press(KeyCode::Char('T')),
            Some(&data)
        ),
        KeyAction::RefreshNow
    );
    assert_eq!(state.time_range, TimeRange::Days30);
    terminal.clear().unwrap();
    terminal
        .draw(|frame| draw(frame, &wrapped, &state, Language::SimplifiedChinese))
        .unwrap();
    let zh = render_text(&terminal);
    assert!(zh.contains("最近30天"), "{zh}");
    assert!(zh.contains("今日预算"), "{zh}");
    assert!(zh.contains("85%"), "{zh}");
    assert!(zh.contains("降级"), "{zh}");

    assert_eq!(
        handle_key(
            &mut state,
            &mut lang,
            press(KeyCode::Char('t')),
            Some(&data)
        ),
        KeyAction::RefreshNow
    );
    assert_eq!(state.time_range, TimeRange::Today);
}
