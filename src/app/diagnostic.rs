use super::command::CommandResult;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Severity {
    Passed,
    Warning,
    Failed,
}

pub(crate) struct Summary {
    pub title: &'static str,
    pub first_failed: Option<String>,
    pub hint: &'static str,
    pub severity: Severity,
}

pub(crate) struct DiagnosticResult {
    pub report: CommandResult,
    pub summary: Summary,
}

impl DiagnosticResult {
    pub(super) fn new(report: CommandResult) -> Self {
        let summary = Summary::read(&report.text, report.success);
        Self { report, summary }
    }
}

impl Summary {
    fn read(report: &str, completed: bool) -> Self {
        use Severity::{Failed, Passed, Warning};

        let (facts, conclusions) = report
            .rsplit_once("===== 诊断结论 =====\n")
            .unwrap_or((report, ""));
        let conclusion = field(conclusions, "DIAGNOSIS=");
        let first_failed = field(conclusions, "FIRST_FAILED=")
            .map(|line| line.chars().take(32).collect::<String>());
        let proxy = field(facts, "PROXY_CORE=");
        let dns_stale = field(facts, "DNS_STALE=") == Some("YES");
        let (title, hint, severity) = if dns_stale {
            (
                "本机 DNS 转发目标未运行",
                "检查 Mihomo 进程和 DNS 转发地址",
                Failed,
            )
        } else {
            match (conclusion, proxy, completed) {
                (Some("LOCAL_DNS"), _, _) => ("本机 DNS 异常", "检查 dnsmasq 是否在监听", Failed),
                (Some("NO_DEFAULT_ROUTE"), _, _) => {
                    ("缺少 IPv4 默认路由", "检查 WAN 地址和默认网关", Failed)
                }
                (Some("WAN_GATEWAY"), _, _) => {
                    ("WAN 网关不可达", "检查 WAN 网线和上级路由", Failed)
                }
                (Some("WAN_UPSTREAM"), _, _) => (
                    "公网 IPv4 探测未通过",
                    "结合 DNS 和 HTTPS 核对上级路由",
                    Warning,
                ),
                (Some("DNS_UPSTREAM"), _, _) => {
                    ("本机和上游 DNS 均失败", "检查上游 DNS 地址和通路", Failed)
                }
                (Some("ROUTER_HTTPS"), _, _) => (
                    "路由器 HTTPS 未通过",
                    "检查出口连通、证书和系统时间",
                    Failed,
                ),
                (_, Some("STOPPED"), _) => ("代理核心未运行", "检查 Mihomo 进程和启动日志", Failed),
                (_, Some("UNREACHABLE"), _) => (
                    "代理控制接口不可读",
                    "检查 Mihomo 控制地址和服务状态",
                    Warning,
                ),
                (Some("ROUTER_OK"), _, true) if first_failed.is_some() => (
                    "HTTPS 通过，探测有异常",
                    "结合原始报告判断失败探测",
                    Warning,
                ),
                (Some("ROUTER_OK"), _, true) => (
                    "路由器连通通过",
                    "客户端仍断网时检查本机 DNS 和代理",
                    Passed,
                ),
                (_, _, false) => ("失败", "诊断未完成，查看原始输出", Failed),
                _ => ("结果待确认", "查看原始输出核对探测结果", Warning),
            }
        };
        Self {
            title,
            first_failed,
            hint,
            severity,
        }
    }
}

fn field<'a>(report: &'a str, prefix: &str) -> Option<&'a str> {
    report.lines().rev().find_map(|line| {
        line.strip_prefix(prefix)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    })
}

#[cfg(test)]
mod tests;
#[derive(Clone, Copy)]
pub(crate) enum Action {
    Diagnose,
    History,
    RouteMatch,
}

impl Action {
    pub(crate) fn items(has_history: bool) -> &'static [Self] {
        if has_history {
            &[Self::Diagnose, Self::History, Self::RouteMatch]
        } else {
            &[Self::Diagnose, Self::RouteMatch]
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Diagnose => "运行网络诊断",
            Self::History => "查看上次诊断结果",
            Self::RouteMatch => "分流命中查询",
        }
    }
}
