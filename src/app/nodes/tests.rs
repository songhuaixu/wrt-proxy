use super::*;
use crate::backend::{Node, SelectionMode};

fn fixture() -> NodeList {
    NodeList {
        snapshot: "test".into(),
        nodes: [
            ("Tokyo West", false, Some(48)),
            ("Tokyo East", true, Some(24)),
            ("Tokyo Relay", true, Some(9)),
            ("Berlin", true, None),
        ]
        .into_iter()
        .map(|(label, alive, delay_ms)| Node {
            label: label.into(),
            alive,
            delay_ms,
            delay_at: None,
        })
        .collect(),
    }
}

#[test]
fn sorting_uses_original_indices_and_keeps_missing_latency_last() {
    let list = fixture();
    let mut browser = NodeBrowser::default();
    browser.update(&list);
    let mut cursor = 1;
    for expected in [[1, 2, 3, 0], [2, 1, 0, 3], [0, 1, 2, 3]] {
        assert_eq!(
            browser.input(&Input::SortNodes, &list, &mut cursor),
            Some(Effect::Redraw)
        );
        assert_eq!(browser.row(0), Some(Row::Automatic));
        for (offset, index) in expected.into_iter().enumerate() {
            assert_eq!(browser.row(offset + 1), Some(Row::Node(index)));
        }
        assert_eq!(browser.row(cursor), Some(Row::Node(0)));
    }
}

#[test]
fn queries_are_bounded_unicode_and_escape_restores_automatic_row() {
    let list = fixture();
    let mut browser = NodeBrowser::default();
    browser.update(&list);
    let mut cursor = 0;
    browser.input(&Input::SearchNodes, &list, &mut cursor);
    assert_eq!(browser.search.label(), "搜索节点");
    browser.input(&Input::Paste("TOKYO\r\n".into()), &list, &mut cursor);
    assert_eq!(browser.len(), 3);
    browser.input(&Input::Character('界'), &list, &mut cursor);
    assert_eq!(browser.len(), 0);
    assert_eq!(browser.row(0), None);
    browser.input(&Input::DeletePrevious, &list, &mut cursor);
    assert_eq!(browser.len(), 3);

    for input in [
        Input::Paste("a\nb".into()),
        Input::Paste("长".repeat(128)),
        Input::PasteTooLong,
    ] {
        browser.input(&input, &list, &mut cursor);
        assert_eq!(browser.search.label(), "限单行 128 字节");
        assert_eq!(browser.search.query, "TOKYO");
    }
    browser.input(&Input::Enter, &list, &mut cursor);
    assert!(!browser.search.editing);
    assert_eq!(browser.position(Row::Automatic), None);
    assert_eq!(browser.row(0), Some(Row::Node(0)));
    browser.input(&Input::Cancel, &list, &mut cursor);
    assert_eq!(browser.row(0), Some(Row::Automatic));
    assert_eq!(browser.len(), 5);
}

#[test]
fn the_current_marker_requires_a_unique_clean_label_from_a_fresh_read() {
    let mut list = fixture();
    let mut browser = NodeBrowser::default();
    let proxy = |name: &str| ProxySelection {
        node: Some(name.into()),
        mode: SelectionMode::Auto,
    };

    browser.mark_current(&list, &Reading::Fresh(proxy("Berlin")));
    assert_eq!(browser.current, Some(3));
    browser.mark_current(&list, &Reading::Stale(proxy("Berlin")));
    assert_eq!(browser.current, None);

    for name in ["[已隐藏]", "Normalized?", "Another�", ""] {
        list.nodes[3].label = name.into();
        browser.mark_current(&list, &Reading::Fresh(proxy(name)));
        assert_eq!(browser.current, None);
    }
    list.nodes[3].label = "Tokyo Relay".into();
    browser.mark_current(&list, &Reading::Fresh(proxy("Tokyo Relay")));
    assert_eq!(browser.current, None);
}

#[test]
fn shared_exit_rows_expand_and_restore_the_current_node() {
    let mut list = fixture();
    list.nodes[1].label.push_str(" | 2x");
    list.nodes[2].label.push_str(" | 0.5× [A]");
    let mut browser = NodeBrowser::default();
    browser.update(&list);
    assert!(browser.retry_request().is_err());

    let shared = "8.8.8.8".parse().unwrap();
    let score = ScoreRow {
        ip: Some(shared),
        score: Some(0),
        ..ScoreRow::default()
    };
    let batch = ScoreBatch {
        snapshot: list.snapshot.clone(),
        rows: vec![ScoreRow::default(), score, score, ScoreRow::default()],
        checked: 4,
        rate_limited: false,
        blocked: false,
    };
    let mut cursor = 2;
    browser.attach_scores(&list, batch, &mut cursor);
    assert_eq!(browser.row(cursor), Some(Row::Exit(1, 2)));
    assert_eq!(browser.len(), 4);

    browser.input(&Input::Enter, &list, &mut cursor);
    assert!(browser.expanded(shared));
    assert_eq!(browser.row(cursor + 2), Some(Row::Node(2)));
    browser.input(&Input::Enter, &list, &mut cursor);
    assert!(!browser.expanded(shared));

    browser.current = Some(2);
    cursor = browser.locate(&list).unwrap();
    assert_eq!(browser.row(cursor), Some(Row::Node(2)));
    assert_eq!(browser.locate(&list), Some(cursor));

    browser.input(&Input::SortNodes, &list, &mut cursor);
    assert!(browser.multiplier_order());
    assert_eq!(browser.row(1), Some(Row::Node(2)));
    assert_eq!(browser.row(2), Some(Row::Node(1)));
    assert!(matches!(
        browser.retry_request(),
        Ok(Request::RetryNodeScores(_))
    ));

    list.snapshot.push('a');
    browser.update(&list);
    assert!(!browser.has_scores());
    assert!(!browser.expanded(shared));
}
