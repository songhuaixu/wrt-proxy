use std::collections::BTreeMap;
use std::path::Path;

use serde::{Serialize, Serializer};
use serde_json::Value;

use super::BotConfig;

mod settings;
pub(super) use settings::run;

pub(super) const CONFIRM: &str = "确认";
const BIND: &str = "绑定";
pub(super) const RULES_ERROR: &str = "企微配置的 actions 无效：动作 ID 见 wrt-proxy wecom actions，取值只能是 off、admin 或 members。";

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum ActionId {
    Status,
    VpnStatus,
    ProxyStatus,
    HistoryRead,
    VpnConnect,
    VpnDisconnect,
    SubscriptionList,
    SubscriptionSwitch,
    NodeGroups,
    NodeList,
    NodeProbe,
    NodeSwitch,
    NodeScores,
    SubscriptionRefresh,
    SubscriptionRename,
    SubscriptionRemove,
    SubscriptionSync,
    Diagnose,
    RouteLookup,
    ProxyToggle,
    ProxyAutostart,
    MemoryRead,
    MemorySample,
    MemoryMonitor,
    IncidentHandle,
    IncidentMute,
    WecomDoctor,
    WebhookTest,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Permission {
    Off,
    Admin,
    Members,
}

impl Permission {
    const ALL: [Self; 3] = [Self::Off, Self::Admin, Self::Members];

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Admin => "admin",
            Self::Members => "members",
        }
    }

    pub(super) fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|value| value.name() == name)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Place {
    Group,
    Private,
    Both,
}

impl Place {
    pub(super) fn admits(self, group: bool) -> bool {
        match self {
            Self::Group => group,
            Self::Private => !group,
            Self::Both => true,
        }
    }
}

struct Spec {
    id: ActionId,
    name: &'static str,
    label: &'static str,
    default: Permission,
    vpn: bool,
    text: &'static [Text],
}

struct Text {
    word: &'static str,
    verb: bool,
    place: Place,
    help: Option<&'static str>,
}

const fn said(word: &'static str, place: Place) -> Text {
    Text {
        word,
        verb: false,
        place,
        help: Some(word),
    }
}

const fn alias(word: &'static str) -> Text {
    Text {
        word,
        verb: false,
        place: Place::Group,
        help: None,
    }
}

const fn verb(word: &'static str, help: &'static str) -> Text {
    Text {
        word,
        verb: true,
        place: Place::Group,
        help: Some(help),
    }
}

const fn spec(
    id: ActionId,
    name: &'static str,
    label: &'static str,
    default: Permission,
    text: &'static [Text],
) -> Spec {
    Spec {
        id,
        name,
        label,
        default,
        vpn: false,
        text,
    }
}

impl Spec {
    const fn vpn(self) -> Self {
        Self { vpn: true, ..self }
    }
}

use ActionId as A;
use Permission::{Admin, Members};

