use std::ffi::OsString;
use std::io::{self, IsTerminal, Read, Write};
use std::path::Path;

use super::subscription::{self, URL_MAX_BYTES, valid_name};

pub(super) mod input;

const USAGE: &str = "用法：wrt-proxy setup|check|diagnose|start|stop|status|render-check|memory|memory-log|monitor|subscription|nodes|usage|autostart|vpn|wecom";
const SUBSCRIPTION_USAGE: &str = "用法：wrt-proxy subscription [set|update [<当前订阅> --user-agent <标识>]|list [--names]|url|add <名称>|use <名称>|rename <新名称>|import-info <名称>]";
const PROFILE_USAGE: &str =
    "订阅名称须为 1–32 个汉字、英文字母、数字、下划线或连字符，并以汉字、字母或数字开头。";
const TUI_USAGE: &str = "无效的终端面板接口命令。";

pub(crate) fn run(root: &Path, args: &[OsString]) -> Result<(), String> {
    let args: Vec<_> = args
        .iter()
        .map(|arg| arg.to_str().ok_or(USAGE))
        .collect::<Result<_, _>>()?;
    let journal = if root.join(super::wecom::CONFIG).is_file() {
        local_write(&args).map(|(label, target)| {
            super::wecom::history::Operation::start(root, "", "本机操作", label, "本机命令", target)
        })
    } else {
        None
    };
    let result = dispatch(root, args.as_slice());
    if let Some(journal) = journal {
        let _ = journal.finish(root, &result);
    }
    result
}

