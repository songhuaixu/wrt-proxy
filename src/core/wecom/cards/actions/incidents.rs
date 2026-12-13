use std::path::Path;

use super::{Action, Read, View, Write};
use crate::core::wecom::{
    delivery, format_time,
    history::{self, Filter, Incident},
    now, status,
};

pub(super) fn alert(name: &str, incident: Incident, content: &str) -> View {
    View::new(format!("{name}告警"), content)
        .field("事件编号", incident.id())
        .log_times()
        .button("立即复测", Action::Read(Read::Recheck(incident)))
        .button("查看上次正常", Action::Read(Read::FollowUp(incident)))
        .button("标记已处理", Action::Preview(Write::Handle(incident)))
        .button("静音 30 分钟", Action::Preview(Write::Mute(incident)))
        .button(
            "故障时间线",
            Action::Read(Read::History(Filter::fault(incident.service), 0)),
        )
        .menu()
}

pub(super) fn follow_up(root: &Path, incident: Incident) -> Result<View, String> {
    let details = history::follow_up(root, incident)?;
    let muted_until = delivery::muted_until(root, incident.service);
    let mut view = View::new(
        format!("{} · 故障跟进", details.label),
        details.phase.label(),
    )
    .field("事件编号", incident.id())
    .field("开始时间", format_time(root, incident.started))
    .field(
        "上次正常",
        details
            .last_good
            .map_or_else(|| "无采样记录".into(), |at| format_time(root, at)),
    )
    .field(
        "处理状态",
        details.handled_at.map_or_else(
            || "待处理".into(),
            |at| format!("已处理 · {}", format_time(root, at)),
        ),
    )
    .field(
        "投递状态",
        muted_until.map_or_else(
            || "正常投递".into(),
            |at| format!("静音至 {}", format_time(root, at)),
        ),
    )
    .button("立即复测", Action::Read(Read::Recheck(incident)));
    if details.handled_at.is_none() {
        view = view.button("标记已处理", Action::Preview(Write::Handle(incident)));
    }
    if muted_until.is_none() {
        view = view.button("静音 30 分钟", Action::Preview(Write::Mute(incident)));
    }
    Ok(view
        .button(
            "故障时间线",
            Action::Read(Read::History(Filter::fault(incident.service), 0)),
        )
        .menu())
}

pub(super) fn recheck(root: &Path, incident: Incident) -> Result<View, String> {
    let details = history::follow_up(root, incident)?;
    let result = match incident.group {
        Some(key) => crate::core::wecom::switches::recheck(root, key),
        None => status::recheck(root, incident.service),
    };
    let next = match incident.service {
        0 | 4 => ("查看内网 VPN", Read::Vpn),
        2 => ("查看内存", Read::Memory),
        3 => ("对比备用节点", Read::RecommendMain),
        _ => ("完整网络诊断", Read::Diagnose),
    };
    Ok(View::new(format!("{} · 复测", details.label), result)
        .field("复测时间", format_time(root, now()))
        .button("故障详情", Action::Read(Read::FollowUp(incident)))
        .button(next.0, Action::Read(next.1))
        .menu())
}

pub(super) fn weekly(root: &Path) -> Result<View, String> {
    let (totals, damaged) = history::weekly(root, &status::NETWORK_SERVICES)?;
    let note = if damaged {
        "按可读取的记录统计。部分历史损坏。"
    } else {
        "统计已记录的故障。最长时长按周期内已恢复记录计算。"
    };
    let mut view = View::new("最近 7 天网络周报", note);
    for (service, total) in status::NETWORK_SERVICES.into_iter().zip(totals) {
        let label = status::label(service);
        let longest = total.longest_recovered.map_or_else(
            || "—".into(),
            |seconds| {
                if seconds >= 3600 {
                    format!("{}时{}分", seconds / 3600, seconds % 3600 / 60)
                } else if seconds >= 60 {
                    format!("{}分{}秒", seconds / 60, seconds % 60)
                } else {
                    format!("{seconds}秒")
                }
            },
        );
        view = view
            .field(
                label,
                format!(
                    "{}次 · 最长{longest} · 待恢复{}",
                    total.count, total.unresolved
                ),
            )
            .button(
                format!("{label}时间线"),
                Action::Read(Read::History(Filter::fault(service), 0)),
            );
    }
    Ok(view
        .button("告警与历史", Action::Page(super::Page::History))
        .menu())
}
