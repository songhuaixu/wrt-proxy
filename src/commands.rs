use std::fmt;
use std::time::Duration;

pub(crate) const MAX_FIELD_BYTES: usize = 4096;

pub(crate) struct Field {
    pub label: &'static str,
    pub masked: bool,
}

const NAME: Field = Field {
    label: "订阅名称",
    masked: false,
};
const NEW_NAME: Field = Field {
    label: "新订阅名称",
    masked: false,
};
const URL: Field = Field {
    label: "HTTP(S) 订阅 URL",
    masked: true,
};
const USAGE: Field = Field {
    label: "订阅统计（单行）",
    masked: true,
};
const NODE_NAME: Field = Field {
    label: "完整节点名称",
    masked: true,
};
const ACTION_ID: Field = Field {
    label: "企微动作 ID",
    masked: false,
};
const PERMISSION: Field = Field {
    label: "取值（off、admin 或 members）",
    masked: false,
};

enum Runtime {
    Read,
    LongRead(u64),
    Write,
}

pub(crate) struct Action {
    pub group: &'static str,
    pub title: &'static str,
    pub fields: &'static [Field],
    pub confirm: bool,
    argv: &'static [&'static str],
    runtime: Runtime,
}

impl Action {
    pub(crate) fn is_read(&self) -> bool {
        !matches!(self.runtime, Runtime::Write)
    }
}

const READ: Action = Action {
    group: "",
    title: "",
    fields: &[],
    confirm: false,
    argv: &[],
    runtime: Runtime::Read,
};
const WRITE: Action = Action {
    confirm: true,
    runtime: Runtime::Write,
    ..READ
};

macro_rules! action {
    ($defaults:ident, $group:expr, $title:expr, $argv:expr $(, $field:ident = $value:expr)* $(,)?) => {
        Action { group: $group, title: $title, argv: $argv, $($field: $value,)* ..$defaults }
    };
}

const PROXY: &str = "分流";
const BOOT: &str = "开机自启";
const SUBS: &str = "订阅";
const MONITOR: &str = "监控";
const VPN: &str = "内网 VPN";
const DIAGNOSTICS: &str = "诊断";
const WECOM: &str = "企微";