const ACTIONS: [Spec; 28] = [
    spec(
        A::Status,
        "status",
        "查看路由器状态",
        Members,
        &[said("状态", Place::Both)],
    ),
    spec(
        A::VpnStatus,
        "vpn.status",
        "查看内网 VPN 状态",
        Members,
        &[said("内网VPN状态", Place::Both), alias("内网 VPN 状态")],
    )
    .vpn(),
    spec(
        A::ProxyStatus,
        "proxy.status",
        "查看分流状态",
        Members,
        &[said("分流状态", Place::Both)],
    ),
    spec(
        A::HistoryRead,
        "history.read",
        "查看告警与历史",
        Members,
        &[said("最近掉线", Place::Private)],
    ),
    spec(
        A::VpnConnect,
        "vpn.connect",
        "连接内网 VPN",
        Members,
        &[said("连接内网VPN", Place::Group), alias("连接内网 VPN")],
    )
    .vpn(),
    spec(
        A::VpnDisconnect,
        "vpn.disconnect",
        "断开内网 VPN",
        Members,
        &[said("断开内网VPN", Place::Group), alias("断开内网 VPN")],
    )
    .vpn(),
    spec(
        A::SubscriptionList,
        "subscription.list",
        "查看订阅",
        Members,
        &[verb("查询订阅", "查询订阅")],
    ),
    spec(
        A::SubscriptionSwitch,
        "subscription.switch",
        "切换订阅",
        Members,
        &[verb("切换订阅", "切换订阅 名称")],
    ),
    spec(
        A::NodeGroups,
        "node.groups",
        "查看分组",
        Members,
        &[verb("查询分组", "查询分组")],
    ),
    spec(
        A::NodeList,
        "node.list",
        "查看节点",
        Members,
        &[verb("查询节点", "查询节点 [页码] [分组]")],
    ),
    spec(
        A::NodeProbe,
        "node.probe",
        "节点测速",
        Members,
        &[verb("查询节点延迟", "查询节点延迟 序号")],
    ),
    spec(
        A::NodeSwitch,
        "node.switch",
        "切换节点",
        Members,
        &[verb("更换节点", "更换节点 序号")],
    ),
    spec(
        A::NodeScores,
        "node.scores",
        "出口评分",
        Members,
        &[alias("全量节点评分")],
    ),
    spec(
        A::SubscriptionRefresh,
        "subscription.refresh",
        "刷新订阅",
        Members,
        &[],
    ),
    spec(
        A::SubscriptionRename,
        "subscription.rename",
        "重命名订阅",
        Admin,
        &[],
    ),
    spec(
        A::SubscriptionRemove,
        "subscription.remove",
        "删除备用订阅",
        Admin,
        &[],
    ),
    spec(
        A::SubscriptionSync,
        "subscription.sync",
        "同步本地订阅分组",
        Admin,
        &[],
    ),
    spec(A::Diagnose, "diagnose", "诊断与检查", Members, &[]),
    spec(A::RouteLookup, "route.lookup", "查分流", Members, &[]),
    spec(A::ProxyToggle, "proxy.toggle", "启动或停止分流", Admin, &[]),
    spec(
        A::ProxyAutostart,
        "proxy.autostart",
        "分流开机自启",
        Admin,
        &[],
    ),
    spec(A::MemoryRead, "memory.read", "查看内存", Members, &[]),
    spec(A::MemorySample, "memory.sample", "记录一次内存", Admin, &[]),
    spec(
        A::MemoryMonitor,
        "memory.monitor",
        "内存定时采样",
        Admin,
        &[],
    ),
    spec(
        A::IncidentHandle,
        "incident.handle",
        "标记故障已处理",
        Members,
        &[],
    ),
    spec(A::IncidentMute, "incident.mute", "静音告警", Admin, &[]),
    spec(A::WecomDoctor, "wecom.doctor", "企微自检", Members, &[]),
    spec(A::WebhookTest, "webhook.test", "测试群 Webhook", Admin, &[]),
];

impl ActionId {
    fn spec(self) -> &'static Spec {
        ACTIONS
            .iter()
            .find(|spec| spec.id == self)
            .expect("every action is in the table")
    }

    fn parse(name: &str) -> Option<Self> {
        ACTIONS
            .iter()
            .find(|spec| spec.name == name)
            .map(|spec| spec.id)
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct Rules(BTreeMap<ActionId, Permission>);

impl Rules {
    pub(super) fn parse(value: Option<Value>) -> Result<Self, &'static str> {
        let Some(value) = value else {
            return Ok(Self::default());
        };
        let raw: BTreeMap<String, String> =
            serde_json::from_value(value).map_err(|_| RULES_ERROR)?;
        raw.iter()
            .map(|(name, value)| ActionId::parse(name).zip(Permission::parse(value)))
            .collect::<Option<_>>()
            .map(Self)
            .ok_or(RULES_ERROR)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn get(&self, id: ActionId) -> Permission {
        self.0.get(&id).copied().unwrap_or(id.spec().default)
    }

    fn with(&self, id: ActionId, permission: Permission) -> Self {
        let mut rules = self.0.clone();
        rules.insert(id, permission);
        Self(rules)
    }
}

impl Serialize for Rules {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_map(
            self.0
                .iter()
                .map(|(id, permission)| (id.spec().name, permission.name())),
        )
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Found<'a> {
    pub(super) id: ActionId,
    pub(super) argument: &'a str,
    pub(super) place: Place,
}

pub(super) fn find(text: &str) -> Option<Found<'_>> {
    let (first, rest) = split(text);
    ACTIONS.iter().find_map(|spec| {
        spec.text.iter().find_map(|trigger| {
            let argument = match trigger.verb {
                true if first == trigger.word => rest,
                false if text == trigger.word => "",
                _ => return None,
            };
            Some(Found {
                id: spec.id,
                argument,
                place: trigger.place,
            })
        })
    })
}

pub(super) fn is_known(text: &str) -> bool {
    find(text).is_some() || matches!(split(text).0, CONFIRM | BIND)
}