/// A CLI command, checked down to the router domain's own parser before anything runs.
pub(super) enum Command<'a> {
    Help,
    Setup(&'a [&'a str]),
    Wecom(super::wecom::Operation<'a>),
    /// A router domain and the arguments it receives after the router root.
    Domain(&'static str, Vec<&'a str>),
    /// A subscription change whose URL is read hidden from the terminal, or piped.
    Submit {
        args: Vec<&'a str>,
        piped: bool,
    },
    Panel(Panel<'a>),
}

/// Terminal-panel queries answered here rather than by a router domain.
pub(super) enum Panel<'a> {
    Version,
    Overview,
    Dashboard,
    VpnStatus,
    ProxySelection,
    Route { watch: bool },
    RuleSource(&'a str),
}

pub(super) fn parse<'a>(args: &'a [&'a str]) -> Result<Command<'a>, String> {
    let command = match args {
        [] | ["status", ..] => Command::Domain("router-diagnostic", vec!["status"]),
        ["-h" | "--help", ..] => Command::Help,
        ["setup", args @ ..] => Command::Setup(args),
        ["check" | "render-check" | "start" | "stop", ..] => {
            Command::Domain("router-network", args[..1].to_vec())
        }
        ["diagnose", ..] => Command::Domain("router-diagnostic", vec!["diagnose"]),
        ["memory" | "memory-log" | "monitor", ..] => {
            Command::Domain("router-monitor", args.to_vec())
        }
        ["vpn", "socks", rest @ ..] => Command::Domain("router-vpn-socks", rest.to_vec()),
        ["usage", rest @ ..] => Command::Domain("router-usage", rest.to_vec()),
        ["vpn" | "autostart", ..] => Command::Domain("router-services", args.to_vec()),
        ["wecom", args @ ..] => Command::Wecom(super::wecom::parse(args)?),
        ["nodes", args @ ..] => node_command(args)?,
        ["subscription", args @ ..] => subscription_command(args)?,
        ["tui-api", args @ ..] => tui_api(args)?,
        _ => return Err(USAGE.into()),
    };
    match &command {
        Command::Domain(domain, args) => super::parse(domain, args)?,
        Command::Submit { args, .. } => super::parse("router-subscription", args)?,
        _ => {}
    }
    Ok(command)
}

fn dispatch(root: &Path, args: &[&str]) -> Result<(), String> {
    match parse(args)? {
        Command::Help => io::stdout()
            .write_all(help(root).as_bytes())
            .map_err(|_| "无法输出帮助。".into()),
        Command::Setup(args) => super::setup::run(root, args),
        Command::Wecom(operation) => super::wecom::run(root, operation),
        Command::Domain(domain, args) => self::domain(root, domain, &args),
        Command::Submit { args, piped } => submit_subscription(root, &args, piped),
        Command::Panel(query) => panel(root, query),
    }
}

/// The tutorial, with the trailing VPN sections replaced by a note when there is no VPN client.
fn help(root: &Path) -> String {
    let text = include_str!("cli/help.txt");
    match text.split_once("\n内网 VPN\n") {
        Some((head, _)) if !super::services::vpn_installed(root) => {
            format!(
                "{head}\n内网 VPN\n  {}安装后这里会列出内网 VPN 命令。\n",
                super::VPN_MISSING
            )
        }
        _ => text.into(),
    }
}

fn local_write<'a>(args: &'a [&str]) -> Option<(&'static str, &'a str)> {
    let name = |value: &'a str| if valid_name(value) { value } else { "订阅" };
    Some(match args {
        ["start"] => ("启动分流", "启用"),
        ["stop"] => ("停止分流", "关闭"),
        ["vpn", action @ ("connect" | "disconnect")] => ("内网 VPN", action),
        [
            "vpn",
            "socks",
            action @ ("enable" | "disable" | "configure"),
        ] => ("内网 VPN SOCKS 入口", action),
        ["autostart", action @ ("enable" | "disable")] => ("分流开机自启", action),
        ["monitor", action @ ("start" | "stop")] => ("定时内存采样", action),
        ["nodes", "routing", action @ ("enable" | "disable")] => ("自动选路接管", action),
        ["nodes", "select", _]
        | [
            "tui-api",
            "v1",
            "select-node" | "select-node-name" | "select-group-member",
            ..,
        ] => ("切换节点", "本机选中节点"),
        ["nodes", "auto"] | ["tui-api", "v1", "auto-node" | "auto-group", ..] => {
            ("恢复自动选节点", "自动选择")
        }
        ["subscription", "use", target] | ["tui-api", "v1", "use-subscription", target] => {
            ("切换订阅", name(target))
        }
        ["subscription", "rename", target] => ("重命名订阅", name(target)),
        ["subscription", "add", target] | ["tui-api", "v1", "add-subscription", target] => {
            ("新增备用订阅", name(target))
        }
        ["tui-api", "v1", "remove-subscription", target] => ("删除备用订阅", name(target)),
        ["subscription", "update", ..] | ["tui-api", "v1", "update-subscription", _] => {
            ("刷新订阅", "当前订阅")
        }
        ["subscription", "set"] | ["tui-api", "v1", "set-subscription"] => {
            ("替换订阅地址", "当前订阅")
        }
        ["subscription", "sync-groups"] => ("同步订阅分组", "本地缓存"),
        ["subscription", "import-info", target] => ("导入订阅统计", name(target)),
        _ => return None,
    })
}

fn domain(root: &Path, domain: &str, args: &[&str]) -> Result<(), String> {
    let mut command = vec![domain.into(), root.into()];
    command.extend(args.iter().map(OsString::from));
    super::run(&command)
}

fn node_command<'a>(args: &'a [&'a str]) -> Result<Command<'a>, String> {
    let args = match args {
        [] => vec!["list"],
        ["score"] => vec!["scores"],
        ["score", "--json"] => vec!["scores-json"],
        ["score", "--retry"] if !io::stdin().is_terminal() => vec!["scores-retry"],
        ["auto"] | ["select", _] | ["routing", "status" | "enable" | "disable"] => args.to_vec(),
        _ => {
            return Err(
                "用法：wrt-proxy nodes [score [--json|--retry]|select <完整节点名称>|auto|routing status|enable|disable]".into(),
            );
        }
    };
    Ok(Command::Domain("router-nodes", args))
}

fn subscription_command<'a>(args: &'a [&'a str]) -> Result<Command<'a>, String> {
    let submit = || Command::Submit {
        args: args.to_vec(),
        piped: false,
    };
    let operation = match args {
        [] => return Ok(Command::Domain("router-nodes", vec!["subscription-config"])),
        ["set"] => return Ok(submit()),
        ["add", name] => {
            require_profile(name, PROFILE_USAGE)?;
            return Ok(submit());
        }
        ["use" | "rename" | "import-info", name] => {
            require_profile(name, PROFILE_USAGE)?;
            args.to_vec()
        }
        ["list", "--names"] => vec!["list-names"],
        ["sync-groups"] | ["list"] | ["url"] | ["update"] => args.to_vec(),
        ["update", name, "--user-agent", agent]
            if valid_name(name) && subscription::valid_user_agent(agent) =>
        {
            args.to_vec()
        }
        _ => return Err(SUBSCRIPTION_USAGE.into()),
    };
    Ok(Command::Domain("router-subscription", operation))
}

fn require_profile(name: &str, message: &str) -> Result<(), String> {
    if valid_name(name) {
        Ok(())
    } else {
        Err(message.into())
    }
}

fn submit_subscription(root: &Path, args: &[&str], piped: bool) -> Result<(), String> {
    let input = if piped {
        let stdin = io::stdin();
        if stdin.is_terminal() {
            return Err("终端面板通过管道提交订阅地址。".into());
        }
        let error = "请提交一行有效的订阅地址。";
        let mut bytes = Vec::new();
        stdin
            .lock()
            .take((URL_MAX_BYTES + 2) as u64)
            .read_to_end(&mut bytes)
            .map_err(|_| error)?;
        let line = bytes.strip_suffix(b"\n").ok_or(error)?;
        if line.is_empty()
            || line.len() > URL_MAX_BYTES
            || line.contains(&b'\n')
            || line.contains(&0)
        {
            return Err(error.into());
        }
        bytes
    } else {
        input::hidden_url()?
    };
    let args: Vec<_> = args.iter().map(OsString::from).collect();
    subscription::submit(root, &args, &input)
}

fn tui_api<'a>(args: &'a [&'a str]) -> Result<Command<'a>, String> {
    let ["v1", args @ ..] = args else {
        return Err("不支持的终端面板接口版本。".into());
    };
    let nodes = |args: Vec<&'a str>| Command::Domain("router-nodes", args);
    let subscriptions = |args: Vec<&'a str>| Command::Domain("router-subscription", args);
    Ok(match args {
        ["version"] => Command::Panel(Panel::Version),
        ["overview"] => Command::Panel(Panel::Overview),
        ["dashboard"] => Command::Panel(Panel::Dashboard),
        ["vpn-status"] => Command::Panel(Panel::VpnStatus),
        ["proxy-selection"] => Command::Panel(Panel::ProxySelection),
        [operation @ ("route-match" | "route-watch")] if !io::stdin().is_terminal() => {
            Command::Panel(Panel::Route {
                watch: *operation == "route-watch",
            })
        }
        ["rule-source", key] => Command::Panel(Panel::RuleSource(key)),
        ["nodes"] => nodes(vec!["json"]),
        ["node-scores"] => nodes(vec!["scores-json"]),
        ["node-scores", "retry"] if !io::stdin().is_terminal() => nodes(vec!["scores-retry"]),
        ["node-groups"]
        | ["route-group", ..]
        | ["group-members", ..]
        | ["group-workspace", ..]
        | ["probe-group-member", ..]
        | ["select-group-member", ..]
        | ["auto-group", ..] => nodes(args.to_vec()),
        ["subscriptions"] => subscriptions(vec!["list-json"]),
        ["subscriptions", "--summary"] => subscriptions(vec!["list-summaries"]),
        ["device-usage", days] => Command::Domain("router-usage", vec!["show", "--days", days]),
        ["auto-node"] => nodes(vec!["auto-json"]),
        ["select-node-name"] => nodes(vec!["select-stdin"]),
        ["select-node", snapshot, index] => nodes(vec!["select-index", snapshot, index]),
        ["probe-node", snapshot, index] => nodes(vec!["probe-index", snapshot, index]),
        ["use-subscription", name] => {
            require_profile(name, "无效的订阅名称。")?;
            subscriptions(vec!["use-json", name])
        }
        [
            operation @ ("subscription-details" | "update-subscription" | "remove-subscription"),
            name,
        ] => {
            require_profile(name, "无效的订阅名称。")?;
            let operation = match *operation {
                "subscription-details" => "detail-json",
                "update-subscription" => "update-json",
                _ => "remove-json",
            };
            subscriptions(vec![operation, name])
        }
        ["set-subscription"] => Command::Submit {
            args: vec!["set"],
            piped: true,
        },
        ["add-subscription", name] => {
            require_profile(name, "无效的订阅名称。")?;
            Command::Submit {
                args: vec!["add", name],
                piped: true,
            }
        }
        _ => return Err(TUI_USAGE.into()),
    })
}

fn panel(root: &Path, query: Panel<'_>) -> Result<(), String> {
    match query {
        Panel::Version => {
            println!("{{\"version\":1}}");
            Ok(())
        }
        Panel::Overview => super::overview::run(&[
            "overview".into(),
            root.join("var/run/wrt-proxy/active").into(),
            root.join("etc/mihomo/subscriptions/active").into(),
            root.join("proc/meminfo").into(),
        ]),
        Panel::Dashboard => super::dashboard::local(root),
        Panel::VpnStatus => super::dashboard::vpn_status(root),
        Panel::ProxySelection => super::dashboard::proxy_selection(root),
        Panel::Route { watch } => {
            super::nodes::connections::run(root, io::stdin().lock(), io::stdout().lock(), watch)
        }
        Panel::RuleSource(key) => super::nodes::route_rules::run(root, key),
    }
}

#[cfg(test)]
mod audit_tests {
    use super::local_write;

    #[test]
    fn local_operation_titles_keep_credential_arguments_out_of_history() {
        let operations: &[(&[&str], (&str, &str))] = &[
            (&["start"], ("启动分流", "启用")),
            (&["stop"], ("停止分流", "关闭")),
            (&["vpn", "connect"], ("内网 VPN", "connect")),
            (
                &["vpn", "socks", "enable"],
                ("内网 VPN SOCKS 入口", "enable"),
            ),
            (
                &["vpn", "socks", "disable"],
                ("内网 VPN SOCKS 入口", "disable"),
            ),
            (&["autostart", "disable"], ("分流开机自启", "disable")),
            (&["monitor", "stop"], ("定时内存采样", "stop")),
            (
                &["nodes", "select", "token-in-node-name"],
                ("切换节点", "本机选中节点"),
            ),
            (
                &["tui-api", "v1", "select-node-name"],
                ("切换节点", "本机选中节点"),
            ),
            (&["nodes", "auto"], ("恢复自动选节点", "自动选择")),
            (&["nodes", "routing", "enable"], ("自动选路接管", "enable")),
            (
                &["nodes", "routing", "disable"],
                ("自动选路接管", "disable"),
            ),
            (&["subscription", "use", "备用"], ("切换订阅", "备用")),
            (&["subscription", "rename", "备用"], ("重命名订阅", "备用")),
            (&["subscription", "add", "备用"], ("新增备用订阅", "备用")),
            (
                &["tui-api", "v1", "remove-subscription", "备用"],
                ("删除备用订阅", "备用"),
            ),
            (
                &[
                    "subscription",
                    "update",
                    "备用",
                    "--user-agent",
                    "private-agent",
                ],
                ("刷新订阅", "当前订阅"),
            ),
            (&["subscription", "set"], ("替换订阅地址", "当前订阅")),
            (
                &["subscription", "sync-groups"],
                ("同步订阅分组", "本地缓存"),
            ),
            (
                &["subscription", "import-info", "https://private.invalid"],
                ("导入订阅统计", "订阅"),
            ),
        ];
        for (args, expected) in operations {
            assert_eq!(local_write(args), Some(*expected), "{args:?}");
        }
        for args in [
            ["subscription", "url"],
            ["monitor", "log"],
            ["vpn", "status"],
        ] {
            assert_eq!(local_write(&args), None, "{args:?}");
        }
        assert_eq!(local_write(&["memory-log"]), None);
        assert_eq!(local_write(&["nodes", "routing", "status"]), None);
        assert_eq!(local_write(&["vpn", "socks", "show"]), None);
        assert_eq!(local_write(&["vpn", "socks", "status"]), None);
    }
}

#[cfg(test)]
mod parse_tests {
    use std::time::Duration;

    use super::parse;
    use crate::commands::{ACTIONS, CommandRequest};

    fn placeholder(label: &str) -> String {
        match label {
            "订阅名称" | "新订阅名称" => "benchsub",
            "HTTP(S) 订阅 URL" => "https://example.invalid/s",
            "订阅统计（单行）" => "upload=1; download=2; total=3; expire=4",
            "完整节点名称" => "节点A",
            "企微动作 ID" => "vpn.connect",
            "取值（off、admin 或 members）" => "admin",
            other => panic!("no placeholder for field {other}"),
        }
        .into()
    }

    #[test]
    fn every_panel_action_parses_through_every_layer() {
        for (index, action) in ACTIONS.iter().enumerate() {
            let request = CommandRequest {
                action: index,
                values: action
                    .fields
                    .iter()
                    .map(|field| placeholder(field.label))
                    .collect(),
            };
            let invocation = request.invocation(Duration::from_secs(5)).unwrap();
            assert!(
                parse(&invocation.argv).is_ok(),
                "{}: {:?} was rejected",
                action.title,
                invocation.argv
            );
        }
    }

    #[test]
    fn a_misspelled_argument_at_any_layer_is_rejected() {
        let misspelled: [&[&str]; 14] = [
            &["nodes", "routing"],
            &["nodes", "routing", "start"],
            &["nodes", "routing", "enable", "now"],
            &["monitor", "strat"],
            &["autostart", "enabel"],
            &["vpn", "conect"],
            &["subscription", "lst"],
            &["tui-api", "v1", "dashbord"],
            &["wecom", "docter"],
            &["usage", "shwo"],
            &["usage", "show", "--days", "9"],
            &["usage", "show", "--days", "0"],
            &["usage", "run", "now"],
            &["tui-api", "v1", "device-usage", "seven"],
        ];
        for args in misspelled {
            assert!(parse(args).is_err(), "{args:?} was accepted");
        }
        for args in [
            &["usage", "run"][..],
            &["nodes", "routing", "status"],
            &["nodes", "routing", "enable"],
            &["nodes", "routing", "disable"],
            &["usage", "show"],
            &["usage", "show", "--days", "8"],
            &["tui-api", "v1", "device-usage", "1"],
        ] {
            assert!(parse(args).is_ok(), "{args:?} was rejected");
        }
    }
}
