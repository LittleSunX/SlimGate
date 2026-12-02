use ratatui::{Terminal, backend::TestBackend};

use super::{
    Language, draw,
    store::{Channel, Dashboard, Recent, Totals},
};

#[test]
fn renders_complete_bilingual_labels_at_minimum_terminal_size() {
    let dashboard = Ok(Some(Dashboard {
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
        channels: vec![Channel {
            provider: "upstream".into(),
            health: Some("cooldown".into()),
            attempts: 2,
            failed: 1,
            cancelled: 0,
            p95_ms: Some(38),
        }],
        recent: vec![Recent {
            time: "12-01 12:30".into(),
            provider: "upstream".into(),
            model: "test-model".into(),
            status: Some(200),
            failed: false,
            cancelled: true,
            bytes_before: 100,
            bytes_after: 12,
            session_id: Some("example".into()),
        }],
    }));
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
            .draw(|frame| draw(frame, &dashboard, None, language))
            .unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .filter_map(|cell| (cell.symbol() != " ").then_some(cell.symbol()))
            .collect::<String>();
        for label in labels {
            assert!(text.contains(&label.replace(' ', "")), "{label}\n{text}");
        }
        assert!(text.contains("test-model"), "{text}");
        assert!(text.contains(language.text("Cancel", "已取消")), "{text}");
    }
}
