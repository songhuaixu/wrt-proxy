use super::{Effect, Input, Page, move_row};

pub(crate) struct Help {
    pub top: usize,
    pub rows: &'static [(&'static str, &'static str)],
}

pub(crate) const COMMON_KEYS: &[(&str, &str)] = &[
    ("1–5 / Tab", "切换页面"),
    ("Esc / ?", "关闭帮助"),
    ("Q", "退出面板"),
];

impl Help {
    pub(super) fn open(page: Page, details: bool, groups: bool) -> Self {
        let rows: &'static [(&str, &str)] = if details {
            &[
                ("T", "测试这个节点的延迟"),
                ("J/K", "上下查看完整名称"),
                ("N/P", "向下或向上跳 10 行"),
            ]
        } else {
            match page {
                Page::Overview => &[("V", "管理内网 VPN"), ("R", "刷新首页状态")],
                Page::Nodes if groups => &[
                    ("B / Esc", "返回分组列表"),
                    ("← / →", "切换分组与成员焦点"),
                    ("L", "查看订阅节点和延迟"),
                    ("/", "搜索当前分组的成员"),
                    ("G", "定位当前生效成员"),
                    ("I", "查看完整名称和出口链路"),
                    ("T", "单独测试选中节点的延迟"),
                    ("J/K", "上下选择分组或成员"),
                    ("N/P", "向下或向上跳 10 行"),
                    ("Enter", "打开分组或确认切换成员"),
                    ("R", "只刷新当前列表"),
                ],
                Page::Nodes => &[
                    ("B", "打开分组列表"),
                    ("/", "搜索节点"),
                    ("S", "切换列表排序"),
                    ("X", "查询订阅节点的出口 IP 和评分"),
                    ("G", "定位当前节点"),
                    ("I", "查看选中节点详情"),
                    ("E", "仅补查缺少评分的节点"),
                    ("J/K", "上下选择节点"),
                    ("N/P", "向下或向上跳 10 行"),
                    ("Enter", "展开或折叠同出口节点，或确认切换节点"),
                    ("R", "刷新节点列表"),
                ],
                Page::Subscriptions => &[
                    ("A", "添加备用订阅"),
                    ("D", "删除选中的备用订阅"),
                    ("U", "更新当前订阅的节点"),
                    ("I", "查看选中订阅的流量和到期时间"),
                    ("J/K", "上下选择订阅"),
                    ("N/P", "向下或向上跳 10 行"),
                    ("Enter", "确认切换订阅"),
                    ("R", "刷新订阅列表"),
                ],
                Page::Diagnostics => &[
                    ("Enter", "打开诊断或分流命中查询"),
                    ("R", "刷新可用内存或重查目标"),
                    ("G", "从命中结果定位策略组"),
                    ("H", "打开本次会话的查询历史"),
                    ("W", "最多观察 5 秒，首次命中即停"),
                    ("I", "查看命中规则的来源"),
                    ("↑↓ / ←→", "浏览诊断结果"),
                ],
                Page::More => &[
                    ("J/K", "上下选择命令"),
                    ("N/P", "向下或向上跳 10 行"),
                    ("Enter", "打开选中的命令"),
                ],
                Page::Vpn => &[
                    ("J/K", "选择连接或断开"),
                    ("Enter", "打开操作确认"),
                    ("R", "验证完成后刷新内网 VPN 状态"),
                ],
            }
        };
        Self { top: 0, rows }
    }

    pub(super) fn scroll(&mut self, input: Input) -> Effect {
        if move_row(
            &mut self.top,
            (self.rows.len() + COMMON_KEYS.len()).saturating_sub(1),
            input,
        ) {
            Effect::Redraw
        } else {
            Effect::None
        }
    }
}

pub(crate) struct NodeDetails {
    pub index: usize,
    pub top: usize,
    pub latency: Latency,
}

pub(crate) enum Latency {
    Idle,
    Testing,
    Measured(u32),
    Failed(String),
}