pub(super) fn split(command: &str) -> (&str, &str) {
    command
        .split_once(char::is_whitespace)
        .map_or((command, ""), |(verb, rest)| (verb, rest.trim()))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Denied {
    Hidden,
    AdminOnly,
}

impl Denied {
    pub(super) fn message(self) -> &'static str {
        match self {
            Self::Hidden => "此操作已关闭。",
            Self::AdminOnly => "此操作需要路由器管理员权限。",
        }
    }
}

pub(super) struct Access {
    admin: bool,
    pub(super) group: bool,
    rules: Rules,
    vpn: bool,
}

impl Access {
    pub(super) fn new(root: &Path, config: &BotConfig, user: &str, group: bool) -> Self {
        Self {
            admin: config.user_id == user,
            group,
            rules: config.actions.clone(),
            vpn: crate::core::services::vpn_installed(root),
        }
    }

    pub(super) fn anyone(root: &Path, config: &BotConfig, group: bool) -> Self {
        Self {
            admin: true,
            ..Self::new(root, config, "", group)
        }
    }

    pub(super) fn is_admin(&self) -> bool {
        self.admin
    }

    fn permission(&self, id: ActionId) -> Permission {
        if id.spec().vpn && !self.vpn {
            Permission::Off
        } else {
            self.rules.get(id)
        }
    }

    pub(super) fn check(&self, id: ActionId) -> Result<(), Denied> {
        match self.permission(id) {
            Permission::Off => Err(Denied::Hidden),
            Permission::Admin if !self.admin => Err(Denied::AdminOnly),
            _ => Ok(()),
        }
    }

    pub(super) fn allows(&self, id: ActionId) -> bool {
        self.check(id).is_ok()
    }

