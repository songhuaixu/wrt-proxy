use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Margin, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Wrap};

use crate::app::{Dashboard, Reading};
use crate::backend::{DashboardLocal, VpnPhase};

use super::theme::{ACCENT, MUTED, RAIL, SURFACE, TEXT, WARNING, strong};
use super::{field, rows, selection, selection_mode, selection_name, visible_name};

pub(super) fn overview(frame: &mut Frame<'_>, area: Rect, data: &Dashboard, compact: bool) {
    if !compact {
        desktop_overview(frame, area, data);
        return;
    }
    let (split, mihomo) = status(&data.local);
    let lines = [
        Line::from_iter([
            Span::raw("分流 "),
            Span::styled(split, local_style(&data.local, |local| local.active)),
            Span::raw("  Mihomo "),
            Span::styled(mihomo, local_style(&data.local, |local| local.mihomo)),
        ]),
        Line::from_iter([
            Span::raw("节点 "),
            Span::styled(selection(&data.proxy, area.width), strong(ACCENT)),
        ]),
        Line::from_iter([
            Span::raw("内网 VPN "),
            Span::styled(vpn_value(&data.vpn), vpn_style(&data.vpn)),
            Span::raw("  "),
            Span::styled("V 管理", strong(ACCENT)),
        ]),
        Line::from_iter([
            Span::raw("当前订阅 "),
            Span::styled(subscription(data, area.width), strong(TEXT)),
        ]),
    ];
    frame.render_widget(Paragraph::new(Vec::from(lines)), area);
}

fn desktop_overview(frame: &mut Frame<'_>, area: Rect, data: &Dashboard) {
    let [route, _, services, _] = Layout::vertical([
        Constraint::Length(6),
        Constraint::Length(1),
        Constraint::Length(3),
        Constraint::Min(0),
    ])
    .areas(area);

    frame.buffer_mut().set_style(route, Style::new().bg(RAIL));
    let [split_area, to_mihomo, mihomo_area, to_node, node_area] = Layout::horizontal([
        Constraint::Length(16),
        Constraint::Length(5),
        Constraint::Length(17),
        Constraint::Length(5),
        Constraint::Min(0),
    ])
    .areas(route.inner(Margin::new(2, 1)));

    let (split, mihomo) = local_values(&data.local);
    let age = if matches!(data.local, Reading::Loading(Some(_)) | Reading::Stale(_)) {
        "上次读取"
    } else {
        ""
    };
    for (area, title, value, style) in [
        (
            split_area,
            "分流",
            split,
            local_style(&data.local, |local| local.active),
        ),
        (
            mihomo_area,
            "Mihomo",
            mihomo,
            local_style(&data.local, |local| local.mihomo),
        ),
    ] {
        frame.render_widget(
            Paragraph::new(vec![
                Line::raw(title),
                Line::styled(value, style),
                Line::styled(age, strong(WARNING)),
            ]),
            area,
        );
    }

    let local_ready = matches!(&data.local, Reading::Fresh(local) if local.active && local.mihomo);
    let node_ready = matches!(&data.proxy, Reading::Fresh(proxy) if proxy.node.is_some());
    for (area, ready) in [
        (to_mihomo, local_ready),
        (to_node, local_ready && node_ready),
    ] {
        let (arrow, color) = if ready {
            ("━▶", ACCENT)
        } else {
            ("┄┄", MUTED)
        };
        frame.render_widget(
            Paragraph::new(vec![
                Line::default(),
                Line::styled(arrow, Style::new().fg(color)),
            ]),
            area,
        );
    }

    let (mode, name, node_age) = match &data.proxy {
        Reading::Fresh(node) => (Some(node.mode), selection_name(node, node_area.width), ""),
        Reading::Loading(Some(node)) | Reading::Stale(node) => (
            Some(node.mode),
            selection_name(node, node_area.width),
            "上次读取",
        ),
        Reading::Loading(None) => (None, "读取中".into(), ""),
        Reading::Unknown => (None, "未知".into(), ""),
    };
    let mut node = vec![Span::styled(name, strong(TEXT))];
    if let Some(mode) = mode {
        node.insert(
            0,
            Span::styled(format!("{} ", selection_mode(mode)), strong(ACCENT)),
        );
    }
    frame.render_widget(
        Paragraph::new(vec![
            Line::raw("当前节点"),
            Line::from(node),
            Line::styled(node_age, strong(WARNING)),
        ]),
        node_area,
    );

    let [vpn, profile] = Layout::horizontal([Constraint::Fill(1), Constraint::Fill(1)])
        .spacing(1)
        .areas(services);
    for panel in [vpn, profile] {
        frame
            .buffer_mut()
            .set_style(panel, Style::new().bg(SURFACE));
    }
    frame.render_widget(
        Paragraph::new(vec![
            Line::from_iter([
                Span::raw("内网 VPN "),
                Span::styled(vpn_value(&data.vpn), vpn_style(&data.vpn)),
            ]),
            Line::styled("V 管理", strong(ACCENT)),
        ]),
        vpn.inner(Margin::new(2, 0)),
    );
    frame.render_widget(
        Paragraph::new(vec![
            Line::styled("当前订阅", Style::new().fg(MUTED)),
            Line::styled(subscription(data, profile.width), strong(TEXT)),
        ]),
        profile.inner(Margin::new(2, 0)),
    );
}