pub(crate) const ACTIONS: &[Action] = &[
    action!(READ, PROXY, "查看状态", &["status"]),
    action!(WRITE, PROXY, "启动分流", &["start"]),
    action!(WRITE, PROXY, "停止分流", &["stop"]),
    action!(READ, BOOT, "查看开机自启", &["autostart", "status"]),
    action!(WRITE, BOOT, "启用开机自启", &["autostart", "enable"]),
    action!(WRITE, BOOT, "关闭开机自启", &["autostart", "disable"]),
    action!(READ, SUBS, "订阅和代理组摘要", &["subscription"]),
    action!(
        READ,
        SUBS,
        "订阅详情和流量",
        &["subscription", "list"],
        runtime = Runtime::LongRead(90)
    ),
    action!(
        READ,
        SUBS,
        "订阅名称列表",
        &["subscription", "list", "--names"]
    ),
    action!(
        READ,
        SUBS,
        "显示订阅 URL（包含凭据）",
        &["subscription", "url"],
        confirm = true
    ),
    action!(
        WRITE,
        SUBS,
        "新增备用订阅",
        &["tui-api", "v1", "add-subscription"],
        fields = &[NAME, URL]
    ),
    action!(
        WRITE,
        SUBS,
        "替换当前订阅地址",
        &["tui-api", "v1", "set-subscription"],
        fields = &[URL]
    ),
    action!(WRITE, SUBS, "刷新当前订阅", &["subscription", "update"]),
    action!(
        WRITE,
        SUBS,
        "切换已保存订阅",
        &["subscription", "use"],
        fields = &[NAME]
    ),
    action!(
        WRITE,
        SUBS,
        "重命名当前订阅",
        &["subscription", "rename"],
        fields = &[NEW_NAME]
    ),
    action!(
        WRITE,
        SUBS,
        "导入订阅统计",
        &["subscription", "import-info"],
        fields = &[NAME, USAGE]
    ),
    action!(
        READ,
        SUBS,
        "按设备查看代理流量（7 天）",
        &["usage", "show", "--days", "7"]
    ),
    action!(READ, MONITOR, "查看内存详情", &["memory"]),
    action!(WRITE, MONITOR, "记录一次内存样本", &["memory-log"]),
    action!(READ, MONITOR, "查看监控状态", &["monitor", "status"]),
    action!(WRITE, MONITOR, "启动定时内存监控", &["monitor", "start"]),
    action!(WRITE, MONITOR, "停止定时内存监控", &["monitor", "stop"]),
    action!(READ, MONITOR, "查看内存监控日志", &["monitor", "log"]),
    action!(WRITE, VPN, "连接内网 VPN", &["vpn", "connect"]),
    action!(WRITE, VPN, "断开内网 VPN", &["vpn", "disconnect"]),
    action!(
        READ,
        VPN,
        "查看内网 VPN SOCKS 入口",
        &["vpn", "socks", "status"]
    ),
    action!(
        WRITE,
        VPN,
        "开启内网 VPN SOCKS 入口",
        &["vpn", "socks", "enable"]
    ),
    action!(
        WRITE,
        VPN,
        "关闭内网 VPN SOCKS 入口",
        &["vpn", "socks", "disable"]
    ),
    action!(
        READ,
        VPN,
        "显示 Clash 客户端配置（含密码）",
        &["vpn", "socks", "show"],
        confirm = true
    ),
    action!(READ, DIAGNOSTICS, "检查 LAN / WAN 网段", &["check"]),
    action!(
        READ,
        DIAGNOSTICS,
        "网络诊断",
        &["diagnose"],
        runtime = Runtime::LongRead(180)
    ),
    action!(READ, DIAGNOSTICS, "检查防火墙规则语法", &["render-check"]),
    action!(READ, WECOM, "查看企微机器人动作", &["wecom", "actions"]),
    action!(
        WRITE,
        WECOM,
        "设置企微机器人动作",
        &["wecom", "actions", "set"],
        fields = &[ACTION_ID, PERMISSION]
    ),
    action!(READ, DIAGNOSTICS, "企微自检", &["wecom", "doctor"]),
    action!(
        WRITE,
        "节点",
        "按完整名称选节点",
        &["tui-api", "v1", "select-node-name"],
        fields = &[NODE_NAME]
    ),
    action!(READ, "帮助", "查看 CLI 帮助", &["--help"]),
];

pub(crate) fn action_index(argv: &[&str]) -> usize {
    ACTIONS
        .iter()
        .position(|action| action.argv == argv)
        .expect("shortcut action must be in the command catalog")
}

pub(crate) fn is_diagnostic(action: usize) -> bool {
    ACTIONS[action].argv == ["diagnose"]
}

#[derive(Clone, Eq, PartialEq)]
pub(crate) struct CommandRequest {
    pub action: usize,
    pub values: Vec<String>,
}

impl fmt::Debug for CommandRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CommandRequest")
            .field("action", &self.action)
            .finish_non_exhaustive()
    }
}

pub(crate) struct Invocation<'a> {
    pub argv: Vec<&'a str>,
    pub stdin_line: Option<&'a str>,
    pub deadline: Option<Duration>,
}

impl CommandRequest {
    pub(crate) fn invocation(
        &self,
        read_timeout: Duration,
    ) -> Result<Invocation<'_>, &'static str> {
        let action = ACTIONS.get(self.action).ok_or("未知操作。")?;
        if self.values.len() != action.fields.len() {
            return Err("输入字段数量不符。");
        }
        let mut argv = action.argv.to_vec();
        let mut stdin_line = None;
        for (field, value) in action.fields.iter().zip(&self.values) {
            if value.trim().is_empty()
                || value.len() > MAX_FIELD_BYTES
                || value.contains(['\0', '\r', '\n'])
            {
                return Err("输入必须为有效的一行，最多 4096 字节。");
            }
            if field.masked {
                stdin_line = Some(value.as_str());
            } else {
                argv.push(value);
            }
        }
        let deadline = match action.runtime {
            Runtime::Read => Some(read_timeout),
            Runtime::LongRead(seconds) => Some(Duration::from_secs(seconds)),
            Runtime::Write => None,
        };
        Ok(Invocation {
            argv,
            stdin_line,
            deadline,
        })
    }
}

#[cfg(test)]
mod tests;