    fn usable(&self, verb: bool) -> Vec<&'static str> {
        ACTIONS
            .iter()
            .filter(|spec| self.allows(spec.id))
            .flat_map(|spec| spec.text)
            .filter(|text| text.verb == verb && text.place.admits(self.group))
            .filter_map(|text| text.help)
            .collect()
    }

    pub(super) fn help(&self) -> String {
        let lines: Vec<_> = [false, true]
            .into_iter()
            .map(|verb| self.usable(verb))
            .filter(|words| !words.is_empty())
            .map(|words| format!("{}。", words.join("、")))
            .collect();
        match (self.group, lines.is_empty()) {
            (true, false) => format!("可用命令：{}", lines.join("\n")),
            (false, false) => format!("可查询：{}", lines.join("\n")),
            (true, true) => "暂无可用命令。".into(),
            (false, true) => "暂无可查询的内容。".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::*;

    const ORIGINAL_HELP: &str = "可用命令：状态、内网VPN状态、分流状态、连接内网VPN、断开内网VPN。\n查询订阅、切换订阅 名称、查询分组、查询节点 [页码] [分组]、查询节点延迟 序号、更换节点 序号。";

    struct Root(PathBuf);

    impl Root {
        fn new(name: &str, vpn: bool) -> Self {
            let path = std::env::temp_dir()
                .join(format!("wrt-wecom-actions-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(path.join("etc/init.d")).unwrap();
            if vpn {
                fs::write(path.join("etc/init.d/l2tp-ipsec-client"), "#!/bin/sh\n").unwrap();
            }
            Self(path)
        }
    }

    impl Drop for Root {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn config(actions: &str) -> Result<BotConfig, &'static str> {
        let text =
            format!(r#"{{"bot_id": "bot", "secret": "secret", "user_id": "owner"{actions}}}"#);
        match super::super::config(text.as_bytes())? {
            super::super::Config::Bot(bot) => Ok(bot),
            super::super::Config::Webhook(_) => panic!("bot config expected"),
        }
    }

    #[test]
    fn without_actions_the_help_and_permissions_are_the_original_ones() {
        let root = Root::new("default", true);
        let config = config("").unwrap();
        let member = Access::new(&root.0, &config, "teammate", true);
        assert_eq!(member.help(), ORIGINAL_HELP);
        assert_eq!(
            Access::new(&root.0, &config, "owner", false).help(),
            "可查询：状态、内网VPN状态、分流状态、最近掉线。"
        );
        assert_eq!(member.check(A::IncidentMute), Err(Denied::AdminOnly));
        assert_eq!(member.check(A::NodeSwitch), Ok(()));
        assert_eq!(
            Access::new(&root.0, &config, "owner", true).check(A::IncidentMute),
            Ok(())
        );
    }

    #[test]
    fn every_original_trigger_resolves_to_one_action() {
        let cases = [
            ("状态", A::Status, ""),
            ("内网VPN状态", A::VpnStatus, ""),
            ("内网 VPN 状态", A::VpnStatus, ""),
            ("分流状态", A::ProxyStatus, ""),
            ("最近掉线", A::HistoryRead, ""),
            ("连接内网VPN", A::VpnConnect, ""),
            ("连接内网 VPN", A::VpnConnect, ""),
            ("断开内网VPN", A::VpnDisconnect, ""),
            ("断开内网 VPN", A::VpnDisconnect, ""),
            ("查询订阅 2", A::SubscriptionList, "2"),
            ("切换订阅 备用", A::SubscriptionSwitch, "备用"),
            ("查询分组", A::NodeGroups, ""),
            ("查询节点 2 PROXY", A::NodeList, "2 PROXY"),
            ("查询节点延迟 3", A::NodeProbe, "3"),
            ("更换节点 3", A::NodeSwitch, "3"),
            ("全量节点评分", A::NodeScores, ""),
        ];
        for (text, id, argument) in cases {
            let found = find(text).unwrap_or_else(|| panic!("{text} not found"));
            assert_eq!((found.id, found.argument), (id, argument), "{text}");
        }
        for text in ["状态 1", "菜单", "查询", "确认 000001", "绑定 abc"] {
            assert!(find(text).is_none(), "{text}");
        }
        assert!(is_known("确认 000001") && is_known("绑定 abc") && !is_known("菜单"));
    }

    #[test]
    fn configured_values_turn_actions_off_or_restrict_them_to_the_admin() {
        let root = Root::new("configured", true);
        let config = config(
            r#", "actions": {"status": "off", "vpn.connect": "admin", "incident.mute": "members"}"#,
        )
        .unwrap();
        let member = Access::new(&root.0, &config, "teammate", true);
        let admin = Access::new(&root.0, &config, "owner", true);
        assert_eq!(member.check(A::Status), Err(Denied::Hidden));
        assert_eq!(admin.check(A::Status), Err(Denied::Hidden));
        assert_eq!(member.check(A::VpnConnect), Err(Denied::AdminOnly));
        assert_eq!(admin.check(A::VpnConnect), Ok(()));
        assert_eq!(member.check(A::IncidentMute), Ok(()));
        assert_eq!(
            member.help(),
            "可用命令：内网VPN状态、分流状态、断开内网VPN。\n查询订阅、切换订阅 名称、查询分组、查询节点 [页码] [分组]、查询节点延迟 序号、更换节点 序号。"
        );
        assert_eq!(
            admin.help(),
            "可用命令：内网VPN状态、分流状态、连接内网VPN、断开内网VPN。\n查询订阅、切换订阅 名称、查询分组、查询节点 [页码] [分组]、查询节点延迟 序号、更换节点 序号。"
        );
    }

    #[test]
    fn vpn_actions_are_hidden_without_the_vpn_client() {
        let root = Root::new("no-vpn", false);
        let config = config(r#", "actions": {"vpn.connect": "members"}"#).unwrap();
        let admin = Access::new(&root.0, &config, "owner", true);
        for id in [A::VpnStatus, A::VpnConnect, A::VpnDisconnect] {
            assert_eq!(admin.check(id), Err(Denied::Hidden));
        }
        assert_eq!(
            admin.help(),
            "可用命令：状态、分流状态。\n查询订阅、切换订阅 名称、查询分组、查询节点 [页码] [分组]、查询节点延迟 序号、更换节点 序号。"
        );
    }

    #[test]
    fn unknown_action_ids_and_values_reject_the_whole_config() {
        for actions in [
            r#", "actions": {"vpn.reboot": "off"}"#,
            r#", "actions": {"vpn.connect": "everyone"}"#,
            r#", "actions": {"vpn.connect": true}"#,
            r#", "actions": ["vpn.connect"]"#,
        ] {
            assert_eq!(config(actions).err(), Some(RULES_ERROR), "{actions}");
        }
    }

    #[test]
    fn saved_actions_survive_a_rewrite_of_the_config() {
        let bot = config(r#", "actions": {"node.switch": "admin", "status": "off"}"#).unwrap();
        let saved = serde_json::to_value(&bot).unwrap();
        assert_eq!(
            saved["actions"],
            serde_json::json!({"status": "off", "node.switch": "admin"})
        );
        let plain = serde_json::to_value(config("").unwrap()).unwrap();
        assert!(plain.get("actions").is_none());
    }
}