fn local_style(reading: &Reading<DashboardLocal>, enabled: fn(&DashboardLocal) -> bool) -> Style {
    let color = match reading {
        Reading::Fresh(local) if enabled(local) => ACCENT,
        Reading::Loading(Some(_)) | Reading::Stale(_) => WARNING,
        _ => MUTED,
    };
    strong(color)
}

fn subscription(data: &Dashboard, width: u16) -> String {
    field(&data.local, |local| {
        if local.subscription.is_empty() {
            "未知".into()
        } else {
            visible_name(&local.subscription, width)
        }
    })
}

fn vpn_value(phase: &Reading<VpnPhase>) -> String {
    field(phase, |phase| vpn_label(*phase).into())
}

fn vpn_style(phase: &Reading<VpnPhase>) -> Style {
    let color = match phase {
        Reading::Fresh(VpnPhase::Connected) => ACCENT,
        Reading::Fresh(VpnPhase::Connecting | VpnPhase::Disconnecting)
        | Reading::Loading(Some(_))
        | Reading::Stale(_) => WARNING,
        _ => MUTED,
    };
    strong(color)
}

fn status(reading: &Reading<DashboardLocal>) -> (String, &'static str) {
    let (split, mihomo) = local_values(reading);
    (field(reading, |_| split.into()), mihomo)
}

fn local_values(reading: &Reading<DashboardLocal>) -> (&'static str, &'static str) {
    match reading {
        Reading::Loading(None) => ("读取中", "读取中"),
        Reading::Unknown => ("未知", "未知"),
        Reading::Fresh(local) | Reading::Loading(Some(local)) | Reading::Stale(local) => (
            if local.active {
                "已启用"
            } else {
                "已停止"
            },
            if local.mihomo {
                "运行中"
            } else {
                "未运行"
            },
        ),
    }
}

pub(super) fn vpn(frame: &mut Frame<'_>, area: Rect, phase: &Reading<VpnPhase>, cursor: usize) {
    let [status, items, hint] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(2),
        Constraint::Min(0),
    ])
    .areas(area);
    frame.render_widget(
        Paragraph::new(Line::from_iter([
            Span::raw("内网 VPN "),
            Span::styled(vpn_value(phase), vpn_style(phase)),
        ])),
        status,
    );
    let note = match phase {
        Reading::Fresh(VpnPhase::NotInstalled) => {
            frame.render_widget(
                Paragraph::new(crate::core::VPN_MISSING)
                    .style(strong(MUTED))
                    .wrap(Wrap { trim: true }),
                items,
            );
            return;
        }
        Reading::Fresh(VpnPhase::Connecting) => Some("如需二次验证，完成后按 R"),
        _ => None,
    };
    let actions = ["连接内网 VPN", "断开内网 VPN"];
    rows(frame, items, cursor, actions.len(), |index| {
        actions[index].into()
    });
    if let Some(note) = note {
        frame.render_widget(Paragraph::new(note).style(strong(WARNING)), hint);
    }
}

fn vpn_label(phase: VpnPhase) -> &'static str {
    match phase {
        VpnPhase::Connected => "已连接",
        VpnPhase::Connecting => "连接中",
        VpnPhase::Disconnected => "未连接",
        VpnPhase::Disconnecting => "断开中",
        VpnPhase::NotInstalled => "未安装",
        VpnPhase::Unknown => "未知",
    }
}
